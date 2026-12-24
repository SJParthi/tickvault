//! The trade journal: paper fills in, one row per trade out. Pure.
//!
//! # What a trade is
//!
//! The brutex trade table (`fill_trades`, `common-fill-v24/src/rows.rs`) keeps
//! one row per ENTRY order and lists its exit orders, so this does too: every
//! entry fill opens its own trade, and a later fill on the other side closes
//! the same strategy's oldest open trade in that contract first. One exit can
//! finish two trades, and one trade can need several exits. That is also how
//! the paper book nets, so the two agree on what is still held; every fill
//! carries the book's own count and a difference is never booked silently.
//!
//! Differences from the brutex table, on purpose:
//! - best and worst prices come from 1 s closing prices and our own fills, not
//!   from each second's high and low, so they can read slightly milder;
//! - brutex names no rule for two entries open together: "oldest first" is
//!   this module's choice;
//! - the run-up and run-down use the full entry quantity, as brutex's do.
//!
//! # Honest amounts
//!
//! All money is whole paise. Charges are taken from the fill; when one fill's
//! charges are not known, the trade's charges and net stay empty (never 0).
//! A trade that was still open when the day ended is `lost`, with no result.
//!
//! # Cost
//!
//! Cold: per paper fill and per 1 s price of a contract in an open trade,
//! never per tick. One hash probe, then the open trades of that one contract.
//! Everything is bounded ([`MAX_OPEN_TRADES`], [`MAX_WAITING_DECISIONS`],
//! [`MAX_UNSAVED_ROWS`]).

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use tickvault_storage::strategy_diary_persistence::{StrategyTradeRow, TradeState};

/// Trades open at once, all strategies together.
pub const MAX_OPEN_TRADES: usize = 4_096;
/// Decisions remembered until their order fills or the day ends.
pub const MAX_WAITING_DECISIONS: usize = 4_096;
/// Rows kept while the database does not answer; past it the oldest is lost
/// and counted.
pub const MAX_UNSAVED_ROWS: usize = 5_000;
/// The shape of [`DiaryFile`].
pub const DIARY_FILE_VERSION: u32 = 1;

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;
/// Continuous trading begins at 09:15 IST: an app first up after it missed
/// part of the day, and the day's rows say from when.
const OPEN_SECS_OF_DAY: i64 = 9 * 3_600 + 15 * 60;

/// A strategy: its recipe name and version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StrategyId {
    pub name: String,
    pub version: i32,
}

/// One paper fill, as booked by the order runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaperFill {
    pub strategy: StrategyId,
    pub ts_ist_nanos: i64,
    /// The order's signal in `live_order_events`.
    pub signal_id: i64,
    pub buy: bool,
    /// The strategy asked to exit.
    pub exit: bool,
    pub qty: i64,
    pub price_paise: i64,
    /// Charges of this whole fill; `None` = not known.
    pub charges_paise: Option<i64>,
    /// The price the order was decided on.
    pub ltp_paise: Option<i64>,
    pub security_id: i64,
    pub segment_code: u8,
    pub symbol: String,
    pub order_id: String,
    pub reason: String,
    /// Shares of this contract the paper book holds after the fill, all
    /// strategies together (short below 0); `None` = not known, not checked.
    pub book_shares_after: Option<i64>,
}

/// One trade that still holds shares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTrade {
    pub trade_id: i64,
    pub strategy: StrategyId,
    pub symbol: String,
    pub security_id: i64,
    pub segment_code: u8,
    pub buy: bool,
    pub entry_order_id: String,
    pub entry_intent_id: Option<i64>,
    pub opened_at_ist_nanos: i64,
    pub entry_ltp_paise: Option<i64>,
    pub qty_in: i64,
    pub qty_out: i64,
    pub entry_value_paise: i64,
    pub exit_value_paise: i64,
    /// Sum of every fill's share so far; `None` once one is not known.
    pub charges_paise: Option<i64>,
    pub best_paise: i64,
    pub worst_paise: i64,
    pub last_mark_paise: Option<i64>,
    pub exit_order_ids: String,
    /// The app restarted while this trade was open.
    pub resumed: bool,
    /// A message to the diary was dropped while this trade was open, so its
    /// numbers may be incomplete.
    pub records_lost: bool,
}

