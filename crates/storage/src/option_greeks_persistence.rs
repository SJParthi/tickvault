//! `option_greeks_1m` — the volatility and Greeks of every option, once a
//! minute (owner, 2026-12-24: the entire option chain in tickvault).
//!
//! ## Why a table
//!
//! `candles_1m` already keeps the price, open interest and volume of every
//! option each minute. The volatility and Greeks are the numbers it does not
//! keep, and they need the share's or index's price of the same moment.
//!
//! ## Table
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS option_greeks_1m (
//!     ts                  TIMESTAMP, -- start of the minute (IST), the same value candles_1m carries
//!     feed                SYMBOL,    -- dhan / ...
//!     segment             SYMBOL,    -- NSE_FNO / BSE_FNO
//!     contract            SYMBOL,    -- NIFTY-29Dec2026-24500-CE, the name candles_1m carries
//!     price_from          SYMBOL,    -- trade / middle; empty when there is no answer
//!     why_none            SYMBOL,    -- why there is no answer; empty when there is one
//!     security_id         LONG,      -- Dhan's id; one contract only together with segment
//!     steps_from_money    LONG,      -- listed strikes from the money for this leg, by the spot at the end of the minute: in negative, out positive
//!     quoted_at           TIMESTAMP, -- the packet everything here belongs to (IST, whole seconds)
//!     secs_to_close       LONG,      -- from quoted_at to the moment the contract stops trading
//!     price_paise         LONG,      -- the option's price used
//!     spot_paise          LONG,      -- the share's or index's price at quoted_at
//!     spot_traded_at      TIMESTAMP, -- when the share or index last traded, seen as the row was made
//!     yearly_rate         DOUBLE,    -- the interest rate used, once a year: 0.10 is 10%
//!     implied_volatility  DOUBLE,    -- 0.12 is 12%
//!     delta               DOUBLE,
//!     gamma               DOUBLE,
//!     vega_per_vol_point  DOUBLE,    -- rupees for one percentage point of volatility
//!     theta_per_day       DOUBLE,    -- rupees for one calendar day
//!     rho_per_rate_point  DOUBLE     -- rupees for one percentage point of interest
//! ) timestamp(ts) PARTITION BY HOUR
//!   DEDUP UPSERT KEYS(ts, security_id, segment, feed);
//! ```
//!
//! ## What a row is
//!
//! One contract that sent a packet in that minute. A contract that sent none
//! has no row: its last numbers would only be repeated. A row without an
//! answer keeps the inputs it had and says why. Nothing unknown is stored as 0.
//!
//! `quoted_at` can fall in the NEXT minute: the picture is made two seconds
//! after the minute ends, later when the machine is busy. A backtest that must
//! not look ahead compares `quoted_at`, never `ts` plus a minute.
//!
//! ## Size and cost (2026-12-24, worked out, not billed)
//!
//! At most about 22,000 rows a minute for the 390 minutes of a session: 8.6
//! million rows a day (09:15 to 15:45; before it no option trades). A row is 140 bytes on disk, so about 1.2 GB a day,
//! about 1% of the 112 GB that 75% of the 150 GB disk allows. It stays on the
//! box as long as `ticks` does (today and the day before), then it is copied
//! to S3, checked and dropped here like every other table. The figures for the
//! copy are in `docs/architecture/option-greeks-1m.md`.
//!
//! ## Keep and export lists
//!
//! Swept with the hour tables, exported every day for brutex
//! (`partition_archive::daily_export`), NOT on the never-lose list: it is not
//! an order or audit record, and it can be worked out again from the prices.

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::option_chain::Known;
use tickvault_common::option_chain::greeks::Greeks;

/// QuestDB table name.
pub const OPTION_GREEKS_TABLE: &str = "option_greeks_1m";

/// DEDUP UPSERT key: one row a contract a minute, so a second write of the
/// same minute lands on the first.
pub const DEDUP_KEY_OPTION_GREEKS: &str = "ts, security_id, segment, feed";

/// Rows per request, so one request stays near 3 MB.
pub const OPTION_GREEKS_ROWS_PER_FLUSH: usize = 8_192;

const DDL_TIMEOUT_SECS: u64 = 10;
const ILP_REQUEST_TIMEOUT_SECS: u64 = 10;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// `(column, type)` for every column, in DDL order. Single source for the
/// `CREATE` and the per-column `ADD COLUMN IF NOT EXISTS` self-heal.
pub const OPTION_GREEKS_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("segment", "SYMBOL"),
    ("contract", "SYMBOL"),
    ("price_from", "SYMBOL"),
    ("why_none", "SYMBOL"),
    ("security_id", "LONG"),
    ("steps_from_money", "LONG"),
    ("quoted_at", "TIMESTAMP"),
    ("secs_to_close", "LONG"),
    ("price_paise", "LONG"),
    ("spot_paise", "LONG"),
    ("spot_traded_at", "TIMESTAMP"),
    ("yearly_rate", "DOUBLE"),
    ("implied_volatility", "DOUBLE"),
    ("delta", "DOUBLE"),
    ("gamma", "DOUBLE"),
    ("vega_per_vol_point", "DOUBLE"),
    ("theta_per_day", "DOUBLE"),
    ("rho_per_rate_point", "DOUBLE"),
];

