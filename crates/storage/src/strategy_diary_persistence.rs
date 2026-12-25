//! The strategies' trade diary (2026-12-24): two tables.
//!
//! `strategy_trades` holds one row when a trade opens and one when it is over,
//! plus one row per strategy per day, so "did it make money today?" is one
//! query and a day with no trades never looks the same as a day nobody ran:
//!
//! ```sql
//! SELECT * FROM strategy_trades WHERE ts IN today() AND state = 'closed' ORDER BY ts;
//! SELECT * FROM strategy_trades WHERE state IN ('day_end','not_running') ORDER BY ts DESC;
//! ```
//!
//! `strategy_bar_values` holds what a strategy saw on each finished candle
//! (its own value columns, `v_<name>`) and whether it asked for a trade.
//!
//! PAPER ONLY today. Nothing here places, changes or cancels an order.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS strategy_trades (
//!     ts                  TIMESTAMP,  -- open: entry fill; closed / lost: the end; day rows: IST midnight
//!     state               SYMBOL,     -- open / closed / lost / unmatched_exit / day_end / not_running
//!     feed                SYMBOL,
//!     mode                SYMBOL,     -- paper
//!     recipe              SYMBOL,
//!     recipe_version      INT,
//!     trade_id            LONG,       -- the entry's signal_id in live_order_events (0 on day rows)
//!     security_id         LONG,       -- 0 on day rows
//!     segment             SYMBOL,
//!     symbol              SYMBOL,
//!     side                SYMBOL,     -- the entry's side
//!     entry_order_id      STRING,
//!     exit_order_ids      STRING,     -- comma separated, in fill order
//!     entry_intent_id     LONG,       -- the strategy's own number for the entry
//!     opened_at           TIMESTAMP,
//!     closed_at           TIMESTAMP,
//!     qty_in              LONG,
//!     qty_out             LONG,
//!     entry_value_paise   LONG,       -- exact: shares x price
//!     exit_value_paise    LONG,
//!     avg_entry_paise     LONG,       -- value / shares, nearest paisa
//!     avg_exit_paise      LONG,
//!     gross_paise         LONG,
//!     charges_paise       LONG,       -- NULL when any fill's charges are not known
//!     net_paise           LONG,       -- NULL with charges_paise
//!     best_paise          LONG,       -- best and worst 1 s close or fill while open
//!     worst_paise         LONG,
//!     run_up_paise        LONG,
//!     run_down_paise      LONG,
//!     last_mark_paise     LONG,
//!     entry_ltp_paise     LONG,       -- the price the entry was decided on
//!     exit_ltp_paise      LONG,
//!     decisions           LONG,       -- day rows only, from here down
//!     orders_filled       LONG,
//!     trades              LONG,
//!     winners_gross       LONG,       -- gross above 0, before charges
//!     losers_gross        LONG,
//!     still_open          LONG,
//!     reason              STRING,
//!     note                STRING
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, recipe, recipe_version, trade_id, security_id, segment, state, feed);
//!
//! CREATE TABLE IF NOT EXISTS strategy_bar_values (
//!     ts                  TIMESTAMP,  -- the candle's end
//!     security_id         LONG,
//!     segment             SYMBOL,
//!     feed                SYMBOL,
//!     timeframe           SYMBOL,
//!     recipe              SYMBOL,
//!     recipe_version      INT,
//!     engine_commit       SYMBOL,     -- the brutex commit the recipe was approved at
//!     bar_open            TIMESTAMP,
//!     ready               SYMBOL,     -- yes / no: did the strategy have values for this candle
//!     decision            SYMBOL,     -- none / entry / exit / both
//!     intents             INT
//!     -- plus one DOUBLE column v_<name> per value column of the strategy
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, security_id, segment, timeframe, recipe, recipe_version, feed);
//! ```
//!
//! Every timestamp is IST wall clock written as Z, like every other table.
//! Money is integer paise. An unknown amount is left out of the row, so it
//! reads as NULL, never as 0.
//!
//! Cold: a few rows per trade, and one row per finished strategy candle, all
//! written by the diary's own tasks. The caller keeps its rows until
//! [`StrategyDiaryWriter::flush`] succeeds.

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::{sanitize_ilp_string, sanitize_ilp_symbol};
use tickvault_common::types::ExchangeSegment;

/// One row per opened and finished trade, and per strategy day.
pub const STRATEGY_TRADES_TABLE: &str = "strategy_trades";
/// One row per finished candle a strategy was shown.
pub const STRATEGY_BAR_VALUES_TABLE: &str = "strategy_bar_values";

