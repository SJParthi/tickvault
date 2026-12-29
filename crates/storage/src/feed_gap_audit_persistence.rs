//! Durable record of every live-feed reconnect GAP (`feed_gap_audit`).
//!
//! ## Why this table exists
//!
//! `ws_event_audit` records each socket lifecycle EVENT as its own row: a
//! `disconnected` row, later a `connected` row. The gap between them — how
//! long one socket carried nothing, and why — is the fact an operator needs
//! when asking "were we blind between 10:02 and 10:04 on connection 3?", and
//! until 2026-10-02 it had to be rebuilt by pairing rows by hand. The rows also
//! carried `dhan_code = -1`, `down_secs = 0` and `attempts = 0` for every live
//! feed socket, whatever had happened.
//!
//! This table is the paired form: **one row per gap**, written when a
//! `connected` follows a `disconnected` for the same connection slot. The
//! row's designated timestamp is the gap START, so a time-range query finds
//! every gap that began in the range.
//!
//! A gap still open at shutdown (a socket parked for the session, or one that
//! never came back before the process stopped) is written with `gap_end` = the
//! shutdown instant and `open_at_shutdown = true`, so "the socket was still
//! down when we stopped" is a row, never a missing row.
//!
//! ## Table
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS feed_gap_audit (
//!     ts                TIMESTAMP,  -- gap start (IST nanos)
//!     gap_end           TIMESTAMP,  -- reconnect, or the shutdown instant
//!     trading_date_ist  TIMESTAMP,  -- IST midnight of the gap start
//!     feed              SYMBOL,     -- dhan / ...
//!     ws_type           SYMBOL,     -- main_feed / depth_20 / depth_200 / order_update
//!     connection_index  LONG,       -- the socket's global slot
//!     reason            SYMBOL,     -- the close cause slug
//!     dhan_code         LONG,       -- vendor disconnect code, -1 = none
//!     instruments_held  LONG,       -- instruments the socket held at the close
//!     down_secs         LONG,       -- gap_end minus ts, whole seconds
//!     attempts          LONG,       -- failed dials inside the gap
//!     open_at_shutdown  BOOLEAN,    -- true = closed by shutdown, not a reconnect
//!     silent_secs       LONG        -- quiet seconds BEFORE ts, NULL = not known
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, trading_date_ist, feed, ws_type, connection_index);
//! ```
//!
//! The DEDUP key carries the designated timestamp first, `feed` (operator
//! override 2026-06-28: feed in every persisted key) and the
//! `(ws_type, connection_index)` composite connection identity. One socket
//! cannot start two gaps at the same nanosecond, so a replayed row UPSERTs in
//! place instead of duplicating. Per connection, not per instrument, so
//! I-P1-11's `(security_id, exchange_segment)` pair is N/A here.

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tracing::{error, warn};

use crate::audit_spill::{AuditSpill, AuditSpillTable, spill_buffered_rows, spill_when_full};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::ws_event_types::WsType;

/// QuestDB table name. One row per reconnect gap.
pub const FEED_GAP_AUDIT_TABLE: &str = "feed_gap_audit";

/// DEDUP UPSERT key — designated `ts` (the gap start) first, then the day,
/// the feed, and the `(ws_type, connection_index)` connection identity.
pub const DEDUP_KEY_FEED_GAP_AUDIT: &str = "ts, trading_date_ist, feed, ws_type, connection_index";

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;

/// This table's disk tier.
const SPILL_TABLE: AuditSpillTable = AuditSpillTable::FeedGapAudit;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// One reconnect gap, ready for ILP write. Every field is `Copy`, so building
/// one allocates nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedGapRow {
    /// When the socket was lost (IST epoch nanos). The designated timestamp.
    pub gap_start_ist_nanos: i64,
    /// When it was back (subscribe acked), or the shutdown instant.
    pub gap_end_ist_nanos: i64,
    /// Which feed.
    pub feed: Feed,
    /// Which pool.
    pub ws_type: WsType,
    /// The socket's global slot.
    pub connection_index: i64,
    /// The close cause slug (fixed set, never vendor text).
    pub reason: &'static str,
    /// The vendor disconnect code that closed the socket, `-1` when none.
    pub dhan_code: i64,
    /// Instruments the socket held when it was lost.
    pub instruments_held: i64,
    /// Failed dials inside the gap.
    pub attempts: i64,
    /// `true` when shutdown, not a reconnect, closed the gap.
    pub open_at_shutdown: bool,
    /// Seconds inside the session with no message on this socket BEFORE the
    /// gap started, `None` when not known. A socket that still answers pings is
    /// hung up only after a wait, so the blind spell is this plus
    /// [`FeedGapRow::down_secs`].
    pub silent_secs: Option<i64>,
}

