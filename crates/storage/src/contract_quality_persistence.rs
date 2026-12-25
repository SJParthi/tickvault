//! `contract_quality_daily` and `contract_holes`: how complete each
//! instrument's own data was on one session day, and when it was blind.
//!
//! Written once per session day by the app's `contract_quality` job, from
//! stored candles and the socket records. Read back the next morning by the
//! paper-entry gate.
//!
//! ## `contract_quality_daily`: one row per instrument and day
//!
//! `ts` is the day's IST midnight, not the run's instant, so a later run of the
//! same day replaces the row; `graded_at` says when the row was written.
//! `grade` is `OK`, `USABLE`, `BAD` or `UNKNOWN`. `reason_bits` says why (the
//! bits are named in the app's `contract_quality::grade::reason`). A number
//! that is not known is `-1`, never `0`.
//!
//! ## `contract_holes`: one row per blind stretch
//!
//! `ts` is the start and `hole_end` the end. `source` is `socket_gap`,
//! `process_down`, `not_subscribed` or `silence`. `live_blind` is true when
//! this app could not have received a price in it (all but `silence`).
//! `stored_minutes` counts the whole minutes inside it that now have a candle:
//! a hole filled later was still a hole for anything decided live. When a
//! later run of a day finds different holes the earlier rows stay, so read the
//! rows with the day's newest `graded_at`.
//!
//! Both DEDUP keys carry the designated `ts`, the day, the
//! `(security_id, segment)` pair (I-P1-11) and `feed`.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS contract_quality_daily (
//!     ts                       TIMESTAMP,
//!     trading_date_ist         TIMESTAMP,
//!     feed                     SYMBOL,
//!     security_id              LONG,
//!     segment                  SYMBOL,
//!     contract                 STRING,
//!     grade                    SYMBOL,
//!     reason_bits              LONG,
//!     subscribed_from_secs     LONG,
//!     minutes_expected         LONG,
//!     minutes_with_ticks       LONG,
//!     minutes_lost             LONG,
//!     hole_count               LONG,
//!     hole_secs                LONG,
//!     longest_hole_secs        LONG,
//!     live_longest_quiet_secs  LONG,
//!     day_ticks                LONG,
//!     day_volume               LONG,
//!     settled                  BOOLEAN,
//!     graded_at                TIMESTAMP
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, trading_date_ist, security_id, segment, feed);
//! CREATE TABLE IF NOT EXISTS contract_holes (
//!     ts                       TIMESTAMP,
//!     hole_end                 TIMESTAMP,
//!     trading_date_ist         TIMESTAMP,
//!     feed                     SYMBOL,
//!     security_id              LONG,
//!     segment                  SYMBOL,
//!     contract                 STRING,
//!     source                   SYMBOL,
//!     connection_index         LONG,
//!     hole_secs                LONG,
//!     live_blind               BOOLEAN,
//!     stored_minutes           LONG,
//!     graded_at                TIMESTAMP
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, trading_date_ist, security_id, segment, feed, source);
//! ```

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tracing::{error, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;

/// One row per instrument and session day.
pub const CONTRACT_QUALITY_DAILY_TABLE: &str = "contract_quality_daily";
/// One row per blind stretch of one instrument.
pub const CONTRACT_HOLES_TABLE: &str = "contract_holes";

/// DEDUP UPSERT key of [`CONTRACT_QUALITY_DAILY_TABLE`].
pub const DEDUP_KEY_CONTRACT_QUALITY_DAILY: &str =
    "ts, trading_date_ist, security_id, segment, feed";
/// DEDUP UPSERT key of [`CONTRACT_HOLES_TABLE`].
pub const DEDUP_KEY_CONTRACT_HOLES: &str =
    "ts, trading_date_ist, security_id, segment, feed, source";

/// Timeout of one DDL statement.
const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;
/// ILP-HTTP request timeout. The caller owns the retry cadence.
const ILP_REQUEST_TIMEOUT_SECS: u64 = 10;

/// Rows one flush carries: about 1 MiB of text.
pub const CONTRACT_QUALITY_ROWS_PER_FLUSH: usize = 4_000;

/// `(column, type)` of [`CONTRACT_QUALITY_DAILY_TABLE`], in DDL order.
pub const CONTRACT_QUALITY_DAILY_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("contract", "STRING"),
    ("grade", "SYMBOL"),
    ("reason_bits", "LONG"),
    ("subscribed_from_secs", "LONG"),
    ("minutes_expected", "LONG"),
    ("minutes_with_ticks", "LONG"),
    ("minutes_lost", "LONG"),
    ("hole_count", "LONG"),
    ("hole_secs", "LONG"),
    ("longest_hole_secs", "LONG"),
    ("live_longest_quiet_secs", "LONG"),
    ("day_ticks", "LONG"),
    ("day_volume", "LONG"),
    ("settled", "BOOLEAN"),
    ("graded_at", "TIMESTAMP"),
];