/// DEDUP key of [`STRATEGY_TRADES_TABLE`].
pub const DEDUP_KEY_STRATEGY_TRADES: &str =
    "ts, recipe, recipe_version, trade_id, security_id, segment, state, feed";
/// DEDUP key of [`STRATEGY_BAR_VALUES_TABLE`].
pub const DEDUP_KEY_STRATEGY_BAR_VALUES: &str =
    "ts, security_id, segment, timeframe, recipe, recipe_version, feed";

/// The feed stamped on every row today.
pub const STRATEGY_DIARY_FEED: &str = "dhan";
/// A SYMBOL that does not apply to the row (an empty tag is invalid ILP).
pub const STRATEGY_DIARY_NA: &str = "n/a";
/// Longest `exit_order_ids`, `reason` and `note` text kept.
pub const STRATEGY_DIARY_TEXT_MAX_CHARS: usize = 400;
/// Longest value-column name, `v_` included.
const VALUE_COLUMN_MAX_CHARS: usize = 64;

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;

/// Columns of [`STRATEGY_TRADES_TABLE`] after `ts`, in DDL order.
pub const STRATEGY_TRADES_COLUMNS: &[(&str, &str)] = &[
    ("state", "SYMBOL"),
    ("feed", "SYMBOL"),
    ("mode", "SYMBOL"),
    ("recipe", "SYMBOL"),
    ("recipe_version", "INT"),
    ("trade_id", "LONG"),
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("symbol", "SYMBOL"),
    ("side", "SYMBOL"),
    ("entry_order_id", "STRING"),
    ("exit_order_ids", "STRING"),
    ("entry_intent_id", "LONG"),
    ("opened_at", "TIMESTAMP"),
    ("closed_at", "TIMESTAMP"),
    ("qty_in", "LONG"),
    ("qty_out", "LONG"),
    ("entry_value_paise", "LONG"),
    ("exit_value_paise", "LONG"),
    ("avg_entry_paise", "LONG"),
    ("avg_exit_paise", "LONG"),
    ("gross_paise", "LONG"),
    ("charges_paise", "LONG"),
    ("net_paise", "LONG"),
    ("best_paise", "LONG"),
    ("worst_paise", "LONG"),
    ("run_up_paise", "LONG"),
    ("run_down_paise", "LONG"),
    ("last_mark_paise", "LONG"),
    ("entry_ltp_paise", "LONG"),
    ("exit_ltp_paise", "LONG"),
    ("decisions", "LONG"),
    ("orders_filled", "LONG"),
    ("trades", "LONG"),
    ("winners_gross", "LONG"),
    ("losers_gross", "LONG"),
    ("still_open", "LONG"),
    ("reason", "STRING"),
    ("note", "STRING"),
];

/// Fixed columns of [`STRATEGY_BAR_VALUES_TABLE`] after `ts`, in DDL order.
/// The strategy's own `v_<name>` columns follow ([`value_column_names`]).
pub const STRATEGY_BAR_VALUES_COLUMNS: &[(&str, &str)] = &[
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("feed", "SYMBOL"),
    ("timeframe", "SYMBOL"),
    ("recipe", "SYMBOL"),
    ("recipe_version", "INT"),
    ("engine_commit", "SYMBOL"),
    ("bar_open", "TIMESTAMP"),
    ("ready", "SYMBOL"),
    ("decision", "SYMBOL"),
    ("intents", "INT"),
];

/// What a `strategy_trades` row says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TradeState {
    /// The entry filled.
    Open,
    /// Every share bought is sold (or the reverse).
    Closed,
    /// Shares were still open when the paper book was emptied for the day, or
    /// when the process that held them never came back. Not a result.
    Lost,
    /// An exit filled and no open trade was on record for it.
    UnmatchedExit,
    /// One strategy's day.
    DayEnd,
    /// No strategy ran that day; with a recipe name: it was loaded and never
    /// ran.
    NotRunning,
}

impl TradeState {
    /// Stable SYMBOL text (part of the DEDUP key).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Lost => "lost",
            Self::UnmatchedExit => "unmatched_exit",
            Self::DayEnd => "day_end",
            Self::NotRunning => "not_running",
        }
    }
}

