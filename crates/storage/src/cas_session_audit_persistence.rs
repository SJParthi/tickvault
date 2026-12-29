//! `cas_session_audit` — one SEBI 5-year durable audit row per trading day's
//! Closing Auction Session (CAS) capture window (Wave-22).
//!
//! Records every daily CAS window outcome (normal, zero-packet, conservation
//! mismatch, 804/805/806 abort, subscribe failure, or cohort-empty) alongside
//! actual QuestDB `SELECT count() FROM cas_snapshots WHERE ts IN '<today>'`
//! verification, backed by [`AuditSpillTable::CasSessionAudit`] so a QuestDB
//! outage at `15:41 IST` spills durably to `data/spill/audit/cas_session_audit/`
//! and replays automatically once QuestDB recovers.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS cas_session_audit (
//!     ts                     TIMESTAMP,
//!     trading_date_ist       TIMESTAMP,
//!     feed                   SYMBOL,
//!     verdict                SYMBOL,
//!     reason                 SYMBOL,
//!     cohort_universe_len    LONG,
//!     cohort_fno_count       LONG,
//!     cohort_truncated_count LONG,
//!     subscribed             LONG,
//!     aborted_today          BOOLEAN,
//!     abort_code             LONG,
//!     stock_packets          LONG,
//!     index_id_packets       LONG,
//!     index_name_packets     LONG,
//!     ato_packets            LONG,
//!     rows_staged            LONG,
//!     rows_encoded           LONG,
//!     rows_spilled           LONG,
//!     rows_wal_deferred      LONG,
//!     rows_dropped           LONG,
//!     rows_encode_failed     LONG,
//!     dlq_rescued            LONG,
//!     dlq_replayed           LONG,
//!     db_cas_rows            LONG
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, trading_date_ist, feed);
//! ```

use anyhow::{Context, Result};
use tracing::{error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;

use crate::audit_spill::{AuditSpill, AuditSpillTable};
use crate::tick_ilp::{IlpLine, OwnIlpBuffer};

/// QuestDB table name.
pub const CAS_SESSION_AUDIT_TABLE: &str = "cas_session_audit";

/// DEDUP UPSERT key — `ts` first, then the trading date and `feed`.
/// Per-day session receipt (not per-instrument), so I-P1-11 `(security_id, segment)` is N/A.
pub const DEDUP_KEY_CAS_SESSION_AUDIT: &str = "ts, trading_date_ist, feed";

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;
const QUESTDB_WRITE_TIMEOUT_SECS: u64 = 10;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// `(column, type)` for every column, in DDL order.
pub const CAS_SESSION_AUDIT_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("verdict", "SYMBOL"),
    ("reason", "SYMBOL"),
    ("cohort_universe_len", "LONG"),
    ("cohort_fno_count", "LONG"),
    ("cohort_truncated_count", "LONG"),
    ("subscribed", "LONG"),
    ("aborted_today", "BOOLEAN"),
    ("abort_code", "LONG"),
    ("stock_packets", "LONG"),
    ("index_id_packets", "LONG"),
    ("index_name_packets", "LONG"),
    ("ato_packets", "LONG"),
    ("rows_staged", "LONG"),
    ("rows_encoded", "LONG"),
    ("rows_spilled", "LONG"),
    ("rows_wal_deferred", "LONG"),
    ("rows_dropped", "LONG"),
    ("rows_encode_failed", "LONG"),
    ("dlq_rescued", "LONG"),
    ("dlq_replayed", "LONG"),
    ("db_cas_rows", "LONG"),
];

/// One daily CAS session audit receipt, ready for ILP persistence (`Copy`, zero heap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CasSessionAuditRow {
    /// Instant of the audit check (IST epoch nanos). Designated timestamp.
    pub checked_at_ist_nanos: i64,
    /// Any instant on the audited IST trading day (IST epoch nanos).
    pub day_ist_nanos: i64,
    /// Feed identifier (e.g. `Feed::Dhan`).
    pub feed: Feed,
    /// `ok` / `aborted` / `zero_packets` / `mismatch` / `subscribe_failed` / `cohort_empty` /
    /// `partial` (overlay incomplete, packets refused, or no receipt until a restart) / `db_partial` (rows staged but not in the table yet).
    pub verdict: &'static str,
    /// Fixed short cause token (never free text).
    pub reason: &'static str,
    pub cohort_universe_len: i64,
    pub cohort_fno_count: i64,
    pub cohort_truncated_count: i64,
    pub subscribed: i64,
    pub aborted_today: bool,
    pub abort_code: i64,
    pub stock_packets: i64,
    pub index_id_packets: i64,
    pub index_name_packets: i64,
    pub ato_packets: i64,
    pub rows_staged: i64,
    pub rows_encoded: i64,
    pub rows_spilled: i64,
    pub rows_wal_deferred: i64,
    pub rows_dropped: i64,
    pub rows_encode_failed: i64,
    pub dlq_rescued: i64,
    pub dlq_replayed: i64,
    /// Actual `SELECT count() FROM cas_snapshots WHERE ts IN '<today>'` (`-1` if unreadable).
    pub db_cas_rows: i64,
}

