//! Restarting while a paper trade is open (`[live_fill] restart_safe`, OFF by
//! default).
//!
//! The order runtime restores its paper book from the safety file; the paper
//! chain used to start from nothing, so it refused to close what the book
//! still held. With the switch on:
//!
//! 1. the runtime hands the chain what it holds ([`Handback`]), so exits and
//!    price marks work at once;
//! 2. no new entry goes out until today's `live_order_events` fills add up to
//!    the restored book ([`compare`]); a book that differs keeps entries
//!    blocked, an exit is never blocked by it;
//! 3. each held trade gets the stop and target its entry was decided with
//!    ([`parse_note`]), and the stored ticks since the entry say whether one
//!    of them was passed meanwhile ([`Seen`]);
//! 4. orders the old process never finished get one closing row, and a lost
//!    exit is handed to the chain to send again: one with no last row, one a
//!    clean stop cut off ([`PROCESS_SHUTDOWN`]), and one an earlier start
//!    promised and never got filled ([`owed_keep`]).
//!
//! Everything here runs once per start (or at a daily reset), never per tick:
//! O(today's order rows) plus one QuestDB read each of `ticks` and
//! `tick_quotes` per held trade, which scans every instrument's rows since
//! the entry on the server (`security_id` is not indexed). PAPER ONLY.
//!
//! # What it cannot see
//!
//! No packet is captured while the app is down. A stop touched in that hole
//! is found only if the price is still beyond it, or if it set a new low or
//! high of the DAY (the vendor sends the day's low and high with every
//! packet). Prices still in a spill file are not in the tables: the chain
//! judges the ones it saw itself since the start, and `look_back` names a
//! trade whose earlier ones may still be on disk. On a day whose `tick_quotes`
//! rows are kept in the raw recording only, it says so too. Trails, break-even moves
//! and time exits are not kept here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::audit_spill::AuditSpillTable;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LIVE_ORDER_EVENTS_SYMBOL_NA, LiveOrderEvent, LiveOrderEventKind,
    LiveOrderMode, LiveOrderSide,
};
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_storage::off_worker::off_worker;
use tickvault_storage::raw_only::{RawOnlyTable, kept_since};
use tickvault_storage::tick_persistence::TICK_SPILL_DIR;
use tickvault_storage::tick_quotes_persistence::TICK_QUOTES_TABLE;
use tickvault_storage::tick_spill_replay::list_spill_files;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::strike_rule::ContractRule;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tickvault_trading::safety_state::{SafetyLoadOutcome, TradingSafetyState, load_safety_state};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::live_fill::event_loss::note_event_row_dropped;
use crate::live_fill_report::recheck::ts_text;
use crate::live_fill_report::rows::{self, EventRow};

/// Entry refusal: the restored book is not yet checked against today's rows.
pub const REASON_WAITING: &str = "restart_check_waiting";
/// Entry refusal: the restored book does not match today's fill rows.
pub const REASON_BOOK_DIFFERS: &str = "restart_book_differs";
/// Entry refusal: this instrument still holds a trade from before the restart.
pub const REASON_TRADE_OPEN: &str = "restart_trade_still_open";
/// Entry refusal: a held trade was opened by another recipe or version.
pub const REASON_OTHER_VERSION: &str = "restart_trade_of_other_version";
/// Entry refusal: a held contract is not in today's list, so nothing prices it.
pub const REASON_UNLISTED: &str = "restart_trade_not_listed";
/// Entry refusal: the contract is watched only because it is held.
pub const REASON_HELD_ONLY: &str = "restart_held_contract_only";
/// Reject reason of an order the old process never finished. The daily report
/// counts it as `orphaned_by_restart`.
pub const REASON_LOST: &str = "lost_in_restart";
/// How the Reject reason of an order a clean stop cut off ends: the chain's
/// `skip:process_shutdown` and the runtime's `<refusal>;process_shutdown`.
pub const PROCESS_SHUTDOWN: &str = "process_shutdown";
/// How the note of an exit the chain owes after a restart starts.
const RESENT_NOTE: &str = "restart:";

/// How long a book that differs, or an unfinished order, may still be rows on
/// their way (a spill file, the database's own queue) before it counts.
pub const SETTLE_SECS: u64 = 90;
const POLL_FAST_SECS: u64 = 10;
const POLL_SLOW_SECS: u64 = 60;
/// How long to wait for a tick received after the start before the look-back
/// is judged on what there is.
const LOOK_BACK_WAIT_SECS: u64 = 120;
const LOOK_BACK_QUERY_TIMEOUT_SECS: u64 = 30;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// One open paper position of the restored book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldPosition {
    pub key: InstrumentKey,
    /// Signed shares.
    pub net_shares: i64,
    pub avg_paise: Option<i64>,
}

/// Why the chain owes an exit on a trade it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwedWhy {
    /// The price is beyond the stop now.
    Stop,
    /// The price is beyond the target now.
    Target,
    /// The stop was passed between the entry and this start's check.
    MissedStop,
    /// The target was passed between the entry and this start's check.
    MissedTarget,
    /// The old process decided an exit and never finished it.
    LostExit,
    /// The strategy asked after the restart and its candle was refused.
    StrategyExit,
    /// The exit watch's square-off time came.
    SquareOff,
}

impl OwedWhy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Target => "target",
            Self::MissedStop => "missed_during_restart_stop",
            Self::MissedTarget => "missed_during_restart_target",
            Self::LostExit => "lost_exit",
            Self::StrategyExit => "strategy_exit",
            Self::SquareOff => "square_off",
        }
    }

    /// Whether the exit always closes the whole trade.
    fn closes_all(why: &str) -> bool {
        [
            Self::Stop,
            Self::Target,
            Self::MissedStop,
            Self::MissedTarget,
            Self::SquareOff,
        ]
        .iter()
        .any(|w| w.as_str() == why)
    }

    pub(crate) const fn missed(self) -> Self {
        match self {
            Self::Stop => Self::MissedStop,
            Self::Target => Self::MissedTarget,
            other => other,
        }
    }
}

/// The contract terms an entry was priced with, from its Decision row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractTerms {
    pub tick_paise: i64,
    pub lot_size: u32,
    pub symbol: String,
}

/// What today's rows say about one held trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeLevels {
    pub key: InstrumentKey,
    pub stop_paise: Option<i64>,
    pub target_paise: Option<i64>,
    /// An exit owed at once, and the shares that should remain after it.
    pub owed: Option<(OwedWhy, i64)>,
    /// The recipe and version that opened it, when its rows were found.
    pub opened_by: Option<(String, i64)>,
    /// For a held contract that is no longer in the day's list.
    pub contract: Option<ContractTerms>,
    /// The underlying and rule that chose the contract, when a rule did.
    pub by_rule: Option<(InstrumentKey, ContractRule)>,
}

/// Whether the chain may take new entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EntryGate {
    #[default]
    Open,
    Refuse(&'static str),
}

/// What the start-up check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub gate: EntryGate,
    pub trades: Vec<TradeLevels>,
}

/// One message for the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandbackMsg {
    /// The restored book. Always first; entries wait for a [`Verdict`].
    Positions(Vec<HeldPosition>),
    Verdict(Verdict),
}