/// One `strategy_trades` row. `None` is written as NULL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyTradeRow {
    pub ts_ist_nanos: i64,
    pub state: TradeState,
    pub recipe: String,
    pub recipe_version: i32,
    pub trade_id: i64,
    pub security_id: i64,
    /// Dhan's segment code; `None` on a day row.
    pub segment_code: Option<u8>,
    pub symbol: String,
    /// `BUY` / `SELL`; `None` on a day row.
    pub buy: Option<bool>,
    pub entry_order_id: String,
    pub exit_order_ids: String,
    pub entry_intent_id: Option<i64>,
    pub opened_at_ist_nanos: Option<i64>,
    pub closed_at_ist_nanos: Option<i64>,
    pub qty_in: Option<i64>,
    pub qty_out: Option<i64>,
    pub entry_value_paise: Option<i64>,
    pub exit_value_paise: Option<i64>,
    pub avg_entry_paise: Option<i64>,
    pub avg_exit_paise: Option<i64>,
    pub gross_paise: Option<i64>,
    pub charges_paise: Option<i64>,
    pub net_paise: Option<i64>,
    pub best_paise: Option<i64>,
    pub worst_paise: Option<i64>,
    pub run_up_paise: Option<i64>,
    pub run_down_paise: Option<i64>,
    pub last_mark_paise: Option<i64>,
    pub entry_ltp_paise: Option<i64>,
    pub exit_ltp_paise: Option<i64>,
    pub decisions: Option<i64>,
    pub orders_filled: Option<i64>,
    pub trades: Option<i64>,
    pub winners_gross: Option<i64>,
    pub losers_gross: Option<i64>,
    pub still_open: Option<i64>,
    pub reason: String,
    pub note: String,
}

impl StrategyTradeRow {
    /// A row with only its identity set. Pure.
    #[must_use]
    pub fn blank(state: TradeState, ts_ist_nanos: i64, recipe: &str, recipe_version: i32) -> Self {
        Self {
            ts_ist_nanos,
            state,
            recipe: recipe.to_owned(),
            recipe_version,
            trade_id: 0,
            security_id: 0,
            segment_code: None,
            symbol: String::new(),
            buy: None,
            entry_order_id: String::new(),
            exit_order_ids: String::new(),
            entry_intent_id: None,
            opened_at_ist_nanos: None,
            closed_at_ist_nanos: None,
            qty_in: None,
            qty_out: None,
            entry_value_paise: None,
            exit_value_paise: None,
            avg_entry_paise: None,
            avg_exit_paise: None,
            gross_paise: None,
            charges_paise: None,
            net_paise: None,
            best_paise: None,
            worst_paise: None,
            run_up_paise: None,
            run_down_paise: None,
            last_mark_paise: None,
            entry_ltp_paise: None,
            exit_ltp_paise: None,
            decisions: None,
            orders_filled: None,
            trades: None,
            winners_gross: None,
            losers_gross: None,
            still_open: None,
            reason: String::new(),
            note: String::new(),
        }
    }
}

/// One `strategy_bar_values` row, borrowed from the diary's queue.
#[derive(Clone, Copy, Debug)]
pub struct StrategyBarRow<'a> {
    pub ts_ist_nanos: i64,
    pub bar_open_ist_nanos: i64,
    pub security_id: i64,
    pub segment_code: u8,
    pub timeframe: &'a str,
    pub recipe: &'a str,
    pub recipe_version: i32,
    pub engine_commit: &'a str,
    pub ready: bool,
    pub decision: &'static str,
    pub intents: i32,
    /// `(column, value)`; a NaN or infinite value is left NULL.
    pub columns: &'a [String],
    pub values: &'a [f64],
}

/// The table columns of a strategy's value names: `v_` plus the name in lower
/// case, every other character than a letter, digit or `_` turned to `_`.
///
/// # Errors
/// An empty name, a name too long, or two names that become the same column:
/// saving them would mix two values, so nothing is saved.
pub fn value_column_names(names: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let clean: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let column = format!("v_{clean}");
        if clean.is_empty() || column.len() > VALUE_COLUMN_MAX_CHARS {
            return Err(format!("value column name {name:?} is empty or too long"));
        }
        if out.contains(&column) {
            return Err(format!("two value columns would both be {column}"));
        }
        out.push(column);
    }
    Ok(out)
}

