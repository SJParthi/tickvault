//! Paper options still held on their last day (feature item 38, 2026-12-24).
//!
//! The daily reset wipes the paper book, so an option nobody managed to sell
//! used to vanish with its profit or loss. Now:
//!
//! 1. just before the reset, and at a start that finds yesterday's unwiped
//!    book, every option and future still open is saved (`store`);
//! 2. a small background task looks the contract up (`contract`) and, for an
//!    index option that expired that day, reads what it traded at (`traded`)
//!    and saves that too: those candles leave the database a day later;
//! 3. once the exchange's final settlement price is in `[expiry_settlement]`
//!    it books the worse of the two readings (`worth`) and writes a `settle`
//!    row to `live_order_events`.
//!
//! It only records. No order is placed, changed, stopped or cancelled, and the
//! risk book, the day's profit and the loss limit are not touched: by the time
//! a final price exists that day's book is gone. A stock option (settled in
//! shares) and a future are refused by name, never valued at zero.
//!
//! # Where this differs from brutex
//!
//! brutex settles against "the official index close". A SEBI circular of
//! October 2026 (link in `config/base.toml`; seen as a quote, not opened)
//! takes the expiry value from the last 30 minutes' average prices of the
//! index's shares, so the input here is the exchange's FINAL SETTLEMENT PRICE.
//! The rest is in `worth` and `traded`.
//!
//! # Cost
//!
//! Nothing per tick or per order. At the reset: O(positions of the day) and
//! one small file write, only when something is open. The task wakes every
//! `PASS_INTERVAL_SECS` outside 09:00-15:50 IST, lists one small folder and
//! does O(waiting positions) work.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::NaiveDate;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{
    TICK_PERSIST_END_SECS_OF_DAY_IST, TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::expiry_settlement_config::ExpirySettlementConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LiveOrderEvent, LiveOrderEventKind, LiveOrderMode, LiveOrderSide,
};
use tickvault_storage::off_worker::off_worker;
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::PositionInfo;
use tickvault_trading::safety_state::SafetyLoadOutcome;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use self::contract::{NextStep, find_contract, next_step};
use self::store::{Leftover, LeftoverDay, LeftoverState};
use self::worth::{HeldOption, LastDayPrices, worth_at_expiry};
use crate::dhan_contract_universe::ContractRow;

mod contract;
mod store;
mod traded;
mod worth;

/// Between two passes of the settling task, seconds.
const PASS_INTERVAL_SECS: u64 = 300;
/// The last session candles are sealed and stored by this much after the
/// session's end, seconds; no pass runs before it.
const AFTER_CLOSE_WAIT_SECS: u32 = 300;
/// The folder beside the trading safety file.
const STATE_FOLDER: &str = "expiry-settlement";
/// The recipe column of a settle row: the book does not keep which strategy
/// opened a position.
const ROW_RECIPE: &str = "expiry_settlement";
/// Positions named one by one in the log; the file and the rows name them all.
const LOGGED_POSITIONS: usize = 20;
const DAY_SECS: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;
/// The option's prices are read again on every pass up to this many days after
/// the last day (late rows can still widen the range); later only when none
/// were ever read. `candles_1s` stays in the database for about one day.
const REREAD_DAYS: i64 = 1;
/// The final row is stamped this much after the awaiting row.
const FINAL_ROW_LATER_NANOS: i64 = 1_000;
/// How long a pass waits for the writer to store the rows it handed over,
/// seconds: the writer flushes once a second and a dead database costs it 5 s.
const ROWS_SAVED_WAIT_SECS: u64 = 15;

fn state_dir(safety_file: &Path) -> PathBuf {
    safety_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(STATE_FOLDER)
}

/// An IST day ordinal (days since 1970-01-01) as a date.
fn date_of(day_ordinal: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp(day_ordinal.checked_mul(DAY_SECS)?, 0).map(|d| d.date_naive())
}

/// The entry value of the shares still held, paise; 0 when the average price
/// cannot give one.
fn entry_value_paise(avg_entry_price: f64, shares: i64) -> i64 {
    /// Rs 1,000 crore: far above any paper position, and exact in an `f64`.
    const TOP_PAISE: f64 = 1.0e12;
    let paise = (avg_entry_price * 100.0 * shares.unsigned_abs() as f64).round();
    if paise.is_finite() && (1.0..=TOP_PAISE).contains(&paise) {
        paise as i64
    } else {
        0
    }
}

/// A position as it is saved; `None` when nothing is held or it is not an
/// option or future (the self-test's index position, a share).
fn leftover_of(
    security_id: u64,
    segment: ExchangeSegment,
    info: &PositionInfo,
) -> Option<Leftover> {
    if info.net_lots == 0 || !matches!(segment, ExchangeSegment::NseFno | ExchangeSegment::BseFno) {
        return None;
    }
    let lot_size = i64::from(info.lot_size.max(1));
    let net_shares = i64::from(info.net_lots).saturating_mul(lot_size);
    Some(Leftover {
        security_id,
        segment,
        net_shares,
        lot_size,
        entry_value_paise: entry_value_paise(info.avg_entry_price, net_shares),
        contract: None,
        traded: None,
        state: LeftoverState::Saved,
        waiting_row_sent: false,
        final_row_sent: false,
    })
}