#[derive(Debug, Default)]
struct Mailbox {
    run: u64,
    queue: Vec<HandbackMsg>,
}

/// The start-up mailbox from the order runtime to the chain thread: a few
/// messages per start. The chain reads one atomic per pass and takes the lock
/// only when something was pushed.
#[derive(Debug, Default)]
pub struct Handback {
    pushed: AtomicU64,
    mailbox: Mutex<Mailbox>,
}

impl Handback {
    /// A new start of the order runtime: forgets anything unread and hands
    /// over the restored book. Returns the run its verdict must name.
    pub fn begin_run(&self, held: Vec<HeldPosition>) -> u64 {
        let mut m = self.mailbox.lock().unwrap_or_else(PoisonError::into_inner);
        m.run = m.run.wrapping_add(1);
        m.queue.clear();
        m.queue.push(HandbackMsg::Positions(held));
        self.pushed.fetch_add(1, Ordering::Release);
        m.run
    }

    /// Hands over a verdict; `false` when a newer run has begun.
    pub fn publish(&self, run: u64, verdict: Verdict) -> bool {
        let mut m = self.mailbox.lock().unwrap_or_else(PoisonError::into_inner);
        if m.run != run {
            return false;
        }
        m.queue.push(HandbackMsg::Verdict(verdict));
        self.pushed.fetch_add(1, Ordering::Release);
        true
    }

    /// Messages pushed so far. One Acquire load.
    #[must_use]
    pub fn pushed(&self) -> u64 {
        self.pushed.load(Ordering::Acquire)
    }

    /// Takes every unread message, oldest first.
    #[must_use]
    pub fn take(&self) -> Vec<HandbackMsg> {
        std::mem::take(
            &mut self
                .mailbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queue,
        )
    }
}

static CURRENT: Mutex<Option<Arc<Handback>>> = Mutex::new(None);

/// Makes `h` the process's mailbox (the chain's start, once). Cold.
pub fn install_handback(h: Arc<Handback>) {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = Some(h);
}

/// The chain's mailbox, or `None` when no chain runs with the switch on.
#[must_use]
pub fn current_handback() -> Option<Arc<Handback>> {
    CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// ---------------------------------------------------------------------------
// The day's universe
// ---------------------------------------------------------------------------

/// The contracts `state` still holds that are not in `universe`. None from a
/// file the order runtime will not restore on IST day `today`: it restores one
/// saved since the last daily reset, which on any day is that day's or the
/// day before's. O(held × universe), once per start.
#[must_use]
pub fn held_outside(
    state: &TradingSafetyState,
    universe: &[InstrumentKey],
    today: i64,
) -> Vec<InstrumentKey> {
    if state.reset_epoch < today.saturating_sub(1) {
        return Vec::new();
    }
    state
        .risk
        .positions
        .iter()
        .filter(|p| p.info.net_lots != 0)
        .map(|p| InstrumentKey {
            security_id: p.security_id,
            exchange_segment: p.exchange_segment.binary_code(),
        })
        .filter(|k| !universe.contains(k))
        .collect()
}

/// [`held_outside`] of the safety file at `path`; none when it cannot be read
/// (the runtime then halts, or starts with an empty book). One small file
/// read, once per start.
#[must_use]
pub fn load_held_outside(
    universe: &[InstrumentKey],
    path: &Path,
    now_ist_ns: i64,
) -> Vec<InstrumentKey> {
    match off_worker(|| load_safety_state(path)) {
        SafetyLoadOutcome::Loaded(state) => held_outside(&state, universe, ist_day(now_ist_ns)),
        SafetyLoadOutcome::Absent | SafetyLoadOutcome::Corrupt { .. } => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// The note on a Decision row
// ---------------------------------------------------------------------------

/// What a Decision row's note says about its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderNote {
    Entry {
        stop_paise: Option<i64>,
        target_paise: Option<i64>,
    },
    Exit,
    /// No note, or one this build does not know: never guessed.
    Unknown,
}

/// The note of an entry's Decision row.
#[must_use]
pub fn entry_note(stop: f64, target: f64, intent_id: u64) -> String {
    format!("stop={stop};target={target};intent={intent_id}")
}

/// The note of an exit's Decision row: the strategy's own, or one the chain
/// owed after a restart.
#[must_use]
pub fn exit_note(owed: Option<OwedWhy>, intent_id: u64) -> String {
    match owed {
        Some(w) => format!("{RESENT_NOTE}{}", w.as_str()),
        None => format!("strategy;intent={intent_id}"),
    }
}

/// Reads a note back. A level that is not a positive price reads as none.
#[must_use]
pub fn parse_note(reason: Option<&str>) -> OrderNote {
    let Some(text) = reason else {
        return OrderNote::Unknown;
    };
    if text.starts_with("strategy;") || text.starts_with(RESENT_NOTE) {
        return OrderNote::Exit;
    }
    if !text.starts_with("stop=") {
        return OrderNote::Unknown;
    }
    let level = |name: &str| {
        text.split(';')
            .find_map(|part| part.strip_prefix(name))
            .and_then(|v| v.parse::<f64>().ok())
            .and_then(|v| rupees_to_paise(v).ok())
    };
    OrderNote::Entry {
        stop_paise: level("stop="),
        target_paise: level("target="),
    }
}

/// What a Decision row says about the rule that chose its contract. The
/// underlying is written only with the restart switch on, and right behind
/// the rule, so a cut note loses both and never half of one.
#[must_use]
pub fn rule_note(rule: ContractRule, underlying: Option<InstrumentKey>) -> String {
    match underlying {
        Some(u) => format!(
            "rule={rule};under={}/{};",
            u.security_id, u.exchange_segment
        ),
        None => format!("rule={rule};"),
    }
}

/// Reads [`rule_note`] back; `None` when either half is missing or unreadable.
#[must_use]
pub fn parse_rule_note(reason: Option<&str>) -> Option<(InstrumentKey, ContractRule)> {
    let mut parts = reason?.split(';');
    let rule = parts.find_map(|p| p.strip_prefix("rule="))?;
    let (id, segment) = parts.next()?.strip_prefix("under=")?.split_once('/')?;
    // Another part follows, so the segment was not cut short.
    parts.next()?;
    let key = InstrumentKey {
        security_id: id.parse().ok()?,
        exchange_segment: segment.parse().ok()?,
    };
    Some((key, ContractRule::parse(rule).ok()?))
}

// ---------------------------------------------------------------------------
// Today's rows against the restored book
// ---------------------------------------------------------------------------

/// The order that opened a trade still open in today's rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeRecord {
    pub signal_id: i64,
    /// The next free `seq` of that signal.
    pub next_seq: i64,
    pub recipe: String,
    pub recipe_version: i64,
    pub symbol: String,
    /// When the levels below were given: the fill of the newest order that
    /// carried one. Prices before it say nothing about them.
    pub levels_since_ns: i64,
    pub stop_paise: Option<i64>,
    pub target_paise: Option<i64>,
    pub contract: Option<ContractTerms>,
    pub by_rule: Option<(InstrumentKey, ContractRule)>,
}

/// An order decided before the restart with no fill, reject or cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostOrder {
    pub decision: EventRow,
    pub next_seq: i64,
    pub note: OrderNote,
}

