//! The exits an open PAPER position is owed (`[live_fill.exit_watch]`, OFF
//! by default): which positions are watched, which exit fired, and when to
//! send it again.
//!
//! The chain used to ask once: an exit whose fill window ended short, or that
//! was refused, was forgotten, and the position stayed open until the daily
//! reset. Here an exit stays OWED until the paper position is down to what it
//! should be:
//!
//! * a rule of [`super::exit_rules`] fires on a traded second or the clock;
//! * a strategy exit is refused for a reason that is not about its candle, or
//!   fills short;
//! * the square-off time comes.
//!
//! Once a stream second, [`ExitWatch::plan`] says what to do for one position:
//! nothing, send (priced from the newest trade), or write down that it could
//! not be closed. The chain does the sending ([`super::chain`]'s `exits`
//! module) through the same path as a strategy exit: same worst-case fill,
//! same reduce-only clamps, same rows.
//!
//! # What it never does
//!
//! * It never sends on a candle or a second the chain does not trust. The
//!   owner's 2026-11-12 rule places no order from a candle that took a late
//!   price or was incomplete, exits included; a strategy exit refused for that
//!   is counted and NOT owed, and an exit that is owed waits for the next
//!   trusted second.
//! * It never blocks an exit. It refuses only NEW entries: while an exit is
//!   owed, after the square-off time, or when their stop, target or entry
//!   price cannot be acted on.
//! * It places nothing itself and knows no broker.
//!
//! # Complexity
//!
//! At most [`MAX_WATCHED_POSITIONS`] positions. Per traded 1 s bar: one array
//! read for an instrument with no position, else O(rules). Per stream second:
//! one O(watched) scan. Per entry fill: one replay of the seconds traded while
//! it was filling, O(fill window). Nothing per tick, no allocation after
//! construction except order rows.

use tickvault_common::config::LiveFillExitWatchConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
use tickvault_trading::brutex_host::engine::{OrderIntent, Side};
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tracing::error;

use super::exit_rules::{EntryLevels, ExitRule, ExitState, Fired};

/// Positions watched at once. An entry past it is refused, never opened
/// unwatched.
pub const MAX_WATCHED_POSITIONS: usize = 256;
/// The longest wait between two refused attempts, seconds.
const MAX_BACKOFF_SECS: i64 = 30;
/// No slot for an instrument.
const NO_SLOT: u16 = u16::MAX;
const SECS_PER_DAY: i64 = 86_400;

/// Entry refusals (only while the watch is on).
pub const REASON_EXIT_OWED: &str = "exit_owed";
pub const REASON_AFTER_SQUARE_OFF: &str = "after_square_off";
pub const REASON_NO_STOP: &str = "no_stop";
pub const REASON_BAD_STOP: &str = "bad_stop";
pub const REASON_BAD_TARGET: &str = "bad_target";
pub const REASON_ENTRY_PRICE: &str = "entry_price_not_supported";
pub const REASON_REPEATED_INTENT: &str = "repeated_intent_id";
pub const REASON_WATCH_FULL: &str = "exit_watch_full";
/// The Reject reason of a position still open when exits may no longer be
/// sent.
pub const REASON_NOT_CLOSED: &str = "not_closed_by_last_exit";

/// Why an exit is owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitWhy {
    /// A rule fired.
    Rule(Fired),
    /// The strategy asked for it.
    Strategy,
    SquareOff,
}

impl ExitWhy {
    #[must_use]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Rule(f) => f.rule.label(),
            Self::Strategy => "strategy",
            Self::SquareOff => "square_off",
        }
    }

    /// The event kind of the first order this exit sends.
    #[must_use]
    pub(super) const fn event(self) -> LiveOrderEventKind {
        match self {
            Self::Rule(f) if f.rule.is_stop() => LiveOrderEventKind::Stop,
            Self::Rule(_) | Self::Strategy => LiveOrderEventKind::Exit,
            Self::SquareOff => LiveOrderEventKind::SquareOff,
        }
    }
}

/// One exit still owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owed {
    why: ExitWhy,
    /// Shares that should remain (0 but for a strategy's part exit).
    keep: i64,
    /// Orders asked for so far.
    tries: u32,
    /// Refusals in a row.
    refusals: u32,
    /// The earliest stream second the next one may go.
    next_sec: i64,
    since_sec: i64,
    /// An order of this exit was held already (its first event row is out).
    announced: bool,
    stuck_reported: bool,
    /// The worst price traded since it was owed.
    worst_paise: Option<i64>,
    /// The last window filled no whole lot although no price was beyond the
    /// LIMIT: too little traded in it, so the next one runs the full window.
    thin: bool,
}

#[derive(Debug)]
struct Slot {
    key_index: u32,
    used: bool,
    /// Entry orders of this instrument still working their fill out.
    entries_held: u32,
    /// Paper orders sent that the runtime has not answered yet. Counted, not
    /// netted: an entry and its exit under way together net to nothing, and
    /// either may still be refused.
    unanswered: u32,
    state: Option<ExitState>,
    owed: Option<Owed>,
    not_closed_reported: bool,
    /// Newest trade: price (rupees), its second and its receipt.
    last_price: f64,
    last_trade_sec: i64,
    last_receipt_ns: i64,
    /// Traded seconds `(sec, high, low)` while an entry fills.
    filling: Vec<(i64, i64, i64)>,
}

/// What the chain knows of one position when it asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionNow {
    /// Signed shares the chain counts.
    pub net: i64,
    pub any_held: bool,
    pub exit_held: bool,
}

/// What to do for one position this second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Send an exit for `shares` (positive), on the side that closes it.
    Send {
        side: Side,
        shares: i64,
    },
    /// Exits may no longer be sent and `shares` are still open; written once.
    NotClosed {
        side: Side,
        shares: i64,
        worst_paise: i64,
    },
}

/// The text a watched exit's rows carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitTag {
    pub why: ExitWhy,
    pub attempt: u32,
    pub left: i64,
    pub reference_paise: Option<i64>,
    /// The kind of the extra row written when the order is held.
    pub event: LiveOrderEventKind,
    /// This order's fill window, seconds; it never runs past the last exit
    /// second.
    pub window_secs: u32,
}

impl ExitTag {
    /// `stop;try=2;left=75;level=9500;ref=10000`. Allocates (per order).
    #[must_use]
    pub(super) fn text(&self) -> String {
        let mut s = format!(
            "{};try={};left={}",
            self.why.label(),
            self.attempt,
            self.left
        );
        if let ExitWhy::Rule(Fired {
            level_paise: Some(l),
            ..
        }) = self.why
        {
            s.push_str(&format!(";level={l}"));
        }
        if let Some(r) = self.reference_paise {
            s.push_str(&format!(";ref={r}"));
        }
        s
    }
}