/// One strategy's day so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayTotals {
    pub decisions: i64,
    pub orders_filled: i64,
    pub trades: i64,
    pub winners_gross: i64,
    pub losers_gross: i64,
    pub gross_paise: i64,
    /// `None` once one finished trade's charges are not known.
    pub charges_paise: Option<i64>,
    /// Exits that matched no trade on record.
    pub unmatched_exits: i64,
}

impl Default for DayTotals {
    fn default() -> Self {
        Self {
            decisions: 0,
            orders_filled: 0,
            trades: 0,
            winners_gross: 0,
            losers_gross: 0,
            gross_paise: 0,
            charges_paise: Some(0),
            unmatched_exits: 0,
        }
    }
}

/// Everything the diary must not forget when the app restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiaryFile {
    pub version: u32,
    /// IST day number (days since 1970-01-01) the entries belong to.
    pub day: i64,
    /// Runs of the app that were up during that day's trading hours; 0 = none.
    pub starts: u32,
    /// IST second of the day the first of those runs was up from.
    pub first_up_secs: Option<i64>,
    /// Why no strategy was running, empty while the paper chain runs.
    pub idle_reason: String,
    pub records_lost: bool,
    pub strategies: Vec<(StrategyId, DayTotals)>,
    pub open: Vec<OpenTrade>,
    pub decisions: Vec<(i64, u64)>,
    pub unsaved: Vec<StrategyTradeRow>,
}

/// How a day is closed. See [`Journal::end_day`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndOfDay {
    /// The exchange held a session that day; otherwise a day with nothing on
    /// record writes nothing.
    pub session_day: bool,
    /// The day is closed at the next start: the app was not running at its end.
    pub late: bool,
    pub now_ist_nanos: i64,
    pub next_day: i64,
}

fn mul(qty: i64, price: i64) -> i64 {
    qty.saturating_mul(price)
}

fn add(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    Some(a?.saturating_add(b?))
}

/// `value / qty` to the nearest paisa (halves away from zero); `None` for no
/// shares.
fn average(value: i64, qty: i64) -> Option<i64> {
    if qty <= 0 {
        return None;
    }
    let (v, q) = (i128::from(value), i128::from(qty));
    let half = if v < 0 { -q / 2 } else { q / 2 };
    i64::try_from((v + half) / q).ok()
}

/// The share of `left`'s charges that belongs to `take` of `of` shares, taken
/// off `left`. The last share takes what remains, so the shares add up to the
/// fill's charges exactly.
fn take_charges(left: &mut Option<i64>, take: i64, of: i64) -> Option<i64> {
    let all = (*left)?;
    let share = if take >= of {
        all
    } else {
        i64::try_from(i128::from(all) * i128::from(take) / i128::from(of.max(1))).ok()?
    };
    *left = Some(all.saturating_sub(share));
    Some(share)
}

impl OpenTrade {
    fn held(&self) -> i64 {
        self.qty_in.saturating_sub(self.qty_out)
    }

    /// Shares held, short below 0.
    fn signed_held(&self) -> i64 {
        if self.buy { self.held() } else { -self.held() }
    }

    /// A price seen while the trade was open.
    fn see(&mut self, price: i64) {
        let (high, low) = if self.buy {
            (&mut self.best_paise, &mut self.worst_paise)
        } else {
            (&mut self.worst_paise, &mut self.best_paise)
        };
        *high = (*high).max(price);
        *low = (*low).min(price);
    }

    fn book_exit(&mut self, f: &PaperFill, take: i64, charges: Option<i64>) {
        self.qty_out = self.qty_out.saturating_add(take);
        self.exit_value_paise = self
            .exit_value_paise
            .saturating_add(mul(take, f.price_paise));
        self.charges_paise = add(self.charges_paise, charges);
        self.see(f.price_paise);
        if !self.exit_order_ids.is_empty() {
            self.exit_order_ids.push(',');
        }
        self.exit_order_ids.push_str(&f.order_id);
    }