/// Today's order rows, added up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayRecords {
    /// Signed shares per instrument, from the Fill rows.
    pub net: BTreeMap<InstrumentKey, i64>,
    pub open: BTreeMap<InstrumentKey, TradeRecord>,
    pub lost: Vec<LostOrder>,
    /// Shares that should remain of an open trade after the exits earlier
    /// processes asked for and never finished; see [`owed_keep`].
    pub owed_keep: BTreeMap<InstrumentKey, i64>,
    /// Fill rows whose instrument, side or quantity could not be read.
    pub unreadable: usize,
}

fn segment_from_text(text: &str) -> Option<ExchangeSegment> {
    tickvault_common::segment::segment_str_to_code(text).and_then(ExchangeSegment::from_byte)
}

fn key_of(r: &EventRow) -> Option<InstrumentKey> {
    Some(InstrumentKey {
        security_id: u64::try_from(r.security_id).ok()?,
        exchange_segment: segment_from_text(&r.segment)?.binary_code(),
    })
}

/// The tick and lot size a Decision row was priced with; `None` when either is
/// missing or not positive, never a guess.
fn terms_of(d: &EventRow) -> Option<ContractTerms> {
    Some(ContractTerms {
        tick_paise: d.tick_paise.filter(|t| *t > 0)?,
        lot_size: d
            .lot_size
            .and_then(|l| u32::try_from(l).ok())
            .filter(|l| *l > 0)?,
        symbol: d.symbol.clone(),
    })
}

fn signed_qty(side: &str, qty: i64) -> Option<i64> {
    match side {
        _ if qty <= 0 => None,
        "BUY" => Some(qty),
        "SELL" => Some(-qty),
        _ => None,
    }
}

/// Whether a Reject reason says the process stopped under the order, not that
/// the order was refused: a clean stop, or a later start's closing row.
fn cut_by_a_stop(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r == REASON_LOST || r.ends_with(PROCESS_SHUTDOWN))
}

/// The shares that should remain of the open trade `t` (`net` signed shares
/// now) after the exits asked for since it opened and never finished, or
/// `None` when none is owed. `cut_at(signal)` is when a stop cut that order
/// off (`i64::MAX`: it has no last row at all), `None` for one that ended.
///
/// * A strategy's exit counts when a stop cut it off, less what later exits of
///   the trade closed: those a start sent again for it, and any after the row
///   that closed it.
/// * One a start sent again (note `restart:`) was asked until the trade was
///   closed, so it counts whatever its last row says.
///
/// O(exits x exit fills of the trade); cold.
fn owed_keep(
    (key, t): (InstrumentKey, &TradeRecord),
    net: i64,
    decisions: &BTreeMap<i64, &EventRow>,
    fills: &[&EventRow],
    cut_at: impl Fn(i64) -> Option<i64>,
) -> Option<i64> {
    // The shares an exit row of this trade closes.
    let closes = |r: &EventRow, qty: i64| {
        signed_qty(&r.side, qty)
            .filter(|q| q.signum() == -net.signum() && key_of(r) == Some(key))
            .map(i64::saturating_abs)
    };
    let resent = |signal: i64| {
        decisions
            .get(&signal)
            .and_then(|d| d.reason.as_deref()?.strip_prefix(RESENT_NOTE))
            .map(|rest| rest.split(';').next().unwrap_or(rest))
    };
    let closed: Vec<(i64, i64, i64)> = fills
        .iter()
        .filter(|f| f.signal_id > t.signal_id)
        .filter_map(|f| Some((f.signal_id, f.ts_ns, closes(f, f.fill_qty?)?)))
        .collect();
    let size = net.saturating_abs();
    let mut keep = size;
    let mut lost = 0i64;
    for (signal, d) in decisions.range(t.signal_id.saturating_add(1)..) {
        if parse_note(d.reason.as_deref()) != OrderNote::Exit || key_of(d) != Some(key) {
            continue;
        }
        let why = resent(*signal);
        if why.is_some_and(OwedWhy::closes_all) {
            keep = 0;
            continue;
        }
        let Some(qty) = closes(d, d.qty) else {
            continue; // refused before its size was known
        };
        if why.is_some() {
            let since = closed.iter().filter(|c| c.1 > d.ts_ns);
            let held_then = since.fold(size, |a, c| a.saturating_add(c.2));
            keep = keep.min(held_then.saturating_sub(qty).max(0));
        } else if let Some(cut) = cut_at(*signal) {
            let done = closed
                .iter()
                .filter(|c| c.1 > cut || (c.0 > *signal && resent(c.0).is_some()))
                .fold(0i64, |a, c| a.saturating_add(c.2));
            lost = lost.saturating_add(qty.saturating_sub(done).max(0));
        }
    }
    keep = keep.min(size.saturating_sub(lost).max(0));
    (keep < size).then_some(keep)
}

/// Adds up the day's rows. Fills and decisions stamped after `upto_ns` belong
/// to the process that is starting and are left out. O(rows log rows).
#[must_use]
pub fn read_records(rows: &[EventRow], upto_ns: i64) -> DayRecords {
    let mut decisions: BTreeMap<i64, &EventRow> = BTreeMap::new();
    let mut last_seq: BTreeMap<i64, i64> = BTreeMap::new();
    let mut finished: BTreeSet<i64> = BTreeSet::new();
    let mut filled_signals: HashSet<i64> = HashSet::new();
    let mut cut: BTreeMap<i64, i64> = BTreeMap::new();
    let mut fills: Vec<&EventRow> = Vec::new();
    for r in rows {
        let seq = last_seq.entry(r.signal_id).or_insert(r.seq);
        *seq = (*seq).max(r.seq);
        match r.event.as_str() {
            "decision" if r.ts_ns <= upto_ns => {
                decisions.insert(r.signal_id, r);
            }
            "fill" => {
                finished.insert(r.signal_id);
                if r.ts_ns <= upto_ns {
                    filled_signals.insert(r.signal_id);
                    fills.push(r);
                }
            }
            "reject" | "cancel" => {
                finished.insert(r.signal_id);
                if r.event == "reject" && cut_by_a_stop(r.reason.as_deref()) {
                    cut.insert(r.signal_id, r.ts_ns);
                }
            }
            _ => {}
        }
    }
    fills.sort_by_key(|r| (r.ts_ns, r.signal_id, r.seq));
    let next_seq = |signal: i64| {
        last_seq
            .get(&signal)
            .copied()
            .unwrap_or(0)
            .saturating_add(1)
    };
    let mut out = DayRecords::default();
    for &f in &fills {
        let qty = f.fill_qty.and_then(|q| signed_qty(&f.side, q));
        let (Some(key), Some(q)) = (key_of(f), qty) else {
            out.unreadable += 1;
            continue;
        };
        let net = out.net.entry(key).or_insert(0);
        let before = *net;
        let after = before.saturating_add(q);
        *net = after;
        if after == 0 {
            out.open.remove(&key);
            continue;
        }
        let opened = before.signum() != after.signum();
        if !opened && q.signum() != after.signum() {
            continue; // a part exit
        }
        let decision = decisions.get(&f.signal_id).copied();
        let (stop, target) = match parse_note(decision.and_then(|d| d.reason.as_deref())) {
            OrderNote::Entry {
                stop_paise,
                target_paise,
            } => (stop_paise, target_paise),
            OrderNote::Exit | OrderNote::Unknown => (None, None),
        };
        if opened {
            out.open.insert(
                key,
                TradeRecord {
                    signal_id: f.signal_id,
                    next_seq: next_seq(f.signal_id),
                    recipe: f.recipe.clone(),
                    recipe_version: f.recipe_version,
                    symbol: f.symbol.clone(),
                    levels_since_ns: f.ts_ns,
                    stop_paise: stop,
                    target_paise: target,
                    contract: decision.and_then(terms_of),
                    by_rule: parse_rule_note(decision.and_then(|d| d.reason.as_deref())),
                },
            );
        } else if let Some(t) = out.open.get_mut(&key) {
            // Added to: the newest levels given are the ones that stand.
            if stop.is_some() || target.is_some() {
                t.levels_since_ns = f.ts_ns;
            }
            t.stop_paise = stop.or(t.stop_paise);
            t.target_paise = target.or(t.target_paise);
        }
    }
    let cut_at = |signal: i64| match cut.get(&signal) {
        // Its Fill row came later than its closing row: it did end.
        Some(_) if filled_signals.contains(&signal) => None,
        Some(at) => Some(*at),
        None => (!finished.contains(&signal)).then_some(i64::MAX),
    };
    for (key, t) in &out.open {
        let net = out.net.get(key).copied().unwrap_or(0);
        if let Some(keep) = owed_keep((*key, t), net, &decisions, &fills, cut_at) {
            out.owed_keep.insert(*key, keep);
        }
    }
    out.lost = decisions
        .into_iter()
        .filter(|(signal, _)| !finished.contains(signal))
        .map(|(signal, d)| LostOrder {
            decision: d.clone(),
            next_seq: next_seq(signal),
            note: parse_note(d.reason.as_deref()),
        })
        .collect();
    out
}