/// `CREATE`, one `ADD COLUMN IF NOT EXISTS` per column, then `DEDUP ENABLE`.
/// Never a drop. Pure.
fn table_statements(
    table: &str,
    columns: &[(&str, &str)],
    value_columns: &[String],
    dedup: &str,
) -> Vec<String> {
    let list = std::iter::once(&("ts", "TIMESTAMP"))
        .chain(columns)
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = vec![format!(
        "CREATE TABLE IF NOT EXISTS {table} ({list}) \
         timestamp(ts) PARTITION BY DAY DEDUP UPSERT KEYS({dedup});"
    )];
    for (col, ty) in columns {
        out.push(format!(
            "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    for col in value_columns {
        out.push(format!(
            "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {col} DOUBLE;"
        ));
    }
    out.push(format!(
        "ALTER TABLE {table} DEDUP ENABLE UPSERT KEYS({dedup});"
    ));
    out
}

/// Every statement that ensures [`STRATEGY_TRADES_TABLE`]. Pure.
#[must_use]
pub fn strategy_trades_ddl_statements() -> Vec<String> {
    table_statements(
        STRATEGY_TRADES_TABLE,
        STRATEGY_TRADES_COLUMNS,
        &[],
        DEDUP_KEY_STRATEGY_TRADES,
    )
}

/// Every statement that ensures [`STRATEGY_BAR_VALUES_TABLE`] with
/// `value_columns` (from [`value_column_names`]). Pure.
#[must_use]
pub fn strategy_bar_values_ddl_statements(value_columns: &[String]) -> Vec<String> {
    table_statements(
        STRATEGY_BAR_VALUES_TABLE,
        STRATEGY_BAR_VALUES_COLUMNS,
        value_columns,
        DEDUP_KEY_STRATEGY_BAR_VALUES,
    )
}

/// Ensures [`STRATEGY_TRADES_TABLE`]; `true` only when every statement was
/// accepted. Never blocks the caller past its own timeouts.
pub async fn ensure_strategy_trades_table(questdb: &QuestDbConfig) -> bool {
    run_statements(
        questdb,
        STRATEGY_TRADES_TABLE,
        &strategy_trades_ddl_statements(),
    )
    .await
}

/// Ensures [`STRATEGY_BAR_VALUES_TABLE`] and its value columns; `true` only
/// when every statement was accepted.
pub async fn ensure_strategy_bar_values_table(
    questdb: &QuestDbConfig,
    value_columns: &[String],
) -> bool {
    run_statements(
        questdb,
        STRATEGY_BAR_VALUES_TABLE,
        &strategy_bar_values_ddl_statements(value_columns),
    )
    .await
}

async fn run_statements(questdb: &QuestDbConfig, table: &'static str, ddl: &[String]) -> bool {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            warn!(?err, table, "trade diary: HTTP client build failed");
            return false;
        }
    };
    for statement in ddl {
        let sent = client
            .get(&url)
            .query(&[("query", statement.as_str())])
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                warn!(status = %r.status(), table, "trade diary: table setup was refused");
                return false;
            }
            Err(err) => {
                // The first failure ends the attempt: the caller tries again,
                // and a database that is down would fail every statement.
                warn!(?err, table, "trade diary: table setup could not be sent");
                return false;
            }
        }
    }
    true
}

/// Free text cleaned for an ILP STRING column and bounded.
fn text(value: &str) -> String {
    sanitize_ilp_string(value)
        .chars()
        .take(STRATEGY_DIARY_TEXT_MAX_CHARS)
        .collect()
}

/// SYMBOL text, never empty (borrows without allocating when clean).
fn symbol(value: &str) -> std::borrow::Cow<'_, str> {
    let clean = sanitize_ilp_symbol(value);
    if clean.is_empty() {
        std::borrow::Cow::Borrowed(STRATEGY_DIARY_NA)
    } else {
        clean
    }
}

/// Lazy ILP-over-HTTP writer for both diary tables. It keeps no row across a
/// failed flush: the caller still holds them and appends them again.
pub struct StrategyDiaryWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
}