/// Running totals, published once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitCounters {
    /// Rules that fired.
    pub fired: u64,
    /// Exit orders held for a watched position.
    pub sends: u64,
    /// Of those, a second or later order for the same exit.
    pub resends: u64,
    /// Seconds an owed exit waited because the chain did not trust its data.
    pub waited_untrusted_secs: u64,
    /// Strategy exits refused because of their candle (owner rule
    /// 2026-11-12): not owed, the position's own rules still watch it.
    pub untrusted_signals: u64,
    /// Exits still owed after `stuck_secs`, once each.
    pub stuck: u64,
    /// Positions still open at the last exit second.
    pub not_closed: u64,
    /// Orders the strategy asked for past the per-call limit (never seen).
    pub intents_overflowed: u64,
    /// Positions watched and exits owed now.
    pub watched_now: u64,
    pub owed_now: u64,
    /// Of the watched positions, those no plain stop watches.
    pub without_stop_now: u64,
}

/// See the module docs.
#[derive(Debug)]
pub struct ExitWatch {
    config: LiveFillExitWatchConfig,
    rules: Vec<ExitRule>,
    slot_of: Vec<u16>,
    slots: Vec<Slot>,
    /// Per instrument: the strategy slot and intent id of its last entry.
    last_entry_id: Vec<Option<(u8, u64)>>,
    /// The strategy slot whose entry is checked and held next.
    asker: u8,
    last_plan_sec: i64,
    /// The chain's full fill window, seconds.
    max_fill_seconds: u32,
    counters: ExitCounters,
}

impl ExitWatch {
    /// Sizes every buffer. Cold, once per chain.
    #[must_use]
    pub(super) fn new(
        config: LiveFillExitWatchConfig,
        rules: Vec<ExitRule>,
        instruments: usize,
        max_fill_seconds: u32,
    ) -> Self {
        // Two full fill windows and the waits around them: an entry refused
        // at the end of its window can overlap a second one.
        let filling = (max_fill_seconds as usize)
            .saturating_mul(2)
            .saturating_add(8);
        let slots = (0..MAX_WATCHED_POSITIONS.min(instruments.max(1)))
            .map(|_| Slot {
                key_index: 0,
                used: false,
                entries_held: 0,
                unanswered: 0,
                state: None,
                owed: None,
                not_closed_reported: false,
                last_price: 0.0,
                last_trade_sec: 0,
                last_receipt_ns: 0,
                filling: Vec::with_capacity(filling),
            })
            .collect();
        Self {
            config,
            rules,
            slot_of: vec![NO_SLOT; instruments],
            slots,
            last_entry_id: vec![None; instruments],
            asker: 0,
            last_plan_sec: i64::MIN,
            max_fill_seconds: max_fill_seconds.max(1),
            counters: ExitCounters::default(),
        }
    }

    /// Takes the clock times of a new day. O(1).
    pub(super) fn set_times(&mut self, config: LiveFillExitWatchConfig) {
        self.config = config;
    }

    /// Whose entry the next [`Self::judge_entry`] and [`Self::entry_held`]
    /// are about. O(1).
    pub(super) fn set_asker(&mut self, slot: u8) {
        self.asker = slot;
    }

    #[must_use]
    pub(super) const fn counters(&self) -> ExitCounters {
        self.counters
    }

    /// Forgets everything (a new trading day). The totals stay. Cold.
    pub(super) fn clear(&mut self) {
        for i in 0..self.slots.len() {
            self.free(i);
        }
        self.last_entry_id.iter_mut().for_each(|i| *i = None);
        self.last_plan_sec = i64::MIN;
        self.counters.watched_now = 0;
        self.counters.owed_now = 0;
        self.counters.without_stop_now = 0;
    }

    fn free(&mut self, i: usize) {
        let s = &mut self.slots[i];
        if s.used
            && let Some(k) = self.slot_of.get_mut(s.key_index as usize)
        {
            *k = NO_SLOT;
        }
        s.used = false;
        s.entries_held = 0;
        s.unanswered = 0;
        s.state = None;
        s.owed = None;
        s.not_closed_reported = false;
        s.filling.clear();
    }

    fn slot_index(&self, ki: u32) -> Option<usize> {
        self.slot_of
            .get(ki as usize)
            .copied()
            .filter(|s| *s != NO_SLOT)
            .map(usize::from)
    }

    fn slot_mut(&mut self, ki: u32) -> Option<&mut Slot> {
        let i = self.slot_index(ki)?;
        self.slots.get_mut(i)
    }