/// `(column, type)` of [`CONTRACT_HOLES_TABLE`], in DDL order.
pub const CONTRACT_HOLES_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("hole_end", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("contract", "STRING"),
    ("source", "SYMBOL"),
    ("connection_index", "LONG"),
    ("hole_secs", "LONG"),
    ("live_blind", "BOOLEAN"),
    ("stored_minutes", "LONG"),
    ("graded_at", "TIMESTAMP"),
];

/// One instrument's day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractQualityRow {
    /// IST midnight of the graded day (IST epoch nanos).
    pub day_start_ist_nanos: i64,
    /// Which feed.
    pub feed: Feed,
    /// `security_id`; with `segment` the identity (I-P1-11).
    pub security_id: i64,
    /// Segment name.
    pub segment: &'static str,
    /// Contract name, empty when not known.
    pub contract: String,
    /// `OK` / `USABLE` / `BAD` / `UNKNOWN`.
    pub grade: &'static str,
    /// Why, one bit per reason.
    pub reason_bits: i64,
    /// First IST second of the day it was on a socket; `-1` not known.
    pub subscribed_from_secs: i64,
    /// Open-market minutes it was subscribed for.
    pub minutes_expected: i64,
    /// Of those, minutes with a stored candle.
    pub minutes_with_ticks: i64,
    /// Of those, whole minutes inside a hole.
    pub minutes_lost: i64,
    /// Holes found.
    pub hole_count: i64,
    /// Seconds inside a hole.
    pub hole_secs: i64,
    /// The longest hole, seconds.
    pub longest_hole_secs: i64,
    /// Longest quiet stretch the live detector saw; `-1` not known.
    pub live_longest_quiet_secs: i64,
    /// Ticks in the stored candles.
    pub day_ticks: i64,
    /// Shares in the stored candles (magnitude).
    pub day_volume: i64,
    /// Every input was complete when the row was written.
    pub settled: bool,
    /// When the row was written (IST epoch nanos).
    pub graded_at_ist_nanos: i64,
}

/// One blind stretch of one instrument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractHoleRow {
    /// Start (IST epoch nanos), the designated timestamp.
    pub start_ist_nanos: i64,
    /// End (IST epoch nanos).
    pub end_ist_nanos: i64,
    /// IST midnight of the day.
    pub day_start_ist_nanos: i64,
    /// Which feed.
    pub feed: Feed,
    /// `security_id`; with `segment` the identity (I-P1-11).
    pub security_id: i64,
    /// Segment name.
    pub segment: &'static str,
    /// Contract name, empty when not known.
    pub contract: String,
    /// `socket_gap` / `process_down` / `not_subscribed` / `silence`.
    pub source: &'static str,
    /// The socket that was down; `-1` when no single socket was.
    pub connection_index: i64,
    /// This app could not have received a price in it.
    pub live_blind: bool,
    /// Whole minutes inside it that have a candle now.
    pub stored_minutes: i64,
    /// When the row was written (IST epoch nanos).
    pub graded_at_ist_nanos: i64,
}