impl CasSessionAuditRow {
    /// IST midnight of the checked trading day in IST epoch nanos. O(1).
    #[must_use]
    pub const fn trading_date_ist_nanos(&self) -> i64 {
        self.day_ist_nanos
            .saturating_sub(self.day_ist_nanos.rem_euclid(NANOS_PER_DAY))
    }

    /// Computes IST epoch nanos from UTC Unix seconds. O(1).
    #[must_use]
    pub const fn ist_nanos_from_utc_secs(utc_secs: i64) -> i64 {
        utc_secs
            .saturating_mul(1_000_000_000)
            .saturating_add(IST_UTC_OFFSET_NANOS)
    }
}

/// Idempotent `CREATE TABLE` DDL for `cas_session_audit`. Pure.
#[must_use]
pub fn cas_session_audit_create_ddl() -> String {
    let mut cols = String::with_capacity(512);
    for (idx, (name, ty)) in CAS_SESSION_AUDIT_COLUMNS.iter().enumerate() {
        if idx > 0 {
            cols.push_str(", ");
        }
        cols.push_str(name);
        cols.push(' ');
        cols.push_str(ty);
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {CAS_SESSION_AUDIT_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_CAS_SESSION_AUDIT});"
    )
}

/// Idempotent DDL sequence: `CREATE TABLE` -> `ALTER ADD COLUMN IF NOT EXISTS` -> `DEDUP ENABLE`.
#[must_use]
pub fn cas_session_audit_ddl_statements() -> Vec<String> {
    let mut stmts = Vec::with_capacity(CAS_SESSION_AUDIT_COLUMNS.len() + 1);
    stmts.push(cas_session_audit_create_ddl());
    for &(col, ty) in CAS_SESSION_AUDIT_COLUMNS {
        if col == "ts" {
            continue;
        }
        stmts.push(format!(
            "ALTER TABLE {CAS_SESSION_AUDIT_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    stmts.push(format!(
        "ALTER TABLE {CAS_SESSION_AUDIT_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_CAS_SESSION_AUDIT});"
    ));
    stmts
}

/// Formats one [`CasSessionAuditRow`] into a pure ILP v1 line (nanosecond precision). O(1).
pub fn encode_cas_session_audit_ilp(row: &CasSessionAuditRow) -> Result<Vec<u8>> {
    let mut buf = OwnIlpBuffer::new();
    buf.reserve(512);
    buf.table(CAS_SESSION_AUDIT_TABLE).context("table")?;
    buf.symbol("feed", row.feed.as_str()).context("feed")?;
    buf.symbol("verdict", row.verdict).context("verdict")?;
    buf.symbol("reason", row.reason).context("reason")?;
    buf.column_ts_nanos("trading_date_ist", row.trading_date_ist_nanos())
        .context("trading_date_ist")?;
    buf.column_i64("cohort_universe_len", row.cohort_universe_len)
        .context("cohort_universe_len")?;
    buf.column_i64("cohort_fno_count", row.cohort_fno_count)
        .context("cohort_fno_count")?;
    buf.column_i64("cohort_truncated_count", row.cohort_truncated_count)
        .context("cohort_truncated_count")?;
    buf.column_i64("subscribed", row.subscribed)
        .context("subscribed")?;
    buf.column_bool("aborted_today", row.aborted_today)
        .context("aborted_today")?;
    buf.column_i64("abort_code", row.abort_code)
        .context("abort_code")?;
    buf.column_i64("stock_packets", row.stock_packets)
        .context("stock_packets")?;
    buf.column_i64("index_id_packets", row.index_id_packets)
        .context("index_id_packets")?;
    buf.column_i64("index_name_packets", row.index_name_packets)
        .context("index_name_packets")?;
    buf.column_i64("ato_packets", row.ato_packets)
        .context("ato_packets")?;
    buf.column_i64("rows_staged", row.rows_staged)
        .context("rows_staged")?;
    buf.column_i64("rows_encoded", row.rows_encoded)
        .context("rows_encoded")?;
    buf.column_i64("rows_spilled", row.rows_spilled)
        .context("rows_spilled")?;
    buf.column_i64("rows_wal_deferred", row.rows_wal_deferred)
        .context("rows_wal_deferred")?;
    buf.column_i64("rows_dropped", row.rows_dropped)
        .context("rows_dropped")?;
    buf.column_i64("rows_encode_failed", row.rows_encode_failed)
        .context("rows_encode_failed")?;
    buf.column_i64("dlq_rescued", row.dlq_rescued)
        .context("dlq_rescued")?;
    buf.column_i64("dlq_replayed", row.dlq_replayed)
        .context("dlq_replayed")?;
    buf.column_i64("db_cas_rows", row.db_cas_rows)
        .context("db_cas_rows")?;
    buf.at_nanos(row.checked_at_ist_nanos)
        .context("designated timestamp")?;
    Ok(buf.as_bytes().to_vec())
}

/// Ensures `cas_session_audit` exists with all columns and its 3-column DEDUP key.
pub async fn ensure_cas_session_audit_table(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match crate::http_client::build_probe_client(QUESTDB_DDL_TIMEOUT_SECS) {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_audit_ddl_client_build",
                ?err,
                "CAS-CAPTURE-01: failed to build HTTP client for cas_session_audit DDL"
            );
            return false;
        }
    };
    let mut all_ok = true;
    for stmt in cas_session_audit_ddl_statements() {
        match client
            .get(&base_url)
            .query(&[("query", &stmt)])
            .send()
            .await
        {
            Ok(resp) => {
                if let Err(rej) = crate::http_client::check_questdb_ddl_response(resp).await {
                    warn!(
                        status = %rej.status,
                        error_envelope = rej.error_envelope,
                        body = %rej.body_snippet,
                        stmt = %stmt,
                        "cas_session_audit DDL statement refused by QuestDB"
                    );
                    all_ok = false;
                }
            }
            Err(err) => {
                warn!(
                    ?err,
                    stmt = %stmt,
                    "cas_session_audit DDL request failed; short-circuiting remaining statements"
                );
                return false;
            }
        }
    }
    all_ok
}