/// Saves what is about to be forgotten. A failure is logged with every
/// position, so the log is then the only copy.
fn save_leftovers(dir: &Path, day: NaiveDate, open: Vec<Leftover>, found: &'static str) {
    if open.is_empty() {
        return;
    }
    for p in open.iter().take(LOGGED_POSITIONS) {
        warn!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            source = "paper_position_open_at_day_end",
            security_id = p.security_id,
            segment = p.segment.as_str(),
            shares = p.net_shares,
            entry_value_paise = p.entry_value_paise,
            %day,
            found,
            "an option or future was still held when the paper day ended (paper only)"
        );
    }
    let count = open.len();
    let now = crate::live_fill::wall_ist_ns();
    let saved = off_worker(|| store::add_to_day(dir, day, now, open));
    match saved {
        Ok((added, moved_aside)) => {
            info!(%day, open = count, added, found, "leftover paper positions kept for settlement");
            if let Some(why) = moved_aside {
                error!(
                    code = ErrorCode::RiskGapPositionPnl.code_str(),
                    source = "expiry_settlement_file_unreadable",
                    %day,
                    why,
                    "the day's leftover file could not be read; it was moved aside and a new \
                     one started"
                );
            }
        }
        Err(err) => error!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            source = "expiry_settlement_not_saved",
            %day,
            open = count,
            %err,
            "leftover paper positions could NOT be saved; the lines above are the only record"
        ),
    }
}

/// Before the daily reset wipes the paper book: saves every option and future
/// still open. `previous_epoch` is the day of the reset before this one, so
/// the book is the day after's. Nothing without the switch, without a state
/// folder, or with nothing open.
pub(crate) fn note_reset(
    config: &ApplicationConfig,
    safety_file: Option<&Path>,
    risk: &RiskEngine,
    previous_epoch: i64,
) {
    let Some(safety_file) = safety_file.filter(|_| config.expiry_settlement.enabled) else {
        return;
    };
    let open: Vec<Leftover> = risk
        .open_position_keys()
        .filter_map(|(id, segment)| {
            leftover_of(id, segment, risk.position_in_segment(id, segment)?)
        })
        .collect();
    if let Some(day) = date_of(previous_epoch.saturating_add(1)) {
        save_leftovers(&state_dir(safety_file), day, open, "daily_reset");
    }
}

/// At a start: the safety file is from before the last daily reset, so its
/// positions are not restored. Saves the options and futures among them.
pub(crate) fn note_not_carried(
    config: &ApplicationConfig,
    safety_file: &Path,
    outcome: &SafetyLoadOutcome,
    current_epoch: i64,
) {
    let SafetyLoadOutcome::Loaded(held) = outcome else {
        return;
    };
    if !config.expiry_settlement.enabled || held.reset_epoch >= current_epoch {
        return;
    }
    let open: Vec<Leftover> = held
        .risk
        .positions
        .iter()
        .filter_map(|p| leftover_of(p.security_id, p.exchange_segment, &p.info))
        .collect();
    // The day after its last reset; the earlier of the two when the file was
    // saved past midnight, before a reset that waited for a Muhurat evening.
    let day = held.ist_day_ordinal.min(held.reset_epoch.saturating_add(1));
    if let Some(day) = date_of(day) {
        save_leftovers(&state_dir(safety_file), day, open, "start_after_the_reset");
    }
}

/// Starts the settling task. Nothing without the switch or a state folder.
pub(crate) fn spawn(
    config: &Arc<ApplicationConfig>,
    safety_file: Option<&Path>,
    events: Option<&mpsc::Sender<LiveOrderEvent>>,
) {
    let Some(safety_file) = safety_file.filter(|_| config.expiry_settlement.enabled) else {
        return;
    };
    let dir = state_dir(safety_file);
    let config = Arc::clone(config);
    // Weak: the row writer stops when its last real sender goes.
    let events = events.map(mpsc::Sender::downgrade);
    let _handle = tokio::spawn(async move {
        let db = &config.questdb;
        let facts = StoredFacts {
            exec_url: format!("http://{}:{}/exec", db.host, db.http_port),
        };
        let calendar = TradingCalendar::from_app_config(&config).ok();
        let mut memo = Memo::default();
        loop {
            let now = crate::live_fill::wall_ist_ns();
            if pass_allowed_on(calendar.as_ref(), now) {
                let sender = events.as_ref().and_then(mpsc::WeakSender::upgrade);
                let cfg = &config.expiry_settlement;
                run_pass(&dir, cfg, &facts, sender.as_ref(), now, &mut memo).await;
            }
            tokio::time::sleep(Duration::from_secs(PASS_INTERVAL_SECS)).await;
        }
    });
}

