//! `token_event_audit`: one row per thing that happened to our Dhan token.
//!
//! The rows answer, long after the day: which token did we run on, was it the
//! shared one or one we made ourselves, who asked for a new one, when did it
//! end, and which tries failed. The token itself is never in a row.
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS token_event_audit (
//!     ts                TIMESTAMP,  -- the event (IST nanos)
//!     trading_date_ist  TIMESTAMP,  -- IST midnight of ts
//!     feed              SYMBOL,     -- dhan
//!     trigger           SYMBOL,     -- boot / scheduled / low_headroom / explicit / stale_credential
//!     method            SYMBOL,     -- shared_parameter / saved_file / renewed / logged_in / renew_or_login
//!     outcome           SYMBOL,     -- adopted / adopted_unverified / renewed / logged_in / deferred / failed
//!     expires_at        TIMESTAMP,  -- end of the token held after the event, NULL = none held
//!     generation        LONG        -- how many tokens this process had installed by then
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, feed, trigger, method, outcome, generation);
//! ```
//!
//! About the account, not an instrument, so there is no `security_id` and no
//! `segment` in the key; `feed` is in it.
//!
//! Cold: a handful of rows a day, through a bounded queue to one task. A row
//! the database did not take goes to `data/spill/audit/token_event_audit` and
//! is replayed. Honest limits: rows still queued when the process stops are
//! lost (the log line and the counter remain), and a process that never calls
//! [`start_token_event_log`] writes none.

use std::sync::OnceLock;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{error, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;

use crate::audit_spill::{
    AuditSpill, AuditSpillTable, confirm_or_rescue_post_flush, spawn_audit_spill_drain_once,
    spill_failed_batch,
};
use crate::tick_ilp::{IlpLine, OwnIlpBuffer};

/// QuestDB table name.
pub const TOKEN_EVENT_AUDIT_TABLE: &str = "token_event_audit";

/// DEDUP UPSERT key: the same event sent twice is one row.
pub const DEDUP_KEY_TOKEN_EVENT_AUDIT: &str = "ts, feed, trigger, method, outcome, generation";

const QUESTDB_TIMEOUT_SECS: u64 = 5;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Events that may wait for the writer. A day has a handful.
const TOKEN_EVENT_QUEUE_DEPTH: usize = 256;

/// `(column, type)` for every column, in DDL order.
pub const TOKEN_EVENT_AUDIT_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("trigger", "SYMBOL"),
    ("method", "SYMBOL"),
    ("outcome", "SYMBOL"),
    ("expires_at", "TIMESTAMP"),
    ("generation", "LONG"),
];

/// One event. Every field is a fixed word or a number, so no secret and no
/// text from the broker can reach a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenEventRow {
    /// When it happened (IST epoch nanos), the designated timestamp.
    pub ts_ist_nanos: i64,
    /// Who asked for the token.
    pub trigger: &'static str,
    /// Where the token came from, or was asked for.
    pub method: &'static str,
    /// What came of it.
    pub outcome: &'static str,
    /// End of the token held after the event (IST epoch nanos), `None` when
    /// none is held.
    pub expires_at_ist_nanos: Option<i64>,
    /// Tokens this process had installed by then.
    pub generation: i64,
}

/// `CREATE`, one `ADD COLUMN IF NOT EXISTS` per column, `DEDUP ENABLE`. Pure.
#[must_use]
pub fn token_event_audit_ddl_statements() -> Vec<String> {
    // O(1) EXEMPT: begin — cold: a fixed 8-column list, once per process.
    let cols = TOKEN_EVENT_AUDIT_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = vec![format!(
        "CREATE TABLE IF NOT EXISTS {TOKEN_EVENT_AUDIT_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_TOKEN_EVENT_AUDIT});"
    )];
    for (col, ty) in TOKEN_EVENT_AUDIT_COLUMNS.iter().skip(1) {
        out.push(format!(
            "ALTER TABLE {TOKEN_EVENT_AUDIT_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    out.push(format!(
        "ALTER TABLE {TOKEN_EVENT_AUDIT_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_TOKEN_EVENT_AUDIT});"
    ));
    // O(1) EXEMPT: end
    out
}

/// One event as an ILP line. No token held means `expires_at` is left out
/// (NULL).
///
/// # Errors
/// A negative designated timestamp.
pub fn encode_token_event_ilp(row: &TokenEventRow) -> Result<Vec<u8>> {
    let mut buf = OwnIlpBuffer::new();
    buf.table(TOKEN_EVENT_AUDIT_TABLE).context("table")?;
    buf.symbol("feed", Feed::Dhan.as_str()).context("feed")?;
    buf.symbol("trigger", row.trigger).context("trigger")?;
    buf.symbol("method", row.method).context("method")?;
    buf.symbol("outcome", row.outcome).context("outcome")?;
    let midnight = row
        .ts_ist_nanos
        .saturating_sub(row.ts_ist_nanos.rem_euclid(NANOS_PER_DAY));
    buf.column_ts_nanos("trading_date_ist", midnight)
        .context("trading_date_ist")?;
    if let Some(end) = row.expires_at_ist_nanos {
        buf.column_ts_nanos("expires_at", end)
            .context("expires_at")?;
    }
    buf.column_i64("generation", row.generation)
        .context("generation")?;
    buf.at_nanos(row.ts_ist_nanos)
        .context("designated timestamp")?;
    Ok(buf.as_bytes().to_vec())
}

/// Ensures the table with its DEDUP key. `false` when any statement failed;
/// the caller then writes nothing to the table, so QuestDB can never create
/// it without the key.
pub async fn ensure_token_event_audit_table(questdb: &QuestDbConfig) -> bool {
    let Ok(client) = crate::http_client::build_probe_client(QUESTDB_TIMEOUT_SECS) else {
        return false;
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    for stmt in token_event_audit_ddl_statements() {
        match client.get(&url).query(&[("query", &stmt)]).send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                warn!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    status = %r.status(),
                    %stmt,
                    "token_event_audit: DDL refused"
                );
                return false;
            }
            Err(err) => {
                warn!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    ?err,
                    "token_event_audit: DDL request failed"
                );
                return false;
            }
        }
    }
    true
}