    /// Why a NEW entry on instrument `ki` must not be held, or the stop and
    /// target it asks for. `last_paise` is the decision candle's close,
    /// `at_sod` its end (IST seconds of day). Never called for an exit.
    /// O(watched) only when a slot is needed. Cold, per entry.
    ///
    /// # Errors
    /// The refusal reason.
    pub(super) fn judge_entry(
        &self,
        ki: u32,
        intent: &OrderIntent,
        last_paise: i64,
        at_sod: i64,
    ) -> Result<EntryLevels, &'static str> {
        if at_sod >= i64::from(self.config.square_off_secs_of_day_ist) {
            return Err(REASON_AFTER_SQUARE_OFF);
        }
        if intent.entry_price != 0.0 {
            // 0 is a market entry (contract §2.2); a price would be ignored.
            return Err(REASON_ENTRY_PRICE);
        }
        if self.last_entry_id.get(ki as usize).copied().flatten()
            == Some((self.asker, intent.intent_id))
        {
            return Err(REASON_REPEATED_INTENT);
        }
        let long = intent.side == Side::Buy;
        let stop_paise = level(intent.stop_loss).map_err(|()| REASON_BAD_STOP)?;
        let target_paise = level(intent.target).map_err(|()| REASON_BAD_TARGET)?;
        // On the wrong side of the price it would fire at once, or never
        // mean what it says.
        if stop_paise.is_some_and(|s| {
            if long {
                s >= last_paise
            } else {
                s <= last_paise
            }
        }) {
            return Err(REASON_BAD_STOP);
        }
        if target_paise.is_some_and(|t| {
            if long {
                t <= last_paise
            } else {
                t >= last_paise
            }
        }) {
            return Err(REASON_BAD_TARGET);
        }
        if self.config.require_stop
            && stop_paise.is_none()
            && !self.rules.iter().any(|r| r.is_stop())
        {
            return Err(REASON_NO_STOP);
        }
        match self.slot_index(ki) {
            Some(i) if self.slots[i].owed.is_some() => return Err(REASON_EXIT_OWED),
            Some(_) => {}
            None if self.slots.iter().all(|s| s.used) => return Err(REASON_WATCH_FULL),
            None => {}
        }
        Ok(EntryLevels {
            stop_paise,
            target_paise,
        })
    }

    /// An entry order of `ki` was held on a candle that closed at
    /// `price`, whose last trade was at `trade_sec`. O(watched), per entry.
    pub(super) fn entry_held(
        &mut self,
        ki: u32,
        intent_id: u64,
        price: f64,
        trade_sec: i64,
        receipt_ns: i64,
    ) {
        if let Some(id) = self.last_entry_id.get_mut(ki as usize) {
            *id = Some((self.asker, intent_id));
        }
        let i = match self.slot_index(ki) {
            Some(i) => i,
            None => {
                let Some(i) = self.slots.iter().position(|s| !s.used) else {
                    return;
                };
                let (Some(k), Ok(id)) = (self.slot_of.get_mut(ki as usize), u16::try_from(i))
                else {
                    return;
                };
                *k = id;
                let s = &mut self.slots[i];
                s.used = true;
                s.key_index = ki;
                s.last_price = price;
                s.last_trade_sec = trade_sec;
                s.last_receipt_ns = receipt_ns;
                i
            }
        };
        let s = &mut self.slots[i];
        if s.entries_held == 0 {
            s.filling.clear();
        }
        s.entries_held = s.entries_held.saturating_add(1);
    }

    /// An entry order of `ki` left the held book (filled, short or refused).
    /// Call it before [`Self::entry_filled`]. O(1).
    pub(super) fn entry_done(&mut self, ki: u32) {
        if let Some(s) = self.slot_mut(ki) {
            s.entries_held = s.entries_held.saturating_sub(1);
        }
    }

    /// A paper order of `ki` went to the runtime, which answers every one.
    /// O(1).
    pub(super) fn order_sent(&mut self, ki: u32) {
        if let Some(s) = self.slot_mut(ki) {
            s.unanswered = s.unanswered.saturating_add(1);
        }
    }

    /// The runtime answered one paper order of `ki` (or its channel refused
    /// it). A lost answer keeps the position watched and refuses new entries
    /// there for the day. O(1).
    pub(super) fn order_answered(&mut self, ki: u32) {
        if let Some(s) = self.slot_mut(ki) {
            s.unanswered = s.unanswered.saturating_sub(1);
        }
    }

    /// `filled` signed shares of an entry were booked at `price_paise`; the
    /// position is now `net` signed shares. `first_sec` is the first second
    /// the entry could fill in. The seconds traded since are replayed through
    /// the new position's rules, so a stop touched while the entry was still
    /// filling is not missed; more of a position already watched is replayed
    /// against its own stop and target. O(fill window), per entry.
    pub(super) fn entry_filled(
        &mut self,
        ki: u32,
        (filled, net): (i64, i64),
        price_paise: i64,
        first_sec: i64,
        levels: EntryLevels,
    ) {
        if filled == 0 {
            return;
        }
        // The side the entry opened, never read off `net`: until the runtime
        // has answered every exit, `net` can lie on the wrong side.
        let long = filled > 0;
        let net_agrees = if long { net > 0 } else { net < 0 };
        let Some(i) = self.slot_index(ki) else {
            return;
        };
        let s = &mut self.slots[i];
        if let Some(st) = s.state.as_mut() {
            if st.is_long() == long {
                let added = filled.saturating_abs();
                let held = if net_agrees {
                    net.saturating_abs().saturating_sub(added)
                } else {
                    0
                };
                st.add(held, added, price_paise, levels);
                // The seconds traded while it filled, against its own stop and
                // target only: the position's other rules saw them live.
                let mut own = ExitState::new(long, price_paise, first_sec, &[], levels);
                let hit = s
                    .filling
                    .iter()
                    .filter(|b| b.0 >= first_sec)
                    .find_map(|&(sec, high, low)| own.on_second(sec, high, low).map(|f| (f, sec)));
                if let Some((f, sec)) = hit
                    && s.owed.is_none_or(|o| o.keep > 0)
                {
                    self.counters.fired = self.counters.fired.saturating_add(1);
                    self.owe(ki, ExitWhy::Rule(f), 0, sec);
                }
                return;
            }
            if !net_agrees {
                // It only closed part (or all) of the position watched.
                return;
            }
            // The position turned over: what was owed belonged to the old one.
            s.owed = None;
        }
        let mut st = ExitState::new(long, price_paise, first_sec, &self.rules, levels);
        let mut hit = None;
        let mut now = first_sec;
        for &(sec, high, low) in s.filling.iter().filter(|b| b.0 >= first_sec) {
            now = sec;
            hit = st.on_second(sec, high, low);
            if hit.is_some() {
                break;
            }
        }
        s.state = Some(st);
        if let Some(f) = hit {
            self.counters.fired = self.counters.fired.saturating_add(1);
            self.owe(ki, ExitWhy::Rule(f), 0, now);
        }
    }

    /// One final traded second of instrument `ki`: `(sec, high, low)` paise,
    /// its close in rupees and its last receipt. One array read when the
    /// instrument is not watched, else O(rules).
    pub(super) fn on_second(
        &mut self,
        ki: u32,
        (sec, high, low): (i64, i64, i64),
        close: f64,
        receipt_ns: i64,
    ) {
        let Some(s) = self.slot_mut(ki) else {
            return;
        };
        s.last_price = close;
        s.last_trade_sec = sec;
        s.last_receipt_ns = receipt_ns;
        // Kept while any entry fills, a position already watched or not: that
        // position can turn out never booked before the later entry fills.
        if s.entries_held > 0 {
            if s.filling.len() >= s.filling.capacity() {
                // Older than any held entry's window: drop the first half.
                let half = s.filling.len() / 2;
                s.filling.drain(..half);
            }
            s.filling.push((sec, high, low));
        }
        let Some(st) = s.state.as_mut() else {
            return;
        };
        if let Some(o) = s.owed.as_mut() {
            let worst = if st.is_long() { low } else { high };
            o.worst_paise = Some(match o.worst_paise {
                Some(w) if st.is_long() => w.min(worst),
                Some(w) => w.max(worst),
                None => worst,
            });
            if o.keep == 0 {
                return;
            }
        }
        if let Some(f) = st.on_second(sec, high, low) {
            self.counters.fired = self.counters.fired.saturating_add(1);
            self.owe(ki, ExitWhy::Rule(f), 0, sec);
        }
    }

    /// Owes an exit of `ki` down to `keep` shares, not to be sent before
    /// second `not_before`. An exit already owed for the whole position keeps
    /// its reason and its count; a part exit is replaced by one that closes
    /// more. `false` when the instrument is not watched. O(1).
    pub(super) fn owe(&mut self, ki: u32, why: ExitWhy, keep: i64, not_before: i64) -> bool {
        let Some(s) = self.slot_mut(ki) else {
            return false;
        };
        let keep = keep.max(0);
        match s.owed.as_mut() {
            Some(o) if o.keep <= keep => {}
            Some(o) if o.why == why => {
                o.keep = keep;
                o.next_sec = o.next_sec.max(not_before);
            }
            _ => {
                s.owed = Some(Owed {
                    why,
                    keep,
                    tries: 0,
                    refusals: 0,
                    next_sec: not_before,
                    since_sec: not_before,
                    announced: false,
                    stuck_reported: false,
                    worst_paise: None,
                    thin: false,
                });
            }
        }
        true
    }

    /// Shares still kept by an exit already owed for `ki`. O(1).
    #[must_use]
    pub(super) fn owed_keep(&self, ki: u32) -> Option<i64> {
        self.slot_index(ki)
            .and_then(|i| self.slots[i].owed)
            .map(|o| o.keep)
    }

    /// A strategy exit was refused because of its own candle (owner rule
    /// 2026-11-12). O(1).
    pub(super) fn note_untrusted_signal(&mut self) {
        self.counters.untrusted_signals = self.counters.untrusted_signals.saturating_add(1);
    }

    /// A strategy exit already held whose own candle turned out
    /// untrustworthy: what it asked for is not owed. An exit owed for any
    /// other reason, or one already being sent again, stands. O(1).
    pub(super) fn forget_strategy_exit(&mut self, ki: u32) {
        self.note_untrusted_signal();
        if let Some(s) = self.slot_mut(ki)
            && s.owed
                .is_some_and(|o| o.why == ExitWhy::Strategy && o.tries <= 1)
        {
            s.owed = None;
        }
    }

    /// Starts the round of stream second `sec` (the newest final one).
    /// `false` when it was already run, except on a backward clock step of at
    /// least `CLOCK_STEP_BACK_SECS` (5 s), which re-anchors active owed retry
    /// and stuck timers so exits never stall until the clock catches up. O(slots)
    /// on a step-back, O(1) otherwise.
    pub(super) fn begin_round(&mut self, sec: i64) -> bool {
        const CLOCK_STEP_BACK_SECS: i64 = 5;
        if sec <= self.last_plan_sec {
            if self.last_plan_sec == i64::MIN
                || self.last_plan_sec.saturating_sub(sec) < CLOCK_STEP_BACK_SECS
            {
                return false;
            }
            let back = self.last_plan_sec.saturating_sub(sec);
            for s in &mut self.slots {
                if s.used
                    && let Some(o) = s.owed.as_mut()
                {
                    o.next_sec = o.next_sec.saturating_sub(back);
                    o.since_sec = o.since_sec.saturating_sub(back);
                }
            }
        }
        self.last_plan_sec = sec;
        self.counters.watched_now = 0;
        self.counters.owed_now = 0;
        self.counters.without_stop_now = 0;
        true
    }

    /// Slots to walk in a round.
    #[must_use]
    pub(super) fn slots(&self) -> usize {
        self.slots.len()
    }

    /// The instrument in slot `i`, when it is in use. O(1).
    #[must_use]
    pub(super) fn slot_key(&self, i: usize) -> Option<u32> {
        self.slots.get(i).filter(|s| s.used).map(|s| s.key_index)
    }

    /// What to do for slot `i` at stream second `sec` (every traded second up
    /// to it was handed in). A slot whose position is closed and reported is
    /// freed. O(rules).
    pub(super) fn plan(&mut self, i: usize, sec: i64, now: PositionNow) -> Step {
        let next = sec.saturating_add(1);
        let next_sod = next.rem_euclid(SECS_PER_DAY);
        let Some(s) = self.slots.get_mut(i).filter(|s| s.used) else {
            return Step::Nothing;
        };
        if now.net == 0 && s.unanswered == 0 {
            if !now.any_held && s.entries_held == 0 {
                self.free(i);
                return Step::Nothing;
            }
            // The position is gone (closed, or the runtime refused its entry)
            // while a later entry still fills: its rules, and an exit they or
            // the clock asked for, go with it. A strategy exit stays: it was
            // sized against the held entries too.
            if s.state.take().is_some() && s.owed.is_some_and(|o| o.why != ExitWhy::Strategy) {
                s.owed = None;
            }
        }
        self.counters.watched_now = self.counters.watched_now.saturating_add(1);
        if s.state.as_ref().is_some_and(|st| !st.has_stop()) {
            self.counters.without_stop_now = self.counters.without_stop_now.saturating_add(1);
        }
        let ki = s.key_index;
        let full_exit_owed = s.owed.is_some_and(|o| o.keep == 0);
        if !full_exit_owed && let Some(st) = s.state.as_mut() {
            if let Some(f) = st.on_clock(next) {
                self.counters.fired = self.counters.fired.saturating_add(1);
                self.owe(ki, ExitWhy::Rule(f), 0, sec);
            } else if next_sod >= i64::from(self.config.square_off_secs_of_day_ist) {
                self.owe(ki, ExitWhy::SquareOff, 0, sec);
            }
        }
        let s = &mut self.slots[i];
        // The count lies on the other side of the position watched: two exits
        // overlapped, or an exit went out for an entry the runtime refused.
        // The runtime's reduce-only clamp never books that, so nothing is
        // open there to close; its answers put the count right.
        if now.net != 0
            && s.state
                .as_ref()
                .is_some_and(|st| st.is_long() != (now.net > 0))
        {
            return Step::Nothing;
        }
        let shares_open = now.net.saturating_abs();
        let Some(o) = s.owed.as_mut() else {
            return Step::Nothing;
        };
        let left = shares_open.saturating_sub(o.keep);
        if left <= 0 {
            // Down to what it should be. A part exit is done once the runtime
            // has reported and no entry it was sized against still fills; a
            // full one waits for the slot to be freed.
            if o.keep > 0 && s.unanswered == 0 && !now.exit_held && s.entries_held == 0 {
                s.owed = None;
            }
            return Step::Nothing;
        }
        self.counters.owed_now = self.counters.owed_now.saturating_add(1);
        let side = if now.net > 0 { Side::Sell } else { Side::Buy };
        if next_sod >= i64::from(self.config.last_exit_secs_of_day_ist) {
            if now.exit_held || s.not_closed_reported {
                return Step::Nothing;
            }
            s.not_closed_reported = true;
            self.counters.not_closed = self.counters.not_closed.saturating_add(1);
            let worst_paise = o
                .worst_paise
                .or_else(|| s.state.map(|st| st.worst_paise()))
                .unwrap_or(0);
            return Step::NotClosed {
                side,
                shares: shares_open,
                worst_paise,
            };
        }
        if !o.stuck_reported && sec.saturating_sub(o.since_sec) >= i64::from(self.config.stuck_secs)
        {
            o.stuck_reported = true;
            self.counters.stuck = self.counters.stuck.saturating_add(1);
        }
        if now.exit_held || sec < o.next_sec {
            return Step::Nothing;
        }
        Step::Send { side, shares: left }
    }

    /// The newest trade of slot `i`: price (rupees), second, receipt. O(1).
    #[must_use]
    pub(super) fn last_trade(&self, i: usize) -> Option<(f64, i64, i64)> {
        self.slots
            .get(i)
            .filter(|s| s.used)
            .map(|s| (s.last_price, s.last_trade_sec, s.last_receipt_ns))
    }

    /// The row text and fill window of slot `i`'s next exit order, for `left`
    /// shares, decided at second `sec`. O(1).
    #[must_use]
    pub(super) fn tag(&self, i: usize, left: i64, sec: i64) -> Option<ExitTag> {
        let s = self.slots.get(i)?;
        let o = s.owed?;
        let window = if o.thin {
            self.max_fill_seconds
        } else {
            self.config.window_secs
        };
        let until_last = i64::from(self.config.last_exit_secs_of_day_ist)
            .saturating_sub(sec.saturating_add(1).rem_euclid(SECS_PER_DAY))
            .max(1);
        Some(ExitTag {
            window_secs: window
                .min(u32::try_from(until_last).unwrap_or(u32::MAX))
                .clamp(1, self.max_fill_seconds),
            why: o.why,
            attempt: o.tries.saturating_add(1),
            left,
            reference_paise: s.state.map(|st| st.reference_paise()),
            event: if o.announced {
                LiveOrderEventKind::Modify
            } else {
                o.why.event()
            },
        })
    }

    /// The chain did not trust the data at this second, so nothing was sent.
    pub(super) fn waited(&mut self) {
        self.counters.waited_untrusted_secs = self.counters.waited_untrusted_secs.saturating_add(1);
    }

    /// The outcome of slot `i`'s exit order at second `sec`: held, or refused
    /// (then the next try waits 1, 2, 4 .. 30 s). O(1).
    pub(super) fn sent(&mut self, i: usize, sec: i64, held: bool) {
        let Some(o) = self.slots.get_mut(i).and_then(|s| s.owed.as_mut()) else {
            return;
        };
        o.tries = o.tries.saturating_add(1);
        if held {
            self.counters.sends = self.counters.sends.saturating_add(1);
            if o.announced {
                self.counters.resends = self.counters.resends.saturating_add(1);
            }
            o.announced = true;
            o.refusals = 0;
            o.next_sec = sec.saturating_add(1);
        } else {
            let wait = 1i64 << o.refusals.min(5);
            o.refusals = o.refusals.saturating_add(1);
            o.next_sec = sec.saturating_add(wait.min(MAX_BACKOFF_SECS));
        }
    }

    /// An exit order of `ki` ended its fill window; `thin` when it filled no
    /// whole lot for want of volume. O(1).
    pub(super) fn exit_window_ended(&mut self, ki: u32, thin: bool) {
        if let Some(o) = self.slot_mut(ki).and_then(|s| s.owed.as_mut()) {
            o.thin = thin;
        }
    }

    /// A strategy exit of `ki` was held by the chain itself: its first order
    /// is out. O(1).
    pub(super) fn strategy_exit_held(&mut self, ki: u32) {
        if let Some(o) = self.slot_mut(ki).and_then(|s| s.owed.as_mut())
            && o.why == ExitWhy::Strategy
        {
            o.tries = o.tries.saturating_add(1);
            o.announced = true;
        }
    }

    /// Orders the strategy asked for past the per-call limit.
    pub(super) fn note_overflow(&mut self, total: u64) {
        self.counters.intents_overflowed = total;
    }
}