/// The days whose leftover file changed in the last `days` days. A settle row
/// is stamped on the day the position was held, so a final price typed in weeks
/// later adds a row to an old day; the evening copy of the order tables
/// (`order_records_boot`) looks at these days again. A folder that cannot be
/// read is none, with a warning. Blocking, O(files).
pub(crate) fn days_changed_within(safety_file: &Path, days: u64) -> Vec<NaiveDate> {
    let within = Duration::from_secs(days.saturating_mul(DAY_SECS.unsigned_abs()));
    store::recently_changed_days(&state_dir(safety_file), SystemTime::now(), within).unwrap_or_else(
        |err| {
            warn!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "expiry_settlement_folder_unreadable",
                %err,
                "the leftover positions folder cannot be read; a late settlement may miss \
                 tonight's copy of the order tables"
            );
            Vec::new()
        },
    )
}

/// Outside the capture window (including Muhurat evening sessions) and the
/// minutes its last candles need. O(1).
#[cfg(test)]
fn pass_allowed(now_ist_nanos: i64) -> bool {
    pass_allowed_on(None, now_ist_nanos)
}

/// [`pass_allowed`] against an explicit [`TradingCalendar`] (falling back to
/// the process-installed calendar when `None`). Respects holidays/weekends
/// (allowed all day), special/shortened/Muhurat own sessions (including 2-part
/// drill breaks), and dual-session weekday Muhurat windows. Pure, O(1).
fn pass_allowed_on(calendar: Option<&TradingCalendar>, now_ist_nanos: i64) -> bool {
    const PRE_OPEN_LEAD_SECS: i64 = 900;
    let ist_secs = now_ist_nanos.div_euclid(NANOS_PER_SEC);
    let secs = ist_secs.rem_euclid(DAY_SECS);
    let after_close = i64::from(AFTER_CLOSE_WAIT_SECS);
    let regular_busy = i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        ..i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST + AFTER_CLOSE_WAIT_SECS);
    let blocks_window = |start: u32, end: u32| -> bool {
        let lo = i64::from(start).saturating_sub(PRE_OPEN_LEAD_SECS);
        let hi = i64::from(end).saturating_add(after_close);
        (lo..hi).contains(&secs)
    };
    let day_ord = ist_secs.div_euclid(DAY_SECS);
    if let Some(cal) = calendar
        && let Some(date) = date_of(day_ord)
    {
        if let Some((start, end)) = cal.own_session_secs(date) {
            if let Some((pf, pt)) = cal.special_windows(date).and_then(|w| w.pause())
                && start < pf
                && pf < pt
                && pt < end
            {
                return !blocks_window(start, pf) && !blocks_window(pt, end);
            }
            return !blocks_window(start, end);
        }
        if !cal.is_trading_day(date) && !cal.is_muhurat_trading_day(date) {
            return true;
        }
        if regular_busy.contains(&secs) {
            return false;
        }
        if let Some((start, end)) = cal.muhurat_session_secs(date)
            && blocks_window(start, end)
        {
            return false;
        }
        return true;
    }
    if let Ok(day_u32) = u32::try_from(day_ord)
        && let Some((start, end)) = tickvault_common::market_hours::own_session_on_ist_day(day_u32)
    {
        if let Some((pf, pt)) =
            tickvault_common::market_hours::own_session_break_on_ist_day(day_u32)
            && start < pf
            && pf < pt
            && pt < end
        {
            return !blocks_window(start, pf) && !blocks_window(pt, end);
        }
        return !blocks_window(start, end);
    }
    if let Some(date) = date_of(day_ord)
        && tickvault_common::market_hours::installed_calendar_session_day(date)
            .is_some_and(|info| !info.trading && info.muhurat_end_secs.is_none())
    {
        return true;
    }
    if regular_busy.contains(&secs) {
        return false;
    }
    if let Some(date) = date_of(day_ord)
        && let Some((start, end)) =
            tickvault_common::market_hours::installed_muhurat_session_secs(date)
        && blocks_window(start, end)
    {
        return false;
    }
    true
}

/// What a pass reads from outside this module.
trait Facts {
    /// The contract file of `day`.
    fn contracts(&self, day: NaiveDate) -> Option<Arc<Vec<ContractRow>>>;
    /// The lowest and highest price of the contract on `day`, paise.
    fn traded(
        &self,
        day: NaiveDate,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> impl Future<Output = Result<(i64, i64), String>> + Send;
    /// Whether every row handed to `events` is stored: in the database or on
    /// its disk tier, no longer in memory only. `lost_before`: the writer's
    /// lost flushes before the rows were handed over.
    fn rows_saved(
        &self,
        events: &mpsc::Sender<LiveOrderEvent>,
        lost_before: u64,
    ) -> impl Future<Output = bool> + Send;
}

/// The real sources: the day's contract file and QuestDB.
struct StoredFacts {
    exec_url: String,
}

impl Facts for StoredFacts {
    fn contracts(&self, day: NaiveDate) -> Option<Arc<Vec<ContractRow>>> {
        match crate::dhan_contract_universe::read_contract_artifact(&day.to_string()) {
            Ok(rows) => Some(rows),
            Err(err) => {
                info!(%day, %err, "no contract file for a day with leftover positions yet");
                None
            }
        }
    }