impl FeedGapRow {
    /// IST midnight of the gap start: the day the gap belongs to.
    #[must_use]
    pub const fn trading_date_ist_nanos(&self) -> i64 {
        self.gap_start_ist_nanos
            .saturating_sub(self.gap_start_ist_nanos.rem_euclid(NANOS_PER_DAY))
    }

    /// The gap's length in whole seconds, never negative (a clock step
    /// backwards between the two stamps reads as zero, not as a negative gap).
    #[must_use]
    pub const fn down_secs(&self) -> i64 {
        let nanos = self
            .gap_end_ist_nanos
            .saturating_sub(self.gap_start_ist_nanos);
        if nanos <= 0 { 0 } else { nanos / NANOS_PER_SEC }
    }
}

/// `(column, type)` for every column, in DDL order.
///
/// SINGLE SOURCE OF TRUTH: both the `CREATE TABLE` statement and the
/// per-column `ADD COLUMN IF NOT EXISTS` self-heal are generated from this
/// one list, so a column added here reaches a fresh table AND one that
/// already exists.
pub const FEED_GAP_AUDIT_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("gap_end", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("ws_type", "SYMBOL"),
    ("connection_index", "LONG"),
    ("reason", "SYMBOL"),
    ("dhan_code", "LONG"),
    ("instruments_held", "LONG"),
    ("down_secs", "LONG"),
    ("attempts", "LONG"),
    ("open_at_shutdown", "BOOLEAN"),
    ("silent_secs", "LONG"),
];

/// The idempotent `CREATE TABLE` DDL, generated from
/// [`FEED_GAP_AUDIT_COLUMNS`]. Pure (testable without QuestDB).
#[must_use]
pub fn feed_gap_audit_create_ddl() -> String {
    // O(1) EXEMPT: begin — boot-time DDL build over a fixed 13-column list
    let cols = FEED_GAP_AUDIT_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    // O(1) EXEMPT: end
    format!(
        "CREATE TABLE IF NOT EXISTS {FEED_GAP_AUDIT_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY \
         DEDUP UPSERT KEYS({DEDUP_KEY_FEED_GAP_AUDIT});"
    )
}

/// The full ordered DDL list: `CREATE` → per-column
/// `ALTER ADD COLUMN IF NOT EXISTS` → `DEDUP ENABLE`. Never a drop. Pure.
///
/// The per-column ALTERs make the schema self-healing: a table created by an
/// older build gains every missing column and the dedup key on the next boot.
/// A table a first ILP write auto-created does NOT: QuestDB names its
/// designated timestamp `timestamp`, the key leads with `ts`, and neither can
/// be changed after the fact, so `DEDUP ENABLE` fails on every boot (measured
/// on `market_depth_book`). Such a table must be renamed aside by hand.
#[must_use]
pub fn feed_gap_audit_ddl_statements() -> Vec<String> {
    let mut statements = vec![feed_gap_audit_create_ddl()];
    // O(1) EXEMPT: begin — boot-time DDL build over a fixed 13-column list
    for (col, ty) in FEED_GAP_AUDIT_COLUMNS {
        // The designated timestamp cannot be added after the fact; it exists
        // by construction on any table this code created.
        if *col == "ts" {
            continue;
        }
        statements.push(format!(
            "ALTER TABLE {FEED_GAP_AUDIT_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    // O(1) EXEMPT: end
    statements.push(format!(
        "ALTER TABLE {FEED_GAP_AUDIT_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_FEED_GAP_AUDIT});"
    ));
    statements
}

/// Create the gap table if absent (idempotent, schema self-heal), at boot,
/// the same way `ws_event_audit` is ensured.
///
/// Failures log at `error!` but never block the caller: the paired events
/// still exist in `ws_event_audit`. Returns whether every statement was
/// accepted. After a refused CREATE the first ILP write may auto-create the
/// table WITHOUT its key, and no later ensure can repair that (see
/// [`feed_gap_audit_ddl_statements`]), so a caller that gets `false` starts
/// the background re-run at once.
// TEST-EXEMPT: live-QuestDB DDL runner (DDL strings unit-tested via feed_gap_audit_ddl_statements tests)
pub async fn ensure_feed_gap_audit_table(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                stage = "feed_gap_ensure_client_build",
                ?err,
                "feed_gap_audit: HTTP client build failed — table not ensured (the first \
                 ILP write may auto-create it WITHOUT its dedup key)"
            );
            return false;
        }
    };
    let mut accepted = true;
    for ddl in &feed_gap_audit_ddl_statements() {
        match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) => {
                if let Err(rej) = crate::http_client::check_questdb_ddl_response(resp).await {
                    accepted = false;
                    error!(
                        code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                        stage = "feed_gap_ensure_ddl",
                        status = %rej.status,
                        error_envelope = rej.error_envelope,
                        ddl = ddl.as_str(),
                        body = %rej.body_snippet,
                        "feed_gap_audit: DDL returned non-2xx or error envelope (dedup may be missing — \
                         duplicate-row window until a later ensure succeeds)"
                    );
                }
            }
            Err(err) => {
                accepted = false;
                error!(
                    code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                    stage = "feed_gap_ensure_ddl",
                    ?err,
                    ddl = ddl.as_str(),
                    "feed_gap_audit: DDL request failed"
                );
            }
        }
    }
    accepted
}