/// Posts one encoded row. `true` when QuestDB answered 2xx.
async fn post_row(questdb: &QuestDbConfig, body: Vec<u8>) -> bool {
    let Ok(client) = crate::http_client::build_probe_client(QUESTDB_TIMEOUT_SECS) else {
        return false;
    };
    let url = format!(
        "http://{}:{}/write?precision=n",
        questdb.host, questdb.http_port
    );
    match client.post(&url).body(body).send().await {
        Ok(resp) if resp.status().is_success() => true,
        Ok(resp) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                status = %resp.status(),
                "token_event_audit: write refused; the row goes to disk"
            );
            false
        }
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                ?err,
                "token_event_audit: write failed; the row goes to disk"
            );
            false
        }
    }
}

/// Writes every queued event until the last sender is gone: to the table once
/// it is ensured, else to the disk tier.
async fn run_token_event_writer(
    mut rows: mpsc::Receiver<TokenEventRow>,
    questdb: QuestDbConfig,
    spill: AuditSpill,
) {
    let mut ensured = false;
    while let Some(row) = rows.recv().await {
        let body = match encode_token_event_ilp(&row) {
            Ok(body) => body,
            Err(err) => {
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    ?err,
                    "token_event_audit: a row could not be encoded and is not stored"
                );
                continue;
            }
        };
        let wal = crate::wal_applied_watermark::applied_watermark();
        let episode = wal.suspect_episode_count();
        if !ensured {
            ensured = ensure_token_event_audit_table(&questdb).await;
        }
        let posted = ensured && post_row(&questdb, body.clone()).await;
        // Each arm that fails logs and counts itself (`spill_failed_batch`).
        crate::off_worker::off_worker(|| {
            if posted {
                let _confirmed = confirm_or_rescue_post_flush(Some(&spill), episode, &body, 1);
            } else {
                let _spilled = spill_failed_batch(Some(&spill), &body, 1);
            }
        });
    }
}

/// Where the token code puts its events. A clone per holder.
#[derive(Debug, Clone)]
pub struct TokenEventSender(mpsc::Sender<TokenEventRow>);

impl TokenEventSender {
    /// A sender and the queue it fills, `depth` events deep.
    #[must_use]
    pub fn channel(depth: usize) -> (Self, mpsc::Receiver<TokenEventRow>) {
        let (tx, rx) = mpsc::channel(depth.max(1));
        (Self(tx), rx)
    }

    /// Queues one event; never waits, so a stuck database cannot hold a
    /// login back. `false` when the event could not be queued; it is then
    /// lost, logged and counted with the other refused audit rows.
    pub fn record(&self, row: TokenEventRow) -> bool {
        let Err(err) = self.0.try_send(row) else {
            return true;
        };
        metrics::counter!(
            "tv_audit_spill_refused_rows_total",
            "table" => TOKEN_EVENT_AUDIT_TABLE
        )
        .increment(1);
        error!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            trigger = row.trigger,
            outcome = row.outcome,
            %err,
            "token_event_audit: the queue refused a row; it is not stored"
        );
        false
    }
}

static PROCESS_SENDER: OnceLock<TokenEventSender> = OnceLock::new();

/// The process's event sender, `None` until [`start_token_event_log`] ran.
#[must_use]
pub fn token_event_sender() -> Option<TokenEventSender> {
    PROCESS_SENDER.get().cloned()
}