/// Queries `SELECT count() FROM cas_snapshots WHERE ts IN '<ist_date>'` via HTTP `/exec`.
/// Returns `Some(count)` on success or `None` if QuestDB is unreachable or the query fails.
pub async fn query_db_cas_rows_for_day(
    questdb_config: &QuestDbConfig,
    ist_date: &str,
) -> Option<i64> {
    if ist_date.len() != 10 || chrono::NaiveDate::parse_from_str(ist_date, "%Y-%m-%d").is_err() {
        warn!(
            ist_date,
            "query_db_cas_rows_for_day rejected invalid YYYY-MM-DD date"
        );
        return None;
    }
    let url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let query = format!("SELECT count() FROM cas_snapshots WHERE ts IN '{ist_date}'");
    let client = match crate::http_client::build_probe_client(QUESTDB_DDL_TIMEOUT_SECS) {
        Ok(c) => c,
        Err(err) => {
            warn!(
                ist_date,
                ?err,
                "query_db_cas_rows_for_day failed to build QuestDB probe HTTP client"
            );
            return None;
        }
    };
    let resp = match client
        .get(&url)
        .query(&[("query", query.as_str())])
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!(
                ist_date,
                ?err,
                "query_db_cas_rows_for_day HTTP /exec request failed"
            );
            return None;
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!(
            ist_date,
            %status,
            body = %body,
            "query_db_cas_rows_for_day QuestDB /exec returned non-2xx"
        );
        return None;
    }
    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            warn!(
                ist_date,
                ?err,
                "query_db_cas_rows_for_day failed decoding QuestDB JSON response"
            );
            return None;
        }
    };
    let count = body
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(serde_json::Value::as_array)
        .and_then(|cols| cols.first())
        .and_then(serde_json::Value::as_i64);
    if count.is_none() {
        warn!(
            ist_date,
            "query_db_cas_rows_for_day received unexpected QuestDB /exec dataset shape"
        );
    }
    count
}