    async fn traded(
        &self,
        day: NaiveDate,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Result<(i64, i64), String> {
        traded::read_traded_range(&self.exec_url, day, security_id, segment).await
    }

    async fn rows_saved(&self, events: &mpsc::Sender<LiveOrderEvent>, lost_before: u64) -> bool {
        let limit = Duration::from_secs(ROWS_SAVED_WAIT_SECS);
        crate::live_order_events_boot::rows_saved(events, lost_before, limit).await
    }
}

/// `(file_len, mtime_nanos)` fingerprint for a day's leftover file. O(1) stat.
fn day_file_stamp(dir: &Path, day: NaiveDate) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(store::day_path(dir, day)).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), mtime_nanos))
}

/// Finished days keyed by `(file_len, mtime_nanos)` so an appended leftover
/// position invalidates the cache in O(1) stat.
#[derive(Debug, Default)]
struct FinishedMemo(HashMap<NaiveDate, (u64, u128)>);

impl FinishedMemo {
    fn matches(&self, day: NaiveDate, stamp: Option<(u64, u128)>) -> bool {
        let Some(stamp) = stamp else {
            return false;
        };
        self.0.get(&day).copied() == Some(stamp)
    }

    fn insert(&mut self, day: NaiveDate, stamp: (u64, u128)) {
        self.0.insert(day, stamp);
    }

    fn remove(&mut self, day: &NaiveDate) {
        self.0.remove(day);
    }