    /// The trade as a row: identity, both legs and the price path. The caller
    /// adds the result.
    fn row(&self, state: TradeState, ts: i64) -> StrategyTradeRow {
        let mut r = StrategyTradeRow::blank(state, ts, &self.strategy.name, self.strategy.version);
        r.trade_id = self.trade_id;
        r.security_id = self.security_id;
        r.segment_code = Some(self.segment_code);
        r.symbol.clone_from(&self.symbol);
        r.buy = Some(self.buy);
        r.entry_order_id.clone_from(&self.entry_order_id);
        r.exit_order_ids.clone_from(&self.exit_order_ids);
        r.entry_intent_id = self.entry_intent_id;
        r.opened_at_ist_nanos = Some(self.opened_at_ist_nanos);
        r.qty_in = Some(self.qty_in);
        r.qty_out = Some(self.qty_out);
        r.entry_value_paise = Some(self.entry_value_paise);
        r.exit_value_paise = Some(self.exit_value_paise);
        r.avg_entry_paise = average(self.entry_value_paise, self.qty_in);
        r.avg_exit_paise = average(self.exit_value_paise, self.qty_out);
        r.charges_paise = self.charges_paise;
        r.best_paise = Some(self.best_paise);
        r.worst_paise = Some(self.worst_paise);
        // At least 0, on the full entry quantity (brutex `path.rs`).
        let at = |price: i64| {
            let gain = mul(self.qty_in, price).saturating_sub(self.entry_value_paise);
            if self.buy {
                gain
            } else {
                gain.saturating_neg()
            }
        };
        r.run_up_paise = Some(at(self.best_paise).max(0));
        r.run_down_paise = Some(at(self.worst_paise).saturating_neg().max(0));
        r.last_mark_paise = self.last_mark_paise;
        r.entry_ltp_paise = self.entry_ltp_paise;
        r.note = notes(&[
            (self.resumed, "app_restarted_while_open"),
            (self.records_lost, "records_lost"),
        ]);
        r
    }

    fn gross(&self) -> i64 {
        let gain = self.exit_value_paise.saturating_sub(self.entry_value_paise);
        if self.buy {
            gain
        } else {
            gain.saturating_neg()
        }
    }
}

fn notes(flags: &[(bool, &str)]) -> String {
    let set: Vec<&str> = flags.iter().filter(|f| f.0).map(|f| f.1).collect();
    set.join(";")
}

/// The diary's books. See the module docs.
#[derive(Debug)]
pub struct Journal {
    day: i64,
    starts: u32,
    first_up_secs: Option<i64>,
    idle_reason: String,
    records_lost: bool,
    strategies: BTreeMap<StrategyId, DayTotals>,
    /// Open trades per `(security_id, segment)`, oldest first.
    open: HashMap<(i64, u8), Vec<OpenTrade>, ahash::RandomState>,
    open_count: usize,
    /// `signal_id` to the strategy's own number, until the order fills.
    decisions: BTreeMap<i64, u64>,
    unsaved: VecDeque<StrategyTradeRow>,
    rows_lost: u64,
}

impl Journal {
    /// An empty diary for IST day number `day`.
    #[must_use]
    pub fn new(day: i64) -> Self {
        Self {
            day,
            starts: 0,
            first_up_secs: None,
            idle_reason: String::new(),
            records_lost: false,
            strategies: BTreeMap::new(),
            open: HashMap::default(),
            open_count: 0,
            decisions: BTreeMap::new(),
            unsaved: VecDeque::new(),
            rows_lost: 0,
        }
    }

    /// The diary a previous run of the app left behind.
    #[must_use]
    pub fn from_file(file: DiaryFile) -> Self {
        let mut j = Self::new(file.day);
        j.starts = file.starts;
        j.first_up_secs = file.first_up_secs;
        j.idle_reason = file.idle_reason;
        j.records_lost = file.records_lost;
        j.strategies = file.strategies.into_iter().collect();
        j.decisions = file.decisions.into_iter().collect();
        j.unsaved = file.unsaved.into();
        for t in file.open {
            j.insert_open(t);
        }
        j
    }

