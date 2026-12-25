//! `instrument_coverage_daily` — the names behind the daily coverage report:
//! what the app wanted to record today, what it recorded, and what it missed.
//!
//! ## Why a table
//!
//! A contract that was never subscribed leaves no tick and no candle, which
//! reads exactly like a contract that did not trade. A backtest run weeks
//! later has nothing but the database, so the difference has to be a row.
//!
//! ## Table
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS instrument_coverage_daily (
//!     ts                     TIMESTAMP, -- the check's instant (IST nanos); one run = one ts
//!     trading_date_ist       TIMESTAMP, -- IST midnight of the checked day
//!     feed                   SYMBOL,    -- dhan / ...
//!     scope                  SYMBOL,    -- total / underlying / instrument / name / list
//!     kind                   SYMBOL,    -- option / spot
//!     underlying             SYMBOL,    -- underlying, stock symbol or list name; ALL on a total
//!     segment                SYMBOL,    -- NSE_FNO / NSE_EQ / IDX_I / ALL
//!     state                  SYMBOL,    -- verdict (total) or what happened (every other scope)
//!     security_id            LONG,      -- the instrument; 0 when the row is not one instrument
//!     detail                 STRING,    -- contract name, ISIN, or why a run is partial
//!     chosen                 LONG,      -- wanted
//!     subscribed             LONG,      -- on a socket at the end of the day's attach
//!     not_subscribed         LONG,      -- wanted, never on a socket
//!     dropped                LONG,      -- subscribed earlier today, not after a restart
//!     nothing_received       LONG,      -- subscribed, no candle and no stored packet; a spot with packets and no candle too
//!     late                   LONG,      -- subscribed after the open
//!     no_trade               LONG,      -- packets came, nothing traded (normal)
//!     unknown                LONG,      -- could not be judged
//!     first_subscribed_secs  LONG       -- IST second of the day, -1 unknown or never
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, scope, kind, underlying, security_id, segment, state, feed);
//! ```
//!
//! ## Reading it
//!
//! Every run is a complete set under its own `ts`. Read the newest `total`
//! row of the day, then the rows with that same `ts`. Only instruments with
//! something to say get an `instrument` row; an instrument that is absent was
//! subscribed before the open and either traded or simply had no trade.
//!
//! Counts that could not be worked out are `-1`, never 0.
//!
//! Cold: written once a day on its own task, at most 25,000 instrument rows.

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tracing::{error, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;

/// QuestDB table name.
pub const INSTRUMENT_COVERAGE_TABLE: &str = "instrument_coverage_daily";

/// DEDUP UPSERT key. `security_id` always travels with `segment` (I-P1-11);
/// `state` is in it because one stock can be named for two reasons.
pub const DEDUP_KEY_INSTRUMENT_COVERAGE: &str =
    "ts, scope, kind, underlying, security_id, segment, state, feed";

/// Where the newest report page is kept, beside its dated copies. Written by
/// the app's coverage task and served read-only by the API.
pub const COVERAGE_REPORT_LATEST_PATH: &str = "data/coverage-reports/coverage-latest.txt";

/// Rows sent in one request. A row is under 1 KiB, so a batch stays far below
/// what one request may take inside its timeout.
pub const COVERAGE_ROWS_PER_FLUSH: usize = 2_000;

/// Longest `underlying` / `detail` stored, in bytes. Both come from vendor
/// files, so the row is bounded whatever they hold.
pub const COVERAGE_TEXT_MAX_BYTES: usize = 160;

/// Timeout of one DDL statement.
const DDL_TIMEOUT_SECS: u64 = 10;

/// Timeout of one write request (the sender adds its own allowance for the
/// body size).
const ILP_REQUEST_TIMEOUT_SECS: u64 = 5;

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// `(column, type)` for every column, in DDL order. Single source for the
/// `CREATE` and the per-column `ADD COLUMN IF NOT EXISTS` self-heal.
pub const INSTRUMENT_COVERAGE_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("scope", "SYMBOL"),
    ("kind", "SYMBOL"),
    ("underlying", "SYMBOL"),
    ("segment", "SYMBOL"),
    ("state", "SYMBOL"),
    ("security_id", "LONG"),
    ("detail", "STRING"),
    ("chosen", "LONG"),
    ("subscribed", "LONG"),
    ("not_subscribed", "LONG"),
    ("dropped", "LONG"),
    ("nothing_received", "LONG"),
    ("late", "LONG"),
    ("no_trade", "LONG"),
    ("unknown", "LONG"),
    ("first_subscribed_secs", "LONG"),
];