    #[cfg(test)]
    fn contains(&self, day: &NaiveDate) -> bool {
        self.0.contains_key(day)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What this process has already finished or said.
#[derive(Debug, Default)]
struct Memo {
    finished: FinishedMemo,
    told: HashSet<NaiveDate>,
}

/// Moves every unfinished position of `held` as far as it can go. With
/// `reread` the option's prices are read again although a range is saved.
async fn settle_day<F: Facts + Sync>(
    held: &mut LeftoverDay,
    cfg: &ExpirySettlementConfig,
    facts: &F,
    reread: bool,
) {
    let day = held.day;
    let rows = if held
        .positions
        .iter()
        .any(|p| p.waits() && p.contract.is_none())
    {
        facts.contracts(day)
    } else {
        None
    };
    for p in held.positions.iter_mut().filter(|p| p.waits()) {
        if p.contract.is_none() {
            let Some(rows) = rows.as_deref() else {
                p.state = LeftoverState::Awaiting {
                    why: "contract_file_missing".to_owned(),
                };
                continue;
            };
            match find_contract(rows, p.security_id, p.segment, day) {
                Ok(found) => p.contract = Some(found),
                Err(why) => {
                    p.state = LeftoverState::Refused {
                        why: why.to_owned(),
                    };
                    continue;
                }
            }
        }
        let Some(contract) = p.contract.as_ref() else {
            continue;
        };
        let strike_paise = contract.strike_paise;
        let rates = cfg.exit_fee_rates(p.segment.as_str(), contract.expiry_ymd);
        let step = match next_step(contract, day, cfg) {
            NextStep::Record(LeftoverState::Awaiting { why }) => Err(why),
            NextStep::Record(state) => {
                p.state = state;
                continue;
            }
            NextStep::WorkOut { call, final_price } => Ok((call, final_price)),
        };
        if p.entry_value_paise <= 0 {
            p.state = LeftoverState::Refused {
                why: "entry_price_unusable".to_owned(),
            };
            continue;
        }
        // Read before the final price is known: the 1-second candles leave
        // the database about a day later, the price may be typed in after.
        let not_read = if reread || p.traded.is_none() {
            match facts.traded(day, p.security_id, p.segment).await {
                Ok((low, high)) => {
                    p.traded = Some(
                        p.traded
                            .map_or((low, high), |(l, h)| (l.min(low), h.max(high))),
                    );
                    None
                }
                Err(why) if why == traded::NO_STORED_PRICE && p.traded.is_some() => None,
                Err(why) => Some(why),
            }
        } else {
            None
        };
        let worked_out = match (step, p.traded, not_read) {
            (Err(why), _, _) | (Ok(_), _, Some(why)) => Err(why),
            (Ok(_), None, None) => Err(traded::NO_STORED_PRICE.to_owned()),
            (Ok((call, final_price)), Some((lowest_traded, highest_traded)), None) => {
                let option = HeldOption {
                    call,
                    strike_paise,
                    net_shares: p.net_shares,
                    entry_value_paise: p.entry_value_paise,
                };
                let prices = LastDayPrices {
                    final_price,
                    lowest_traded,
                    highest_traded,
                };
                worth_at_expiry(&option, &prices, rates).map_err(str::to_owned)
            }
        };
        p.state = match worked_out {
            Ok(worth) => LeftoverState::Settled { worth },
            Err(why) => LeftoverState::Awaiting { why },
        };
    }
}

/// The `live_order_events` row of one position: `seq` 0 while it waits, 1 for
/// the end of it. The same file always gives the same key, so a row sent twice
/// replaces itself.
fn settle_row(held: &LeftoverDay, index: i64, p: &Leftover) -> LiveOrderEvent {
    let shares = p.net_shares.saturating_abs();
    let last = !p.waits();
    let mut row = LiveOrderEvent {
        ts_ist_nanos: held.saved_ist_nanos.saturating_add(if last {
            FINAL_ROW_LATER_NANOS
        } else {
            0
        }),
        event: LiveOrderEventKind::Settle,
        signal_id: held.saved_ist_nanos.max(0).saturating_add(index),
        seq: i32::from(last),
        feed: LIVE_ORDER_EVENTS_FEED_DHAN,
        mode: LiveOrderMode::Paper,
        recipe: ROW_RECIPE.to_owned(),
        recipe_version: 0,
        security_id: i64::try_from(p.security_id).unwrap_or(i64::MAX),
        segment: p.segment,
        symbol: p
            .contract
            .as_ref()
            .map(contract::LeftoverContract::label)
            .unwrap_or_default(),
        // The side that closes it.
        side: if p.net_shares < 0 {
            LiveOrderSide::Buy
        } else {
            LiveOrderSide::Sell
        },
        qty: shares,
        slot_paise: 0,
        candle_start_ist_nanos: None,
        candle_end_ist_nanos: None,
        last_tick_exchange_ist_nanos: None,
        last_tick_receipt_ist_nanos: None,
        close_by: None,
        decision_ist_nanos: None,
        best_bid_paise: None,
        best_bid_qty: None,
        best_ask_paise: None,
        best_ask_qty: None,
        ltp_paise: None,
        second_volume: None,
        limit_paise: None,
        limit_bound: None,
        queue_wait_us: None,
        feed_lag_us: None,
        api_rtt_us: None,
        order_id: None,
        exchange_order_ist_nanos: None,
        exchange_trade_ist_nanos: None,
        fill_qty: None,
        fill_price_paise: None,
        avg_price_paise: None,
        remainder_qty: Some(shares),
        model_price_paise: None,
        worse_than_model: None,
        reason: None,
        charges_paise: None,
        tick_paise: None,
        lot_size: Some(p.lot_size),
        participation_bps: None,
        max_fill_seconds: None,
    };
    if shares > 0 && p.entry_value_paise > 0 {
        row.avg_price_paise = Some(p.entry_value_paise / shares);
    }
    row.reason = Some(match &p.state {
        LeftoverState::Saved => "saved".to_owned(),
        LeftoverState::RunsOn => "runs_on".to_owned(),
        LeftoverState::Awaiting { why } => format!("awaiting:{why}"),
        LeftoverState::Refused { why } => format!("refused:{why}"),
        LeftoverState::Settled { worth: w } => {
            row.remainder_qty = Some(0);
            row.fill_qty = Some(shares);
            row.fill_price_paise = Some(w.unit_paise);
            row.charges_paise = w.fees_paise;
            let net = w
                .net_paise
                .map_or_else(|| format!("unknown:{}", w.fees_note), |n| n.to_string());
            format!(
                "settled:{};final={};intrinsic={};worst={};gross={};net={net}",
                w.basis.as_str(),
                w.final_price_paise,
                w.intrinsic_paise,
                w.worst_traded_paise,
                w.gross_paise,
            )
        }
    });
    row
}

/// Hands over the rows that are due and returns whether there was one. A full
/// writer leaves them for the next pass.
fn send_rows(held: &mut LeftoverDay, events: &mpsc::Sender<LiveOrderEvent>) -> bool {
    let mut sent = false;
    for (i, index) in (0..held.positions.len()).zip(0i64..) {
        let Some(p) = held.positions.get(i) else {
            break;
        };
        let last = match p.state {
            LeftoverState::Awaiting { .. } if !p.waiting_row_sent => false,
            LeftoverState::Settled { .. } | LeftoverState::Refused { .. } if !p.final_row_sent => {
                true
            }
            _ => continue,
        };
        if events.try_send(settle_row(held, index, p)).is_err() {
            break;
        }
        sent = true;
        if let Some(p) = held.positions.get_mut(i) {
            if last {
                p.final_row_sent = true;
            } else {
                p.waiting_row_sent = true;
            }
        }
    }
    sent
}

/// Takes back this pass's "sent" marks: the rows were handed over and not seen
/// stored, so the next pass (or the next start) sends them again. The same key
/// makes a second copy replace the first.
fn unmark_sent(before: &LeftoverDay, held: &mut LeftoverDay) {
    for (old, new) in before.positions.iter().zip(&mut held.positions) {
        new.waiting_row_sent = old.waiting_row_sent;
        new.final_row_sent = old.final_row_sent;
    }
}

/// One pass over every day that still has something to settle.
async fn run_pass<F: Facts + Sync>(
    dir: &Path,
    cfg: &ExpirySettlementConfig,
    facts: &F,
    events: Option<&mpsc::Sender<LiveOrderEvent>>,
    now_ist_nanos: i64,
    memo: &mut Memo,
) {
    let days = match off_worker(|| store::saved_days(dir)) {
        Ok(days) => days,
        Err(err) => {
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "expiry_settlement_folder_unreadable",
                %err,
                "the leftover positions folder cannot be listed; tried again next pass"
            );
            return;
        }
    };
    let today = date_of(now_ist_nanos.div_euclid(NANOS_PER_SEC * DAY_SECS));
    for day in days {
        let stamp = off_worker(|| day_file_stamp(dir, day));
        if memo.finished.matches(day, stamp) {
            continue;
        }
        let mut held = match off_worker(|| store::load_day(dir, day)) {
            Ok(held) => held,
            Err(why) => {
                if memo.told.insert(day) {
                    error!(
                        code = ErrorCode::RiskGapPositionPnl.code_str(),
                        source = "expiry_settlement_file_unreadable",
                        %day,
                        why,
                        "a day's leftover file cannot be read; its positions are not settled"
                    );
                }
                continue;
            }
        };
        let before = held.clone();
        let reread = today.is_some_and(|t| t.signed_duration_since(day).num_days() <= REREAD_DAYS);
        settle_day(&mut held, cfg, facts, reread).await;
        report_changes(&before, &held);
        if let Some(events) = events {
            let lost_before = crate::live_order_events_boot::flushes_lost();
            if send_rows(&mut held, events) && !facts.rows_saved(events, lost_before).await {
                unmark_sent(&before, &mut held);
            }
        }
        if held != before
            && let Err(err) = off_worker(|| store::save_progress(dir, &mut held))
        {
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "expiry_settlement_not_saved",
                %day,
                %err,
                "a day's progress could not be saved; it is worked out again next pass"
            );
            continue;
        }
        if held.positions.iter().all(Leftover::finished) {
            let final_stamp = if held != before {
                off_worker(|| day_file_stamp(dir, day))
            } else {
                stamp
            };
            if let Some(st) = final_stamp {
                memo.finished.insert(day, st);
            }
        } else {
            memo.finished.remove(&day);
            if today.is_some_and(|t| t > day) && memo.told.insert(day) {
                warn_still_waiting(&held);
            }
        }
    }
}