/// Whether the day's fills add up to the restored book.
///
/// # Errors
/// The first difference, in words.
pub fn compare(held: &[HeldPosition], rec: &DayRecords) -> Result<(), String> {
    if rec.unreadable > 0 {
        return Err(format!("{} fill rows could not be read", rec.unreadable));
    }
    let book: BTreeMap<InstrumentKey, i64> = held
        .iter()
        .filter(|h| h.net_shares != 0)
        .map(|h| (h.key, h.net_shares))
        .collect();
    let keys: BTreeSet<InstrumentKey> = book.keys().chain(rec.net.keys()).copied().collect();
    for k in keys {
        let b = book.get(&k).copied().unwrap_or(0);
        let r = rec.net.get(&k).copied().unwrap_or(0);
        if b != r {
            return Err(format!(
                "instrument {} segment {}: the book holds {b} shares, the fill rows add up to {r}",
                k.security_id, k.exchange_segment
            ));
        }
    }
    Ok(())
}

/// The order that opened the trade `h` still holds: from today's Fill rows
/// when they hold the same direction. Else the newest entry on that contract
/// and side with no last row: a process killed right after it booked a fill
/// has the shares in its book and no Fill row. O(lost), one clone.
#[must_use]
fn trade_of(h: &HeldPosition, rec: &DayRecords) -> Option<TradeRecord> {
    let way = h.net_shares.signum();
    let same_way = rec.net.get(&h.key).is_some_and(|n| n.signum() == way);
    if let Some(t) = rec.open.get(&h.key).filter(|_| same_way) {
        return Some(t.clone());
    }
    rec.lost.iter().rev().find_map(|l| {
        let d = &l.decision;
        let OrderNote::Entry {
            stop_paise,
            target_paise,
        } = l.note
        else {
            return None;
        };
        if key_of(d) != Some(h.key) || signed_qty(&d.side, d.qty)?.signum() != way {
            return None;
        }
        Some(TradeRecord {
            signal_id: d.signal_id,
            next_seq: l.next_seq,
            recipe: d.recipe.clone(),
            recipe_version: d.recipe_version,
            symbol: d.symbol.clone(),
            levels_since_ns: d.ts_ns,
            stop_paise,
            target_paise,
            contract: terms_of(d),
            by_rule: parse_rule_note(d.reason.as_deref()),
        })
    })
}

/// The levels of every held trade whose opening order is known
/// ([`trade_of`]), and an owed exit for the exits of THIS trade earlier
/// processes never finished (decided after the order that opened it: signal
/// ids rise with time across starts). An exit is owed only when the trade's
/// own rows add up to the book, whatever the other instruments say.
/// O(held × lost).
#[must_use]
pub fn levels_for(held: &[HeldPosition], rec: &DayRecords) -> Vec<TradeLevels> {
    held.iter()
        .filter(|h| h.net_shares != 0)
        .map(|h| {
            let t = trade_of(h, rec);
            let agrees = rec.unreadable == 0 && rec.net.get(&h.key) == Some(&h.net_shares);
            let owed = rec.owed_keep.get(&h.key).filter(|_| agrees);
            TradeLevels {
                key: h.key,
                stop_paise: t.as_ref().and_then(|t| t.stop_paise),
                target_paise: t.as_ref().and_then(|t| t.target_paise),
                owed: owed.map(|keep| (OwedWhy::LostExit, *keep)),
                opened_by: t.as_ref().map(|t| (t.recipe.clone(), t.recipe_version)),
                contract: t.as_ref().and_then(|t| t.contract.clone()),
                by_rule: t.as_ref().and_then(|t| t.by_rule),
            }
        })
        .collect()
}

/// What one read of the day's rows came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The book matches and nothing is still on its way.
    Ready(Box<DayRecords>),
    /// Not yet: why, and the rows read.
    Wait(String, Option<Box<DayRecords>>),
}

/// Judges one read taken `settled_secs` into the wait for late rows
/// ([`SettleClock`]). An order with no last row counts as lost only after
/// [`SETTLE_SECS`]: its row may still be in a spill file. O(rows log rows).
#[must_use]
pub fn judge(
    rows: &[EventRow],
    held: &[HeldPosition],
    boot_ist_ns: i64,
    settled_secs: u64,
) -> Step {
    let rec = Box::new(read_records(rows, boot_ist_ns));
    if let Err(why) = compare(held, &rec) {
        return Step::Wait(why, Some(rec));
    }
    if !rec.lost.is_empty() && settled_secs < SETTLE_SECS {
        return Step::Wait("order rows may still be on their way".to_owned(), Some(rec));
    }
    Step::Ready(rec)
}

/// The wait for late rows: from the first read that worked, and again from
/// each read made while order rows still wait on disk. Counted from the start
/// of the process, a database down for longer than the wait made its first
/// good read look settled, and orders whose fills were still in a spill file
/// were written down as lost.
#[derive(Debug, Default)]
struct SettleClock(Option<tokio::time::Instant>);

impl SettleClock {
    /// One good read begun at `now`: the seconds waited so far. O(1).
    fn on_read(&mut self, now: tokio::time::Instant, rows_on_disk: bool) -> u64 {
        let from = match self.0 {
            Some(from) if !rows_on_disk => from,
            _ => now,
        };
        self.0 = Some(from);
        now.saturating_duration_since(from).as_secs()
    }
}