impl StrategyDiaryWriter {
    /// Production constructor. Each flush is bounded by `request_timeout`.
    // TEST-EXEMPT: production ILP-connect constructor; append and flush are covered through for_test() and the mock-server test.
    #[must_use]
    pub fn new(questdb: &QuestDbConfig) -> Self {
        let conf = format!(
            "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout=5000;",
            questdb.host, questdb.http_port
        );
        match Sender::from_conf(conf) {
            Ok(sender) => {
                let buffer = sender.new_buffer();
                Self {
                    sender: Some(sender),
                    buffer,
                    pending: 0,
                }
            }
            Err(err) => {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    stage = "trade_diary_writer_setup",
                    ?err,
                    "AUDIT-06: the trade diary's database writer could not be built; \
                     rows stay in the diary's own file"
                );
                Self::for_test()
            }
        }
    }

    /// A writer with no database behind it.
    // TEST-EXEMPT: test helper and the fallback of `new`; exercised by every append test below.
    #[must_use]
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
        }
    }

    /// Rows appended and not yet sent.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// Forgets every row not sent and returns how many. Nothing is lost: the
    /// caller owns the rows until [`Self::flush`] succeeds.
    pub fn discard_pending(&mut self) -> usize {
        self.buffer.clear();
        std::mem::take(&mut self.pending)
    }

    /// Runs `write` as one whole row: a row that fails half way is taken back
    /// out, so the buffer only ever holds whole rows.
    fn whole_row(&mut self, write: impl FnOnce(&mut Buffer) -> Result<()>) -> Result<()> {
        self.buffer.set_marker().context("set_marker")?;
        if let Err(err) = write(&mut self.buffer) {
            crate::audit_spill::rewind_ilp_buffer_after_error(
                &mut self.buffer,
                &mut self.pending,
                None,
            );
            return Err(err);
        }
        self.buffer.clear_marker();
        self.pending = self.pending.saturating_add(1);
        Ok(())
    }

    /// Appends one trade or day row.
    ///
    /// # Errors
    /// The ILP buffer refused the row (it is taken back out).
    pub fn append_trade(&mut self, r: &StrategyTradeRow) -> Result<()> {
        self.whole_row(|b| {
            b.table(STRATEGY_TRADES_TABLE)
                .context("table")?
                .symbol("state", r.state.as_str())
                .context("state")?
                .symbol("feed", STRATEGY_DIARY_FEED)
                .context("feed")?
                .symbol("mode", "paper")
                .context("mode")?
                .symbol("recipe", symbol(&r.recipe).as_ref())
                .context("recipe")?
                .symbol("segment", segment_text(r.segment_code))
                .context("segment")?
                .symbol("symbol", symbol(&r.symbol).as_ref())
                .context("symbol")?;
            if let Some(buy) = r.buy {
                b.symbol("side", if buy { "BUY" } else { "SELL" })
                    .context("side")?;
            }
            b.column_i64("recipe_version", i64::from(r.recipe_version))
                .context("recipe_version")?
                .column_i64("trade_id", r.trade_id)
                .context("trade_id")?
                .column_i64("security_id", r.security_id)
                .context("security_id")?;
            for (name, value) in [
                ("entry_intent_id", r.entry_intent_id),
                ("qty_in", r.qty_in),
                ("qty_out", r.qty_out),
                ("entry_value_paise", r.entry_value_paise),
                ("exit_value_paise", r.exit_value_paise),
                ("avg_entry_paise", r.avg_entry_paise),
                ("avg_exit_paise", r.avg_exit_paise),
                ("gross_paise", r.gross_paise),
                ("charges_paise", r.charges_paise),
                ("net_paise", r.net_paise),
                ("best_paise", r.best_paise),
                ("worst_paise", r.worst_paise),
                ("run_up_paise", r.run_up_paise),
                ("run_down_paise", r.run_down_paise),
                ("last_mark_paise", r.last_mark_paise),
                ("entry_ltp_paise", r.entry_ltp_paise),
                ("exit_ltp_paise", r.exit_ltp_paise),
                ("decisions", r.decisions),
                ("orders_filled", r.orders_filled),
                ("trades", r.trades),
                ("winners_gross", r.winners_gross),
                ("losers_gross", r.losers_gross),
                ("still_open", r.still_open),
            ] {
                if let Some(v) = value {
                    b.column_i64(name, v).context(name)?;
                }
            }
            for (name, value) in [
                ("opened_at", r.opened_at_ist_nanos),
                ("closed_at", r.closed_at_ist_nanos),
            ] {
                if let Some(v) = value {
                    b.column_ts(name, TimestampNanos::new(v)).context(name)?;
                }
            }
            for (name, value) in [
                ("entry_order_id", &r.entry_order_id),
                ("exit_order_ids", &r.exit_order_ids),
                ("reason", &r.reason),
                ("note", &r.note),
            ] {
                let value = text(value);
                if !value.is_empty() {
                    b.column_str(name, value).context(name)?;
                }
            }
            b.at(TimestampNanos::new(r.ts_ist_nanos))
                .context("designated timestamp")
        })
    }

    /// Appends one candle row.
    ///
    /// # Errors
    /// `columns` and `values` differ in length, or the ILP buffer refused the
    /// row (it is taken back out).
    pub fn append_bar(&mut self, r: &StrategyBarRow<'_>) -> Result<()> {
        anyhow::ensure!(
            r.columns.len() == r.values.len(),
            "strategy_bar_values: columns length ({}) != values length ({})",
            r.columns.len(),
            r.values.len()
        );
        self.whole_row(|b| {
            b.table(STRATEGY_BAR_VALUES_TABLE)
                .context("table")?
                .symbol("segment", segment_text(Some(r.segment_code)))
                .context("segment")?
                .symbol("feed", STRATEGY_DIARY_FEED)
                .context("feed")?
                .symbol("timeframe", symbol(r.timeframe).as_ref())
                .context("timeframe")?
                .symbol("recipe", symbol(r.recipe).as_ref())
                .context("recipe")?
                .symbol("engine_commit", symbol(r.engine_commit).as_ref())
                .context("engine_commit")?
                .symbol("ready", if r.ready { "yes" } else { "no" })
                .context("ready")?
                .symbol("decision", r.decision)
                .context("decision")?
                .column_i64("security_id", r.security_id)
                .context("security_id")?
                .column_i64("recipe_version", i64::from(r.recipe_version))
                .context("recipe_version")?
                .column_i64("intents", i64::from(r.intents))
                .context("intents")?
                .column_ts("bar_open", TimestampNanos::new(r.bar_open_ist_nanos))
                .context("bar_open")?;
            if r.ready {
                for (name, value) in r.columns.iter().zip(r.values) {
                    if value.is_finite() {
                        b.column_f64(name.as_str(), *value)
                            .with_context(|| name.clone())?;
                    }
                }
            }
            b.at(TimestampNanos::new(r.ts_ist_nanos))
                .context("designated timestamp")
        })
    }

    /// Sends every appended row. On a failure the rows are forgotten here and
    /// the caller, which still holds them, appends them again later.
    ///
    /// # Errors
    /// No database, or it did not accept the batch.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let sent = match self.sender.as_mut() {
            None => Err(anyhow::anyhow!("trade diary: no database connection")),
            Some(sender) => sender
                .flush(&mut self.buffer)
                .map_err(|err| anyhow::Error::new(err).context("trade diary flush")),
        };
        self.discard_pending();
        sent
    }
}