    /// The app started again. Trades still open from its earlier run are
    /// marked, because prices between the two runs were not seen.
    pub fn on_app_start(&mut self) {
        for t in self.open.values_mut().flatten() {
            t.resumed = true;
        }
    }

    /// This run of the app is up during the day's trading hours, from IST
    /// second of the day `secs_of_day`. Called once per run and day. A day no
    /// run reached this way was not traded, and its row says so.
    pub fn on_day_begun(&mut self, secs_of_day: i64) {
        self.starts = self.starts.saturating_add(1);
        self.first_up_secs.get_or_insert(secs_of_day);
    }

    /// The file is for a day later than any that can be open (a clock that ran
    /// ahead): the diary goes on with `day`, and says records were lost.
    pub fn move_back_to(&mut self, day: i64) {
        self.day = day;
        self.starts = 0;
        self.first_up_secs = None;
        self.on_records_lost();
    }

    /// Why no strategy is running now, `None` while the paper chain runs.
    /// `true` when it changed.
    pub fn set_idle_reason(&mut self, reason: Option<&'static str>) -> bool {
        let reason = reason.unwrap_or_default();
        let changed = self.idle_reason != reason;
        if changed {
            reason.clone_into(&mut self.idle_reason);
        }
        changed
    }

    /// Everything worth keeping, in a fixed order.
    #[must_use]
    pub fn to_file(&self) -> DiaryFile {
        let mut open: Vec<OpenTrade> = self.open.values().flatten().cloned().collect();
        open.sort_by_key(|t| t.trade_id);
        DiaryFile {
            version: DIARY_FILE_VERSION,
            day: self.day,
            starts: self.starts,
            first_up_secs: self.first_up_secs,
            idle_reason: self.idle_reason.clone(),
            records_lost: self.records_lost,
            strategies: self
                .strategies
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            open,
            decisions: self.decisions.iter().map(|(k, v)| (*k, *v)).collect(),
            unsaved: self.unsaved.iter().cloned().collect(),
        }
    }

    /// The IST day number being written.
    #[must_use]
    pub const fn day(&self) -> i64 {
        self.day
    }

    /// Trades that still hold shares.
    #[must_use]
    pub const fn open_trades(&self) -> usize {
        self.open_count
    }

    /// Rows not yet in the database, oldest first. The sender takes out what
    /// the database accepted.
    pub const fn unsaved_mut(&mut self) -> &mut VecDeque<StrategyTradeRow> {
        &mut self.unsaved
    }

    /// Rows lost because the database stayed away past [`MAX_UNSAVED_ROWS`],
    /// since this was last asked.
    pub fn take_rows_lost(&mut self) -> u64 {
        std::mem::take(&mut self.rows_lost)
    }

    /// `id` is running today, so it gets a day row even if it never trades.
    pub fn strategy_loaded(&mut self, id: StrategyId) {
        self.strategies.entry(id).or_default();
    }

    /// The strategy asked for a trade: its own number is kept until the order
    /// fills.
    pub fn on_decision(&mut self, strategy: StrategyId, signal_id: i64, intent_id: u64) {
        let totals = self.strategies.entry(strategy).or_default();
        totals.decisions = totals.decisions.saturating_add(1);
        if self.decisions.len() >= MAX_WAITING_DECISIONS {
            // The oldest is an order that never filled.
            let _oldest = self.decisions.pop_first();
        }
        self.decisions.insert(signal_id, intent_id);
    }

    /// A message to the diary was dropped: what is open now, and the day, may
    /// be incomplete, and their rows say so.
    pub fn on_records_lost(&mut self) {
        self.records_lost = true;
        for t in self.open.values_mut().flatten() {
            t.records_lost = true;
        }
    }

