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
        client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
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
                .symbol("contract", r.contract)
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
                .context("quoted_at")?
                .column_f64("yearly_rate", r.yearly_rate)
                .context("yearly_rate")?;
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
                    .context("price_paise")?
                    .column_f64("implied_volatility", to_places(g.implied_volatility, 6))
                    .context("implied_volatility")?
                    .column_f64("delta", to_places(g.delta, 6))
                    .context("delta")?
                    .column_f64("gamma", to_places(g.gamma, 9))
                    .context("gamma")?
                    .column_f64("vega_per_vol_point", to_places(g.vega_per_vol_point, 5))
                    .context("vega_per_vol_point")?
                    .column_f64("theta_per_day", to_places(g.theta_per_day, 5))
                    .context("theta_per_day")?
                    .column_f64("rho_per_rate_point", to_places(g.rho_per_rate_point, 5))
                    .context("rho_per_rate_point")?;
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
}