/// One row, ready for the write. Counts default to `-1` (not known).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstrumentCoverageRow {
    /// The run's instant (IST epoch nanos), the same on every row of the run.
    pub checked_at_ist_nanos: i64,
    /// Any instant on the checked IST day (IST epoch nanos).
    pub day_ist_nanos: i64,
    /// Which feed.
    pub feed: Feed,
    /// `total` / `underlying` / `instrument` / `name` / `list`.
    pub scope: &'static str,
    /// `option` / `spot`.
    pub kind: &'static str,
    /// Underlying, stock symbol or list name.
    pub underlying: String,
    /// Segment name, or `ALL`.
    pub segment: &'static str,
    /// Verdict or state (fixed set, never free text).
    pub state: &'static str,
    /// The instrument, 0 when the row is not one instrument.
    pub security_id: i64,
    /// Contract name, ISIN, or the reasons a run is partial.
    pub detail: String,
    /// Wanted.
    pub chosen: i64,
    /// On a socket.
    pub subscribed: i64,
    /// Wanted, never on a socket.
    pub not_subscribed: i64,
    /// Subscribed earlier today, not after a restart.
    pub dropped: i64,
    /// Subscribed, nothing ever stored.
    pub nothing_received: i64,
    /// Subscribed after the open.
    pub late: i64,
    /// Packets came, nothing traded.
    pub no_trade: i64,
    /// Could not be judged.
    pub unknown: i64,
    /// IST second of the day it was first subscribed, `-1` unknown or never.
    pub first_subscribed_secs: i64,
}

impl InstrumentCoverageRow {
    /// IST midnight of the checked day.
    #[must_use]
    pub const fn trading_date_ist_nanos(&self) -> i64 {
        self.day_ist_nanos
            .saturating_sub(self.day_ist_nanos.rem_euclid(NANOS_PER_DAY))
    }
}

/// `text` cut to [`COVERAGE_TEXT_MAX_BYTES`] on a char boundary; an empty
/// text reads `none`, so a key column is never an empty symbol. Pure.
#[must_use]
pub fn bounded_coverage_text(text: &str) -> &str {
    let text = text.trim();
    if text.is_empty() {
        return "none";
    }
    if text.len() <= COVERAGE_TEXT_MAX_BYTES {
        return text;
    }
    let mut cut = COVERAGE_TEXT_MAX_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.get(..cut).unwrap_or("none")
}

/// The idempotent `CREATE TABLE` DDL. Pure.
#[must_use]
pub fn instrument_coverage_create_ddl() -> String {
    // O(1) EXEMPT: begin — cold DDL build over a fixed 19-column list
    let cols = INSTRUMENT_COVERAGE_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    // O(1) EXEMPT: end
    format!(
        "CREATE TABLE IF NOT EXISTS {INSTRUMENT_COVERAGE_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY \
         DEDUP UPSERT KEYS({DEDUP_KEY_INSTRUMENT_COVERAGE});"
    )
}

/// `CREATE`, then one `ADD COLUMN IF NOT EXISTS` per column, then
/// `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn instrument_coverage_ddl_statements() -> Vec<String> {
    let mut statements = vec![instrument_coverage_create_ddl()];
    // O(1) EXEMPT: begin — cold DDL build over a fixed 19-column list
    for (col, ty) in INSTRUMENT_COVERAGE_COLUMNS {
        if *col == "ts" {
            continue;
        }
        statements.push(format!(
            "ALTER TABLE {INSTRUMENT_COVERAGE_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    // O(1) EXEMPT: end
    statements.push(format!(
        "ALTER TABLE {INSTRUMENT_COVERAGE_TABLE} DEDUP ENABLE UPSERT \
         KEYS({DEDUP_KEY_INSTRUMENT_COVERAGE});"
    ));
    statements
}

/// Ensures the table (idempotent, self-healing) and returns whether every
/// statement was accepted. The caller writes only on `true`, so a write never
/// makes QuestDB create the table itself without its key.
pub async fn ensure_instrument_coverage_table(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "instrument_coverage_ensure_client_build",
                ?err,
                "instrument_coverage_daily: HTTP client build failed — table not ensured"
            );
            return false;
        }
    };
    for ddl in &instrument_coverage_ddl_statements() {
        match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let status = resp.status();
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    stage = "instrument_coverage_ensure_ddl",
                    %status,
                    ddl = ddl.as_str(),
                    "instrument_coverage_daily: DDL refused"
                );
                return false;
            }
            Err(err) => {
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    stage = "instrument_coverage_ensure_ddl",
                    ?err,
                    ddl = ddl.as_str(),
                    "instrument_coverage_daily: DDL request failed"
                );
                return false;
            }
        }
    }
    true
}