/// ILP-over-HTTP conf. HTTP (not TCP) so every flush gets a server ACK and a
/// server-side reject surfaces as `Err` instead of a silently empty table.
///
/// 2026-11-23: `retry_timeout=0;request_timeout=5000;`, the order-audit
/// writer's shape, so a QuestDB outage holds each per-gap flush for at most
/// one 5 s request instead of the client's default retry loop. Unsent rows stay
/// in the buffer and go out with the next flush.
fn feed_gap_audit_ilp_http_conf(config: &QuestDbConfig) -> String {
    format!(
        "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout=5000;",
        config.host, config.http_port
    )
}

/// Lazy ILP-over-HTTP writer for `feed_gap_audit`. An unreachable QuestDB at
/// construction still builds (`sender = None`); `append_row` fills the local
/// buffer and `flush` returns `Err` until QuestDB is reachable.
pub struct FeedGapAuditWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
    /// Disk tier for rows a flush could not send (2026-12-24); `None` in
    /// `for_test`.
    spill: Option<AuditSpill>,
}

impl FeedGapAuditWriter {
    /// Production constructor — ILP-over-HTTP sender, lazy on failure.
    #[must_use]
    // TEST-EXEMPT: production ILP-connect constructor (needs live QuestDB); append/flush covered via for_test()
    pub fn new(config: &QuestDbConfig) -> Self {
        // Seeded so an absent discard series can never read as a healthy zero.
        crate::ilp_overflow::register_overflow_baseline(FEED_GAP_AUDIT_TABLE);
        match Sender::from_conf(feed_gap_audit_ilp_http_conf(config)) {
            Ok(s) => {
                let b = s.new_buffer();
                Self {
                    sender: Some(s),
                    buffer: b,
                    pending: 0,
                    spill: Some(AuditSpill::for_table(SPILL_TABLE)),
                }
            }
            Err(err) => {
                warn!(
                    ?err,
                    "feed_gap_audit writer: QuestDB unreachable — buffering locally"
                );
                Self {
                    sender: None,
                    buffer: Buffer::new(ProtocolVersion::V1),
                    pending: 0,
                    spill: Some(AuditSpill::for_table(SPILL_TABLE)),
                }
            }
        }
    }