/// A price the strategy wrote on an entry: 0 is "none"; anything else must be
/// a usable price.
fn level(rupees: f64) -> Result<Option<i64>, ()> {
    if rupees == 0.0 {
        return Ok(None);
    }
    rupees_to_paise(rupees).map(Some).map_err(|_| ())
}

/// Gauge: open paper positions watched. Local `/metrics` only, as every
/// series here.
pub const WATCHED_GAUGE: &str = "tv_live_fill_exit_watched_positions";
/// Gauge: exits owed and not yet complete.
pub const OWED_GAUGE: &str = "tv_live_fill_exits_owed";
/// Gauge: watched positions no plain stop protects.
pub const WITHOUT_STOP_GAUGE: &str = "tv_live_fill_exit_positions_without_stop";
/// Counter: exit rules that fired.
pub const FIRED_COUNTER: &str = "tv_live_fill_exit_rules_fired_total";
/// Counter: exit orders sent again for a position still open.
pub const RESENDS_COUNTER: &str = "tv_live_fill_exit_sent_again_total";
/// Counter: seconds an owed exit waited for data the chain trusts.
pub const WAITED_COUNTER: &str = "tv_live_fill_exit_waited_seconds_total";
/// Counter: strategy exits not placed because of their candle.
pub const UNTRUSTED_COUNTER: &str = "tv_live_fill_exit_signals_untrusted_total";
/// Counter: positions still open when exits may no longer be sent.
pub const NOT_CLOSED_COUNTER: &str = "tv_live_fill_exit_not_closed_total";

