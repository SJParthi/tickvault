//! The one boundary where brutex's strategy crate plugs in (contract §2.2).
//!
//! tickvault never implements strategy logic itself (rule
//! `brutex-strategy-host-2026-10-29.md`). When the crate exists, an adapter maps
//! its API onto [`StrategyEngine`]. [`ReferenceDouble`] is a TEST DOUBLE with a
//! fixed, documented toy rule, used only by tests and the fixture dry run; it is
//! not a strategy and never trades.

use super::contract_sheet::ContractFacts;
use super::recipe::{ParamSnapshot, Recipe};
use super::strike_rule::ContractRule;
use super::{InstrumentKey, Refusal};

/// One closed candle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarInput {
    pub key: InstrumentKey,
    /// Index into the recipe's `timeframes`.
    pub timeframe: u8,
    /// Bar open time, IST seconds since the epoch.
    pub open_ist_secs: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: u64,
}

/// One side of the best quote on a tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuoteSide {
    pub price: f64,
    pub qty: u32,
}

impl QuoteSide {
    /// One side of the feed's book, or `None` when it is empty (Dhan sends 0
    /// for a missing side, and a packet with no book carries 0 too) or not a
    /// usable price. Per tick on the paper chain's own thread, never on the
    /// frame drain: O(1), no allocation.
    #[inline]
    #[must_use]
    pub fn from_feed(price: f32, qty: u32) -> Option<Self> {
        (price.is_finite() && price > 0.0 && qty > 0).then(|| Self {
            price: tickvault_common::price_precision::f32_to_f64_clean(price),
            qty,
        })
    }
}

/// One live tick, as tickvault can supply it. What tickvault does not know is
/// `None`, never 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickInput {
    pub key: InstrumentKey,
    pub exchange_time_ist_secs: u32,
    pub receipt_ns: i64,
    pub ltp: f64,
    pub cumulative_volume: u64,
    /// `None` when the packet carried no book, or nobody bids.
    pub best_bid: Option<QuoteSide>,
    /// `None` when the packet carried no book, or nobody offers.
    pub best_ask: Option<QuoteSide>,
    /// Open interest. Always `None` today: the live tap does not carry it, so
    /// a strategy that needs it must refuse, never read a false zero.
    pub open_interest: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IntentKind {
    Entry,
    Exit,
}

/// What the crate asks tickvault to do. tickvault's own risk checks come after.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrderIntent {
    pub key: InstrumentKey,
    pub timeframe: u8,
    pub kind: IntentKind,
    pub side: Side,
    pub qty_lots: u32,
    /// 0.0 = market.
    pub entry_price: f64,
    pub stop_loss: f64,
    pub target: f64,
    pub intent_id: u64,
    pub at_ist_secs: i64,
}

/// How much of the instrument list a candle end can be trusted for. Counts of
/// instruments, except `late_ticks` (prints that arrived after their candle
/// had been closed for the instrument).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coverage {
    /// Instruments in the approved list.
    pub expected: u32,
    /// Candles handed over for this end. The rest did not trade in it, or were
    /// not heard.
    pub candles: u32,
    /// No packet at all today.
    pub unheard: u32,
    /// First packet arrived after the candle had opened: a partial candle.
    pub heard_late: u32,
    /// The day volume is known to be short.
    pub volume_unknown: u32,
    pub late_ticks: u32,
    /// Lost ticks, a feed gap, a clock step or a mid-session start touched the
    /// candle: any instrument may be short.
    pub gap: bool,
}

impl Coverage {
    /// Instruments whose candle (or silence) can be compared with the others,
    /// basis points of the list; 0 under a gap or for an empty list. A late
    /// print counts as one instrument each, so this never reads high. O(1).
    #[must_use]
    pub fn trusted_bps(&self) -> u16 {
        if self.gap || self.expected == 0 {
            return 0;
        }
        let lost = u64::from(self.unheard)
            .saturating_add(u64::from(self.heard_late))
            .saturating_add(u64::from(self.volume_unknown))
            .saturating_add(u64::from(self.late_ticks));
        let expected = u64::from(self.expected);
        let bps = expected.saturating_sub(lost) * 10_000 / expected;
        u16::try_from(bps).unwrap_or(10_000)
    }
}