/// Seconds until the next read: slow once [`SETTLE_SECS`] of the start are
/// over, except while late rows are still given their wait (`settled_secs`,
/// [`SettleClock`]) and none of them is on disk any more. O(1).
const fn next_read_secs(age_secs: u64, settled_secs: u64, rows_on_disk: bool) -> u64 {
    if age_secs >= SETTLE_SECS && (settled_secs >= SETTLE_SECS || rows_on_disk) {
        POLL_SLOW_SECS
    } else {
        POLL_FAST_SECS
    }
}

/// What the check does after one read.
#[derive(Debug, PartialEq, Eq)]
enum Act {
    Wait,
    Finish(Box<DayRecords>),
    /// Entries stay blocked; the chain gets what the rows give so far.
    Tell {
        rec: Box<DayRecords>,
        matched: bool,
        /// Set once per start: why the book and the rows differ.
        differs: Option<String>,
    },
}

/// What this start's check has told so far.
#[derive(Debug, Default)]
struct Told {
    differs: bool,
    levels: Option<Vec<TradeLevels>>,
}

impl Told {
    /// Judges one step taken `age_secs` after the start. Past [`SETTLE_SECS`]
    /// a difference is told once, and the levels again whenever a later read
    /// gives other ones: a trade whose rows came back keeps its stop although
    /// another trade never agrees. O(held × lost).
    fn next(&mut self, step: Step, held: &[HeldPosition], age_secs: u64) -> Act {
        let (why, rec) = match step {
            Step::Ready(rec) => return Act::Finish(rec),
            Step::Wait(why, rec) => (why, rec),
        };
        if age_secs < SETTLE_SECS || (rec.is_none() && self.levels.is_some()) {
            return Act::Wait;
        }
        let matched = rec.as_ref().is_some_and(|r| compare(held, r).is_ok());
        let rec = rec.unwrap_or_default();
        let levels = levels_for(held, &rec);
        let differs = (!matched && !self.differs).then_some(why);
        let told = self.levels.as_deref().unwrap_or_default();
        if differs.is_none() && told == levels {
            return Act::Wait;
        }
        self.differs |= !matched;
        self.levels = Some(levels);
        Act::Tell {
            rec,
            matched,
            differs,
        }
    }
}

// ---------------------------------------------------------------------------
// Was a stop or target passed meanwhile?
// ---------------------------------------------------------------------------

/// The level a price range `[low, high]` passed, the stop first when it
/// passed both (the order is not known, so the worse one is taken). O(1).
#[must_use]
pub fn passed(
    long: bool,
    (stop, target): (Option<i64>, Option<i64>),
    (low, high): (Option<i64>, Option<i64>),
) -> Option<OwedWhy> {
    let reached = |level: Option<i64>, downwards: bool| match (level, low, high) {
        (Some(l), Some(lo), _) if downwards => lo <= l,
        (Some(l), _, Some(hi)) if !downwards => hi >= l,
        _ => false,
    };
    if reached(stop, long) {
        Some(OwedWhy::Stop)
    } else if reached(target, !long) {
        Some(OwedWhy::Target)
    } else {
        None
    }
}

/// The day's low and high as the vendor sent them with each packet since a
/// moment: the first and the furthest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DayRange {
    first_low: Option<i64>,
    min_low: Option<i64>,
    first_high: Option<i64>,
    max_high: Option<i64>,
}

impl DayRange {
    /// The day low and high set after that moment: only one beyond the first
    /// seen proves the price was there since.
    fn moved(&self) -> (Option<i64>, Option<i64>) {
        (
            self.min_low
                .filter(|now| self.first_low.is_some_and(|first| *now < first)),
            self.max_high
                .filter(|now| self.first_high.is_some_and(|first| *now > first)),
        )
    }
}

fn lowest(all: impl IntoIterator<Item = Option<i64>>) -> Option<i64> {
    all.into_iter().flatten().min()
}

fn highest(all: impl IntoIterator<Item = Option<i64>>) -> Option<i64> {
    all.into_iter().flatten().max()
}

/// The price range one instrument is known to have traded in since a moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    pub low_paise: Option<i64>,
    pub high_paise: Option<i64>,
    /// Second of the newest row, IST epoch seconds.
    pub newest_secs: Option<i64>,
    day: DayRange,
}

impl Seen {
    /// Both ranges of one instrument since the same moment, read from two
    /// tables. The day's low only falls, so of the two first ones the higher
    /// was the day's low at some time since that moment, and one below it was
    /// set after (the high mirrored).
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        let day = DayRange {
            first_low: highest([self.day.first_low, other.day.first_low]),
            min_low: lowest([self.day.min_low, other.day.min_low]),
            first_high: lowest([self.day.first_high, other.day.first_high]),
            max_high: highest([self.day.max_high, other.day.max_high]),
        };
        let (new_low, new_high) = day.moved();
        Self {
            low_paise: lowest([self.low_paise, other.low_paise, new_low]),
            high_paise: highest([self.high_paise, other.high_paise, new_high]),
            newest_secs: highest([self.newest_secs, other.newest_secs]),
            day,
        }
    }
}

/// The look-back query over `ticks` after `from_secs`. Besides the traded
/// prices it reads the day's low and high the vendor sends with each packet:
/// when they moved after the first of these ticks, the price was there, even
/// while the app was down. Pure.
#[must_use]
pub fn look_back_sql(security_id: u64, segment: ExchangeSegment, from_secs: i64) -> String {
    format!(
        "SELECT min(ltp), max(ltp), first(low), min(low), first(high), max(high), max(ts) \
         FROM ticks WHERE security_id = {security_id} AND segment = '{}' AND feed = 'dhan' \
         AND ts > '{}'",
        segment.as_str(),
        ts_text(from_secs)
    )
}

/// The same over `tick_quotes`, where a packet goes whose trade is more than
/// 2 s old when it arrives: for an option that trades rarely, all of them. `ts`
/// there is the arrival, so its price counts only when the trade itself was
/// after `from_secs`; the day's low and high count as they came. Pure.
#[must_use]
pub fn look_back_quotes_sql(security_id: u64, segment: ExchangeSegment, from_secs: i64) -> String {
    let from = ts_text(from_secs);
    let traded = format!("CASE WHEN exchange_timestamp > '{from}' THEN ltp END");
    format!(
        "SELECT min({traded}), max({traded}), first(low), min(low), first(high), max(high), \
         max(ts) FROM {TICK_QUOTES_TABLE} WHERE security_id = {security_id} \
         AND segment = '{}' AND feed = 'dhan' AND ts > '{from}'",
        segment.as_str()
    )
}

/// Reads the reply of [`look_back_sql`] or [`look_back_quotes_sql`]. No tick
/// gives an empty range.
///
/// # Errors
/// The body is not the reply of that query.
pub fn parse_look_back(body: &str) -> Result<Seen, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "the reply is not JSON".to_owned())?;
    let row = v
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .and_then(|d| d.first())
        .and_then(serde_json::Value::as_array)
        .filter(|c| c.len() == 7)
        .ok_or_else(|| "the reply has no seven-column row".to_owned())?;
    let paise = |i: usize| {
        row.get(i)
            .and_then(serde_json::Value::as_f64)
            .and_then(|p| rupees_to_paise(p).ok())
    };
    let day = DayRange {
        first_low: paise(2),
        min_low: paise(3),
        first_high: paise(4),
        max_high: paise(5),
    };
    let (new_low, new_high) = day.moved();
    Ok(Seen {
        low_paise: lowest([paise(0), new_low]),
        high_paise: highest([paise(1), new_high]),
        day,
        newest_secs: row
            .get(6)
            .and_then(rows::parse_ts_nanos)
            .map(|n| n.div_euclid(NANOS_PER_SEC)),
    })
}