/// Publishes [`ExitCounters`] and logs each stuck or unclosed position count
/// once as it moves. Handles are resolved once.
pub struct ExitPublisher {
    watched: metrics::Gauge,
    owed: metrics::Gauge,
    without_stop: metrics::Gauge,
    fired: metrics::Counter,
    resends: metrics::Counter,
    waited: metrics::Counter,
    untrusted: metrics::Counter,
    not_closed: metrics::Counter,
    last: ExitCounters,
}

impl Default for ExitPublisher {
    /// Resolves the handles, registering every series at 0. Cold.
    fn default() -> Self {
        let p = Self {
            watched: metrics::gauge!(WATCHED_GAUGE),
            owed: metrics::gauge!(OWED_GAUGE),
            without_stop: metrics::gauge!(WITHOUT_STOP_GAUGE),
            fired: metrics::counter!(FIRED_COUNTER),
            resends: metrics::counter!(RESENDS_COUNTER),
            waited: metrics::counter!(WAITED_COUNTER),
            untrusted: metrics::counter!(UNTRUSTED_COUNTER),
            not_closed: metrics::counter!(NOT_CLOSED_COUNTER),
            last: ExitCounters::default(),
        };
        p.watched.set(0.0);
        p.owed.set(0.0);
        p.without_stop.set(0.0);
        for c in [&p.fired, &p.resends, &p.waited, &p.untrusted, &p.not_closed] {
            c.increment(0);
        }
        p
    }
}

/// Pre-registers all 8 [`ExitPublisher`] gauges and counters at 0 at boot so
/// Prometheus scrapes see every exit-watch series even while the chain idles.
pub(super) fn register_exit_metrics() {
    let _ = ExitPublisher::default();
}