/// The idempotent `CREATE TABLE` of one of the two tables. Pure.
#[must_use]
pub fn contract_quality_create_ddl(table: &str, columns: &[(&str, &str)], key: &str) -> String {
    // O(1) EXEMPT: begin — cold DDL build over a fixed column list
    let cols = columns
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    // O(1) EXEMPT: end
    format!(
        "CREATE TABLE IF NOT EXISTS {table} ({cols}) timestamp(ts) PARTITION BY DAY \
         DEDUP UPSERT KEYS({key});"
    )
}

/// Every statement of the ensure, both tables: `CREATE`, one
/// `ADD COLUMN IF NOT EXISTS` per column, `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn contract_quality_ddl_statements() -> Vec<String> {
    let mut out = Vec::new();
    // O(1) EXEMPT: begin — cold DDL build over two fixed column lists
    for (table, columns, key) in [
        (
            CONTRACT_QUALITY_DAILY_TABLE,
            CONTRACT_QUALITY_DAILY_COLUMNS,
            DEDUP_KEY_CONTRACT_QUALITY_DAILY,
        ),
        (
            CONTRACT_HOLES_TABLE,
            CONTRACT_HOLES_COLUMNS,
            DEDUP_KEY_CONTRACT_HOLES,
        ),
    ] {
        out.push(contract_quality_create_ddl(table, columns, key));
        for (col, ty) in columns.iter().filter(|(c, _)| *c != "ts") {
            out.push(format!(
                "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {col} {ty};"
            ));
        }
        out.push(format!(
            "ALTER TABLE {table} DEDUP ENABLE UPSERT KEYS({key});"
        ));
    }
    // O(1) EXEMPT: end
    out
}

/// Ensures both tables (idempotent, self-healing). Returns whether every
/// statement was accepted; the caller writes no row otherwise, so a write can
/// never create a table without its DEDUP key. Stops at the first refusal.
// TEST-EXEMPT: live-QuestDB DDL runner (the statements are unit-tested below); the unreachable path is tested.
pub async fn ensure_contract_quality_tables(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match crate::http_client::build_probe_client(QUESTDB_DDL_TIMEOUT_SECS) {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "contract_quality_ensure_client_build",
                ?err,
                "contract quality tables: HTTP client build failed, tables not ensured"
            );
            return false;
        }
    };
    for ddl in &contract_quality_ddl_statements() {
        let failure = match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => continue,
            Ok(resp) => format!("status {}", resp.status()),
            Err(err) => format!("request: {err}"),
        };
        error!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            stage = "contract_quality_ensure_ddl",
            failure,
            ddl = ddl.as_str(),
            "contract quality tables: a table statement was not accepted, so no mark is written"
        );
        return false;
    }
    true
}

/// ILP-over-HTTP writer of both tables. Cold: once a day, in batches.
pub struct ContractQualityWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
    pending_quality: usize,
    pending_holes: usize,
}