/// Outcome of persisting one daily `cas_session_audit` receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasSessionAuditWriteOutcome {
    /// Confirmed written directly to QuestDB `/write?precision=n`.
    Persisted,
    /// QuestDB was unavailable or unkeyed; receipt safely spooled to `data/spill/audit/cas_session_audit/`.
    Spilled,
    /// Both QuestDB write and audit spill failed.
    Failed,
}

/// Persists one daily [`CasSessionAuditRow`] into QuestDB `cas_session_audit`,
/// falling back durably to [`AuditSpillTable::CasSessionAudit`] on any outage.
pub async fn write_or_queue_cas_session_audit_row(
    questdb_config: &QuestDbConfig,
    row: &CasSessionAuditRow,
) -> CasSessionAuditWriteOutcome {
    let spool = AuditSpill::for_table(AuditSpillTable::CasSessionAudit);
    write_or_queue_cas_session_audit_row_with_spool(questdb_config, row, &spool, true).await
}

async fn write_or_queue_cas_session_audit_row_with_spool(
    questdb_config: &QuestDbConfig,
    row: &CasSessionAuditRow,
    spool: &AuditSpill,
    spawn_drain: bool,
) -> CasSessionAuditWriteOutcome {
    let payload = match encode_cas_session_audit_ilp(row) {
        Ok(p) => p,
        Err(err) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_audit_encode_failed",
                ?err,
                "CAS-CAPTURE-01: failed encoding cas_session_audit ILP row"
            );
            return CasSessionAuditWriteOutcome::Failed;
        }
    };

    // Wave-26/27 (DA-13b): never rely on a raw HTTP 204 direct POST while
    // QuestDB's WAL sink is suspect or transitions through a suspicion episode
    // mid-ensure/mid-POST. Bracket with suspect_episode_count() and fall
    // through to the DA-13b confirmed AuditSpill disk tier on any suspicion.
    let wm = crate::wal_applied_watermark::applied_watermark();
    let pre_episode = wm.suspect_episode_count();
    let sink_suspect = wm.is_sink_suspect();
    let ensured = !sink_suspect && ensure_cas_session_audit_table(questdb_config).await;
    if ensured {
        let write_url = format!(
            "http://{}:{}/write?precision=n",
            questdb_config.host, questdb_config.http_port
        );
        if let Ok(client) = crate::http_client::build_probe_client(QUESTDB_WRITE_TIMEOUT_SECS) {
            match client.post(&write_url).body(payload.clone()).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let post_suspect = wm.is_sink_suspect();
                    let post_episode = wm.suspect_episode_count();
                    if post_suspect || post_episode != pre_episode {
                        warn!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            verdict = row.verdict,
                            "CAS-CAPTURE-01: QuestDB WAL turned suspect during cas_session_audit POST; spooling to DA-13b audit_spill"
                        );
                    } else {
                        info!(
                            verdict = row.verdict,
                            reason = row.reason,
                            subscribed = row.subscribed,
                            rows_staged = row.rows_staged,
                            db_cas_rows = row.db_cas_rows,
                            "persisted daily cas_session_audit receipt to QuestDB"
                        );
                        return CasSessionAuditWriteOutcome::Persisted;
                    }
                }
                Ok(resp) => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_audit_write_rejected",
                        status = resp.status().as_u16(),
                        verdict = row.verdict,
                        "CAS-CAPTURE-01: cas_session_audit HTTP /write rejected; spooling to audit_spill"
                    );
                }
                Err(err) => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_audit_write_failed",
                        ?err,
                        verdict = row.verdict,
                        "CAS-CAPTURE-01: cas_session_audit HTTP /write failed; spooling to audit_spill"
                    );
                }
            }
        }
    }

    // Spill FIRST via `audit_spill::spill_failed_batch` off the shared Tokio
    // worker thread (updates `tv_audit_spill_rows_total` /
    // `tv_audit_spill_refused_rows_total`), then ensure the drain task is armed
    // AFTER the file exists on disk.
    let spilled = crate::off_worker::off_worker(|| {
        crate::audit_spill::spill_failed_batch(Some(spool), &payload, 1)
    });
    if spawn_drain {
        let _ = crate::audit_spill::spawn_audit_spill_drain_once(
            AuditSpillTable::CasSessionAudit,
            questdb_config,
        );
    }
    if spilled {
        warn!(
            verdict = row.verdict,
            reason = row.reason,
            "spooled daily cas_session_audit receipt to data/spill/audit/cas_session_audit/"
        );
        CasSessionAuditWriteOutcome::Spilled
    } else {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_audit_spill_failed",
            verdict = row.verdict,
            "CAS-CAPTURE-01: failed spooling daily cas_session_audit receipt"
        );
        CasSessionAuditWriteOutcome::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sample_row() -> CasSessionAuditRow {
        CasSessionAuditRow {
            checked_at_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
            day_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
            feed: Feed::Dhan,
            verdict: "ok",
            reason: "window_complete",
            cohort_universe_len: 869,
            cohort_fno_count: 224,
            cohort_truncated_count: 469,
            subscribed: 400,
            aborted_today: false,
            abort_code: 0,
            stock_packets: 12_345,
            index_id_packets: 678,
            index_name_packets: 90,
            ato_packets: 421,
            rows_staged: 13_113,
            rows_encoded: 13_113,
            rows_spilled: 0,
            rows_wal_deferred: 0,
            rows_dropped: 0,
            rows_encode_failed: 0,
            dlq_rescued: 0,
            dlq_replayed: 0,
            db_cas_rows: 13_113,
        }
    }

    #[test]
    fn test_cas_session_audit_create_ddl_cas_session_audit_ddl_statements_and_encode_cas_session_audit_ilp()
     {
        let ddl = cas_session_audit_create_ddl();
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS cas_session_audit"));
        assert!(ddl.contains("PARTITION BY DAY WAL"));
        assert!(ddl.contains("DEDUP UPSERT KEYS(ts, trading_date_ist, feed)"));
        let stmts = cas_session_audit_ddl_statements();
        assert_eq!(stmts.len(), CAS_SESSION_AUDIT_COLUMNS.len() + 1);
        assert!(stmts.last().unwrap().contains("DEDUP ENABLE UPSERT KEYS"));

        let row = sample_row();
        assert_eq!(row.trading_date_ist_nanos() % NANOS_PER_DAY, 0);
        let ilp = encode_cas_session_audit_ilp(&row).expect("encode");
        let text = std::str::from_utf8(&ilp).expect("utf8");
        assert!(text.starts_with("cas_session_audit,feed=dhan,verdict=ok,reason=window_complete "));
        assert!(text.contains("cohort_fno_count=224i"));
        assert!(text.contains("db_cas_rows=13113i"));
        assert!(text.ends_with('\n'));
    }

    #[tokio::test]
    async fn test_query_db_cas_rows_for_day_ensure_cas_session_audit_table_and_write_or_queue_cas_session_audit_row()
     {
        // Invalid date string rejected before network I/O.
        let unreachable_cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert_eq!(
            query_db_cas_rows_for_day(&unreachable_cfg, "bad-date").await,
            None
        );
        assert_eq!(
            query_db_cas_rows_for_day(&unreachable_cfg, "2026-99-99").await,
            None
        );
        assert_eq!(
            query_db_cas_rows_for_day(&unreachable_cfg, "2026-02-30").await,
            None
        );
        assert_eq!(
            query_db_cas_rows_for_day(&unreachable_cfg, "2026-1-05").await,
            None
        );

        // Mock QuestDB server answering /exec (count + DDL) and /write (204).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("POST /write") {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if req.contains("SELECT") {
                    let body = r#"{"dataset":[[13113]]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                        .to_string()
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let ok_cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: addr.port(),
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert_eq!(
            query_db_cas_rows_for_day(&ok_cfg, "2026-12-10").await,
            Some(13_113)
        );
        assert!(ensure_cas_session_audit_table(&ok_cfg).await);
        assert!(!ensure_cas_session_audit_table(&unreachable_cfg).await);

        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-session-audit-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
        let spool = AuditSpill::in_dir(AuditSpillTable::CasSessionAudit, tmp_dir.clone());
        let row = sample_row();
        assert_eq!(
            write_or_queue_cas_session_audit_row(&ok_cfg, &row).await,
            CasSessionAuditWriteOutcome::Persisted
        );
        assert_eq!(
            write_or_queue_cas_session_audit_row_with_spool(&ok_cfg, &row, &spool, false).await,
            CasSessionAuditWriteOutcome::Persisted
        );

        // Unreachable QuestDB falls back durably to AuditSpill.
        assert_eq!(
            write_or_queue_cas_session_audit_row_with_spool(&unreachable_cfg, &row, &spool, false)
                .await,
            CasSessionAuditWriteOutcome::Spilled
        );
        let entries: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("read_dir")
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ilp"))
            .collect();
        assert_eq!(entries.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