    /// The 1 s closing price of a contract. `true` when an open trade saw it.
    pub fn on_mark(&mut self, security_id: i64, segment_code: u8, price_paise: i64) -> bool {
        if price_paise <= 0 {
            return false;
        }
        let Some(list) = self.open.get_mut(&(security_id, segment_code)) else {
            return false;
        };
        for t in list {
            t.see(price_paise);
            t.last_mark_paise = Some(price_paise);
        }
        true
    }

    /// One paper fill: closes the strategy's oldest open trades on the other
    /// side first, then opens a trade with what is left of an entry.
    pub fn on_fill(&mut self, f: &PaperFill) {
        if f.qty <= 0 || f.price_paise <= 0 {
            // A fill without shares or a price is not a fill; never guessed.
            self.on_records_lost();
            return;
        }
        self.check_against_the_book(f);
        let intent = self
            .decisions
            .remove(&f.signal_id)
            .and_then(|i| i64::try_from(i).ok());
        let mut left = f.qty;
        let mut charges = f.charges_paise;
        let finished = self.close_oldest(f, &mut left, &mut charges);
        let totals = self.strategies.entry(f.strategy.clone()).or_default();
        totals.orders_filled = totals.orders_filled.saturating_add(1);
        for t in &finished {
            let gross = t.gross();
            totals.trades = totals.trades.saturating_add(1);
            totals.winners_gross += i64::from(gross > 0);
            totals.losers_gross += i64::from(gross < 0);
            totals.gross_paise = totals.gross_paise.saturating_add(gross);
            totals.charges_paise = add(totals.charges_paise, t.charges_paise);
        }
        if left > 0 && f.exit {
            totals.unmatched_exits = totals.unmatched_exits.saturating_add(1);
        }
        for t in &finished {
            self.push_closed(t, f);
        }
        if left > 0 {
            if f.exit {
                self.push_unmatched(f, left, charges);
            } else {
                self.open_trade(f, left, charges, intent);
            }
        }
    }

    /// Compares the open trades of this contract with what the paper book held
    /// just before `f`. They always agree unless a message was dropped or a
    /// restart lost one side. When they do not, the trades and the day say
    /// `records_lost`; trades the book held none of are written as `lost`,
    /// so this fill's price never becomes the result of a trade that was gone.
    fn check_against_the_book(&mut self, f: &PaperFill) {
        let Some(after) = f.book_shares_after else {
            return;
        };
        let before = after.saturating_sub(if f.buy { f.qty } else { -f.qty });
        let key = (f.security_id, f.segment_code);
        let mine = self.open.get(&key).map_or(0, |list| {
            list.iter()
                .fold(0_i64, |sum, t| sum.saturating_add(t.signed_held()))
        });
        if mine == before {
            return;
        }
        self.records_lost = true;
        for t in self.open.get_mut(&key).into_iter().flatten() {
            t.records_lost = true;
        }
        if mine.signum() == before.signum() {
            return;
        }
        let gone = self.open.remove(&key).unwrap_or_default();
        self.open_count = self.open_count.saturating_sub(gone.len());
        for t in &gone {
            let mut r = t.row(TradeState::Lost, f.ts_ist_nanos);
            r.reason = "not_in_the_paper_book".to_owned();
            self.push_row(r);
        }
    }

    /// Books `f` against the strategy's open trades on the other side, oldest
    /// first, and takes the finished ones out.
    fn close_oldest(
        &mut self,
        f: &PaperFill,
        left: &mut i64,
        charges: &mut Option<i64>,
    ) -> Vec<OpenTrade> {
        let key = (f.security_id, f.segment_code);
        let Some(list) = self.open.get_mut(&key) else {
            return Vec::new();
        };
        let mut finished = 0_usize;
        for t in list.iter_mut() {
            if *left == 0 {
                break;
            }
            if t.buy == f.buy || t.strategy != f.strategy {
                continue;
            }
            let take = t.held().min(*left);
            let share = take_charges(charges, take, *left);
            t.book_exit(f, take, share);
            *left -= take;
            finished += usize::from(t.held() == 0);
        }
        if finished == 0 {
            return Vec::new();
        }
        let (done, still): (Vec<OpenTrade>, Vec<OpenTrade>) = std::mem::take(list)
            .into_iter()
            .partition(|t| t.held() == 0);
        *list = still;
        if list.is_empty() {
            self.open.remove(&key);
        }
        self.open_count = self.open_count.saturating_sub(finished);
        done
    }