/// A candle time that is finished for every instrument: each candle of
/// `timeframe` ending at `end_ist_secs` has been handed over, and no more of
/// them will come. Sent for every candle time of the session, traded or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandleEnd {
    /// Index into the recipe's `timeframes`.
    pub timeframe: u8,
    /// First IST second the candle covers.
    pub start_ist_secs: i64,
    /// First IST second it does NOT cover: the decision time.
    pub end_ist_secs: i64,
    pub coverage: Coverage,
    /// `coverage` reaches the recipe's `min_coverage_bps`. When false the host
    /// refuses any entry decided on this end; an exit still goes out.
    pub usable: bool,
}

/// A fixed-capacity sink: no allocation on the hot path. Pushing past the
/// capacity is refused and counted, never grown.
#[derive(Debug)]
pub struct IntentSink {
    buf: Vec<OrderIntent>,
    /// The contract rule of each intent, same positions as `buf`.
    rules: Vec<Option<ContractRule>>,
    /// The strategy slot each intent came from (`owners[i]` for `buf[i]`).
    owners: Vec<u8>,
    /// The slot the next pushes are stamped with (0 for a single engine).
    owner: u8,
    cap: usize,
    overflowed: u64,
}

impl IntentSink {
    /// Allocates once, at construction (cold).
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            rules: Vec::with_capacity(cap),
            owners: Vec::with_capacity(cap),
            owner: 0,
            cap,
            overflowed: 0,
        }
    }
    /// Stamps every later push with strategy slot `owner`, until the next
    /// call or [`Self::clear`]. O(1).
    pub fn set_owner(&mut self, owner: u8) {
        self.owner = owner;
    }
    /// The strategy slot intent `i` came from; 0 past the end. O(1).
    #[must_use]
    pub fn owner(&self, i: usize) -> u8 {
        self.owners.get(i).copied().unwrap_or(0)
    }
    /// O(1), no allocation.
    pub fn push(&mut self, intent: OrderIntent) -> bool {
        self.push_with(intent, None)
    }
    /// An order for the contract `rule` names, instead of for `intent.key`:
    /// the key stays the UNDERLYING whose bar gave the signal. An exit closes
    /// what entries with the same underlying and rule opened. O(1), no
    /// allocation.
    pub fn push_by_rule(&mut self, intent: OrderIntent, rule: ContractRule) -> bool {
        self.push_with(intent, Some(rule))
    }
    fn push_with(&mut self, intent: OrderIntent, rule: Option<ContractRule>) -> bool {
        if self.buf.len() >= self.cap {
            self.overflowed = self.overflowed.saturating_add(1);
            return false;
        }
        self.buf.push(intent);
        self.rules.push(rule);
        self.owners.push(self.owner);
        true
    }
    /// The contract rule of intent `i`, if it names one. O(1).
    #[must_use]
    pub fn rule_of(&self, i: usize) -> Option<ContractRule> {
        self.rules.get(i).copied().flatten()
    }
    #[must_use]
    pub fn intents(&self) -> &[OrderIntent] {
        &self.buf
    }
    #[must_use]
    pub fn overflowed(&self) -> u64 {
        self.overflowed
    }
    /// Counts `n` intents turned away before they reached this sink (by a
    /// strategy's own list, when several share the chain). O(1).
    pub fn note_overflowed(&mut self, n: u64) {
        self.overflowed = self.overflowed.saturating_add(n);
    }
    /// O(1) (truncate keeps capacity).
    pub fn clear(&mut self) {
        self.buf.clear();
        self.rules.clear();
        self.owners.clear();
        self.owner = 0;
    }
}

/// How one order the strategy asked for ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderOutcome {
    /// Every lot asked for was booked.
    Filled,
    /// Some lots were booked; the rest was cancelled.
    PartFilled,
    /// Nothing filled inside the fill window; the order was cancelled.
    NotFilled,
    /// No order was placed, or none of its fill was booked. Nothing changed.
    Refused,
}