impl ContractQualityWriter {
    /// Production constructor. The HTTP sender connects lazily.
    #[must_use]
    // TEST-EXEMPT: production ILP-connect constructor (needs live QuestDB); append and flush covered via for_test()
    pub fn new(config: &QuestDbConfig) -> Self {
        crate::ilp_overflow::register_overflow_baseline(CONTRACT_QUALITY_DAILY_TABLE);
        crate::ilp_overflow::register_overflow_baseline(CONTRACT_HOLES_TABLE);
        let conf = format!(
            "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout={};",
            config.host,
            config.http_port,
            ILP_REQUEST_TIMEOUT_SECS * 1_000
        );
        match Sender::from_conf(conf) {
            Ok(s) => Self {
                buffer: s.new_buffer(),
                sender: Some(s),
                pending: 0,
                pending_quality: 0,
                pending_holes: 0,
            },
            Err(err) => {
                warn!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    ?err,
                    "contract quality tables: no ILP sender (address config refused); the flush \
                     that follows reports the rows"
                );
                Self::for_test()
            }
        }
    }

    /// Disconnected writer with an empty buffer.
    #[must_use]
    // TEST-EXEMPT: test helper and the refused-config fallback of `new`; exercised by the append tests below.
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
            pending_quality: 0,
            pending_holes: 0,
        }
    }

    /// Rows appended and not yet flushed.
    #[must_use]
    // TEST-EXEMPT: accessor, exercised by the append tests below.
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// Appends one instrument's day.
    ///
    /// # Errors
    /// Propagates ILP buffer errors; the buffer is put back as it was.
    pub fn append_quality(&mut self, r: &ContractQualityRow) -> Result<()> {
        let contract = tickvault_common::sanitize::sanitize_ilp_string(&r.contract);
        self.append_with(false, |buffer| {
            buffer
                .table(CONTRACT_QUALITY_DAILY_TABLE)?
                .symbol("feed", r.feed.as_str())?
                .symbol("segment", r.segment)?
                .symbol("grade", r.grade)?
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(r.day_start_ist_nanos),
                )?
                .column_i64("security_id", r.security_id)?
                .column_str("contract", &contract)?
                .column_i64("reason_bits", r.reason_bits)?
                .column_i64("subscribed_from_secs", r.subscribed_from_secs)?
                .column_i64("minutes_expected", r.minutes_expected)?
                .column_i64("minutes_with_ticks", r.minutes_with_ticks)?
                .column_i64("minutes_lost", r.minutes_lost)?
                .column_i64("hole_count", r.hole_count)?
                .column_i64("hole_secs", r.hole_secs)?
                .column_i64("longest_hole_secs", r.longest_hole_secs)?
                .column_i64("live_longest_quiet_secs", r.live_longest_quiet_secs)?
                .column_i64("day_ticks", r.day_ticks)?
                .column_i64("day_volume", r.day_volume)?
                .column_bool("settled", r.settled)?
                .column_ts("graded_at", TimestampNanos::new(r.graded_at_ist_nanos))?
                .at(TimestampNanos::new(r.day_start_ist_nanos))
        })
    }

    /// Appends one blind stretch.
    ///
    /// # Errors
    /// Propagates ILP buffer errors; the buffer is put back as it was.
    pub fn append_hole(&mut self, r: &ContractHoleRow) -> Result<()> {
        let secs = r.end_ist_nanos.saturating_sub(r.start_ist_nanos).max(0) / 1_000_000_000;
        let contract = tickvault_common::sanitize::sanitize_ilp_string(&r.contract);
        self.append_with(true, |buffer| {
            buffer
                .table(CONTRACT_HOLES_TABLE)?
                .symbol("feed", r.feed.as_str())?
                .symbol("segment", r.segment)?
                .symbol("source", r.source)?
                .column_ts("hole_end", TimestampNanos::new(r.end_ist_nanos))?
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(r.day_start_ist_nanos),
                )?
                .column_i64("security_id", r.security_id)?
                .column_str("contract", &contract)?
                .column_i64("connection_index", r.connection_index)?
                .column_i64("hole_secs", secs)?
                .column_bool("live_blind", r.live_blind)?
                .column_i64("stored_minutes", r.stored_minutes)?
                .column_ts("graded_at", TimestampNanos::new(r.graded_at_ist_nanos))?
                .at(TimestampNanos::new(r.start_ist_nanos))
        })
    }

    fn append_with(
        &mut self,
        is_hole: bool,
        row: impl FnOnce(&mut Buffer) -> questdb::Result<()>,
    ) -> Result<()> {
        self.buffer.set_marker().context("set_marker")?;
        if let Err(err) = row(&mut self.buffer) {
            crate::audit_spill::rewind_ilp_buffer_after_error(
                &mut self.buffer,
                &mut self.pending,
                None,
            );
            if self.pending == 0 {
                self.pending_quality = 0;
                self.pending_holes = 0;
            }
            return Err(anyhow::Error::new(err).context("contract quality row"));
        }
        self.pending = self.pending.saturating_add(1);
        if is_hole {
            self.pending_holes = self.pending_holes.saturating_add(1);
        } else {
            self.pending_quality = self.pending_quality.saturating_add(1);
        }
        Ok(())
    }

    fn discard_if_overflowing_both(&mut self) -> usize {
        if self.pending < crate::ilp_overflow::MAX_PENDING_ROWS {
            return 0;
        }
        if self.pending_holes == 0 {
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                CONTRACT_QUALITY_DAILY_TABLE,
            );
            if dropped > 0 {
                self.pending_quality = 0;
            }
            return dropped;
        }
        if self.pending_quality == 0 {
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                CONTRACT_HOLES_TABLE,
            );
            if dropped > 0 {
                self.pending_holes = 0;
            }
            return dropped;
        }
        let quality = std::mem::take(&mut self.pending_quality);
        let holes = std::mem::take(&mut self.pending_holes);
        metrics::counter!(
            crate::ilp_overflow::PENDING_DISCARDED_COUNTER,
            "table" => CONTRACT_QUALITY_DAILY_TABLE
        )
        .increment(quality as u64);
        metrics::counter!(
            crate::ilp_overflow::PENDING_DISCARDED_COUNTER,
            "table" => CONTRACT_HOLES_TABLE
        )
        .increment(holes as u64);
        self.buffer.clear();
        self.pending = 0;
        quality.saturating_add(holes)
    }

    /// Sends the buffered rows as one request.
    ///
    /// # Errors
    /// `Err` when disconnected or refused; the rows stay buffered.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let Some(sender) = self.sender.as_mut() else {
            let dropped = self.discard_if_overflowing_both();
            anyhow::bail!(
                "contract quality tables: no ILP sender; {}",
                crate::ilp_overflow::flush_failure_context("contract quality flush", dropped)
            );
        };
        if let Err(err) = sender.flush(&mut self.buffer) {
            let dropped = self.discard_if_overflowing_both();
            return Err(anyhow::Error::new(err).context(
                crate::ilp_overflow::flush_failure_context("contract quality flush", dropped),
            ));
        }
        self.pending = 0;
        self.pending_quality = 0;
        self.pending_holes = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 1_798_070_400_000_000_000; // 2026-12-24 00:00, IST epoch
    const SEC: i64 = 1_000_000_000;

    fn quality() -> ContractQualityRow {
        ContractQualityRow {
            day_start_ist_nanos: DAY,
            feed: Feed::Dhan,
            security_id: 27,
            segment: "NSE_FNO",
            contract: "NIFTY-29Dec2026-26000-CE".to_owned(),
            grade: "BAD",
            reason_bits: 4,
            subscribed_from_secs: 32_900,
            minutes_expected: 375,
            minutes_with_ticks: 373,
            minutes_lost: 2,
            hole_count: 1,
            hole_secs: 150,
            longest_hole_secs: 150,
            live_longest_quiet_secs: -1,
            day_ticks: 40_000,
            day_volume: 9_000,
            settled: true,
            graded_at_ist_nanos: DAY + 57_800 * SEC,
        }
    }

    fn hole() -> ContractHoleRow {
        ContractHoleRow {
            start_ist_nanos: DAY + 36_000 * SEC,
            end_ist_nanos: DAY + 36_150 * SEC,
            day_start_ist_nanos: DAY,
            feed: Feed::Dhan,
            security_id: 27,
            segment: "NSE_FNO",
            contract: String::new(),
            source: "socket_gap",
            connection_index: 3,
            live_blind: true,
            stored_minutes: 0,
            graded_at_ist_nanos: DAY + 57_800 * SEC,
        }
    }

    fn text(w: &ContractQualityWriter) -> String {
        String::from_utf8(w.buffer.as_bytes().to_vec()).unwrap_or_default()
    }

    #[test]
    fn test_dedup_keys_carry_ts_day_composite_id_and_feed() {
        for key in [DEDUP_KEY_CONTRACT_QUALITY_DAILY, DEDUP_KEY_CONTRACT_HOLES] {
            for part in ["ts", "trading_date_ist", "security_id", "segment", "feed"] {
                assert!(key.split(", ").any(|p| p == part), "{key} lacks {part}");
            }
        }
        assert!(DEDUP_KEY_CONTRACT_HOLES.ends_with("source"));
    }

    #[test]
    fn test_contract_quality_create_ddl_is_day_partitioned_with_its_key() {
        let ddl = contract_quality_create_ddl(
            CONTRACT_HOLES_TABLE,
            CONTRACT_HOLES_COLUMNS,
            DEDUP_KEY_CONTRACT_HOLES,
        );
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS contract_holes ("));
        assert!(ddl.contains("timestamp(ts) PARTITION BY DAY"));
        assert!(ddl.contains(&format!("DEDUP UPSERT KEYS({DEDUP_KEY_CONTRACT_HOLES})")));
    }

    #[test]
    fn test_contract_quality_ddl_statements_self_heal_both_tables_and_never_drop() {
        let all = contract_quality_ddl_statements();
        for (table, columns) in [
            (CONTRACT_QUALITY_DAILY_TABLE, CONTRACT_QUALITY_DAILY_COLUMNS),
            (CONTRACT_HOLES_TABLE, CONTRACT_HOLES_COLUMNS),
        ] {
            for (col, ty) in columns.iter().skip(1) {
                let alter = format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {col} {ty};");
                assert!(all.contains(&alter), "missing {alter}");
            }
            assert!(
                all.iter()
                    .any(|s| s.starts_with(&format!("ALTER TABLE {table} DEDUP ENABLE")))
            );
        }
        assert!(all.iter().all(|s| !s.to_ascii_uppercase().contains("DROP")));
        assert_eq!(
            all.len(),
            CONTRACT_QUALITY_DAILY_COLUMNS.len() + CONTRACT_HOLES_COLUMNS.len() + 2
        );
    }

    #[test]
    fn test_append_quality_writes_every_column_stamped_at_the_day() {
        let mut w = ContractQualityWriter::for_test();
        w.append_quality(&quality()).expect("append");
        assert_eq!(w.pending(), 1);
        let line = text(&w);
        for (col, _) in CONTRACT_QUALITY_DAILY_COLUMNS.iter().skip(1) {
            assert!(line.contains(&format!("{col}=")), "{col} missing in {line}");
        }
        assert!(line.trim_end().ends_with(&DAY.to_string()), "{line}");
    }

    #[test]
    fn test_append_hole_writes_every_column_stamped_at_the_start() {
        let mut w = ContractQualityWriter::for_test();
        w.append_hole(&hole()).expect("append");
        let line = text(&w);
        for (col, _) in CONTRACT_HOLES_COLUMNS.iter().skip(1) {
            assert!(line.contains(&format!("{col}=")), "{col} missing in {line}");
        }
        assert!(line.contains("hole_secs=150i"));
        assert!(line.trim_end().ends_with(&(DAY + 36_000 * SEC).to_string()));
    }

    #[test]
    fn test_flush_without_a_sender_reports_and_keeps_the_rows() {
        let mut w = ContractQualityWriter::for_test();
        assert!(w.flush().is_ok(), "nothing pending is a no-op");
        w.append_quality(&quality()).expect("append");
        w.append_hole(&hole()).expect("append");
        assert!(w.flush().is_err());
        assert_eq!(w.pending(), 2);
    }

    #[tokio::test]
    async fn test_ensure_contract_quality_tables_refuses_when_questdb_is_unreachable() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(!ensure_contract_quality_tables(&cfg).await);
    }
}