    fn push_closed(&mut self, t: &OpenTrade, f: &PaperFill) {
        let mut r = t.row(TradeState::Closed, f.ts_ist_nanos);
        r.closed_at_ist_nanos = Some(f.ts_ist_nanos);
        r.gross_paise = Some(t.gross());
        r.net_paise = t.charges_paise.map(|c| t.gross().saturating_sub(c));
        r.exit_ltp_paise = f.ltp_paise;
        r.reason = if !f.exit {
            "reversed_by_entry".to_owned()
        } else if f.reason.is_empty() {
            "strategy_exit".to_owned()
        } else {
            f.reason.clone()
        };
        self.push_row(r);
    }

    fn push_unmatched(&mut self, f: &PaperFill, qty: i64, charges: Option<i64>) {
        let mut r = StrategyTradeRow::blank(
            TradeState::UnmatchedExit,
            f.ts_ist_nanos,
            &f.strategy.name,
            f.strategy.version,
        );
        r.trade_id = f.signal_id;
        r.security_id = f.security_id;
        r.segment_code = Some(f.segment_code);
        r.symbol.clone_from(&f.symbol);
        // The side of the trade this exit belonged to.
        r.buy = Some(!f.buy);
        r.exit_order_ids.clone_from(&f.order_id);
        r.closed_at_ist_nanos = Some(f.ts_ist_nanos);
        r.qty_out = Some(qty);
        r.exit_value_paise = Some(mul(qty, f.price_paise));
        r.avg_exit_paise = Some(f.price_paise);
        r.charges_paise = charges;
        r.exit_ltp_paise = f.ltp_paise;
        r.reason = "no_open_trade_on_record".to_owned();
        self.push_row(r);
    }

    fn open_trade(&mut self, f: &PaperFill, qty: i64, charges: Option<i64>, intent: Option<i64>) {
        let t = OpenTrade {
            trade_id: f.signal_id,
            strategy: f.strategy.clone(),
            symbol: f.symbol.clone(),
            security_id: f.security_id,
            segment_code: f.segment_code,
            buy: f.buy,
            entry_order_id: f.order_id.clone(),
            entry_intent_id: intent,
            opened_at_ist_nanos: f.ts_ist_nanos,
            entry_ltp_paise: f.ltp_paise,
            qty_in: qty,
            qty_out: 0,
            entry_value_paise: mul(qty, f.price_paise),
            exit_value_paise: 0,
            charges_paise: charges,
            best_paise: f.price_paise,
            worst_paise: f.price_paise,
            last_mark_paise: None,
            exit_order_ids: String::new(),
            resumed: false,
            records_lost: false,
        };
        if self.open_count >= MAX_OPEN_TRADES {
            let mut r = t.row(TradeState::Lost, f.ts_ist_nanos);
            r.reason = "too_many_open_trades".to_owned();
            self.push_row(r);
            self.on_records_lost();
            return;
        }
        let r = t.row(TradeState::Open, f.ts_ist_nanos);
        self.insert_open(t);
        self.push_row(r);
    }

    fn insert_open(&mut self, t: OpenTrade) {
        self.open
            .entry((t.security_id, t.segment_code))
            .or_default()
            .push(t);
        self.open_count = self.open_count.saturating_add(1);
    }

    fn push_row(&mut self, r: StrategyTradeRow) {
        if self.unsaved.len() >= MAX_UNSAVED_ROWS {
            let _oldest = self.unsaved.pop_front();
            self.rows_lost = self.rows_lost.saturating_add(1);
        }
        self.unsaved.push_back(r);
    }