/// One line per position that was settled or refused in this pass.
fn report_changes(before: &LeftoverDay, after: &LeftoverDay) {
    for (old, new) in before.positions.iter().zip(&after.positions) {
        if old.state == new.state {
            continue;
        }
        let symbol = new
            .contract
            .as_ref()
            .map(contract::LeftoverContract::label)
            .unwrap_or_default();
        match &new.state {
            LeftoverState::Settled { worth } => info!(
                day = %after.day,
                symbol,
                shares = new.net_shares,
                basis = worth.basis.as_str(),
                unit_paise = worth.unit_paise,
                gross_paise = worth.gross_paise,
                net_paise = ?worth.net_paise,
                fees_note = worth.fees_note,
                "a paper option held to its last day is settled (paper only)"
            ),
            LeftoverState::Refused { why } => warn!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "expiry_settlement_refused",
                day = %after.day,
                security_id = new.security_id,
                symbol,
                shares = new.net_shares,
                why,
                "a paper position held to its last day has no result here; it is unknown, \
                 not zero (paper only)"
            ),
            LeftoverState::Saved | LeftoverState::Awaiting { .. } | LeftoverState::RunsOn => {}
        }
    }
}

/// Once per process and day: what is still missing from an earlier day.
fn warn_still_waiting(held: &LeftoverDay) {
    for p in &held.positions {
        let LeftoverState::Awaiting { why } = &p.state else {
            continue;
        };
        warn!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            source = "expiry_settlement_still_waiting",
            day = %held.day,
            security_id = p.security_id,
            symbol = p
                .contract
                .as_ref()
                .map(contract::LeftoverContract::label)
                .unwrap_or_default(),
            shares = p.net_shares,
            why,
            "a paper option held to its last day is still not settled; a missing final price \
             is typed into [expiry_settlement] in config/base.toml (paper only)"
        );
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;
    use crate::live_fill::strategy_books::{BookMember, REASON_FACTS_UNKNOWN, StrategyBooks};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tickvault_trading::brutex_host::InstrumentKey;

    struct CountingFacts {
        rows: Arc<Vec<ContractRow>>,
        lookups: AtomicUsize,
    }

    impl Facts for CountingFacts {
        fn contracts(&self, _day: NaiveDate) -> Option<Arc<Vec<ContractRow>>> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            Some(Arc::clone(&self.rows))
        }

        async fn traded(
            &self,
            _day: NaiveDate,
            _security_id: u64,
            _segment: ExchangeSegment,
        ) -> Result<(i64, i64), String> {
            Ok((10_000, 12_000))
        }

        async fn rows_saved(
            &self,
            _events: &mpsc::Sender<LiveOrderEvent>,
            _lost_before: u64,
        ) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn test_wave42_strategy_books_accepts_futures_and_expiry_settlement_stat_memo() {
        // Part 1: StrategyBooks multi-strategy desk accepts NSE & BSE -FUT futures while
        // still rejecting unparseable derivative labels as UNKNOWN_GROUP.
        let members = [
            BookMember {
                name: "s1".to_owned(),
                version: 1,
                daily_loss_limit_rupees: 5_000,
                entries_off: false,
            },
            BookMember {
                name: "s2".to_owned(),
                version: 1,
                daily_loss_limit_rupees: 5_000,
                entries_off: false,
            },
        ];
        let universe = [
            InstrumentKey {
                security_id: 70_001,
                exchange_segment: ExchangeSegment::NseFno.binary_code(),
            },
            InstrumentKey {
                security_id: 70_002,
                exchange_segment: ExchangeSegment::BseFno.binary_code(),
            },
            InstrumentKey {
                security_id: 70_003,
                exchange_segment: ExchangeSegment::NseFno.binary_code(),
            },
        ];
        let books = StrategyBooks::new(
            &members,
            &universe,
            |k| match k.security_id {
                70_001 => Some("NIFTY-25Jun2026-FUT"),
                70_002 => Some("SENSEX-25Jun2026-FUT"),
                70_003 => Some("BAD_DERIV_LABEL"),
                _ => None,
            },
            20_600,
        );
        assert_eq!(books.judge_entry(0, 0), Ok(()));
        assert_eq!(books.judge_entry(1, 1), Ok(()));
        assert_eq!(books.judge_entry(0, 2), Err(REASON_FACTS_UNKNOWN));

        // Part 2: pass_allowed_on respects Muhurat evening sessions.
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:30:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Synthetic Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
            }],
            nse_mock_trading_dates: vec![],
        })
        .expect("calendar");
        let muhurat_day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let day_ord = muhurat_day
            .signed_duration_since(NaiveDate::default())
            .num_days();
        let at = |sod: i64| (day_ord * DAY_SECS + sod) * NANOS_PER_SEC;
        // Before Muhurat pre-open (17:59 IST = 64_740): allowed.
        assert!(pass_allowed_on(Some(&cal), at(64_740)));
        // During Muhurat pre-open / trading / post-close wait (18:00..19:20 IST): blocked.
        assert!(!pass_allowed_on(Some(&cal), at(64_800)));
        assert!(!pass_allowed_on(Some(&cal), at(66_000)));
        assert!(!pass_allowed_on(Some(&cal), at(69_599)));
        // After Muhurat close + AFTER_CLOSE_WAIT_SECS (19:20 IST = 69_600): allowed.
        assert!(pass_allowed_on(Some(&cal), at(69_600)));

        // Part 3: Stat-keyed FinishedMemo skips unchanged finished day in O(1) stat, and
        // immediately invalidates when another leftover position is appended to the same file.
        let dir = std::env::temp_dir().join(format!("tv-w42-expiry-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let day = NaiveDate::from_ymd_opt(2026, 6, 18).expect("date");
        let now_ns = (day.signed_duration_since(NaiveDate::default()).num_days() * DAY_SECS
            + 70_000)
            * NANOS_PER_SEC;
        let first = Leftover {
            security_id: 101,
            segment: ExchangeSegment::NseFno,
            net_shares: 75,
            lot_size: 75,
            entry_value_paise: 100_000,
            contract: None,
            traded: None,
            state: LeftoverState::Saved,
            waiting_row_sent: false,
            final_row_sent: false,
        };
        store::add_to_day(&dir, day, now_ns, vec![first]).expect("add first");

        // Contract 101 expires in the future (RunsOn -> immediately finished); contract 102 is a future (Refused).
        let rows = Arc::new(vec![
            ContractRow {
                i: 101,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260625,
                s: 2_500_000,
                l: "CE".to_owned(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
            ContractRow {
                i: 102,
                x: "NSE".to_owned(),
                c: "FUTIDX".to_owned(),
                e: 20260618,
                s: 0,
                l: String::new(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
        ]);
        let facts = CountingFacts {
            rows,
            lookups: AtomicUsize::new(0),
        };
        let cfg = ExpirySettlementConfig::default();
        let (tx, _rx) = mpsc::channel(16);
        let mut memo = Memo::default();

        // Pass 1 settles 101 as RunsOn and caches (file_len, mtime_nanos).
        run_pass(&dir, &cfg, &facts, Some(&tx), now_ns, &mut memo).await;
        assert!(memo.finished.contains(&day));
        assert_eq!(facts.lookups.load(Ordering::Relaxed), 1);

        // Pass 2 sees unchanged stat -> O(1) skip (no contract reload).
        run_pass(&dir, &cfg, &facts, Some(&tx), now_ns, &mut memo).await;
        assert_eq!(facts.lookups.load(Ordering::Relaxed), 1);

        // Append a second leftover position to the SAME day file -> file_len/mtime changes!
        let second = Leftover {
            security_id: 102,
            segment: ExchangeSegment::NseFno,
            net_shares: 75,
            lot_size: 75,
            entry_value_paise: 100_000,
            contract: None,
            traded: None,
            state: LeftoverState::Saved,
            waiting_row_sent: false,
            final_row_sent: false,
        };
        store::add_to_day(&dir, day, now_ns + 1_000, vec![second]).expect("add second");

        // Pass 3 detects changed stat, reloads, settles position 102, and re-caches new stamp.
        run_pass(&dir, &cfg, &facts, Some(&tx), now_ns, &mut memo).await;
        assert_eq!(facts.lookups.load(Ordering::Relaxed), 2);
        let reloaded = store::load_day(&dir, day).expect("load");
        assert_eq!(reloaded.positions.len(), 2);
        assert!(reloaded.positions.iter().all(Leftover::finished));
        assert!(memo.finished.contains(&day));

        // Pass 4 skips again with the new stamp.
        run_pass(&dir, &cfg, &facts, Some(&tx), now_ns, &mut memo).await;
        assert_eq!(facts.lookups.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave45_pass_allowed_on_calendar_aware_holiday_short_weekday_and_drill_break() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let trading = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_owned(),
                name: "Republic Day".to_owned(),
            }],
            muhurat_trading_dates: vec![
                // Shortened Friday 09:15..13:00
                MuhuratTradingEntry {
                    date: "2026-06-19".to_owned(),
                    name: "Short Friday".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "13:00".to_owned(),
                },
                // 2-part Saturday drill 09:15..12:30 with break 10:00..11:30
                MuhuratTradingEntry {
                    date: "2026-06-20".to_owned(),
                    name: "Saturday Drill".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "12:30".to_owned(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: "2026-06-20".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/TEST/2026".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let cal = TradingCalendar::from_config(&trading)
            .and_then(|c| c.with_special_days(&special))
            .expect("calendar");
        let ns_on = |y: i32, m: u32, d: u32, sod: i64| -> i64 {
            let date = NaiveDate::from_ymd_opt(y, m, d).expect("date");
            let ord = date.signed_duration_since(NaiveDate::default()).num_days();
            (ord * DAY_SECS + sod) * NANOS_PER_SEC
        };

        // Holiday (Monday 2026-01-26): allowed even at 11:00 IST.
        assert!(pass_allowed_on(Some(&cal), ns_on(2026, 1, 26, 11 * 3600)));
        // Quiet Sunday (2026-06-21): allowed at 11:00 IST.
        assert!(pass_allowed_on(Some(&cal), ns_on(2026, 6, 21, 11 * 3600)));

        // Shortened Friday (09:15..13:00): blocked 09:00..13:05, allowed at 13:05 (13:10).
        assert!(!pass_allowed_on(Some(&cal), ns_on(2026, 6, 19, 12 * 3600)));
        assert!(!pass_allowed_on(
            Some(&cal),
            ns_on(
                2026,
                6,
                19,
                13 * 3600 + i64::from(AFTER_CLOSE_WAIT_SECS) - 1
            )
        ));
        assert!(pass_allowed_on(
            Some(&cal),
            ns_on(2026, 6, 19, 13 * 3600 + i64::from(AFTER_CLOSE_WAIT_SECS))
        ));

        // 2-part Saturday drill (09:15..10:00, break 10:00..11:30, 11:30..12:30):
        // blocked during Part 1 (09:30) and Part 2 (12:00), allowed mid-break (10:45) and after 12:35!
        assert!(!pass_allowed_on(
            Some(&cal),
            ns_on(2026, 6, 20, 9 * 3600 + 30 * 60)
        ));
        assert!(pass_allowed_on(
            Some(&cal),
            ns_on(2026, 6, 20, 10 * 3600 + 45 * 60)
        ));
        assert!(!pass_allowed_on(Some(&cal), ns_on(2026, 6, 20, 12 * 3600)));
        assert!(pass_allowed_on(
            Some(&cal),
            ns_on(
                2026,
                6,
                20,
                12 * 3600 + 30 * 60 + i64::from(AFTER_CLOSE_WAIT_SECS)
            )
        ));
    }

    #[test]
    fn test_wave45_pass_allowed_on_unpublished_muhurat_day() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};

        let trading = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![
                NseHolidayEntry {
                    date: "2026-01-26".to_owned(),
                    name: "Republic Day".to_owned(),
                },
                NseHolidayEntry {
                    date: "2026-11-09".to_owned(),
                    name: "Diwali Holiday".to_owned(),
                },
            ],
            muhurat_trading_dates: vec![
                // Unpublished-times Muhurat on a Sunday.
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Unpublished Sunday Muhurat".to_owned(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
                // Unpublished-times Muhurat on a weekday holiday.
                MuhuratTradingEntry {
                    date: "2026-11-09".to_owned(),
                    name: "Unpublished Holiday Muhurat".to_owned(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&trading).expect("calendar");
        let ns_on = |y: i32, m: u32, d: u32, sod: i64| -> i64 {
            let date = NaiveDate::from_ymd_opt(y, m, d).expect("date");
            let ord = date.signed_duration_since(NaiveDate::default()).num_days();
            (ord * DAY_SECS + sod) * NANOS_PER_SEC
        };

        // True holiday & quiet weekend allow passes all day (including 11:00 IST).
        assert!(pass_allowed_on(Some(&cal), ns_on(2026, 1, 26, 11 * 3600)));
        assert!(pass_allowed_on(Some(&cal), ns_on(2026, 11, 7, 11 * 3600)));

        // Unpublished-times Muhurat days (weekend OR weekday holiday) must NOT
        // short-circuit to all-day allow during regular busy hours (11:00 IST),
        // while still allowing passes well outside regular capture hours.
        for (y, m, d) in [(2026, 11, 8), (2026, 11, 9)] {
            assert!(
                !pass_allowed_on(Some(&cal), ns_on(y, m, d, 11 * 3600)),
                "{y}-{m:02}-{d:02} unpublished Muhurat must stay blocked during busy hours"
            );
            assert!(pass_allowed_on(Some(&cal), ns_on(y, m, d, 8 * 3600)));
            assert!(pass_allowed_on(Some(&cal), ns_on(y, m, d, 20 * 3600)));
        }
    }
}