async fn read_look_back(exec_url: &str, sql: &str) -> Result<Seen, String> {
    let client = tickvault_storage::http_client::shared_probe_client()
        .map_err(|e| format!("client: {e}"))?;
    let limit = Duration::from_secs(LOOK_BACK_QUERY_TIMEOUT_SECS);
    let read = async {
        let resp = client
            .get(exec_url)
            .timeout(limit)
            .query(&[("query", sql)])
            .send()
            .await
            .map_err(|e| format!("request: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("status {status}"));
        }
        resp.text().await.map_err(|e| format!("body: {e}"))
    };
    let body = tokio::time::timeout(limit, read)
        .await
        .map_err(|_| "timeout".to_owned())??;
    parse_look_back(&body)
}

/// Reads both tables ([`look_back_sql`], [`look_back_quotes_sql`]). When only
/// `tick_quotes` cannot be read, the range of `ticks` and why.
async fn read_both(
    exec_url: &str,
    (security_id, segment): (u64, ExchangeSegment),
    from_secs: i64,
) -> Result<(Seen, Option<String>), String> {
    let sql = look_back_sql(security_id, segment, from_secs);
    let ticks = read_look_back(exec_url, &sql).await?;
    let sql = look_back_quotes_sql(security_id, segment, from_secs);
    Ok(match read_look_back(exec_url, &sql).await {
        Ok(quotes) => (ticks.and(quotes), None),
        Err(e) => (ticks, Some(e)),
    })
}

/// Whether tick spill files last written since `since_ist_ns` wait in `dir`:
/// prices of that time are then not all in the tables. A file whose time
/// cannot be read counts. O(files).
fn prices_on_disk(dir: &Path, since_ist_ns: i64) -> bool {
    let since_utc = since_ist_ns.saturating_sub(IST_UTC_OFFSET_NANOS);
    list_spill_files(dir).iter().any(|f| {
        std::fs::metadata(f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX) >= since_utc)
    })
}