/// The writer's ILP conf string for `host:port`. Pure.
#[must_use]
pub fn instrument_coverage_ilp_conf(host: &str, http_port: u16) -> String {
    format!(
        "http::addr={host}:{http_port};protocol_version=1;retry_timeout=0;request_timeout={};",
        ILP_REQUEST_TIMEOUT_SECS * 1_000
    )
}

/// ILP-over-HTTP writer, built for one run and thrown away. A failed flush
/// drops what it held: the caller retries the whole run, and the same `ts`
/// makes the second write land on the first.
pub struct InstrumentCoverageWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
}

impl InstrumentCoverageWriter {
    /// Builds a writer. No network call is made here.
    // TEST-EXEMPT: constructor over the unit-tested conf string; the append and flush paths are tested on `for_test`.
    #[must_use]
    pub fn new(config: &QuestDbConfig) -> Self {
        match Sender::from_conf(instrument_coverage_ilp_conf(&config.host, config.http_port)) {
            Ok(sender) => {
                let buffer = sender.new_buffer();
                Self {
                    sender: Some(sender),
                    buffer,
                    pending: 0,
                }
            }
            Err(err) => {
                warn!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    ?err,
                    "instrument_coverage_daily: no ILP sender for this run (address config \
                     refused); the flush that follows reports the rows"
                );
                Self::for_test()
            }
        }
    }

    /// Disconnected writer with an empty buffer.
    // TEST-EXEMPT: test helper and the no-sender fallback of `new`; exercised by the append tests below.
    #[must_use]
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
        }
    }

    /// Rows appended and not flushed.
    // TEST-EXEMPT: accessor, exercised by the append tests below.
    #[must_use]
    pub const fn pending(&self) -> usize {
        self.pending
    }

    /// Appends one row.
    ///
    /// # Errors
    /// The ILP buffer refused the row; the buffer keeps the rows before it.
    pub fn append_row(&mut self, r: &InstrumentCoverageRow) -> Result<()> {
        let clean_underlying = tickvault_common::sanitize::sanitize_ilp_symbol(&r.underlying);
        let clean_detail = tickvault_common::sanitize::sanitize_ilp_string(&r.detail);
        self.buffer.set_marker().context("set_marker")?;
        let appended: Result<()> = (|| {
            self.buffer
                .table(INSTRUMENT_COVERAGE_TABLE)
                .context("table")?
                .symbol("feed", r.feed.as_str())
                .context("feed")?
                .symbol("scope", r.scope)
                .context("scope")?
                .symbol("kind", r.kind)
                .context("kind")?
                .symbol(
                    "underlying",
                    bounded_coverage_text(clean_underlying.as_ref()),
                )
                .context("underlying")?
                .symbol("segment", r.segment)
                .context("segment")?
                .symbol("state", r.state)
                .context("state")?
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(r.trading_date_ist_nanos()),
                )
                .context("trading_date_ist")?
                .column_i64("security_id", r.security_id)
                .context("security_id")?
                .column_str("detail", bounded_coverage_text(&clean_detail))
                .context("detail")?
                .column_i64("chosen", r.chosen)
                .context("chosen")?
                .column_i64("subscribed", r.subscribed)
                .context("subscribed")?
                .column_i64("not_subscribed", r.not_subscribed)
                .context("not_subscribed")?
                .column_i64("dropped", r.dropped)
                .context("dropped")?
                .column_i64("nothing_received", r.nothing_received)
                .context("nothing_received")?
                .column_i64("late", r.late)
                .context("late")?
                .column_i64("no_trade", r.no_trade)
                .context("no_trade")?
                .column_i64("unknown", r.unknown)
                .context("unknown")?
                .column_i64("first_subscribed_secs", r.first_subscribed_secs)
                .context("first_subscribed_secs")?
                .at(TimestampNanos::new(r.checked_at_ist_nanos))
                .context("designated timestamp")?;
            Ok(())
        })();
        if let Err(err) = appended {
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

    /// Drops every unsent row and returns how many there were.
    // TEST-EXEMPT: exercised by test_flush_without_a_sender_reports_and_drops_the_rows.
    pub fn discard_pending(&mut self) -> usize {
        self.buffer.clear();
        std::mem::take(&mut self.pending)
    }

    /// Sends the buffered rows.
    ///
    /// # Errors
    /// There is no sender, or the request failed. The rows are dropped either
    /// way and their count is in the error, so the caller must write the run
    /// again.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let Some(sender) = self.sender.as_mut() else {
            let rows = self.discard_pending();
            anyhow::bail!("instrument_coverage_daily: no ILP sender; {rows} rows not written");
        };
        if let Err(err) = sender.flush(&mut self.buffer) {
            let rows = self.discard_pending();
            return Err(anyhow::Error::new(err).context(format!(
                "instrument_coverage_daily ILP flush; {rows} rows not written"
            )));
        }
        self.pending = 0;
        Ok(())
    }
}