    /// Test constructor — disconnected writer, empty buffer.
    #[must_use]
    // TEST-EXEMPT: test-only helper used by the append/flush unit tests below.
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
            spill: None,
        }
    }

    /// A writer that sends nothing: its rows only ever go to the disk tier,
    /// whose drain writes them. For a row the live writer had no room for.
    #[must_use]
    pub fn disk_only() -> Self {
        Self {
            spill: Some(AuditSpill::for_table(SPILL_TABLE)),
            ..Self::for_test()
        }
    }

    /// Moves the buffered rows to disk, so a crash cannot lose them; the drain
    /// `spawn_supervised_wal_suspension_watcher` starts for every spill table
    /// writes them once QuestDB answers. `false` when nothing moved: no rows,
    /// or the disk tier refused them and they are still in memory.
    ///
    /// Blocking: one file write and two syncs. Call it off the async worker.
    pub fn spill_pending(&mut self) -> bool {
        spill_buffered_rows(self.spill.as_ref(), &mut self.buffer, &mut self.pending)
    }

    /// Points this writer's disk tier at `dir` (tests).
    #[cfg(test)]
    pub(crate) fn with_spill_dir(mut self, dir: &std::path::Path) -> Self {
        self.spill = Some(AuditSpill::in_dir(SPILL_TABLE, dir.to_path_buf()));
        self
    }

    /// Rows appended but not yet flushed.
    #[must_use]
    // TEST-EXEMPT: observability accessor, exercised by the append tests below.
    pub fn pending(&self) -> usize {
        self.pending
    }

    #[cfg(test)]
    fn buffer_utf8(&self) -> String {
        String::from_utf8(self.buffer.as_bytes().to_vec()).unwrap_or_default()
    }

    /// Appends one gap row. Cold path: one row per reconnect.
    ///
    /// # Errors
    /// Propagates ILP buffer errors.
    pub fn append_row(&mut self, r: &FeedGapRow) -> Result<()> {
        self.buffer.set_marker().context("set_marker")?;
        let append_res: Result<()> = (|| {
            self.buffer
                .table(FEED_GAP_AUDIT_TABLE)
                .context("table")?
                // Symbols BEFORE columns (ILP tags-before-fields rule).
                .symbol("feed", r.feed.as_str())
                .context("feed")?
                .symbol("ws_type", r.ws_type.as_str())
                .context("ws_type")?
                .symbol("reason", r.reason)
                .context("reason")?
                .column_ts("gap_end", TimestampNanos::new(r.gap_end_ist_nanos))
                .context("gap_end")?
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(r.trading_date_ist_nanos()),
                )
                .context("trading_date_ist")?
                .column_i64("connection_index", r.connection_index)
                .context("connection_index")?
                .column_i64("dhan_code", r.dhan_code)
                .context("dhan_code")?
                .column_i64("instruments_held", r.instruments_held)
                .context("instruments_held")?
                .column_i64("down_secs", r.down_secs())
                .context("down_secs")?
                .column_i64("attempts", r.attempts)
                .context("attempts")?
                .column_bool("open_at_shutdown", r.open_at_shutdown)
                .context("open_at_shutdown")?;
            if let Some(silent_secs) = r.silent_secs {
                self.buffer
                    .column_i64("silent_secs", silent_secs)
                    .context("silent_secs")?;
            }
            self.buffer
                .at(TimestampNanos::new(r.gap_start_ist_nanos))
                .context("designated timestamp")?;
            Ok(())
        })();
        if let Err(err) = append_res {
            crate::audit_spill::rewind_ilp_buffer_after_error(
                &mut self.buffer,
                &mut self.pending,
                None,
            );
            return Err(err);
        }
        self.pending = self.pending.saturating_add(1);
        Ok(())
    }

    /// Flushes buffered rows over ILP-HTTP.
    ///
    /// # Errors
    /// `Err` when disconnected or the HTTP flush fails (rows stay buffered,
    /// bounded by `ilp_overflow::discard_if_overflowing`), or when WAL is
    /// suspect and the disk tier refuses the batch.
    pub fn flush(&mut self) -> Result<()> {
        self.flush_with_watermark(crate::wal_applied_watermark::applied_watermark())
    }

    // TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_token_and_audit_writers_respect_da13b_sink_suspect
    pub(crate) fn flush_with_watermark(
        &mut self,
        wm: &crate::wal_applied_watermark::AppliedWatermark,
    ) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let pre_episode = wm.suspect_episode_count();
        if wm.is_sink_suspect() {
            if spill_buffered_rows(self.spill.as_ref(), &mut self.buffer, &mut self.pending) {
                return Ok(());
            }
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                FEED_GAP_AUDIT_TABLE,
            );
            if dropped > 0 {
                anyhow::bail!(
                    "feed_gap_audit: QuestDB WAL sink is suspect and the disk tier refused the \
                     batch; {}",
                    crate::ilp_overflow::flush_failure_context("feed_gap_audit ILP flush", dropped)
                );
            }
            anyhow::bail!(
                "feed_gap_audit: QuestDB WAL sink is suspect and the disk tier refused the batch"
            );
        }
        let Some(sender) = self.sender.as_mut() else {
            let saved = spill_when_full(self.spill.as_ref(), &mut self.buffer, &mut self.pending);
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                FEED_GAP_AUDIT_TABLE,
            );
            if saved > 0 {
                anyhow::bail!(
                    "feed_gap_audit: no ILP sender (QuestDB unreachable); {saved} row(s) moved to the \
                     disk tier"
                );
            }
            if dropped > 0 {
                anyhow::bail!(
                    "feed_gap_audit: no ILP sender (QuestDB unreachable); {}",
                    crate::ilp_overflow::flush_failure_context("feed_gap_audit ILP flush", dropped)
                );
            }
            anyhow::bail!("feed_gap_audit: no ILP sender (QuestDB unreachable)");
        };
        let rows = self.pending;
        let saved_bytes = self.buffer.as_bytes().to_vec();
        if let Err(err) = sender.flush(&mut self.buffer) {
            let saved = spill_when_full(self.spill.as_ref(), &mut self.buffer, &mut self.pending);
            if saved > 0 {
                // APPROVED: error path, once per full buffer
                return Err(anyhow::Error::new(err).context(format!(
                    "feed_gap_audit ILP flush failed; {saved} row(s) moved to the disk tier"
                )));
            }
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                FEED_GAP_AUDIT_TABLE,
            );
            return Err(anyhow::Error::new(err).context(
                crate::ilp_overflow::flush_failure_context("feed_gap_audit ILP flush", dropped),
            ));
        }
        match crate::audit_spill::confirm_or_rescue_post_flush_on(
            self.spill.as_ref(),
            wm,
            pre_episode,
            &saved_bytes,
            rows,
        ) {
            Ok(_) => {
                self.pending = 0;
                Ok(())
            }
            Err(()) => {
                let dropped = std::mem::take(&mut self.pending);
                if dropped > 0 {
                    metrics::counter!(
                        crate::ilp_overflow::PENDING_DISCARDED_COUNTER,
                        "table" => FEED_GAP_AUDIT_TABLE
                    )
                    .increment(dropped as u64);
                }
                anyhow::bail!(
                    "feed_gap_audit: QuestDB WAL turned suspect mid-flush and the disk tier \
                     refused the batch — {dropped} pending row(s) not confirmed"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-24: a full buffer goes to the disk tier instead of being
    /// discarded, and `spill_pending` saves whatever a stopping consumer still
    /// holds. The files hold the exact rows.
    #[test]
    fn test_spill_pending_and_a_full_buffer_put_the_rows_on_disk() {
        let dir = crate::audit_spill::test_support::TestDir::new();
        let mut w = FeedGapAuditWriter::for_test();
        assert!(!w.spill_pending(), "nothing waits");
        w.append_row(&sample()).expect("append");
        assert!(!w.spill_pending(), "no disk tier in this writer");
        assert_eq!(w.pending(), 1, "so the row is still held");

        w.spill = Some(AuditSpill::in_dir(
            AuditSpillTable::FeedGapAudit,
            dir.path().to_path_buf(),
        ));
        let row = w.buffer.as_bytes().to_vec();
        assert!(w.flush().is_err(), "no sender");
        assert_eq!(w.pending(), 1, "below the bound the row waits in memory");
        w.pending = crate::ilp_overflow::MAX_PENDING_ROWS;
        let err = w.flush().expect_err("no sender").to_string();
        assert!(err.contains("moved to the disk tier"), "{err}");
        assert_eq!(w.pending(), 0);

        w.append_row(&sample()).expect("append");
        assert!(w.spill_pending());
        assert_eq!(w.pending(), 0);
        let files = crate::tick_spill_replay::list_spill_files(dir.path());
        assert_eq!(files.len(), 2);
        for file in files {
            assert_eq!(std::fs::read(file).expect("spill"), row);
        }
    }

    const DAY_START: i64 = 1_769_990_400_000_000_000;

    fn sample() -> FeedGapRow {
        FeedGapRow {
            gap_start_ist_nanos: DAY_START + 37_800 * NANOS_PER_SEC,
            gap_end_ist_nanos: DAY_START + 37_842 * NANOS_PER_SEC + 900_000_000,
            feed: Feed::Dhan,
            ws_type: WsType::MainFeed,
            connection_index: 3,
            reason: "transport_error",
            dhan_code: 800,
            instruments_held: 4_990,
            attempts: 2,
            open_at_shutdown: false,
            silent_secs: Some(17),
        }
    }

    /// The boot ensure never blocks or panics the writer task when QuestDB is
    /// down: every DDL fails fast, is logged with a code, and the fn returns
    /// so the writer still buffers rows.
    #[tokio::test]
    async fn test_ensure_feed_gap_audit_table_returns_when_questdb_is_unreachable() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let done = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ensure_feed_gap_audit_table(&cfg),
        )
        .await;
        assert_eq!(done, Ok(false), "it must return, and report the refusal");
        let mut w = FeedGapAuditWriter::for_test();
        w.append_row(&sample())
            .expect("append after a failed ensure");
        assert_eq!(w.pending(), 1);
    }

    /// Transport ratchet: ILP-over-HTTP on the HTTP port, and a failed flush
    /// gives up after one 5 s request (no client retry loop), the order-audit
    /// writer's shape.
    #[test]
    fn test_feed_gap_audit_ilp_http_conf_bounds_a_failed_flush() {
        let cfg = QuestDbConfig {
            host: "tv-questdb".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let conf = feed_gap_audit_ilp_http_conf(&cfg);
        assert_eq!(
            conf,
            "http::addr=tv-questdb:9000;protocol_version=1;retry_timeout=0;request_timeout=5000;"
        );
        assert!(!conf.contains("9009"), "must target the HTTP port: {conf}");
        assert!(
            Sender::from_conf(&conf).is_ok(),
            "the conf must parse: {conf}"
        );
    }

    #[test]
    fn test_feed_gap_row_down_secs_and_trading_date() {
        let r = sample();
        assert_eq!(r.down_secs(), 42, "whole seconds, truncated");
        assert_eq!(r.trading_date_ist_nanos(), DAY_START);
        let mut back = r;
        back.gap_end_ist_nanos = r.gap_start_ist_nanos - 5;
        assert_eq!(
            back.down_secs(),
            0,
            "a backwards clock never reads negative"
        );
    }

    #[test]
    fn test_dedup_key_feed_gap_audit_is_ts_first_with_feed_and_connection() {
        assert_eq!(
            DEDUP_KEY_FEED_GAP_AUDIT,
            "ts, trading_date_ist, feed, ws_type, connection_index"
        );
        assert!(DEDUP_KEY_FEED_GAP_AUDIT.starts_with("ts,"));
        let ddl = feed_gap_audit_create_ddl();
        assert!(
            ddl.contains(
                "DEDUP UPSERT KEYS(ts, trading_date_ist, feed, ws_type, connection_index)"
            )
        );
        assert!(ddl.contains("timestamp(ts) PARTITION BY DAY"));
    }

    #[test]
    fn test_feed_gap_audit_create_ddl_carries_every_column() {
        let ddl = feed_gap_audit_create_ddl();
        for (col, ty) in FEED_GAP_AUDIT_COLUMNS {
            assert!(ddl.contains(&format!("{col} {ty}")), "missing {col} {ty}");
        }
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS feed_gap_audit ("));
    }

    #[test]
    fn test_feed_gap_audit_ddl_statements_self_heal_every_column_and_never_drop() {
        let stmts = feed_gap_audit_ddl_statements();
        assert_eq!(stmts.len(), 1 + (FEED_GAP_AUDIT_COLUMNS.len() - 1) + 1);
        for (col, ty) in FEED_GAP_AUDIT_COLUMNS.iter().filter(|(c, _)| *c != "ts") {
            let want = format!("ALTER TABLE feed_gap_audit ADD COLUMN IF NOT EXISTS {col} {ty};");
            assert!(stmts.contains(&want), "missing self-heal for {col}");
        }
        assert_eq!(
            stmts.last().map(String::as_str),
            Some(
                "ALTER TABLE feed_gap_audit DEDUP ENABLE UPSERT KEYS(ts, trading_date_ist, \
                 feed, ws_type, connection_index);"
            )
        );
        for s in &stmts {
            assert!(
                !s.to_ascii_uppercase().contains("DROP"),
                "never a drop: {s}"
            );
        }
    }

    #[test]
    fn test_append_row_writes_every_column_and_the_gap_start_as_ts() {
        let mut w = FeedGapAuditWriter::for_test();
        let r = sample();
        w.append_row(&r).expect("append");
        assert_eq!(w.pending(), 1);
        let line = w.buffer_utf8();
        assert!(
            line.starts_with("feed_gap_audit,feed=dhan,ws_type=main_feed,reason=transport_error ")
        );
        for part in [
            "connection_index=3i",
            "dhan_code=800i",
            "instruments_held=4990i",
            "down_secs=42i",
            "attempts=2i",
            "open_at_shutdown=f",
            "silent_secs=17i",
        ] {
            assert!(line.contains(part), "missing {part} in {line}");
        }
        assert!(
            line.trim_end()
                .ends_with(&r.gap_start_ist_nanos.to_string()),
            "the designated timestamp is the gap START"
        );
        // A quiet time nobody measured stays NULL, never 0.
        let mut unknown = FeedGapAuditWriter::for_test();
        unknown
            .append_row(&FeedGapRow {
                silent_secs: None,
                ..r
            })
            .expect("append");
        assert!(!unknown.buffer_utf8().contains("silent_secs"));
    }

    #[test]
    fn test_flush_without_a_sender_errors_and_keeps_rows() {
        let mut w = FeedGapAuditWriter::for_test();
        assert!(w.flush().is_ok(), "nothing pending = nothing to flush");
        w.append_row(&sample()).expect("append");
        assert!(w.flush().is_err());
        assert_eq!(w.pending(), 1, "rows stay buffered on a failed flush");
    }

    /// A failed flush kept the rows in memory only, so a crash before the next
    /// try lost them. Now they are on disk, and the drain of a later process
    /// writes every one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_regression_spill_pending_after_a_failed_flush_survives_a_restart() {
        use crate::audit_spill::test_support::{OK_204, TestDir, status_server};
        let dir = TestDir::new();
        let nobody_listens = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut w = FeedGapAuditWriter::new(&nobody_listens).with_spill_dir(dir.path());
        assert!(!w.spill_pending(), "no rows, no file");
        for index in [3, 4] {
            let mut row = sample();
            row.connection_index = index;
            w.append_row(&row).expect("append");
        }
        assert!(w.flush().is_err(), "nothing listens");
        assert_eq!(w.pending(), 2);
        assert!(w.spill_pending());
        assert_eq!(w.pending(), 0, "never sent twice by this process");
        drop(w);

        let files = crate::tick_spill_replay::list_spill_files(dir.path());
        assert_eq!(files.len(), 1);
        let body = std::fs::read_to_string(&files[0]).expect("spill file");
        assert_eq!(body.lines().count(), 2);
        assert!(body.contains("connection_index=3i") && body.contains("connection_index=4i"));

        let (url, server) = status_server(OK_204, 1);
        let outcome = crate::audit_spill::drain_audit_spill_dir(
            dir.path(),
            SPILL_TABLE,
            &url,
            &crate::http_client::build_probe_client(5).expect("client"),
        )
        .await;
        assert_eq!((outcome.files_replayed, outcome.rows_replayed), (1, 2));
        assert_eq!(server.join().expect("server"), 1);
        assert!(crate::tick_spill_replay::list_spill_files(dir.path()).is_empty());
    }

    /// A disk that refuses keeps the rows in memory, and a disk-only writer
    /// stores a row without a database.
    #[test]
    fn test_spill_pending_refused_keeps_the_rows_and_disk_only_needs_no_database() {
        let dir = crate::audit_spill::test_support::TestDir::new();
        let blocker = dir.path().join("a-file");
        std::fs::write(&blocker, b"x").expect("blocker");
        let mut w = FeedGapAuditWriter::for_test().with_spill_dir(&blocker);
        w.append_row(&sample()).expect("append");
        assert!(!w.spill_pending(), "a file is not a folder");
        assert_eq!(w.pending(), 1);

        let mut w = FeedGapAuditWriter::disk_only().with_spill_dir(&dir.path().join("rows"));
        assert!(w.sender.is_none(), "it can send nothing");
        w.append_row(&sample()).expect("append");
        assert!(w.spill_pending());
        assert_eq!(
            crate::tick_spill_replay::list_spill_files(&dir.path().join("rows")).len(),
            1
        );
    }
}