/// What really happened to one [`OrderIntent`], told back to the strategy
/// once: when it is refused, or when the order runtime has booked it. `Copy`,
/// no heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderNotice {
    /// The slot of the strategy that asked (0 when only one runs).
    pub strategy: u8,
    /// The strategy's own id for the intent.
    pub intent_id: u64,
    pub key: InstrumentKey,
    /// `true` when the intent asked to close.
    pub exit: bool,
    pub side: Side,
    pub outcome: OrderOutcome,
    /// Lots the order was sent with (an exit may be cut to the lots held);
    /// for a refusal before any order, the lots asked for.
    pub asked_lots: u32,
    /// Lots really booked.
    pub filled_lots: u32,
    /// Average price per share of the booked lots, paise; `None` when nothing
    /// was booked.
    pub avg_price_paise: Option<i64>,
    /// Signed lots this strategy holds in the contract after this order.
    pub net_lots: i64,
    /// When tickvault learned the outcome, IST epoch nanoseconds.
    pub at_ist_ns: i64,
}

/// The engine's own answer to "are the readings of this instrument and
/// timeframe usable?" (brutex's ready flags). tickvault never works it out
/// itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Every reading the strategy's rules use has seen enough candles.
    Ready,
    NotReady,
    /// The engine does not report readiness. Treated as not ready.
    Unknown,
}

/// The boundary. Contract R3–R7: deterministic, no I/O, no blocking, no
/// allocation in `on_tick`/`on_bar`/`bar_values` after `configure`, O(1) per call
/// in the number of instruments, never panics.
pub trait StrategyEngine {
    /// The contract sheet: strike, call or put, expiry, lot, days left and
    /// underlying of every contract in the universe. Called once, BEFORE
    /// [`Self::configure`], which must not clear it; spot instruments have no
    /// row. Cold; may allocate. An engine that needs no contract facts keeps
    /// this default. The check-file replay supplies no sheet.
    ///
    /// # Errors
    /// The engine refuses the sheet; the chain then does not start.
    fn load_contracts(&mut self, _sheet: &[ContractFacts]) -> Result<(), Refusal> {
        Ok(())
    }
    /// Sizes all state. Cold; may allocate.
    fn configure(
        &mut self,
        recipe: &Recipe,
        params: Option<&ParamSnapshot>,
        universe: &[InstrumentKey],
    ) -> Result<(), Refusal>;
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink);
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink);
    /// Every instrument's candle for one candle time has been handed over (see
    /// [`CandleEnd`]). The one call that may cost O(instruments): ranking the
    /// list is a question about all of them. No allocation, no I/O. Called only
    /// for a recipe with a `session` block. An intent's `at_ist_secs` is the
    /// candle's START, as for [`Self::on_bar`].
    fn on_candle_end(&mut self, _end: &CandleEnd, _out: &mut IntentSink) {}
    /// Once a second in the session, traded or not, by the WALL clock (the
    /// usual wait behind it), so a late feed cannot delay a time exit. While
    /// the feed is late, candles and candle ends before `now_ist_secs` can
    /// still follow; after a stall only the newest second is sent. For time
    /// exits; the host refuses an entry from here. O(open positions), no allocation. Called only for a recipe with a
    /// `session` block.
    fn on_clock(&mut self, _now_ist_secs: i64, _out: &mut IntentSink) {}
    /// What really happened to an intent this engine returned: exactly one
    /// call per intent while `[strategy_books]` is on, never per tick. Same
    /// rules as `on_bar` (R3-R7). It may not ask for an order here; it decides
    /// on its next bar. The default ignores it.
    ///
    /// An intent the full sink turned away (`push` said `false`) was never
    /// asked. Three cases get no call: tickvault restarted before the answer, the
    /// trading day rolled over, or the answer itself was lost (its channel was
    /// full; counted and logged). An engine must not wait for ever.
    fn on_order_update(&mut self, _notice: &OrderNotice) {}
    /// The value columns, in order, that `bar_values` writes (must equal the
    /// check file's header).
    fn value_columns(&self) -> &[String];
    /// The values after the latest bar of `(key, timeframe)`; returns false if
    /// that instrument has had no bar.
    fn bar_values(&self, key: InstrumentKey, timeframe: u8, out: &mut [f64]) -> bool;
    /// Clears all loaded configuration and state so a refused or failed load
    /// never leaves an unaccepted candidate active on the engine.
    ///
    /// Default implementation is a no-op for legacy test doubles; real engines
    /// and [`ReferenceDouble`] clear their active state and stop emitting
    /// intents until the next [`Self::configure`] succeeds.
    fn reset(&mut self) {}

    /// Whether `(key, timeframe)` may be traded on now. May go back to not
    /// ready. O(1), no allocation: asked once per closed candle.
    fn ready(&self, _key: InstrumentKey, _timeframe: u8) -> Readiness {
        Readiness::Unknown
    }
    /// Warm-up only: the candles that follow are of IST day `ist_day` (days
    /// since 1970-01-01); `regular` is false for a special session (Muhurat),
    /// which must not become the "previous day". Cold.
    fn on_history_day(&mut self, _ist_day: i64, _regular: bool) {}
    /// Warm-up only: the last history candle was handed over. Every order the
    /// engine asked for on history was thrown away, so it must now hold no
    /// position and no open order, while keeping its indicator state. Cold.
    fn on_history_end(&mut self) {}
}