/// Starts the writer task and the disk tier's replay, once per process. Call
/// it before the first login. `true` when this call started them.
// TEST-EXEMPT: process-wide OnceLock plus a spawn; its loop is tested as run_token_event_writer and its call site is pinned in ensure_ddl_boot_wiring_guard.
pub fn start_token_event_log(questdb: &QuestDbConfig) -> bool {
    let (sender, rows) = TokenEventSender::channel(TOKEN_EVENT_QUEUE_DEPTH);
    if PROCESS_SENDER.set(sender).is_err() {
        return false;
    }
    spawn_audit_spill_drain_once(AuditSpillTable::TokenEventAudit, questdb);
    tokio::spawn(run_token_event_writer(
        rows,
        questdb.clone(),
        AuditSpill::for_table(AuditSpillTable::TokenEventAudit),
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_spill::test_support::TestDir;

    const DAY: i64 = 1_765_152_000_000_000_000;

    fn row() -> TokenEventRow {
        TokenEventRow {
            ts_ist_nanos: DAY + 5,
            trigger: "boot",
            method: "shared_parameter",
            outcome: "adopted",
            expires_at_ist_nanos: Some(DAY + 7),
            generation: 1,
        }
    }

    fn dead_database() -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    #[test]
    fn test_token_event_audit_ddl_statements_key_and_self_heal() {
        let s = token_event_audit_ddl_statements();
        assert_eq!(s.len(), TOKEN_EVENT_AUDIT_COLUMNS.len() + 1);
        assert!(s[0].contains("PARTITION BY DAY WAL"));
        assert!(s[0].contains("DEDUP UPSERT KEYS(ts, feed, trigger, method, outcome, generation)"));
        assert!(s.last().is_some_and(|l| l.contains("DEDUP ENABLE")));
        assert!(s.iter().all(|l| !l.contains("DROP")));
        for (col, ty) in &TOKEN_EVENT_AUDIT_COLUMNS[1..] {
            assert!(s.contains(&format!(
                "ALTER TABLE token_event_audit ADD COLUMN IF NOT EXISTS {col} {ty};"
            )));
        }
        for part in DEDUP_KEY_TOKEN_EVENT_AUDIT.split(", ") {
            assert!(TOKEN_EVENT_AUDIT_COLUMNS.iter().any(|(c, _)| *c == part));
        }
    }

    #[test]
    fn test_encode_token_event_ilp_writes_the_day_and_leaves_an_unknown_end_out() {
        let line = String::from_utf8(encode_token_event_ilp(&row()).expect("row")).expect("text");
        assert!(line.starts_with(
            "token_event_audit,feed=dhan,trigger=boot,method=shared_parameter,outcome=adopted "
        ));
        assert!(line.contains("trading_date_ist="), "{line}");
        assert!(line.contains("expires_at="), "{line}");
        assert!(line.contains("generation=1i"), "{line}");
        assert!(line.ends_with(&format!(" {}\n", DAY + 5)), "{line}");
        let none = TokenEventRow {
            expires_at_ist_nanos: None,
            ..row()
        };
        let line = String::from_utf8(encode_token_event_ilp(&none).expect("row")).expect("text");
        assert!(!line.contains("expires_at"), "{line}");
        let before_time = TokenEventRow {
            ts_ist_nanos: -1,
            ..row()
        };
        assert!(encode_token_event_ilp(&before_time).is_err());
    }

    #[test]
    fn test_record_and_channel_refuse_a_row_past_the_queue() {
        let (sender, mut rows) = TokenEventSender::channel(1);
        assert!(sender.record(row()));
        assert!(!sender.record(row()), "a full queue refuses, never waits");
        assert_eq!(rows.try_recv().ok(), Some(row()));
        drop(rows);
        assert!(!sender.record(row()), "no writer left");
    }

    #[test]
    fn test_token_event_sender_is_none_until_the_log_starts() {
        assert!(token_event_sender().is_none());
    }

    #[tokio::test]
    async fn test_ensure_token_event_audit_table_reports_a_dead_database() {
        assert!(!ensure_token_event_audit_table(&dead_database()).await);
    }

    /// With the database away, every event is on disk and holds the same line.
    #[tokio::test]
    async fn test_run_token_event_writer_puts_every_row_on_disk_while_the_database_is_away() {
        let dir = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::TokenEventAudit, dir.path().to_path_buf());
        let (sender, rows) = TokenEventSender::channel(4);
        let failed = TokenEventRow {
            outcome: "failed",
            method: "renew_or_login",
            expires_at_ist_nanos: None,
            ..row()
        };
        assert!(sender.record(row()));
        assert!(sender.record(failed));
        drop(sender);
        run_token_event_writer(rows, dead_database(), spill).await;

        let mut stored: Vec<Vec<u8>> = std::fs::read_dir(dir.path())
            .expect("spill dir")
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ilp"))
            .map(|e| std::fs::read(e.path()).expect("spill file"))
            .collect();
        stored.sort();
        let mut expected = vec![
            encode_token_event_ilp(&row()).expect("row"),
            encode_token_event_ilp(&failed).expect("row"),
        ];
        expected.sort();
        assert_eq!(stored, expected);
    }
}