    /// Closes the day: every trade still open is written as `lost` (the paper
    /// book is emptied for the day, so it has no result), every strategy gets
    /// its day row, and a session day with no strategy gets one row saying so.
    /// Then an empty day `next_day` begins.
    pub fn end_day(&mut self, e: &EndOfDay) {
        let midnight = self.day.saturating_mul(NANOS_PER_DAY);
        let last_instant = midnight.saturating_add(NANOS_PER_DAY - 1);
        let ts = e.now_ist_nanos.clamp(midnight, last_instant);
        let mut open: Vec<OpenTrade> = std::mem::take(&mut self.open)
            .into_values()
            .flatten()
            .collect();
        open.sort_by_key(|t| t.trade_id);
        self.open_count = 0;
        let mut still_open: BTreeMap<StrategyId, i64> = BTreeMap::new();
        for t in &open {
            *still_open.entry(t.strategy.clone()).or_default() += 1;
            self.strategies.entry(t.strategy.clone()).or_default();
            let mut r = t.row(TradeState::Lost, ts);
            // Only part of the trade was priced, so it has no result.
            r.reason = if e.late {
                "app_stopped_while_open"
            } else {
                "open_at_daily_reset"
            }
            .to_owned();
            self.push_row(r);
        }
        let day_note = |unmatched: bool| {
            let mut n = notes(&[
                (self.records_lost, "records_lost"),
                (unmatched, "unmatched_exits"),
                (e.late, "written_at_next_start"),
            ]);
            if self.starts > 1 {
                if !n.is_empty() {
                    n.push(';');
                }
                n.push_str(&format!("app_starts={}", self.starts));
            }
            if let Some(up) = self.first_up_secs.filter(|s| *s > OPEN_SECS_OF_DAY) {
                if !n.is_empty() {
                    n.push(';');
                }
                n.push_str(&format!(
                    "app_up_from={:02}:{:02}",
                    up / 3_600,
                    up % 3_600 / 60
                ));
            }
            n
        };
        let idle: &str = if self.starts == 0 {
            "app_not_started"
        } else {
            &self.idle_reason
        };
        let mut rows: Vec<StrategyTradeRow> = Vec::with_capacity(self.strategies.len() + 1);
        for (id, t) in &self.strategies {
            if !idle.is_empty() && t.decisions == 0 && t.orders_filled == 0 {
                // Loaded, but it never ran: no zeros that read like a quiet day.
                let mut r =
                    StrategyTradeRow::blank(TradeState::NotRunning, midnight, &id.name, id.version);
                r.still_open = still_open.get(id).copied();
                r.reason = idle.to_owned();
                r.note = day_note(false);
                rows.push(r);
                continue;
            }
            let mut r = StrategyTradeRow::blank(TradeState::DayEnd, midnight, &id.name, id.version);
            r.decisions = Some(t.decisions);
            r.orders_filled = Some(t.orders_filled);
            r.trades = Some(t.trades);
            r.winners_gross = Some(t.winners_gross);
            r.losers_gross = Some(t.losers_gross);
            r.still_open = Some(still_open.get(id).copied().unwrap_or(0));
            r.gross_paise = Some(t.gross_paise);
            r.charges_paise = t.charges_paise;
            r.net_paise = t.charges_paise.map(|c| t.gross_paise.saturating_sub(c));
            r.reason = if idle.is_empty() && t.decisions == 0 {
                "no_decisions".to_owned()
            } else {
                idle.to_owned()
            };
            r.note = day_note(t.unmatched_exits > 0);
            rows.push(r);
        }
        if rows.is_empty() && e.session_day {
            let mut r = StrategyTradeRow::blank(TradeState::NotRunning, midnight, "", 0);
            r.reason = if idle.is_empty() {
                "no_strategy_loaded".to_owned()
            } else {
                idle.to_owned()
            };
            r.note = day_note(false);
            rows.push(r);
        }
        for r in rows {
            self.push_row(r);
        }
        self.strategies.clear();
        self.decisions.clear();
        self.records_lost = false;
        self.starts = 0;
        self.first_up_secs = None;
        self.day = e.next_day;
    }
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