/// Whether the database leaves out `tick_quotes` rows of the IST day holding
/// `ist_secs`. A record that cannot be read counts as yes. One small file
/// read, cold.
fn quotes_left_out(ist_secs: i64) -> bool {
    ist_day_date(ist_secs.div_euclid(SECS_PER_DAY)).is_none_or(|day| {
        !matches!(
            off_worker(|| kept_since(RawOnlyTable::TickQuotes, day)),
            Ok(None)
        )
    })
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// A `live_order_events` row with only its identity set.
#[must_use]
pub fn bare_row(
    ts_ist_nanos: i64,
    event: LiveOrderEventKind,
    (security_id, segment): (u64, ExchangeSegment),
    signed_shares: i64,
) -> LiveOrderEvent {
    LiveOrderEvent {
        ts_ist_nanos,
        event,
        signal_id: ts_ist_nanos.max(0),
        seq: 0,
        feed: LIVE_ORDER_EVENTS_FEED_DHAN,
        mode: LiveOrderMode::Paper,
        recipe: LIVE_ORDER_EVENTS_SYMBOL_NA.to_owned(),
        recipe_version: 0,
        security_id: i64::try_from(security_id).unwrap_or(i64::MAX),
        segment,
        symbol: LIVE_ORDER_EVENTS_SYMBOL_NA.to_owned(),
        side: if signed_shares < 0 {
            LiveOrderSide::Sell
        } else {
            LiveOrderSide::Buy
        },
        qty: signed_shares.saturating_abs(),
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
        remainder_qty: None,
        model_price_paise: None,
        worse_than_model: None,
        reason: None,
        charges_paise: None,
        tick_paise: None,
        lot_size: None,
        participation_bps: None,
        max_fill_seconds: None,
    }
}

/// The closing row of a lost order: a Reject on its own signal, nothing
/// filled. `None` when its instrument or side cannot be read.
#[must_use]
pub fn lost_row(l: &LostOrder, ts_ist_nanos: i64) -> Option<LiveOrderEvent> {
    let d = &l.decision;
    let id = u64::try_from(d.security_id).ok()?;
    let segment = segment_from_text(&d.segment)?;
    // A zero-quantity decision still names its side.
    let signed = signed_qty(&d.side, d.qty.max(1))?;
    let mut row = bare_row(
        ts_ist_nanos,
        LiveOrderEventKind::Reject,
        (id, segment),
        signed,
    );
    row.signal_id = d.signal_id;
    row.seq = i32::try_from(l.next_seq).unwrap_or(i32::MAX);
    row.recipe.clone_from(&d.recipe);
    row.recipe_version = i32::try_from(d.recipe_version).unwrap_or(i32::MAX);
    row.symbol.clone_from(&d.symbol);
    row.qty = d.qty.max(0);
    row.remainder_qty = Some(d.qty.max(0));
    row.reason = Some(REASON_LOST.to_owned());
    Some(row)
}

/// The Position row of a held trade after the check: what the book holds and
/// what today's rows know about it.
#[must_use]
pub fn restored_row(
    h: &HeldPosition,
    rec: &DayRecords,
    levels: Option<&TradeLevels>,
    ts_ist_nanos: i64,
    matched: bool,
) -> Option<LiveOrderEvent> {
    let segment = ExchangeSegment::from_byte(h.key.exchange_segment)?;
    let mut row = bare_row(
        ts_ist_nanos,
        LiveOrderEventKind::Position,
        (h.key.security_id, segment),
        h.net_shares,
    );
    row.avg_price_paise = h.avg_paise;
    if let Some(t) = trade_of(h, rec) {
        row.signal_id = t.signal_id;
        row.seq = i32::try_from(t.next_seq).unwrap_or(i32::MAX);
        row.recipe.clone_from(&t.recipe);
        row.recipe_version = i32::try_from(t.recipe_version).unwrap_or(i32::MAX);
        row.symbol.clone_from(&t.symbol);
    }
    let level = |v: Option<i64>| v.map_or_else(|| "none".to_owned(), |p| p.to_string());
    row.reason = Some(format!(
        "restored;verdict={};rows={};stop_paise={};target_paise={};owed={}",
        if matched { "match" } else { "differs" },
        rec.net.get(&h.key).copied().unwrap_or(0),
        level(levels.and_then(|l| l.stop_paise)),
        level(levels.and_then(|l| l.target_paise)),
        levels
            .and_then(|l| l.owed)
            .map_or("none", |(w, _)| w.as_str()),
    ));
    Some(row)
}

/// [`restored_row`] of every held trade. A trade none of today's rows opened
/// has no signal of its own; each gets a number of its own, or the table's key
/// (time, signal, event, seq, feed: no contract in it) would keep only the
/// last of them.
fn restored_rows(
    held: &[HeldPosition],
    levels: &[TradeLevels],
    rec: &DayRecords,
    ts_ist_nanos: i64,
    matched: bool,
) -> Vec<LiveOrderEvent> {
    held.iter()
        .filter(|h| h.net_shares != 0)
        .zip(levels)
        .zip(0i64..)
        .filter_map(|((h, l), i)| {
            let mut row = restored_row(h, rec, Some(l), ts_ist_nanos, matched)?;
            if trade_of(h, rec).is_none() {
                row.signal_id = row.signal_id.saturating_add(i);
            }
            Some(row)
        })
        .collect()
}

/// Hands rows to the event writer without waiting; a full channel is counted,
/// also for the day's report.
pub fn send_rows(
    events: Option<&mpsc::Sender<LiveOrderEvent>>,
    rows: impl IntoIterator<Item = LiveOrderEvent>,
) {
    let Some(tx) = events else { return };
    for r in rows {
        if tx.try_send(r).is_err() {
            note_event_row_dropped("restart_event_channel");
        }
    }
}

// ---------------------------------------------------------------------------
// The check itself
// ---------------------------------------------------------------------------

/// One start's check. See [`run_records_check`].
#[derive(Debug)]
pub struct RecordsJob {
    pub handback: Arc<Handback>,
    pub run: u64,
    pub exec_url: String,
    pub events: Option<mpsc::Sender<LiveOrderEvent>>,
    pub held: Vec<HeldPosition>,
    pub boot_ist_ns: i64,
}

fn ist_day(ist_ns: i64) -> i64 {
    ist_ns.div_euclid(NANOS_PER_SEC).div_euclid(SECS_PER_DAY)
}

/// The calendar date of an IST-epoch instant.
#[must_use]
pub fn ist_date(ist_ns: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp(ist_ns.div_euclid(NANOS_PER_SEC), 0).map(|d| d.date_naive())
}

/// Reads today's rows until they add up to the restored book, then opens the
/// entries. While they do not (or cannot be read) entries stay blocked; read
/// again after [`next_read_secs`] until the IST day ends. Its own task, once
/// per start.
pub async fn run_records_check(job: RecordsJob) {
    let Some(day) = ist_date(job.boot_ist_ns) else {
        return;
    };
    let started = tokio::time::Instant::now();
    let order_rows = AuditSpillTable::LiveOrderEvents.default_dir();
    let mut settle = SettleClock::default();
    let mut told = Told::default();
    loop {
        // One instant for both clocks, taken before the read: with a slow
        // first read the wait for late rows ended a whole slow round later
        // than the start's own.
        let asked = tokio::time::Instant::now();
        let age = asked.saturating_duration_since(started).as_secs();
        let mut settled = SETTLE_SECS;
        // Looked at before the read: rows drained after it are in the next one.
        let on_disk = off_worker(|| !list_spill_files(&order_rows).is_empty());
        let step = match rows::read_day(&job.exec_url, day).await {
            Ok((rows, false)) => {
                settled = settle.on_read(asked, on_disk);
                off_worker(|| judge(&rows, &job.held, job.boot_ist_ns, settled))
            }
            Ok((_, true)) => Step::Wait("today has too many order rows to check".to_owned(), None),
            Err(e) => Step::Wait(format!("today's order rows could not be read: {e}"), None),
        };
        match told.next(step, &job.held, age) {
            Act::Finish(rec) => {
                finish(&job, &rec).await;
                return;
            }
            Act::Tell {
                rec,
                matched,
                differs,
            } => tell(&job, &rec, matched, differs).await,
            Act::Wait => {}
        }
        if ist_day(crate::live_fill::wall_ist_ns()) != ist_day(job.boot_ist_ns) {
            return;
        }
        let wait = next_read_secs(age, settled, on_disk);
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// The book differs, or late rows are still waited for: entries stay blocked,
/// and a held trade still gets the stop, target and lost exit its own rows
/// give, and the look-back. A difference is logged once per start.
async fn tell(job: &RecordsJob, rec: &DayRecords, matched: bool, differs: Option<String>) {
    if let Some(why) = differs {
        error!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "restart_book_differs",
            held = job.held.len(),
            why = why.as_str(),
            "live paper fill: after this start the paper book does not match today's order rows; \
             no new paper entry goes out until they agree, exits still do (paper only)"
        );
    }
    let mut trades = levels_for(&job.held, rec);
    let verdict = |trades: Vec<TradeLevels>| Verdict {
        gate: EntryGate::Refuse(if matched {
            REASON_WAITING
        } else {
            REASON_BOOK_DIFFERS
        }),
        trades,
    };
    job.handback.publish(job.run, verdict(trades.clone()));
    look_back(job, rec, &mut trades).await;
    let now = crate::live_fill::wall_ist_ns();
    let rows = restored_rows(&job.held, &trades, rec, now, matched);
    send_rows(job.events.as_ref(), rows);
    job.handback.publish(job.run, verdict(trades));
}

/// The book matches: levels first (they protect the trade), then the
/// look-back, then the entries open.
async fn finish(job: &RecordsJob, rec: &DayRecords) {
    let mut trades = levels_for(&job.held, rec);
    if !trades.is_empty() {
        job.handback.publish(
            job.run,
            Verdict {
                gate: EntryGate::Refuse(REASON_WAITING),
                trades: trades.clone(),
            },
        );
        look_back(job, rec, &mut trades).await;
    }
    let now = crate::live_fill::wall_ist_ns();
    for l in &rec.lost {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "restart_order_lost",
            signal_id = l.decision.signal_id,
            security_id = l.decision.security_id,
            note = ?l.note,
            "live paper fill: an order the last process never finished is closed as lost \
             (an exit is sent again while its trade is open; paper only)"
        );
    }
    send_rows(
        job.events.as_ref(),
        rec.lost.iter().filter_map(|l| lost_row(l, now)),
    );
    let rows = restored_rows(&job.held, &trades, rec, now, true);
    send_rows(job.events.as_ref(), rows);
    info!(
        held = job.held.len(),
        lost_orders = rec.lost.len(),
        "live paper fill: the paper book matches today's order rows; entries are open"
    );
    job.handback.publish(
        job.run,
        Verdict {
            gate: EntryGate::Open,
            trades,
        },
    );
}

/// Marks every trade whose stop or target was passed since it was given.
/// Waits at most [`LOOK_BACK_WAIT_SECS`] in all for a tick newer than the
/// start.
async fn look_back(job: &RecordsJob, rec: &DayRecords, trades: &mut [TradeLevels]) {
    let started = tokio::time::Instant::now();
    let boot_secs = job.boot_ist_ns.div_euclid(NANOS_PER_SEC);
    for (h, l) in job
        .held
        .iter()
        .filter(|h| h.net_shares != 0)
        .zip(trades.iter_mut())
    {
        if l.stop_paise.is_none() && l.target_paise.is_none() {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_trade_without_levels",
                security_id = h.key.security_id,
                "live paper fill: a held trade has no stop or target in today's rows, so \
                 nothing watches it for one after this start (paper only)"
            );
            continue;
        }
        let (Some(t), Some(segment)) = (
            trade_of(h, rec),
            ExchangeSegment::from_byte(h.key.exchange_segment),
        ) else {
            continue;
        };
        let since = t.levels_since_ns.div_euclid(NANOS_PER_SEC);
        let key = (h.key.security_id, segment);
        if off_worker(|| prices_on_disk(Path::new(TICK_SPILL_DIR), t.levels_since_ns)) {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_look_back_prices_on_disk",
                security_id = h.key.security_id,
                "live paper fill: some prices since a held trade's entry are still in spill \
                 files, so the look-back for its stop and target cannot see them all; the ones \
                 since this start are judged by the chain itself (paper only)"
            );
        }
        if quotes_left_out(since) {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_look_back_quotes_in_recording",
                security_id = h.key.security_id,
                "live paper fill: today's late prices are kept in the raw recording only, so the \
                 look-back for a held trade's stop and target sees only the ones in `ticks` \
                 (paper only)"
            );
        }
        let last = loop {
            let read = read_both(&job.exec_url, key, since).await;
            let fresh =
                matches!(&read, Ok((s, _)) if s.newest_secs.is_some_and(|n| n >= boot_secs));
            if fresh {
                break read;
            }
            if started.elapsed().as_secs() >= LOOK_BACK_WAIT_SECS {
                if read.is_ok() {
                    warn!(
                        code = ErrorCode::OrderReady01GateRefused.code_str(),
                        source = "restart_look_back_no_new_tick",
                        security_id = h.key.security_id,
                        "live paper fill: no price of a held trade newer than this start is \
                         stored yet; the prices up to the last stored one are judged, later \
                         ones as they come (paper only)"
                    );
                }
                break read;
            }
            tokio::time::sleep(Duration::from_secs(POLL_FAST_SECS)).await;
        };
        match last {
            Ok((seen, quotes_error)) => {
                if let Some(e) = quotes_error {
                    warn!(
                        code = ErrorCode::OrderReady01GateRefused.code_str(),
                        source = "restart_look_back_quotes_failed",
                        security_id = h.key.security_id,
                        error = %e,
                        "live paper fill: the packets of a held trade with an old trade time \
                         could not be read, so a stop or target only they show is not seen \
                         (paper only)"
                    );
                }
                let why = passed(
                    h.net_shares > 0,
                    (l.stop_paise, l.target_paise),
                    (seen.low_paise, seen.high_paise),
                );
                if let Some(why) = why {
                    let why = why.missed();
                    warn!(
                        code = ErrorCode::OrderReady01GateRefused.code_str(),
                        source = "restart_exit_rule_passed",
                        security_id = h.key.security_id,
                        rule = why.as_str(),
                        "live paper fill: a held trade's stop or target was passed before this \
                         start could act; it is closed at the price now (paper only)"
                    );
                    l.owed = Some((why, 0));
                }
            }
            Err(e) => warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "restart_look_back_failed",
                security_id = h.key.security_id,
                error = %e,
                "live paper fill: the prices since a held trade's entry could not be read; its \
                 stop and target are watched from now on only (paper only)"
            ),
        }
    }
}