/// Writes one whole run in batches of [`COVERAGE_ROWS_PER_FLUSH`], the last
/// rows first: a run's `total` rows lead it, and a reader takes them as proof
/// that the rest is there, so they land with the last batch. Returns the rows
/// written. O(rows), blocking, cold: call it off a shared worker.
///
/// # Errors
/// The first batch that did not land. Earlier batches stay written; writing
/// the same run again replaces them.
pub fn write_instrument_coverage_rows(
    config: &QuestDbConfig,
    rows: &[InstrumentCoverageRow],
) -> Result<usize> {
    let mut writer = InstrumentCoverageWriter::new(config);
    for batch in rows.rchunks(COVERAGE_ROWS_PER_FLUSH) {
        for row in batch {
            writer.append_row(row)?;
        }
        writer.flush()?;
    }
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_START: i64 = 1_793_145_600_000_000_000; // 2026-10-28 00:00 IST-epoch

    fn row() -> InstrumentCoverageRow {
        InstrumentCoverageRow {
            checked_at_ist_nanos: DAY_START + 57_600 * 1_000_000_000,
            day_ist_nanos: DAY_START + 57_600 * 1_000_000_000,
            feed: Feed::Dhan,
            scope: "instrument",
            kind: "option",
            underlying: "SBIN".to_owned(),
            segment: "NSE_FNO",
            state: "not_subscribed",
            security_id: 41_234,
            detail: "SBIN-29Dec2026-1040-PE".to_owned(),
            chosen: 1,
            subscribed: 0,
            not_subscribed: 1,
            dropped: 0,
            nothing_received: 0,
            late: 0,
            no_trade: 0,
            unknown: 0,
            first_subscribed_secs: -1,
        }
    }

    fn dead_questdb() -> QuestDbConfig {
        QuestDbConfig {
            host: "tv-test-unreachable.invalid".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    #[test]
    fn test_dedup_key_instrument_coverage_carries_ts_segment_and_feed() {
        for part in [
            "ts",
            "scope",
            "underlying",
            "security_id",
            "segment",
            "state",
            "feed",
        ] {
            assert!(
                DEDUP_KEY_INSTRUMENT_COVERAGE.split(", ").any(|k| k == part),
                "{part}"
            );
        }
    }

    #[test]
    fn test_instrument_coverage_create_ddl_lists_every_column_and_the_key() {
        let ddl = instrument_coverage_create_ddl();
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS instrument_coverage_daily ("));
        assert!(ddl.contains("timestamp(ts) PARTITION BY DAY"));
        assert!(ddl.contains(&format!(
            "DEDUP UPSERT KEYS({DEDUP_KEY_INSTRUMENT_COVERAGE})"
        )));
        for (col, ty) in INSTRUMENT_COVERAGE_COLUMNS {
            assert!(ddl.contains(&format!("{col} {ty}")), "{col}");
        }
    }

    #[test]
    fn test_instrument_coverage_ddl_statements_heal_every_column_and_never_drop() {
        let statements = instrument_coverage_ddl_statements();
        assert_eq!(statements.len(), INSTRUMENT_COVERAGE_COLUMNS.len() + 1);
        for (col, _) in INSTRUMENT_COVERAGE_COLUMNS.iter().skip(1) {
            assert!(
                statements
                    .iter()
                    .any(|s| s.contains(&format!("ADD COLUMN IF NOT EXISTS {col} "))),
                "{col}"
            );
        }
        assert!(statements.iter().all(|s| !s.contains("DROP")));
        assert!(
            statements
                .last()
                .is_some_and(|s| s.contains("DEDUP ENABLE"))
        );
    }

    #[test]
    fn test_instrument_coverage_ilp_conf_pins_protocol_and_timeout() {
        let conf = instrument_coverage_ilp_conf("tv-questdb", 9000);
        assert!(conf.contains("protocol_version=1"));
        assert!(conf.contains("request_timeout=5000"));
        assert!(Sender::from_conf(conf).is_ok());
    }

    #[test]
    fn test_bounded_coverage_text_never_empty_and_cuts_on_a_char_boundary() {
        assert_eq!(bounded_coverage_text("  "), "none");
        assert_eq!(bounded_coverage_text(" SBIN "), "SBIN");
        let long = "₹".repeat(COVERAGE_TEXT_MAX_BYTES);
        let cut = bounded_coverage_text(&long);
        assert!(cut.len() <= COVERAGE_TEXT_MAX_BYTES && !cut.is_empty());
        assert!(cut.chars().all(|c| c == '₹'));
    }

    #[test]
    fn test_append_row_writes_every_column_under_the_run_instant() {
        let mut writer = InstrumentCoverageWriter::for_test();
        writer.append_row(&row()).expect("append");
        assert_eq!(writer.pending(), 1);
        let line = String::from_utf8_lossy(writer.buffer.as_bytes()).into_owned();
        for (col, _) in INSTRUMENT_COVERAGE_COLUMNS.iter().skip(1) {
            assert!(line.contains(&format!("{col}=")), "{col} missing: {line}");
        }
        assert!(line.contains("state=not_subscribed"), "{line}");
    }

    #[test]
    fn test_trading_date_ist_nanos_is_midnight_of_the_day() {
        assert_eq!(row().trading_date_ist_nanos(), DAY_START);
    }

    #[test]
    fn test_flush_without_a_sender_reports_and_drops_the_rows() {
        let mut writer = InstrumentCoverageWriter::for_test();
        assert!(writer.flush().is_ok(), "nothing pending is not a failure");
        writer.append_row(&row()).expect("append");
        let err = writer.flush().expect_err("no sender");
        assert!(err.to_string().contains("1 rows not written"), "{err}");
        assert_eq!(writer.pending(), 0);
    }

    #[test]
    fn test_write_instrument_coverage_rows_reports_a_dead_database() {
        assert!(write_instrument_coverage_rows(&dead_questdb(), &[row()]).is_err());
        assert_eq!(
            write_instrument_coverage_rows(&dead_questdb(), &[]).ok(),
            Some(0)
        );
    }

    /// The database takes the first batch and then goes away: what it holds
    /// must not have the `total` row that says the run is complete.
    #[test]
    fn test_regression_a_run_cut_short_leaves_no_total_row() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let config = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: listener.local_addr().expect("addr").port(),
            pg_port: 1,
            ilp_port: 1,
        };
        let one_request = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the first batch");
            drop(listener);
            let mut request = Vec::new();
            let mut buf = [0_u8; 65_536];
            loop {
                let n = stream.read(&mut buf).expect("read");
                assert!(n > 0, "the request ended early");
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let want: usize = head
                    .to_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .expect("a length");
                if body.len() >= want {
                    let body = body.to_owned();
                    stream
                        .write_all(
                            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .expect("answer");
                    return body;
                }
            }
        });
        let mut rows = vec![InstrumentCoverageRow {
            scope: "total",
            ..row()
        }];
        rows.extend((0..COVERAGE_ROWS_PER_FLUSH).map(|_| row()));
        assert!(write_instrument_coverage_rows(&config, &rows).is_err());
        let landed = one_request.join().expect("server");
        assert_eq!(landed.lines().count(), COVERAGE_ROWS_PER_FLUSH);
        assert!(!landed.contains("scope=total"));
    }

    #[tokio::test]
    async fn test_ensure_instrument_coverage_table_is_false_when_unreachable() {
        assert!(!ensure_instrument_coverage_table(&dead_questdb()).await);
    }
}