// O(1) EXEMPT: begin — the test double: used by tests and the fixture dry run, never on the live path.

/// TEST DOUBLE. Toy rule, documented so fixtures can be written by hand:
/// values `[close, prev_close]`; an `Entry`/`Buy` of 1 lot when close > prev
/// close, an `Exit`/`Sell` when close < prev close, else nothing; market entry,
/// stop-loss `close - 1.0`, target `close + 2.0`. Not a strategy; never trades.
#[derive(Debug, Default)]
pub struct ReferenceDouble {
    columns: Vec<String>,
    slots: std::collections::HashMap<(InstrumentKey, u8), (f64, f64)>,
    next_id: u64,
    disarmed: bool,
}

impl ReferenceDouble {
    #[must_use]
    pub fn new() -> Self {
        Self {
            columns: vec!["close".to_owned(), "prev_close".to_owned()],
            slots: std::collections::HashMap::with_capacity(64),
            next_id: 1,
            disarmed: false,
        }
    }
}

impl StrategyEngine for ReferenceDouble {
    fn configure(
        &mut self,
        recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        if universe.is_empty() {
            return Err(Refusal::Engine("empty universe".to_owned()));
        }
        self.slots.clear();
        self.slots.reserve(universe.len() * recipe.timeframes.len());
        self.next_id = 1;
        self.disarmed = false;
        Ok(())
    }

    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}

    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        if self.disarmed {
            return;
        }
        let slot = self
            .slots
            .entry((bar.key, bar.timeframe))
            .or_insert((f64::NAN, f64::NAN));
        let prev = slot.0;
        *slot = (bar.close, prev);
        if prev.is_nan() {
            return;
        }
        let (kind, side) = if bar.close > prev {
            (IntentKind::Entry, Side::Buy)
        } else if bar.close < prev {
            (IntentKind::Exit, Side::Sell)
        } else {
            return;
        };
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        out.push(OrderIntent {
            key: bar.key,
            timeframe: bar.timeframe,
            kind,
            side,
            qty_lots: 1,
            entry_price: 0.0,
            stop_loss: bar.close - 1.0,
            target: bar.close + 2.0,
            intent_id: id,
            at_ist_secs: bar.open_ist_secs,
        });
    }

    fn value_columns(&self) -> &[String] {
        &self.columns
    }

    fn bar_values(&self, key: InstrumentKey, timeframe: u8, out: &mut [f64]) -> bool {
        if self.disarmed {
            return false;
        }
        match self.slots.get(&(key, timeframe)) {
            Some(&(close, prev)) if out.len() >= 2 => {
                out[0] = close;
                out[1] = if prev.is_nan() { 0.0 } else { prev };
                true
            }
            _ => false,
        }
    }

    fn reset(&mut self) {
        self.slots.clear();
        self.next_id = 1;
        self.disarmed = true;
    }
}
// O(1) EXEMPT: end