#[cfg(test)]
#[path = "restart_holding_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    #[test]
    fn test_wave42_restart_holding_o1_filled_lookup_and_option_chain_minute_boundary() {
        // 1) O(1) segment_from_text matches every valid ExchangeSegment round-trip and rejects junk.
        for code in 0..=u8::MAX {
            if let Some(seg) = ExchangeSegment::from_byte(code) {
                assert_eq!(segment_from_text(seg.as_str()), Some(seg));
            }
        }
        assert_eq!(segment_from_text("UNKNOWN"), None);
        assert_eq!(segment_from_text(""), None);
        assert_eq!(segment_from_text("nse_fno"), None);

        // 2) read_records uses O(1) HashSet<i64> for filled_signals: an exit that was first
        //    cut by shutdown (Reject/lost_in_restart) AND later filled must NOT be counted as owed!
        let day_ns = 1_779_321_600_i64 * NANOS_PER_SEC;
        let upto_ns = day_ns + 40_000 * NANOS_PER_SEC;
        let mk_row = |sig: i64,
                      seq: i64,
                      secs: i64,
                      ev: &str,
                      side: &str,
                      qty: i64,
                      reason: Option<&str>,
                      fill_qty: Option<i64>| EventRow {
            ts_ns: day_ns + secs * NANOS_PER_SEC,
            event: ev.to_owned(),
            signal_id: sig,
            seq,
            recipe: "w42".to_owned(),
            recipe_version: 1,
            security_id: 42_002,
            segment: "NSE_FNO".to_owned(),
            symbol: "NIFTY-25Jun2026-25000-CE".to_owned(),
            side: side.to_owned(),
            qty,
            fill_qty,
            reason: reason.map(str::to_owned),
            ..EventRow::default()
        };
        let rows = vec![
            // Entry: Buy 150 shares (stop=80, target=150)
            mk_row(
                100,
                0,
                34_000,
                "decision",
                "BUY",
                150,
                Some("stop=80;target=150;intent=1"),
                None,
            ),
            mk_row(100, 4, 34_001, "fill", "BUY", 150, None, Some(150)),
            // Exit 1 (signal 101): Sell 75 cut by shutdown, THEN filled -> filled_signals cancels cut!
            mk_row(
                101,
                0,
                35_000,
                "decision",
                "SELL",
                75,
                Some("strategy;intent=2"),
                None,
            ),
            mk_row(
                101,
                2,
                35_005,
                "reject",
                "SELL",
                75,
                Some(REASON_LOST),
                None,
            ),
            mk_row(101, 4, 35_006, "fill", "SELL", 75, None, Some(75)),
            // Exit 2 (signal 102): Sell 25 cut by shutdown with NO fill -> still owed (keep 50 of 75)!
            mk_row(
                102,
                0,
                36_000,
                "decision",
                "SELL",
                25,
                Some("strategy;intent=3"),
                None,
            ),
            mk_row(
                102,
                2,
                36_005,
                "reject",
                "SELL",
                25,
                Some(PROCESS_SHUTDOWN),
                None,
            ),
        ];
        let rec = read_records(&rows, upto_ns);
        let active_key = InstrumentKey {
            security_id: 42_002,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        assert_eq!(rec.net.get(&active_key), Some(&75));
        assert_eq!(
            rec.owed_keep.get(&active_key),
            Some(&50),
            "filled exit 101 must not count as lost; only unfilled cut exit 102 reduces keep from 75 to 50"
        );

        // 3) Consistent net_shares != 0 alignment across levels_for and restored_rows:
        //    a leading zero-share position must never shift TradeLevels onto the wrong contract!
        let flat_key = InstrumentKey {
            security_id: 99_999,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        };
        let held = vec![
            HeldPosition {
                key: flat_key,
                net_shares: 0,
                avg_paise: None,
            },
            HeldPosition {
                key: active_key,
                net_shares: 75,
                avg_paise: Some(10_000),
            },
        ];
        let levels = levels_for(&held, &rec);
        assert_eq!(levels.len(), 1);
        assert_eq!(levels[0].key, active_key);
        assert_eq!(levels[0].stop_paise, Some(8_000));
        assert_eq!(levels[0].target_paise, Some(15_000));
        let restored = restored_rows(&held, &levels, &rec, upto_ns, true);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].security_id, 42_002);
        assert_eq!(restored[0].qty, 75);
        assert!(
            restored[0]
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("stop_paise=8000;target_paise=15000;owed=lost_exit")),
            "restored row must align with active_key's TradeLevels, got {:?}",
            restored[0].reason
        );
    }
}