/// The segment's stored name, `n/a` for none, `UNKNOWN` for a code outside
/// Dhan's list (never guessed).
fn segment_text(code: Option<u8>) -> &'static str {
    match code {
        None => STRATEGY_DIARY_NA,
        Some(c) => ExchangeSegment::from_byte(c).map_or("UNKNOWN", |s| s.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(w: &StrategyDiaryWriter) -> String {
        String::from_utf8(w.buffer.as_bytes().to_vec()).unwrap_or_default()
    }

    fn full_row() -> StrategyTradeRow {
        let mut r =
            StrategyTradeRow::blank(TradeState::Closed, 1_798_000_000_000_000_000, "orb, v1", 3);
        r.trade_id = 77;
        r.security_id = 49_081;
        r.segment_code = Some(2);
        r.symbol = "NIFTY-Jan2027-26000-CE".to_owned();
        r.buy = Some(true);
        r.entry_order_id = "PAPER-1".to_owned();
        r.exit_order_ids = "PAPER-2,PAPER-3".to_owned();
        r.entry_intent_id = Some(5);
        r.opened_at_ist_nanos = Some(1_797_999_000_000_000_000);
        r.closed_at_ist_nanos = Some(1_798_000_000_000_000_000);
        for f in [
            &mut r.qty_in,
            &mut r.qty_out,
            &mut r.entry_value_paise,
            &mut r.exit_value_paise,
            &mut r.avg_entry_paise,
            &mut r.avg_exit_paise,
            &mut r.gross_paise,
            &mut r.charges_paise,
            &mut r.net_paise,
            &mut r.best_paise,
            &mut r.worst_paise,
            &mut r.run_up_paise,
            &mut r.run_down_paise,
            &mut r.last_mark_paise,
            &mut r.entry_ltp_paise,
            &mut r.exit_ltp_paise,
            &mut r.decisions,
            &mut r.orders_filled,
            &mut r.trades,
            &mut r.winners_gross,
            &mut r.losers_gross,
            &mut r.still_open,
        ] {
            *f = Some(-12);
        }
        r.reason = "strategy \"exit\"\nline2".to_owned();
        r.note = "records_lost".to_owned();
        r
    }

    fn unreachable() -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    #[test]
    fn test_strategy_trades_ddl_statements_create_heal_and_key() {
        let s = strategy_trades_ddl_statements();
        assert_eq!(s.len(), STRATEGY_TRADES_COLUMNS.len() + 2);
        assert!(s[0].starts_with("CREATE TABLE IF NOT EXISTS strategy_trades (ts TIMESTAMP, "));
        assert!(s[0].contains(&format!("DEDUP UPSERT KEYS({DEDUP_KEY_STRATEGY_TRADES})")));
        assert!(s[0].contains("PARTITION BY DAY"));
        for (col, ty) in STRATEGY_TRADES_COLUMNS {
            assert!(s[0].contains(&format!("{col} {ty}")), "{col}");
            assert!(s.contains(&format!(
                "ALTER TABLE strategy_trades ADD COLUMN IF NOT EXISTS {col} {ty};"
            )));
        }
        assert!(s.iter().all(|q| !q.contains("DROP")));
    }

    /// Money is whole paise: a decimal column would round it.
    #[test]
    fn test_strategy_trades_ddl_statements_have_zero_decimal_columns() {
        let s = strategy_trades_ddl_statements();
        assert!(
            s.iter()
                .all(|q| !q.contains("DOUBLE") && !q.contains("FLOAT"))
        );
        let money: Vec<_> = STRATEGY_TRADES_COLUMNS
            .iter()
            .filter(|(col, _)| col.ends_with("_paise") || col.starts_with("qty_"))
            .collect();
        assert!(money.len() > 10, "{money:?}");
        assert!(money.iter().all(|(_, ty)| *ty == "LONG"), "{money:?}");
    }

    #[test]
    fn test_strategy_bar_values_ddl_statements_add_the_value_columns() {
        let cols = value_column_names(&["RSI 14".to_owned(), "ema".to_owned()]).expect("names");
        assert_eq!(cols, ["v_rsi_14", "v_ema"]);
        let s = strategy_bar_values_ddl_statements(&cols);
        assert_eq!(s.len(), STRATEGY_BAR_VALUES_COLUMNS.len() + 2 + 2);
        assert!(s.contains(
            &"ALTER TABLE strategy_bar_values ADD COLUMN IF NOT EXISTS v_rsi_14 DOUBLE;".to_owned()
        ));
        assert!(
            s.last()
                .is_some_and(|q| q.contains(DEDUP_KEY_STRATEGY_BAR_VALUES))
        );
    }

    #[test]
    fn test_value_column_names_refuses_what_would_mix_two_values() {
        for bad in [
            vec![String::new()],
            vec!["x".repeat(70)],
            vec!["a b".to_owned(), "A-B".to_owned()],
        ] {
            assert!(value_column_names(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(value_column_names(&[]), Ok(Vec::new()));
    }

    #[test]
    fn test_append_trade_writes_every_column_once() {
        let mut w = StrategyDiaryWriter::for_test();
        w.append_trade(&full_row()).expect("append");
        assert_eq!(w.pending(), 1);
        let line = text_of(&w);
        for (col, _) in STRATEGY_TRADES_COLUMNS {
            let hits = line.matches(&format!(",{col}=")).count()
                + line.matches(&format!(" {col}=")).count();
            assert_eq!(hits, 1, "{col} in {line}");
        }
        assert!(line.contains("segment=NSE_FNO"));
        assert!(line.contains("side=BUY"));
        assert!(line.contains("gross_paise=-12i"));
        assert_eq!(
            line.lines().count(),
            1,
            "a newline in the reason is removed"
        );
    }

    /// The largest loss, the largest profit and an exact zero are written to the
    /// paisa; a zero is a figure, not an unknown.
    #[test]
    fn test_append_trade_writes_zero_and_extreme_amounts_exactly() {
        for amount in [i64::MIN + 1, -1, 0, 1, i64::MAX] {
            let mut row = full_row();
            row.gross_paise = Some(amount);
            row.net_paise = Some(amount);
            row.qty_in = Some(amount);
            row.charges_paise = None;
            let mut w = StrategyDiaryWriter::for_test();
            w.append_trade(&row).expect("append");
            let line = text_of(&w);
            for col in ["gross_paise", "net_paise", "qty_in"] {
                assert!(line.contains(&format!(",{col}={amount}i,")), "{line}");
            }
            assert!(!line.contains("charges_paise"), "{line}");
        }
    }

    #[test]
    fn test_append_trade_leaves_unknown_amounts_null() {
        let mut w = StrategyDiaryWriter::for_test();
        let day = StrategyTradeRow::blank(TradeState::NotRunning, 1_798_000_000_000_000_000, "", 0);
        w.append_trade(&day).expect("append");
        let line = text_of(&w);
        assert!(line.contains("state=not_running"));
        assert!(line.contains("recipe=n/a"));
        assert!(line.contains("segment=n/a"));
        for absent in [
            "gross_paise",
            "charges_paise",
            "net_paise",
            "side=",
            "reason",
        ] {
            assert!(!line.contains(absent), "{absent} in {line}");
        }
    }

    #[test]
    fn test_append_bar_writes_values_and_skips_what_is_not_a_number() {
        let columns = vec!["v_a".to_owned(), "v_b".to_owned()];
        let row = StrategyBarRow {
            ts_ist_nanos: 1_798_000_060_000_000_000,
            bar_open_ist_nanos: 1_798_000_000_000_000_000,
            security_id: 13,
            segment_code: 0,
            timeframe: "1m",
            recipe: "orb",
            recipe_version: 2,
            engine_commit: "abc",
            ready: true,
            decision: "entry",
            intents: 1,
            columns: &columns,
            values: &[1.5, f64::NAN],
        };
        let mut w = StrategyDiaryWriter::for_test();
        w.append_bar(&row).expect("append");
        let line = text_of(&w);
        assert!(line.contains("v_a=1.5") && !line.contains("v_b"), "{line}");
        for (col, _) in STRATEGY_BAR_VALUES_COLUMNS {
            assert!(line.contains(&format!("{col}=")), "{col} in {line}");
        }
        let mut w = StrategyDiaryWriter::for_test();
        w.append_bar(&StrategyBarRow {
            ready: false,
            ..row
        })
        .expect("append");
        let line = text_of(&w);
        assert!(line.contains("ready=no") && !line.contains("v_a"), "{line}");
    }

    #[test]
    fn test_flush_without_a_database_is_an_error_and_discard_pending_empties() {
        let mut w = StrategyDiaryWriter::for_test();
        assert!(w.flush().is_ok(), "nothing to send");
        w.append_trade(&full_row()).expect("append");
        assert!(w.flush().is_err());
        assert_eq!(w.pending(), 0, "the caller appends again");
        w.append_trade(&full_row()).expect("append");
        assert_eq!(w.discard_pending(), 1);
        assert!(text_of(&w).is_empty());
    }

    #[test]
    fn test_trade_state_as_str_is_distinct_for_every_state() {
        let all = [
            TradeState::Open,
            TradeState::Closed,
            TradeState::Lost,
            TradeState::UnmatchedExit,
            TradeState::DayEnd,
            TradeState::NotRunning,
        ];
        let names: std::collections::BTreeSet<&str> = all.iter().map(|s| s.as_str()).collect();
        assert_eq!(names.len(), all.len());
    }

    #[test]
    fn test_blank_row_survives_the_diary_file() {
        for row in [
            full_row(),
            StrategyTradeRow::blank(TradeState::Open, 1, "r", 1),
        ] {
            let json = serde_json::to_string(&row).expect("write");
            let back: StrategyTradeRow = serde_json::from_str(&json).expect("read");
            assert_eq!(back, row);
        }
    }

    /// The table is ready only when the LAST statement, the one that keys it,
    /// was accepted too: rows sent to an unkeyed table would be doubled.
    #[tokio::test]
    async fn test_ensure_strategy_trades_table_edge_a_refused_last_statement_is_not_ready() {
        use std::io::{Read as _, Write as _};
        let all = strategy_trades_ddl_statements().len();
        for (accepted, ready) in [(all, true), (all - 1, false), (0, false)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let expected = all.min(accepted + 1);
            let server = std::thread::spawn(move || {
                for n in 0..expected {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let mut seen = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        let got = stream.read(&mut chunk).expect("read");
                        assert!(got > 0, "the request ended early");
                        seen.extend_from_slice(&chunk[..got]);
                    }
                    let status = if n < accepted {
                        "200 OK"
                    } else {
                        "400 Bad Request"
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                    )
                    .expect("answer");
                }
            });
            let questdb = QuestDbConfig {
                http_port: port,
                ..unreachable()
            };
            assert_eq!(
                ensure_strategy_trades_table(&questdb).await,
                ready,
                "{accepted} of {all}"
            );
            server.join().expect("every statement up to the refusal");
        }
    }

    #[tokio::test]
    async fn test_ensure_strategy_trades_table_and_ensure_strategy_bar_values_table_unreachable() {
        assert!(!ensure_strategy_trades_table(&unreachable()).await);
        assert!(!ensure_strategy_bar_values_table(&unreachable(), &[]).await);
    }
}