/// One contract of one minute.
#[derive(Debug, Clone, PartialEq)]
pub struct OptionGreeksRow<'a> {
    /// Start of the minute, IST epoch seconds.
    pub minute_ist_secs: i64,
    pub feed: Feed,
    pub security_id: i64,
    pub segment: &'static str,
    pub contract: &'a str,
    pub steps_from_money: Option<i32>,
    /// When the packet everything belongs to arrived, IST epoch seconds.
    pub quoted_ist_secs: i64,
    pub secs_to_close: Option<i64>,
    pub spot_paise: Option<i64>,
    pub spot_traded_ist_secs: Option<i64>,
    pub yearly_rate: f64,
    pub greeks: Known<Greeks>,
}

/// `value` with `places` decimals, so a stored number has no more digits than
/// it is good for and packs smaller. Not for money. O(1).
#[must_use]
pub fn to_places(value: f64, places: u8) -> f64 {
    let unit = 10_f64.powi(i32::from(places));
    let out = (value * unit).round() / unit;
    // Too large to scale is already whole.
    if out.is_finite() { out } else { value }
}

/// `CREATE`, then one `ADD COLUMN IF NOT EXISTS` per column, then
/// `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn option_greeks_ddl_statements() -> Vec<String> {
    // O(1) EXEMPT: begin — cold DDL build over a fixed 20-column list
    let cols = OPTION_GREEKS_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut statements = vec![format!(
        "CREATE TABLE IF NOT EXISTS {OPTION_GREEKS_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY HOUR \
         DEDUP UPSERT KEYS({DEDUP_KEY_OPTION_GREEKS});"
    )];
    for (col, ty) in OPTION_GREEKS_COLUMNS {
        if *col == "ts" {
            continue;
        }
        statements.push(format!(
            "ALTER TABLE {OPTION_GREEKS_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    // O(1) EXEMPT: end
    statements.push(format!(
        "ALTER TABLE {OPTION_GREEKS_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_OPTION_GREEKS});"
    ));
    statements
}

/// Ensures the table (idempotent, self-healing). The caller writes only after
/// `Ok`, so a write never makes QuestDB create the table itself without its
/// key.
///
/// # Errors
/// The first statement QuestDB did not accept, or did not answer.
pub async fn ensure_option_greeks_table(config: &QuestDbConfig) -> Result<()> {
    let base_url = format!("http://{}:{}/exec", config.host, config.http_port);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
        .context("option_greeks_1m: HTTP client")?;
    for ddl in &option_greeks_ddl_statements() {
        let resp = client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
            .with_context(|| format!("option_greeks_1m: {ddl}"))?;
        crate::http_client::check_questdb_ddl_response(resp)
            .await
            .with_context(|| format!("option_greeks_1m: {ddl}"))?;
    }
    Ok(())
}

/// The writer's ILP conf string for `host:port`. Pure.
#[must_use]
pub fn option_greeks_ilp_conf(host: &str, http_port: u16) -> String {
    format!(
        "http::addr={host}:{http_port};protocol_version=1;retry_timeout=0;request_timeout={};",
        ILP_REQUEST_TIMEOUT_SECS * 1_000
    )
}

/// ILP-over-HTTP writer, built for one minute and thrown away. A failed flush
/// drops what it held: the caller writes the whole minute again.
pub struct OptionGreeksWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
}

impl OptionGreeksWriter {
    /// Builds a writer. No network call is made here.
    ///
    /// # Errors
    /// The address in the config was refused.
    // TEST-EXEMPT: constructor over the unit-tested conf string; the append and flush paths are tested on `for_test`.
    pub fn new(config: &QuestDbConfig) -> Result<Self> {
        let sender = Sender::from_conf(option_greeks_ilp_conf(&config.host, config.http_port))
            .context("option_greeks_1m: ILP address")?;
        let buffer = sender.new_buffer();
        Ok(Self {
            sender: Some(sender),
            buffer,
            pending: 0,
        })
    }

    /// Disconnected writer with an empty buffer.
    // TEST-EXEMPT: test helper; exercised by the append tests below.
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

    /// Appends one row. What is not known is left out, never written as 0.
    ///
    /// # Errors
    /// The ILP buffer refused the row; the buffer keeps the rows before it.
    pub fn append_row(&mut self, r: &OptionGreeksRow<'_>) -> Result<()> {
        let clean_contract = tickvault_common::sanitize::sanitize_ilp_symbol(r.contract);
        let contract = if clean_contract.is_empty() {
            "n/a"
        } else {
            clean_contract.as_ref()
        };
        self.buffer.set_marker().context("set_marker")?;
        let appended: Result<()> = (|| {
            let mut row = self
                .buffer
                .table(OPTION_GREEKS_TABLE)
                .context("table")?
                .symbol("feed", r.feed.as_str())
                .context("feed")?
                .symbol("segment", r.segment)
                .context("segment")?
                .symbol("contract", contract)
                .context("contract")?;
            row = match &r.greeks {
                Ok(g) => row.symbol("price_from", g.price_from.as_str()),
                Err(why) => row.symbol("why_none", why.as_str()),
            }
            .context("price_from / why_none")?;
            row = row
                .column_i64("security_id", r.security_id)
                .context("security_id")?
                .column_ts("quoted_at", nanos(r.quoted_ist_secs))
                .context("quoted_at")?;
            if r.yearly_rate.is_finite() {
                row = row
                    .column_f64("yearly_rate", r.yearly_rate)
                    .context("yearly_rate")?;
            }
            if let Some(steps) = r.steps_from_money {
                row = row
                    .column_i64("steps_from_money", i64::from(steps))
                    .context("steps_from_money")?;
            }
            if let Some(secs) = r.secs_to_close {
                row = row
                    .column_i64("secs_to_close", secs)
                    .context("secs_to_close")?;
            }
            if let Some(paise) = r.spot_paise {
                row = row.column_i64("spot_paise", paise).context("spot_paise")?;
            }
            if let Some(at) = r.spot_traded_ist_secs {
                row = row
                    .column_ts("spot_traded_at", nanos(at))
                    .context("spot_traded_at")?;
            }
            if let Ok(g) = &r.greeks {
                row = row
                    .column_i64("price_paise", g.price_paise)
                    .context("price_paise")?;
                for (name, val) in [
                    ("implied_volatility", to_places(g.implied_volatility, 6)),
                    ("delta", to_places(g.delta, 6)),
                    ("gamma", to_places(g.gamma, 9)),
                    ("vega_per_vol_point", to_places(g.vega_per_vol_point, 5)),
                    ("theta_per_day", to_places(g.theta_per_day, 5)),
                    ("rho_per_rate_point", to_places(g.rho_per_rate_point, 5)),
                ] {
                    if val.is_finite() {
                        row = row.column_f64(name, val).context(name)?;
                    }
                }
            }
            row.at(nanos(r.minute_ist_secs))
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
    // TEST-EXEMPT: exercised by test_flush_without_a_sender_says_how_many_rows_and_starts_empty.
    pub fn discard_pending(&mut self) -> usize {
        self.buffer.clear();
        std::mem::take(&mut self.pending)
    }

    /// Sends the buffered rows. Blocking.
    ///
    /// # Errors
    /// There is no sender, or the request failed. The rows are dropped either
    /// way; the caller must write the minute again.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let Some(sender) = self.sender.as_mut() else {
            let rows = self.discard_pending();
            anyhow::bail!("option_greeks_1m: no ILP sender; {rows} rows not written");
        };
        if let Err(err) = sender.flush(&mut self.buffer) {
            let rows = self.discard_pending();
            return Err(anyhow::Error::new(err)
                .context(format!("option_greeks_1m: {rows} rows not written")));
        }
        self.pending = 0;
        Ok(())
    }
}

fn nanos(ist_secs: i64) -> TimestampNanos {
    TimestampNanos::new(ist_secs.saturating_mul(NANOS_PER_SEC))
}

/// Writes one minute in requests of [`OPTION_GREEKS_ROWS_PER_FLUSH`] rows and
/// returns how many rows. O(rows), blocking.
///
/// # Errors
/// The first request that did not land. Earlier ones stay written; writing the
/// same minute again replaces them.
pub fn write_option_greeks_rows<'a>(
    config: &QuestDbConfig,
    rows: impl IntoIterator<Item = OptionGreeksRow<'a>>,
) -> Result<usize> {
    let mut writer = OptionGreeksWriter::new(config)?;
    let mut written = 0;
    for row in rows {
        writer.append_row(&row)?;
        written += 1;
        if writer.pending() >= OPTION_GREEKS_ROWS_PER_FLUSH {
            writer.flush()?;
        }
    }
    writer.flush()?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_questdb::TestQuestDb;
    use tickvault_common::option_chain::Unknown;
    use tickvault_common::option_chain::greeks::PriceFrom;

    fn row() -> OptionGreeksRow<'static> {
        OptionGreeksRow {
            minute_ist_secs: 1_798_106_400,
            feed: Feed::Dhan,
            security_id: 41_234,
            segment: "NSE_FNO",
            contract: "NIFTY-29Dec2026-24550-CE",
            steps_from_money: Some(-2),
            quoted_ist_secs: 1_798_106_459,
            secs_to_close: Some(451_741),
            spot_paise: Some(2_453_640),
            spot_traded_ist_secs: Some(1_798_106_458),
            yearly_rate: 0.1,
            greeks: Ok(Greeks {
                implied_volatility: 0.097_893_947_424_416_11,
                delta: 0.542_751_670_560_793_1,
                gamma: 0.001_192_442_709_077_478_3,
                vega_per_vol_point: 13.477_837_792_687_456,
                theta_per_day: -13.031_721_152_896_4,
                rho_per_rate_point: 2.525_211_085_666_709_4,
                price_paise: 15_000,
                price_from: PriceFrom::Trade,
            }),
        }
    }

    fn line(r: &OptionGreeksRow<'_>) -> String {
        let mut w = OptionGreeksWriter::for_test();
        w.append_row(r).expect("append");
        assert_eq!(w.pending(), 1);
        String::from_utf8(w.buffer.as_bytes().to_vec()).expect("text")
    }

    #[test]
    fn test_option_greeks_ddl_statements_create_self_heal_and_key() {
        let all = option_greeks_ddl_statements();
        assert_eq!(all.len(), OPTION_GREEKS_COLUMNS.len() + 1);
        assert!(all[0].starts_with("CREATE TABLE IF NOT EXISTS option_greeks_1m (ts TIMESTAMP, "));
        assert!(all[0].contains("timestamp(ts) PARTITION BY HOUR"));
        for ddl in [&all[0], all.last().expect("the key")] {
            assert!(
                ddl.contains("UPSERT KEYS(ts, security_id, segment, feed)"),
                "{ddl}"
            );
        }
        for (col, ty) in &OPTION_GREEKS_COLUMNS[1..] {
            let heal = format!("ALTER TABLE option_greeks_1m ADD COLUMN IF NOT EXISTS {col} {ty};");
            assert!(all.contains(&heal), "{heal}");
        }
        assert!(all.iter().all(|s| !s.to_ascii_uppercase().contains("DROP")));
    }

    #[test]
    fn test_append_row_writes_every_column_once() {
        let l = line(&row());
        assert_eq!(
            l,
            "option_greeks_1m,feed=dhan,segment=NSE_FNO,contract=NIFTY-29Dec2026-24550-CE,\
             price_from=trade security_id=41234i,quoted_at=1798106459000000t,yearly_rate=0.1,\
             steps_from_money=-2i,secs_to_close=451741i,spot_paise=2453640i,\
             spot_traded_at=1798106458000000t,price_paise=15000i,implied_volatility=0.097894,\
             delta=0.542752,gamma=0.001192443,vega_per_vol_point=13.47784,\
             theta_per_day=-13.03172,rho_per_rate_point=2.52521 1798106400000000000\n"
        );
        for (col, _) in &OPTION_GREEKS_COLUMNS[1..] {
            let n = l.matches(&format!(",{col}=")).count() + l.matches(&format!(" {col}=")).count();
            assert_eq!(n, usize::from(*col != "why_none"), "{col}");
        }
    }

    #[test]
    fn test_append_row_leaves_out_what_is_not_known() {
        let l = line(&OptionGreeksRow {
            steps_from_money: None,
            secs_to_close: None,
            spot_paise: None,
            spot_traded_ist_secs: None,
            greeks: Err(Unknown::NoSpot),
            ..row()
        });
        assert_eq!(
            l,
            "option_greeks_1m,feed=dhan,segment=NSE_FNO,contract=NIFTY-29Dec2026-24550-CE,\
             why_none=no_spot security_id=41234i,quoted_at=1798106459000000t,yearly_rate=0.1 \
             1798106400000000000\n"
        );
    }

    #[test]
    fn test_append_row_refused_keeps_the_rows_before_it() {
        let mut w = OptionGreeksWriter::for_test();
        w.append_row(&row()).expect("append");
        let held = w.buffer.len();
        let before_1970 = OptionGreeksRow {
            minute_ist_secs: -1,
            ..row()
        };
        assert!(w.append_row(&before_1970).is_err());
        assert_eq!((w.pending(), w.buffer.len()), (1, held));
    }

    #[test]
    fn test_flush_without_a_sender_says_how_many_rows_and_starts_empty() {
        let mut w = OptionGreeksWriter::for_test();
        w.flush().expect("nothing to send");
        w.append_row(&row()).expect("append");
        let err = w.flush().expect_err("no sender").to_string();
        assert!(err.contains("1 rows not written"), "{err}");
        assert_eq!((w.pending(), w.buffer.len()), (0, 0));
    }

    #[test]
    fn test_to_places_at_the_edges() {
        for (value, places, want) in [
            (0.123_456_5, 6, 0.123_457),
            (-13.031_721, 5, -13.031_72),
            (0.000_000_000_4, 9, 0.0),
            (2.5, 0, 3.0),
            (1e300, 9, 1e300),
        ] {
            assert_eq!(to_places(value, places), want, "{value} to {places}");
        }
        assert!(to_places(f64::NAN, 6).is_nan());
        assert_eq!(to_places(f64::MAX, 9), f64::MAX);
    }

    #[test]
    fn test_option_greeks_ilp_conf_is_one_bounded_request() {
        assert_eq!(
            option_greeks_ilp_conf("tv-questdb", 9000),
            "http::addr=tv-questdb:9000;protocol_version=1;retry_timeout=0;request_timeout=10000;"
        );
    }

    #[tokio::test]
    async fn test_ensure_then_write_sends_every_row_in_bounded_requests() {
        let db = TestQuestDb::answering("200 OK");
        ensure_option_greeks_table(&db.config).await.expect("ready");
        let statements = db.bodies().len();
        assert_eq!(statements, option_greeks_ddl_statements().len());
        let config = db.config.clone();
        let rows = OPTION_GREEKS_ROWS_PER_FLUSH + 1;
        let wrote = tokio::task::spawn_blocking(move || {
            write_option_greeks_rows(&config, std::iter::repeat_n(row(), rows))
        })
        .await
        .expect("joined");
        assert_eq!(wrote.expect("written"), rows);
        let sent: Vec<usize> = db.bodies()[statements..]
            .iter()
            .map(|b| b.lines().count())
            .collect();
        assert_eq!(sent, [OPTION_GREEKS_ROWS_PER_FLUSH, 1]);
    }

    #[tokio::test]
    async fn test_a_refused_statement_or_write_is_an_error() {
        let db = TestQuestDb::answering("400 Bad Request");
        let err = ensure_option_greeks_table(&db.config)
            .await
            .expect_err("refused");
        assert!(format!("{err:#}").contains("400"), "{err:#}");
        assert_eq!(db.bodies().len(), 1, "it stops at the first refusal");
        let config = db.config.clone();
        let wrote = tokio::task::spawn_blocking(move || write_option_greeks_rows(&config, [row()]))
            .await
            .expect("joined");
        let err = format!("{:#}", wrote.expect_err("refused"));
        assert!(err.contains("1 rows not written"), "{err}");
    }

    #[tokio::test]
    async fn test_ensure_option_greeks_table_and_write_option_greeks_rows_report_a_dead_database() {
        let dead = QuestDbConfig {
            host: "tv-test-unreachable.invalid".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let err = ensure_option_greeks_table(&dead).await.expect_err("dead");
        assert!(format!("{err:#}").contains("CREATE TABLE"), "{err:#}");
        let wrote = tokio::task::spawn_blocking(move || write_option_greeks_rows(&dead, [row()]))
            .await
            .expect("joined");
        assert!(wrote.is_err());
    }

    #[tokio::test]
    async fn test_wave42_wave40_ilp_writers_guard_nonfinite_and_sanitize_symbols() {
        use std::borrow::Cow;
        use std::sync::Arc;

        use crate::contract_quality_persistence::{
            ContractHoleRow, ContractQualityRow, ContractQualityWriter,
        };
        use crate::expiry_scope_audit_persistence::{
            EXPIRY_SCOPE_SAMPLE_MAX_BYTES, ExpiryScopeAuditWriter, ExpiryScopeClock, ExpiryScopeRow,
        };
        use crate::index_membership_changes_persistence::{
            IndexMembershipChangeRow, MembershipChange, append_index_membership_changes,
        };
        use crate::instrument_coverage_persistence::{
            COVERAGE_TEXT_MAX_BYTES, InstrumentCoverageRow, InstrumentCoverageWriter,
        };
        use crate::option_pcr_persistence::OptionPcrWriter;
        use crate::order_leg_pnl_persistence::{
            LegChargeColumns, OrderLegPnlRecord, OrderLegPnlWriter,
        };
        use crate::premarket_checks_persistence::{PremarketCheckRow, append_premarket_checks};
        use crate::strategy_diary_persistence::{StrategyBarRow, StrategyDiaryWriter};
        use tickvault_common::contract_clock::DerivativeKind;
        use tickvault_common::option_chain::pcr::Pcr;
        use tickvault_common::option_chain::{ChainGroup, ChainSnapshot};

        let db = TestQuestDb::answering("200 OK");

        // 1. option_greeks_persistence: non-finite yearly_rate & all 6 Greeks omitted,
        //    control-only contract falls back to "n/a", dirty contract sanitized.
        let mut g_bad = row();
        g_bad.yearly_rate = f64::NAN;
        g_bad.contract = "\n\r\t";
        g_bad.greeks = Ok(Greeks {
            implied_volatility: f64::INFINITY,
            delta: f64::NEG_INFINITY,
            gamma: f64::NAN,
            vega_per_vol_point: f64::NAN,
            theta_per_day: f64::INFINITY,
            rho_per_rate_point: f64::NEG_INFINITY,
            price_paise: 15_000,
            price_from: PriceFrom::Trade,
        });
        let mut g_dirty = row();
        g_dirty.security_id = 41_235;
        g_dirty.contract = "NIFTY,24550=CE\n";
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || write_option_greeks_rows(&cfg, [g_bad, g_dirty]))
            .await
            .expect("join greeks")
            .expect("greeks written");
        let greeks_wire = &db.bodies()[before];
        let lines: Vec<&str> = greeks_wire.lines().collect();
        assert_eq!(lines.len(), 2, "{greeks_wire}");
        assert!(lines[0].contains("contract=n/a"), "{}", lines[0]);
        for col in [
            "yearly_rate=",
            "implied_volatility=",
            "delta=",
            "gamma=",
            "vega_per_vol_point=",
            "theta_per_day=",
            "rho_per_rate_point=",
        ] {
            assert!(
                !lines[0].contains(col),
                "non-finite {col} must be omitted: {}",
                lines[0]
            );
        }
        assert!(
            !lines[1].contains('\r') && lines[1].contains("contract=NIFTY"),
            "{}",
            lines[1]
        );

        // 2. option_pcr_persistence: underlying sanitization + "n/a" fallback,
        //    atomic MAX_PENDING_ROWS check, and whole-picture mid-loop rewind.
        let mk_group = |u: &str| ChainGroup {
            underlying: Arc::from(u),
            underlying_key: Some((13, 0)),
            option_segment: 2,
            kind: DerivativeKind::Stock,
            expiry_ymd: 20_261_229,
            ends_ist_secs: Err(Unknown::NoClosingTime),
            spot_paise: Some(2_450_000),
            spot_trade_ist_secs: None,
            at_the_money_paise: Err(Unknown::NoSpot),
            strikes_listed: 1,
            contracts_listed: 2,
            contracts_watched: 2,
            pcr: Pcr {
                call_open_interest: 1_000,
                put_open_interest: 1_250,
                call_volume: 100,
                put_volume: 50,
                call_open_interest_change: 40,
                put_open_interest_change: -10,
                calls_listed: 2,
                puts_listed: 2,
                calls: 1,
                calls_heard: 1,
                puts: 1,
                puts_heard: 1,
                calls_blank: 0,
                puts_blank: 0,
                calls_volume_known: 1,
                puts_volume_known: 1,
                calls_change_known: 1,
                puts_change_known: 1,
                calls_quiet: 0,
                puts_quiet: 1,
                newest_ist_ns: Some(1_061 * NANOS_PER_SEC),
            },
            history: Arc::from([]),
            rows: 0..0,
        };
        let pcr_pic = ChainSnapshot {
            minute_ist_secs: 1_000,
            built_ist_ns: 1_062 * NANOS_PER_SEC,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![mk_group("\n\t"), mk_group("M&M,FO=1\n")],
            rows: Vec::new(),
        };
        let cfg = db.config.clone();
        let before = db.bodies().len();
        let pcr_pic_c = pcr_pic.clone();
        tokio::task::spawn_blocking(move || {
            let mut w = OptionPcrWriter::new(&cfg).expect("pcr writer");
            w.append_picture(&pcr_pic_c).expect("append pcr");
            assert_eq!(w.pending(), 2);
            // Negative timestamp fails and rewinds the ENTIRE picture atomically.
            let mut bad_pic = pcr_pic_c.clone();
            bad_pic.minute_ist_secs = -1;
            assert!(w.append_picture(&bad_pic).is_err());
            assert_eq!(
                w.pending(),
                2,
                "failed picture must leave pending untouched"
            );
            w.flush().expect("flush pcr");
            // Atomic MAX_PENDING_ROWS bound: fill to MAX-1, then reject a 2-group picture whole.
            let single = ChainSnapshot {
                groups: vec![mk_group("NIFTY")],
                ..pcr_pic_c.clone()
            };
            let max = crate::ilp_overflow::MAX_PENDING_ROWS;
            let mut bounded = OptionPcrWriter::for_test();
            for _ in 0..(max - 1) {
                bounded.append_picture(&single).expect("fits");
            }
            assert_eq!(bounded.pending(), max - 1);
            assert!(
                bounded.append_picture(&pcr_pic_c).is_err(),
                "2-group picture past MAX_PENDING_ROWS must be rejected atomically"
            );
            assert_eq!(bounded.pending(), max - 1);
        })
        .await
        .expect("join pcr");
        let pcr_wire = &db.bodies()[before];
        let pcr_lines: Vec<&str> = pcr_wire.lines().collect();
        assert_eq!(pcr_lines.len(), 2, "{pcr_wire}");
        assert!(pcr_lines[0].contains("underlying=n/a"), "{}", pcr_lines[0]);
        assert!(!pcr_lines[1].contains('\r'), "{}", pcr_lines[1]);

        // 3. order_leg_pnl_persistence: sanitize underlying + zero-alloc Cow::Borrowed check.
        assert!(matches!(
            tickvault_common::sanitize::sanitize_ilp_symbol("NIFTY"),
            Cow::Borrowed("NIFTY")
        ));
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || {
            let mut w = OrderLegPnlWriter::new(&cfg);
            let rec = OrderLegPnlRecord {
                ts_ist_nanos: 1_770_000_900_000_000_000,
                feed: "dhan",
                security_id: 12_345,
                segment: "NSE_FNO",
                event_seq: 7,
                event_kind: "mark",
                underlying: "\n\r\t".to_owned(),
                expiry: "2026-07-30\n".to_owned(),
                strike_paise: 2_450_000,
                option_type: "CE",
                net_lots: -2,
                lot_size: 75,
                avg_entry_price: 123.45,
                mark_price: 120.10,
                realized_pnl: 0.0,
                unrealized_pnl: 502.5,
                charges: Some(LegChargeColumns {
                    status: "priced",
                    fill: None,
                    day_paise: Some(100),
                    exit_estimate_paise: None,
                    net_pnl: Some(f64::NAN),
                }),
            };
            w.append(&rec).expect("append leg pnl");
            w.flush().expect("flush leg pnl");
        })
        .await
        .expect("join leg pnl");
        let leg_wire = &db.bodies()[before];
        assert!(leg_wire.contains("underlying=n/a"), "{leg_wire}");
        assert!(!leg_wire.contains("net_pnl="), "{leg_wire}");
        assert_eq!(leg_wire.lines().count(), 1, "{leg_wire}");

        // 4. contract_quality_persistence: sanitize contract + clamp negative hole_secs.
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || {
            let mut w = ContractQualityWriter::new(&cfg);
            let day = 1_798_070_400_000_000_000_i64;
            w.append_quality(&ContractQualityRow {
                day_start_ist_nanos: day,
                feed: Feed::Dhan,
                security_id: 13,
                segment: "NSE_EQ",
                contract: "RELIANCE\n\"BAD".to_owned(),
                grade: "OK",
                reason_bits: 0,
                subscribed_from_secs: 33_300,
                minutes_expected: 375,
                minutes_with_ticks: 375,
                minutes_lost: 0,
                hole_count: 0,
                hole_secs: 0,
                longest_hole_secs: 0,
                live_longest_quiet_secs: 1,
                day_ticks: 100,
                day_volume: 1_000,
                settled: true,
                graded_at_ist_nanos: day + 1_000,
            })
            .expect("append quality");
            w.append_hole(&ContractHoleRow {
                start_ist_nanos: day + 50_000_000_000,
                end_ist_nanos: day + 10_000_000_000, // reversed: end < start -> clamped to 0!
                day_start_ist_nanos: day,
                feed: Feed::Dhan,
                security_id: 13,
                segment: "NSE_EQ",
                contract: "RELIANCE\r\nHOLE".to_owned(),
                source: "socket_gap",
                connection_index: 0,
                live_blind: true,
                stored_minutes: 0,
                graded_at_ist_nanos: day + 60_000_000_000,
            })
            .expect("append hole");
            w.flush().expect("flush quality+hole");
        })
        .await
        .expect("join cq");
        let cq_wire = &db.bodies()[before];
        assert_eq!(cq_wire.lines().count(), 2, "{cq_wire}");
        assert!(
            cq_wire.contains("hole_secs=0i"),
            "reversed hole must clamp to 0: {cq_wire}"
        );

        // 5. instrument_coverage_persistence: sanitize detail BEFORE UTF-8 cap.
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || {
            let mut w = InstrumentCoverageWriter::new(&cfg);
            let day = 1_798_070_400_000_000_000_i64;
            w.append_row(&InstrumentCoverageRow {
                day_ist_nanos: day,
                checked_at_ist_nanos: day + 1_000,
                feed: Feed::Dhan,
                scope: "instrument",
                kind: "spot",
                underlying: "NIFTY\nBAD".to_owned(),
                segment: "NSE_EQ",
                state: "ok",
                security_id: 13,
                detail: format!("bad\nline{}", "é".repeat(COVERAGE_TEXT_MAX_BYTES)),
                chosen: 1,
                subscribed: 1,
                not_subscribed: 0,
                dropped: 0,
                nothing_received: 0,
                late: 0,
                no_trade: 0,
                unknown: 0,
                first_subscribed_secs: 33_300,
            })
            .expect("append coverage");
            w.flush().expect("flush coverage");
        })
        .await
        .expect("join cov");
        let cov_wire = &db.bodies()[before];
        assert_eq!(cov_wire.lines().count(), 1, "{cov_wire}");
        assert!(cov_wire.len() < COVERAGE_TEXT_MAX_BYTES + 400, "{cov_wire}");

        // 6. premarket_checks_persistence: control-only DEDUP symbol -> "n/a".
        let before = db.bodies().len();
        append_premarket_checks(
            &db.config,
            &[PremarketCheckRow {
                day_start_ist_nanos: 1_798_070_400_000_000_000,
                check_name: "\n\r\t".to_owned(),
                feed: "dhan",
                state: "ok",
                answer: "ok".to_owned(),
                details: "ok".to_owned(),
                checked_at_ist_nanos: 1_798_103_107_000_000_000,
            }],
        )
        .await
        .expect("append premarket");
        let pm_wire = &db.bodies()[before];
        assert!(pm_wire.contains("check_name=n/a"), "{pm_wire}");

        // 7. index_membership_changes_persistence: "n/a" fallback + 1,000-row batch chunking.
        let before = db.bodies().len();
        let mut changes = Vec::with_capacity(1_005);
        for i in 0..1_005 {
            changes.push(IndexMembershipChangeRow {
                ts_nanos: 1_798_070_400_000_000_000 + i,
                index_name: if i == 0 {
                    "\n\t".to_owned()
                } else {
                    "NIFTY 50".to_owned()
                },
                member_key: if i == 0 {
                    "\r\n".to_owned()
                } else {
                    format!("ISIN{i}")
                },
                change: MembershipChange::Joined,
                exchange_segment: "NSE_EQ",
                feed: "dhan",
                isin: String::new(),
                symbol: String::new(),
                other_isin: String::new(),
                other_symbol: String::new(),
                security_id: None,
                compared_with: String::new(),
                file_sha256: String::new(),
                recorded_at_nanos: 1_798_070_400_000_000_000,
            });
        }
        append_index_membership_changes(&db.config, &changes)
            .await
            .expect("membership written");
        let mem_bodies = db.bodies();
        let mem_batches: Vec<usize> = mem_bodies[before..]
            .iter()
            .map(|b| b.lines().count())
            .collect();
        assert_eq!(
            mem_batches,
            vec![1_000, 5],
            "index_membership_changes must chunk into 1,000-row batches"
        );
        let first_mem = mem_bodies[before].lines().next().expect("line");
        assert!(
            first_mem.contains("index_name=n/a") && first_mem.contains("member_key=n/a"),
            "{first_mem}"
        );

        // 8. expiry_scope_audit_persistence: sanitize & cap clock_detail.
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || {
            let mut w = ExpiryScopeAuditWriter::new(&cfg);
            let day = 1_798_070_400_000_000_000_i64;
            w.append_row(&ExpiryScopeRow {
                checked_at_ist_nanos: day + 1_000,
                day_ist_nanos: day,
                feed: Feed::Dhan,
                verdict: "ok",
                reason: "none",
                rows_read: 1,
                contracts_checked: 1,
                off_expiry: 0,
                expired: 0,
                unlabelled: 0,
                unknown_underlying: 0,
                malformed_labels: 0,
                label_mismatch: 0,
                unresolved: 0,
                subscribe_refused: 0,
                sample_offender: "ok\nsample".to_owned(),
                clock: ExpiryScopeClock {
                    verdict: "ok",
                    late_contracts: 0,
                    detail: format!("line1\nline2{}", "é".repeat(EXPIRY_SCOPE_SAMPLE_MAX_BYTES)),
                },
            })
            .expect("append expiry scope");
            w.flush().expect("flush expiry scope");
        })
        .await
        .expect("join expiry");
        let exp_wire = &db.bodies()[before];
        assert_eq!(exp_wire.lines().count(), 1, "{exp_wire}");
        assert!(
            exp_wire.len() < EXPIRY_SCOPE_SAMPLE_MAX_BYTES + 500,
            "clock_detail must be capped: len={}",
            exp_wire.len()
        );

        // 9. strategy_diary_persistence: columns.len() != values.len() rejected cleanly + NaN omitted.
        let cfg = db.config.clone();
        let before = db.bodies().len();
        tokio::task::spawn_blocking(move || {
            let mut w = StrategyDiaryWriter::new(&cfg);
            let cols = vec!["v_a".to_owned(), "v_b".to_owned()];
            let bad_vals = vec![1.0];
            let good_vals = vec![1.5, f64::NAN];
            let bar = StrategyBarRow {
                ts_ist_nanos: 1_798_070_400_000_000_000,
                bar_open_ist_nanos: 1_798_070_340_000_000_000,
                security_id: 13,
                segment_code: 1,
                timeframe: "1m",
                recipe: "orb",
                recipe_version: 1,
                engine_commit: "abc123",
                ready: true,
                decision: "hold",
                intents: 0,
                columns: &cols,
                values: &bad_vals,
            };
            assert!(
                w.append_bar(&bar).is_err(),
                "mismatched columns/values length must return Err"
            );
            assert_eq!(w.pending(), 0, "failed bar must not advance pending");
            let good_bar = StrategyBarRow {
                values: &good_vals,
                ..bar
            };
            w.append_bar(&good_bar).expect("append valid bar");
            w.flush().expect("flush bar");
        })
        .await
        .expect("join diary");
        let diary_wire = &db.bodies()[before];
        assert!(diary_wire.contains("v_a=1.5"), "{diary_wire}");
        assert!(
            !diary_wire.contains("v_b="),
            "NaN bar value omitted: {diary_wire}"
        );
    }
}