impl ExitPublisher {
    /// Adds what moved since the last call. O(1); allocates only for a log
    /// line.
    pub(super) fn publish(&mut self, c: ExitCounters) {
        let last = std::mem::replace(&mut self.last, c);
        // APPROVED: at most MAX_WATCHED_POSITIONS (256), exact in f64.
        #[allow(clippy::cast_precision_loss)]
        {
            self.watched.set(c.watched_now as f64);
            self.owed.set(c.owed_now as f64);
            self.without_stop.set(c.without_stop_now as f64);
        }
        self.fired.increment(c.fired.saturating_sub(last.fired));
        self.resends
            .increment(c.resends.saturating_sub(last.resends));
        self.waited.increment(
            c.waited_untrusted_secs
                .saturating_sub(last.waited_untrusted_secs),
        );
        self.untrusted
            .increment(c.untrusted_signals.saturating_sub(last.untrusted_signals));
        self.not_closed
            .increment(c.not_closed.saturating_sub(last.not_closed));
        if c.stuck > last.stuck {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_exit_stuck",
                positions = c.stuck - last.stuck,
                owed_now = c.owed_now,
                "live paper fill chain: an exit has not closed its paper position in time; it \
                 is still being sent again (paper only, no broker order)"
            );
        }
        if c.not_closed > last.not_closed {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_exit_not_closed",
                positions = c.not_closed - last.not_closed,
                "live paper fill chain: paper positions were still open at the last exit \
                 time and are written down as not closed (paper only, no broker order)"
            );
        }
        if c.intents_overflowed > last.intents_overflowed {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_intents_overflowed",
                lost = c.intents_overflowed - last.intents_overflowed,
                "live paper fill chain: the strategy asked for more orders in one call than \
                 the chain accepts; the extra ones were not seen (paper only)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tickvault_trading::brutex_host::InstrumentKey;
    use tickvault_trading::brutex_host::engine::IntentKind;

    /// 10:00:00 IST of a day.
    const T0: i64 = 1_779_321_600 + 36_000;

    fn watch(rules: Vec<ExitRule>) -> ExitWatch {
        ExitWatch::new(LiveFillExitWatchConfig::default(), rules, 4, 60)
    }

    fn entry(side: Side, stop: f64, target: f64, id: u64) -> OrderIntent {
        OrderIntent {
            key: InstrumentKey {
                security_id: 1,
                exchange_segment: 2,
            },
            timeframe: 0,
            kind: IntentKind::Entry,
            side,
            qty_lots: 1,
            entry_price: 0.0,
            stop_loss: stop,
            target,
            intent_id: id,
            at_ist_secs: 0,
        }
    }

    fn at(net: i64) -> PositionNow {
        PositionNow {
            net,
            any_held: false,
            exit_held: false,
        }
    }

    /// Instrument 0 holds 10 shares bought at 100.00, stop 95.00.
    fn holding() -> ExitWatch {
        let mut w = watch(Vec::new());
        w.entry_held(0, 7, 100.0, T0 - 1, 0);
        w.entry_done(0);
        w.entry_filled(
            0,
            (10, 10),
            10_000,
            T0,
            EntryLevels {
                stop_paise: Some(9_500),
                target_paise: None,
            },
        );
        w
    }

    #[test]
    fn test_judge_entry_refuses_what_the_watch_could_not_act_on() {
        let w = watch(Vec::new());
        let ok = |i: &OrderIntent| w.judge_entry(0, i, 10_000, 36_000);
        assert_eq!(
            ok(&entry(Side::Buy, 95.0, 110.0, 1)),
            Ok(EntryLevels {
                stop_paise: Some(9_500),
                target_paise: Some(11_000)
            })
        );
        assert!(ok(&entry(Side::Sell, 105.0, 90.0, 1)).is_ok());
        for (i, why) in [
            (entry(Side::Buy, 0.0, 0.0, 1), REASON_NO_STOP),
            (entry(Side::Buy, 100.0, 0.0, 1), REASON_BAD_STOP),
            (entry(Side::Buy, f64::NAN, 0.0, 1), REASON_BAD_STOP),
            (entry(Side::Buy, -5.0, 0.0, 1), REASON_BAD_STOP),
            (entry(Side::Sell, 95.0, 0.0, 1), REASON_BAD_STOP),
            (entry(Side::Buy, 95.0, 99.0, 1), REASON_BAD_TARGET),
            (
                entry(Side::Sell, 105.0, f64::INFINITY, 1),
                REASON_BAD_TARGET,
            ),
        ] {
            assert_eq!(ok(&i), Err(why), "{i:?}");
        }
        let mut priced = entry(Side::Buy, 95.0, 0.0, 1);
        priced.entry_price = 99.0;
        assert_eq!(ok(&priced), Err(REASON_ENTRY_PRICE));
        assert_eq!(
            w.judge_entry(0, &entry(Side::Buy, 95.0, 0.0, 1), 10_000, 54_600),
            Err(REASON_AFTER_SQUARE_OFF)
        );
        // A recipe stop is a stop.
        let w = watch(vec![ExitRule::Stop { distance_paise: 50 }]);
        assert!(
            w.judge_entry(0, &entry(Side::Buy, 0.0, 0.0, 1), 10_000, 36_000)
                .is_ok()
        );
        let mut w = holding();
        let again = entry(Side::Buy, 95.0, 0.0, 7);
        assert_eq!(
            w.judge_entry(0, &again, 10_000, 36_000),
            Err(REASON_REPEATED_INTENT)
        );
        // The same id from another strategy is another order.
        w.set_asker(1);
        assert!(w.judge_entry(0, &again, 10_000, 36_000).is_ok());
        w.set_asker(0);
        w.owe(0, ExitWhy::SquareOff, 0, T0);
        let other = entry(Side::Buy, 95.0, 0.0, 8);
        assert_eq!(
            w.judge_entry(0, &other, 10_000, 36_000),
            Err(REASON_EXIT_OWED)
        );
        assert!(w.judge_entry(1, &other, 10_000, 36_000).is_ok());
        let mut small = ExitWatch::new(LiveFillExitWatchConfig::default(), Vec::new(), 1, 60);
        small.slot_of.push(NO_SLOT);
        small.entry_held(0, 1, 100.0, T0, 0);
        assert_eq!(
            small.judge_entry(1, &other, 10_000, 36_000),
            Err(REASON_WATCH_FULL)
        );
    }

    #[test]
    fn test_plan_keeps_sending_until_the_position_is_flat_and_then_frees_the_slot() {
        let mut w = holding();
        assert_eq!(w.plan(0, T0, at(10)), Step::Nothing);
        w.on_second(0, (T0 + 1, 9_600, 9_490), 95.5, 1);
        assert_eq!(
            w.plan(0, T0 + 1, at(10)),
            Step::Send {
                side: Side::Sell,
                shares: 10
            }
        );
        let t = w.tag(0, 10, T0 + 1).expect("tag");
        assert_eq!(t.text(), "stop;try=1;left=10;level=9500;ref=10000");
        assert_eq!(t.event, LiveOrderEventKind::Stop);
        w.sent(0, T0 + 1, true);
        // In the held book: nothing more. Filled short: again, as a change.
        let mut held = at(10);
        held.exit_held = true;
        held.any_held = true;
        assert_eq!(w.plan(0, T0 + 5, held), Step::Nothing);
        assert_eq!(
            w.plan(0, T0 + 17, at(4)),
            Step::Send {
                side: Side::Sell,
                shares: 4
            }
        );
        assert_eq!(
            w.tag(0, 4, T0 + 17).map(|t| (t.event, t.attempt)),
            Some((LiveOrderEventKind::Modify, 2))
        );
        // A refusal waits 1, 2, 4 .. seconds and is never given up.
        w.sent(0, T0 + 17, false);
        assert!(matches!(w.plan(0, T0 + 18, at(4)), Step::Send { .. }));
        w.sent(0, T0 + 18, false);
        assert_eq!(w.plan(0, T0 + 19, at(4)), Step::Nothing);
        assert!(matches!(w.plan(0, T0 + 20, at(4)), Step::Send { .. }));
        // Closed by the chain's count but not yet answered: kept.
        w.order_sent(0);
        assert_eq!(w.plan(0, T0 + 21, at(0)), Step::Nothing);
        assert_eq!(w.slot_key(0), Some(0));
        w.order_answered(0);
        // The runtime booked nothing: still owed.
        assert!(matches!(w.plan(0, T0 + 60, at(4)), Step::Send { .. }));
        assert_eq!(w.counters().stuck, 1, "reported once");
        assert_eq!(w.plan(0, T0 + 61, at(0)), Step::Nothing);
        assert_eq!(w.slot_key(0), None);
    }

    #[test]
    fn test_plan_squares_off_and_writes_an_unclosed_position_down_once() {
        let mut w = holding();
        let sq = 1_779_321_600 + 54_600;
        assert_eq!(w.plan(0, sq - 2, at(10)), Step::Nothing);
        assert!(matches!(w.plan(0, sq - 1, at(10)), Step::Send { .. }));
        assert_eq!(
            w.tag(0, 10, sq - 1).map(|t| t.event),
            Some(LiveOrderEventKind::SquareOff)
        );
        w.on_second(0, (sq + 5, 9_900, 9_700), 98.0, 1);
        w.on_second(0, (sq + 6, 9_950, 9_800), 98.0, 1);
        let end = 1_779_321_600 + 55_800;
        assert!(matches!(w.plan(0, end - 2, at(10)), Step::Send { .. }));
        assert_eq!(
            w.plan(0, end - 1, at(10)),
            Step::NotClosed {
                side: Side::Sell,
                shares: 10,
                worst_paise: 9_700
            }
        );
        assert_eq!(w.plan(0, end, at(10)), Step::Nothing);
        assert_eq!(w.counters().not_closed, 1);
    }

    #[test]
    fn test_entry_filled_replays_the_seconds_traded_while_the_entry_was_filling() {
        let mut w = watch(Vec::new());
        w.entry_held(0, 1, 100.0, T0 - 1, 0);
        w.on_second(0, (T0, 10_050, 9_990), 100.0, 1);
        w.on_second(0, (T0 + 1, 10_000, 9_400), 95.0, 1);
        w.on_second(0, (T0 + 2, 10_100, 10_000), 101.0, 1);
        w.entry_done(0);
        let levels = EntryLevels {
            stop_paise: Some(9_500),
            target_paise: None,
        };
        w.entry_filled(0, (10, 10), 10_010, T0, levels);
        assert_eq!(w.owed_keep(0), Some(0), "the stop was touched at T0 + 1");
        assert!(matches!(w.plan(0, T0 + 3, at(10)), Step::Send { .. }));
        assert_eq!(w.counters().fired, 1);
    }

    /// Regression: an add-on's own stop, touched while that add-on was still
    /// filling, was lost once the price came back.
    #[test]
    fn test_regression_entry_filled_replays_an_add_ons_own_stop_and_target() {
        let add_on = |low: i64, high: i64, levels: EntryLevels| {
            let mut w = holding();
            // Traded before the add-on could fill: not its business.
            w.entry_held(0, 8, 100.0, T0, 0);
            w.on_second(0, (T0 + 1, 10_900, 9_600), 100.0, 1);
            w.on_second(0, (T0 + 2, high, low), 100.0, 1);
            w.on_second(0, (T0 + 3, 10_100, 10_050), 101.0, 1);
            w.entry_done(0);
            w.entry_filled(0, (10, 20), 10_000, T0 + 2, levels);
            (w.owed_keep(0), w.counters().fired)
        };
        let levels = |stop: i64, target: Option<i64>| EntryLevels {
            stop_paise: Some(stop),
            target_paise: target,
        };
        assert_eq!(add_on(9_700, 10_000, levels(9_800, None)), (Some(0), 1));
        assert_eq!(add_on(9_850, 10_000, levels(9_800, None)), (None, 0));
        let both = levels(9_800, Some(10_500));
        assert_eq!(add_on(9_900, 10_600, both), (Some(0), 1));
        assert_eq!(add_on(9_900, 10_400, both), (None, 0));
        assert_eq!(add_on(9_700, 10_000, EntryLevels::default()), (None, 0));
    }

    #[test]
    fn test_owe_a_part_exit_stops_at_what_should_remain_and_a_stop_takes_over() {
        let mut w = holding();
        assert!(w.owe(0, ExitWhy::Strategy, 6, T0));
        w.strategy_exit_held(0);
        assert_eq!(
            w.plan(0, T0 + 1, at(8)),
            Step::Send {
                side: Side::Sell,
                shares: 2
            }
        );
        assert_eq!(w.plan(0, T0 + 2, at(6)), Step::Nothing);
        assert_eq!(w.owed_keep(0), None, "done");
        w.owe(0, ExitWhy::Strategy, 3, T0);
        w.on_second(0, (T0 + 3, 9_600, 9_400), 94.0, 1);
        assert_eq!(w.owed_keep(0), Some(0));
        assert_eq!(w.tag(0, 6, T0 + 3).map(|t| t.why.label()), Some("stop"));
        // The strategy cannot loosen it, nor can a doubtful candle drop it.
        w.owe(0, ExitWhy::Strategy, 5, T0);
        w.forget_strategy_exit(0);
        assert_eq!(w.owed_keep(0), Some(0));
        assert!(!w.owe(2, ExitWhy::Strategy, 0, T0), "not watched");
        let mut w = holding();
        w.owe(0, ExitWhy::Strategy, 0, T0);
        w.forget_strategy_exit(0);
        assert_eq!(w.owed_keep(0), None);
        assert_eq!(w.counters().untrusted_signals, 1);
    }

    /// Two exits that overlapped leave the chain's count on the other side
    /// until the runtime answers: never an exit of a position nobody holds.
    #[test]
    fn test_plan_never_sends_an_exit_against_a_count_on_the_other_side() {
        let mut w = holding();
        w.owe(0, ExitWhy::SquareOff, 0, T0);
        w.order_sent(0);
        w.order_sent(0);
        assert_eq!(w.plan(0, T0 + 1, at(-10)), Step::Nothing);
        w.order_answered(0);
        w.order_answered(0);
        // A later entry's fill read against that count is still a long.
        w.entry_filled(0, (4, -6), 10_100, T0 + 1, EntryLevels::default());
        assert_eq!(w.plan(0, T0 + 1, at(-6)), Step::Nothing);
        // The runtime still holds four: asked for, on the right side.
        assert_eq!(
            w.plan(0, T0 + 2, at(4)),
            Step::Send {
                side: Side::Sell,
                shares: 4
            }
        );
    }

    #[test]
    fn test_entry_filled_reads_the_side_off_the_fill_not_the_count() {
        let stop = |p: i64| EntryLevels {
            stop_paise: Some(p),
            target_paise: None,
        };
        // Bought ten while the count read minus ten: a long, watched.
        let mut w = watch(Vec::new());
        w.entry_held(0, 1, 100.0, T0 - 1, 0);
        w.entry_done(0);
        w.entry_filled(0, (10, 0), 10_000, T0, stop(9_500));
        w.on_second(0, (T0 + 1, 9_600, 9_500), 95.0, 1);
        assert_eq!(
            w.plan(0, T0 + 1, at(10)),
            Step::Send {
                side: Side::Sell,
                shares: 10
            }
        );
        // A sale that only closes part of a long leaves its stop alone.
        let mut w = holding();
        w.entry_filled(0, (-4, 6), 10_000, T0, stop(10_500));
        w.on_second(0, (T0 + 1, 10_600, 9_900), 100.0, 1);
        assert_eq!(w.owed_keep(0), None);
        // One that turns it over is a short with its own stop.
        w.entry_filled(0, (-16, -10), 10_000, T0 + 2, stop(10_500));
        w.on_second(0, (T0 + 2, 10_500, 9_900), 100.0, 1);
        assert_eq!(
            w.plan(0, T0 + 2, at(-10)),
            Step::Send {
                side: Side::Buy,
                shares: 10
            }
        );
    }

    /// The first entry was never booked: its fired stop does not close the
    /// second entry, whose own seconds are all replayed.
    #[test]
    fn test_plan_drops_the_rules_of_a_position_the_runtime_refused() {
        let mut w = holding();
        w.entry_held(0, 8, 100.0, T0, 0);
        w.on_second(0, (T0 + 1, 9_600, 9_490), 95.5, 1);
        assert_eq!(w.owed_keep(0), Some(0), "the first stop fired");
        let mut filling = at(0);
        filling.any_held = true;
        assert_eq!(w.plan(0, T0 + 1, filling), Step::Nothing);
        assert_eq!(w.owed_keep(0), None);
        let levels = EntryLevels {
            stop_paise: Some(9_400),
            target_paise: None,
        };
        w.entry_done(0);
        w.entry_filled(0, (10, 10), 9_550, T0 + 1, levels);
        assert_eq!(w.owed_keep(0), None, "9,490 is above the second stop");
        w.on_second(0, (T0 + 2, 9_500, 9_400), 94.0, 1);
        assert_eq!(w.owed_keep(0), Some(0));
        // A strategy exit was sized against the held entry: it stays, and a
        // part exit is not called done while that entry still fills.
        let mut w = holding();
        w.entry_held(0, 8, 100.0, T0, 0);
        w.owe(0, ExitWhy::Strategy, 15, T0);
        let mut both = at(10);
        both.any_held = true;
        assert_eq!(w.plan(0, T0 + 1, both), Step::Nothing);
        assert_eq!(w.owed_keep(0), Some(15));
        w.entry_done(0);
        w.entry_filled(0, (10, 20), 10_000, T0 + 1, EntryLevels::default());
        assert_eq!(
            w.plan(0, T0 + 2, at(20)),
            Step::Send {
                side: Side::Sell,
                shares: 5
            }
        );
    }

    /// A window that filled no whole lot is followed by a full one, and none
    /// runs past the last exit second.
    #[test]
    fn test_exit_window_ended_thin_asks_for_the_full_window_within_the_day() {
        let mut w = holding();
        w.owe(0, ExitWhy::SquareOff, 0, T0);
        let window = |w: &ExitWatch, sec: i64| w.tag(0, 10, sec).map(|t| t.window_secs);
        assert_eq!(window(&w, T0), Some(15));
        w.exit_window_ended(0, true);
        assert_eq!(window(&w, T0), Some(60));
        let end = 1_779_321_600 + 55_800;
        assert_eq!(window(&w, end - 21), Some(20));
        assert_eq!(window(&w, end - 2), Some(1));
        w.exit_window_ended(0, false);
        assert_eq!(window(&w, T0), Some(15));
    }

    #[test]
    fn test_begin_round_runs_a_second_once_and_clear_forgets_positions() {
        let mut w = holding();
        assert!(w.begin_round(T0));
        assert!(!w.begin_round(T0));
        assert!(!w.begin_round(T0 - 1));
        w.waited();
        w.note_overflow(3);
        assert_eq!(w.counters().waited_untrusted_secs, 1);
        assert_eq!(w.counters().intents_overflowed, 3);
        assert_eq!(w.last_trade(0).map(|t| t.1), Some(T0 - 1));
        w.clear();
        assert_eq!(w.slot_key(0), None);
        assert_eq!(w.last_trade(0), None);
        assert!(w.begin_round(T0), "a new day starts over");
        assert!(w.slots() > 0);
    }

    #[test]
    fn test_exit_publisher_publish_takes_the_totals() {
        let mut p = ExitPublisher::default();
        let c = ExitCounters {
            stuck: 1,
            not_closed: 1,
            intents_overflowed: 1,
            ..ExitCounters::default()
        };
        p.publish(c);
        assert_eq!(p.last, c);
    }

    proptest! {
        /// However the fills, refusals and reports fall, an owed exit asks
        /// for exactly the shares still open, on the closing side, and never
        /// stops asking while something is open before the last exit second.
        #[test]
        fn proptest_plan_never_over_closes_and_never_forgets(
            sold in any::<bool>(),
            size in 1i64..500,
            steps in prop::collection::vec((0i64..120, any::<bool>()), 1..60),
        ) {
            let sign = if sold { -1 } else { 1 };
            let mut w = watch(Vec::new());
            w.entry_held(0, 1, 100.0, T0 - 1, 0);
            w.entry_done(0);
            w.entry_filled(0, (sign * size, sign * size), 10_000, T0, EntryLevels::default());
            w.owe(0, ExitWhy::SquareOff, 0, T0);
            let mut open = size;
            let mut sec = T0;
            for (fill, held) in steps {
                if open == 0 {
                    break;
                }
                let mut sent = false;
                for _ in 0..=MAX_BACKOFF_SECS {
                    sec += 1;
                    if let Step::Send { side, shares } = w.plan(0, sec, at(sign * open)) {
                        prop_assert_eq!(shares, open);
                        prop_assert_eq!(side == Side::Buy, sold);
                        w.sent(0, sec, held);
                        if held {
                            open -= fill.min(open);
                        }
                        sent = true;
                        break;
                    }
                }
                prop_assert!(sent, "an open position was forgotten");
            }
            if open == 0 {
                prop_assert_eq!(w.plan(0, sec + 1, at(0)), Step::Nothing);
                prop_assert_eq!(w.slot_key(0), None);
            }
        }
    }
}
