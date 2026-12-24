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
//!    exit is handed to the chain to send again.
//!
//! Everything here runs once per start (or at a daily reset), never per tick:
//! O(today's order rows) plus one QuestDB read of `ticks` per held trade,
//! which scans every instrument's ticks since the entry on the server
//! (`security_id` is not indexed). PAPER ONLY.
//!
//! # What it cannot see
//!
//! No packet is captured while the app is down. A stop touched in that hole
//! is found only if the price is still beyond it, or if it set a new low or
//! high of the DAY (the vendor sends the day's low and high with every
//! packet). Trails, break-even moves and time exits are not kept here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LIVE_ORDER_EVENTS_SYMBOL_NA, LiveOrderEvent, LiveOrderEventKind,
    LiveOrderMode, LiveOrderSide,
};
use tickvault_storage::off_worker::off_worker;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::strike_rule::ContractRule;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tickvault_trading::safety_state::{SafetyLoadOutcome, TradingSafetyState, load_safety_state};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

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

    const fn missed(self) -> Self {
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
        Some(w) => format!("restart:{}", w.as_str()),
        None => format!("strategy;intent={intent_id}"),
    }
}

/// Reads a note back. A level that is not a positive price reads as none.
#[must_use]
pub fn parse_note(reason: Option<&str>) -> OrderNote {
    let Some(text) = reason else {
        return OrderNote::Unknown;
    };
    if text.starts_with("strategy;") || text.starts_with("restart:") {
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
    /// Fill rows whose instrument, side or quantity could not be read.
    pub unreadable: usize,
}

fn segment_from_text(text: &str) -> Option<ExchangeSegment> {
    (0..=u8::MAX)
        .filter_map(ExchangeSegment::from_byte)
        .find(|s| s.as_str() == text)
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

/// Adds up the day's rows. Fills and decisions stamped after `upto_ns` belong
/// to the process that is starting and are left out. O(rows log rows).
#[must_use]
pub fn read_records(rows: &[EventRow], upto_ns: i64) -> DayRecords {
    let mut decisions: BTreeMap<i64, &EventRow> = BTreeMap::new();
    let mut last_seq: BTreeMap<i64, i64> = BTreeMap::new();
    let mut finished: BTreeSet<i64> = BTreeSet::new();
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
                    fills.push(r);
                }
            }
            "reject" | "cancel" => {
                finished.insert(r.signal_id);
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
    for f in fills {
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

/// The levels of every held trade whose rows hold the same direction, and an
/// owed exit for each exit of THIS trade the old process lost (decided after
/// the order that opened it: signal ids rise with time across starts). A lost
/// exit is owed only when the trade's own rows add up to the book, whatever
/// the other instruments say. O(held × lost).
#[must_use]
pub fn levels_for(held: &[HeldPosition], rec: &DayRecords) -> Vec<TradeLevels> {
    held.iter()
        .filter(|h| h.net_shares != 0)
        .map(|h| {
            let same_way = rec
                .net
                .get(&h.key)
                .is_some_and(|n| n.signum() == h.net_shares.signum());
            let t = rec.open.get(&h.key).filter(|_| same_way);
            let size = h.net_shares.saturating_abs();
            let agrees = rec.unreadable == 0 && rec.net.get(&h.key) == Some(&h.net_shares);
            let lost: i64 = rec
                .lost
                .iter()
                .filter(|l| agrees && l.note == OrderNote::Exit)
                .filter(|l| t.is_some_and(|t| l.decision.signal_id > t.signal_id))
                .filter(|l| key_of(&l.decision) == Some(h.key))
                .filter_map(|l| signed_qty(&l.decision.side, l.decision.qty))
                .filter(|q| q.signum() == -h.net_shares.signum())
                .fold(0i64, |a, q| a.saturating_add(q.saturating_abs()));
            TradeLevels {
                key: h.key,
                stop_paise: t.and_then(|t| t.stop_paise),
                target_paise: t.and_then(|t| t.target_paise),
                owed: if lost > 0 {
                    Some((OwedWhy::LostExit, size.saturating_sub(lost).max(0)))
                } else {
                    None
                },
                opened_by: t.map(|t| (t.recipe.clone(), t.recipe_version)),
                contract: t.and_then(|t| t.contract.clone()),
                by_rule: t.and_then(|t| t.by_rule),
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

/// Judges one read taken `age_secs` after the start. An order with no last
/// row counts as lost only after [`SETTLE_SECS`]: its row may still be in a
/// spill file. O(rows log rows).
#[must_use]
pub fn judge(rows: &[EventRow], held: &[HeldPosition], boot_ist_ns: i64, age_secs: u64) -> Step {
    let rec = Box::new(read_records(rows, boot_ist_ns));
    if let Err(why) = compare(held, &rec) {
        return Step::Wait(why, Some(rec));
    }
    if !rec.lost.is_empty() && age_secs < SETTLE_SECS {
        return Step::Wait("order rows may still be on their way".to_owned(), Some(rec));
    }
    Step::Ready(rec)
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

/// The price range one instrument is known to have traded in since a moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    pub low_paise: Option<i64>,
    pub high_paise: Option<i64>,
    /// Trade second of the newest tick, IST epoch seconds.
    pub newest_secs: Option<i64>,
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

/// Reads the [`look_back_sql`] reply. No tick gives an empty range.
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
    let new_low = paise(3).filter(|now| paise(2).is_some_and(|first| *now < first));
    let new_high = paise(5).filter(|now| paise(4).is_some_and(|first| *now > first));
    Ok(Seen {
        low_paise: [paise(0), new_low].into_iter().flatten().min(),
        high_paise: [paise(1), new_high].into_iter().flatten().max(),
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
    if let Some(t) = rec.open.get(&h.key) {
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
        .zip(levels)
        .zip(0i64..)
        .filter_map(|((h, l), i)| {
            let mut row = restored_row(h, rec, Some(l), ts_ist_nanos, matched)?;
            if !rec.open.contains_key(&h.key) {
                row.signal_id = row.signal_id.saturating_add(i);
            }
            Some(row)
        })
        .collect()
}

/// Hands rows to the event writer without waiting; a full channel is counted.
pub fn send_rows(
    events: Option<&mpsc::Sender<LiveOrderEvent>>,
    rows: impl IntoIterator<Item = LiveOrderEvent>,
) {
    let Some(tx) = events else { return };
    for r in rows {
        if tx.try_send(r).is_err() {
            metrics::counter!(crate::live_fill::EVENTS_DROPPED_COUNTER).increment(1);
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
/// entries. While they do not (or cannot be read) entries stay blocked: every
/// [`POLL_FAST_SECS`] at first, every [`POLL_SLOW_SECS`] after
/// [`SETTLE_SECS`], until the IST day ends. Its own task, once per start.
pub async fn run_records_check(job: RecordsJob) {
    let Some(day) = ist_date(job.boot_ist_ns) else {
        return;
    };
    let started = tokio::time::Instant::now();
    let mut reported = false;
    loop {
        let age = started.elapsed().as_secs();
        let step = match rows::read_day(&job.exec_url, day).await {
            Ok((rows, false)) => off_worker(|| judge(&rows, &job.held, job.boot_ist_ns, age)),
            Ok((_, true)) => Step::Wait("today has too many order rows to check".to_owned(), None),
            Err(e) => Step::Wait(format!("today's order rows could not be read: {e}"), None),
        };
        match step {
            Step::Ready(rec) => {
                finish(&job, &rec).await;
                return;
            }
            Step::Wait(why, rec) if age >= SETTLE_SECS && !reported => {
                reported = true;
                report_differs(&job, &why, rec.as_deref()).await;
            }
            Step::Wait(..) => {}
        }
        if ist_day(crate::live_fill::wall_ist_ns()) != ist_day(job.boot_ist_ns) {
            return;
        }
        let wait = if reported {
            POLL_SLOW_SECS
        } else {
            POLL_FAST_SECS
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// The book differs: entries stay blocked, and a held trade still gets the
/// stop, target and lost exit its own rows give, and the look-back.
async fn report_differs(job: &RecordsJob, why: &str, rec: Option<&DayRecords>) {
    error!(
        code = ErrorCode::OrderReady01GateRefused.code_str(),
        source = "restart_book_differs",
        held = job.held.len(),
        why,
        "live paper fill: after this start the paper book does not match today's order rows; \
         no new paper entry goes out until they agree, exits still do (paper only)"
    );
    let none = DayRecords::default();
    let rec = rec.unwrap_or(&none);
    let mut trades = levels_for(&job.held, rec);
    let verdict = |trades: Vec<TradeLevels>| Verdict {
        gate: EntryGate::Refuse(REASON_BOOK_DIFFERS),
        trades,
    };
    job.handback.publish(job.run, verdict(trades.clone()));
    look_back(job, rec, &mut trades).await;
    let now = crate::live_fill::wall_ist_ns();
    let rows = restored_rows(&job.held, &trades, rec, now, false);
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
    for (h, l) in job.held.iter().zip(trades.iter_mut()) {
        let (Some(t), Some(segment)) = (
            rec.open.get(&h.key),
            ExchangeSegment::from_byte(h.key.exchange_segment),
        ) else {
            continue;
        };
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
        let sql = look_back_sql(
            h.key.security_id,
            segment,
            t.levels_since_ns.div_euclid(NANOS_PER_SEC),
        );
        let last = loop {
            let read = read_look_back(&job.exec_url, &sql).await;
            let fresh = matches!(&read, Ok(s) if s.newest_secs.is_some_and(|n| n >= boot_secs));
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
            Ok(seen) => {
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
