//! The paper fill chain itself (plan item LF-6b): ticks in, strategy candles,
//! the approved strategy engine, held would-be orders, paper commands and
//! event rows out.
//!
//! Pure: no clock, no channel, no thread. [`LiveFillChain::on_tap`] takes one
//! tick, [`LiveFillChain::on_pass`] takes the wall and monotonic clocks, and
//! everything the chain wants sent is left in an outbox the thread drains
//! ([`LiveFillChain::drain_outputs`]). That keeps every rule testable with a
//! hand-driven clock.
//!
//! PAPER ONLY. The chain's only way out is [`PaperCmd`], which the order
//! runtime refuses unless its OMS is dry-run. The chain defines no strategy:
//! every decision comes from the engine it was given (brutex's crate, behind
//! [`StrategyEngine`]).
//!
//! # Per tick (the hot path of the `tv-live-fill` thread)
//!
//! [`LiveFillChain::on_tap`]: the stream watch (O(1)), the held-order taint
//! check when the watch tainted a stretch (O(64), rare), and one hash probe
//! for the instrument's index. EVERY packet of a listed instrument, a repeat
//! quote or an older trade too, then costs one array store of when it arrived
//! (`option_updates`). For a tick that carried a NEW trade there follow the
//! candle book's `on_tick` (one hash probe plus O(frames)), the book quote,
//! the late-price marks, the engine's `on_tick` (its own O(1) contract), and
//! one queue push per bar the tick closed (O(opening ends) for its release
//! instant). A repeat quote or a first-sight packet (`new_trade` false)
//! otherwise only refreshes the best bid/ask: its trade time and price are
//! old and never reach a candle or the engine. A real but OLDER trade
//! (`older_trade`) otherwise goes through the candle book only: its price joins
//! the bar it belongs to, or counts late on a closed bar; it moves the close only
//! when it is not a stale packet and its second is at or past the close's, as
//! the fold's close does (LF-9 review); it never reaches the engine. No
//! allocation unless
//! the engine asks for an order on a tick (refused with a row; rows
//! allocate). DHAT-gated by `crates/app/tests/dhat_live_fill.rs`.
//!
//! An exit intent is reduce-only against the paper position the chain sent
//! (refused `exit_without_position` when none), and the runtime clamps it
//! again against the position it booked. Once an order filled something, the
//! instrument's 1 s closes are marked for the rest of the day.
//!
//! # Per pass
//!
//! [`LiveFillChain::on_pass`]: the clock-step check (O(1)), the book clock
//! (O(frames), plus the book's per-boundary scan), the release queue (see
//! `timing`), one hash probe per released 1 s bar, the engine's `on_bar` per
//! released strategy bar, and the held-order scan (O(64)). Per order (not per
//! tick): the limit price, `worst_fill`, and the event rows, which allocate
//! their text fields.

// The session bells: candle ends, the second's clock and the square-off.
#[path = "chain_bells.rs"]
mod bells;
pub(crate) use bells::REASON_SQUARE_OFF_REACHED;

use std::collections::HashMap;

use tickvault_common::owner_control::OwnerControl;
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::special_days::EntryGate;
use tickvault_common::strategy_books_config::MAX_STRATEGIES;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LIVE_ORDER_EVENTS_SYMBOL_NA, LiveCandleCloseBy, LiveLimitBound,
    LiveOrderEvent, LiveOrderEventKind, LiveOrderMode, LiveOrderSide,
};
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::{
    IntentKind, IntentSink, OrderIntent, QuoteSide, Readiness, Side, StrategyEngine, TickInput,
};
use tickvault_trading::brutex_host::live_candles::{
    CloseBy, ClosedBar, ClosedBars, LiveCandleBook, TickVerdict, TradeVolume,
};
use tickvault_trading::brutex_host::order_price::LimitBound;
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};
use tickvault_trading::brutex_host::strike_rule::StrikeBook;
use tickvault_trading::brutex_host::worst_fill::{SecondBar, rupees_to_paise};
use tickvault_trading::candles::multi_tf_aggregator::{
    CUMULATIVE_WRAP_SPAN, CUMULATIVE_WRAP_WINDOW,
};

use super::LATE_FILL_TICKS_KEY;
use super::exit_rules::EntryLevels;
use super::fill_window::{Finished, HeldOrder, MAX_PENDING_ORDERS, PendingBook};
use super::strategy_books::{OpenOrder, StrategyBooks};
use super::taint::{
    FEED_GAP_NS, StreamWatch, TaintRanges, TaintReason, chain_start_taint_in_window,
    session_open_ns_at,
};
use super::timing::{BookClock, DaySessionSchedule, ReleaseQueue};
use super::warm_gate::WarmGate;
use crate::contract_clock_book::ContractClockBook;
use crate::contract_quality::gate::QualityGate;
use crate::dhan_feed_stack::live_fill_tap::TapTick;
use crate::owner_trading::{OWNER_CLOSE_RETRY_SECS, REASON_OWNER_CLOSE, chain_reason};
use crate::price_bands::paper::{LimitAsk, PaperPriceLimits};
use crate::trade_safety::{REASON_FEED_TIME_ALARM, SafetySwitch, ist_day_of_ist_nanos};

/// The exit watch's hooks into this chain (`[live_fill.exit_watch]`, OFF).
#[path = "chain_exits.rs"]
mod exits;
use exits::ExitLink;

/// The market-wide halt inside the chain (`[market_halt]`, default off).
#[path = "chain_halt.rs"]
pub mod halt;

/// Trades still open from before a restart (`restart_safe`, OFF).
#[path = "chain_restart.rs"]
mod restart;
use restart::RestartLink;

// No new trade in an option whose price is not updating.
mod option_updates;
use option_updates::OptionUpdates;
pub use option_updates::{REASON_OPTION_NOT_UPDATING, UpdateLimits};

// Orders for a contract named by a rule ("CE ATM") instead of by its id.
mod rule_orders;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
/// Intents one engine call may return.
pub const INTENT_SINK_CAPACITY: usize = 64;
/// Outbox slots kept for decision rows and finished orders (every intent of
/// the released bars plus every finished order, with room to spare). Marks
/// never take these slots (LF-6b review round 3, finding 1).
const OUTBOX_ORDER_ROOM: usize = INTENT_SINK_CAPACITY * 8 + MAX_PENDING_ORDERS * 4;
/// Reason on a refusal row when a late price reached the decision candle.
pub const REASON_LATE_PRICE: &str = "skip:late_price";
/// The Reject reason of an order still held when the process stopped.
pub const REASON_PROCESS_SHUTDOWN: &str = "skip:process_shutdown";

/// Refusal reason: a late 1 s price moved a fill second whose share the held
/// order had already counted past its LIMIT (LF-9 review), so the share no
/// longer holds and no order is sent.
pub const REASON_LATE_FILL_PRICE: &str = "skip:late_fill_price";
/// Reason on a refusal row when the instrument's day volume is no longer the
/// candle fold's (LF-9 review, findings 3 and 9): ticks of it the tap ring
/// dropped could not be credited to the bars they belong to, so its candles
/// are short for the rest of the day and no ENTRY is placed on them (an
/// exit still goes out, LF-9 review second pass).
pub const REASON_DAY_VOLUME_UNKNOWN: &str = "day_volume_unknown";
/// Reason on a refusal row when the instrument's first packet of the day came
/// after the decision candle opened, so the candle is partial.
pub const REASON_FIRST_BAR_PARTIAL: &str = "first_bar_partial";
/// Reason on a refusal row when every held-order slot was taken.
pub const REASON_HELD_ORDERS_FULL: &str = "held_orders_full";
/// Reasons on refusal rows that say nothing about the decision candle.
pub const REASON_NO_CONTRACT_SPEC: &str = "no_contract_spec";
pub const REASON_BAD_LAST_PRICE: &str = "bad_last_price";
pub const REASON_LIMIT_REFUSED: &str = "limit_price_refused";

/// Tick size, lot size and label of one tradable contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractSpec {
    pub tick_paise: i64,
    pub lot_size: u32,
    pub symbol: String,
}

/// What the chain needs for one trading day.
#[derive(Debug, Clone)]
pub struct ChainSetup {
    pub recipe: Recipe,
    pub snapshot: Option<ParamSnapshot>,
    /// The recipe's `timeframes`, in its order, as whole seconds.
    pub engine_frames_secs: Vec<u32>,
    pub universe: Vec<InstrumentKey>,
    /// Built from the day's contract artifact; a contract missing here has
    /// its orders refused.
    pub contracts: HashMap<InstrumentKey, ContractSpec>,
    /// The IST day number (IST seconds / 86,400) this setup was loaded and
    /// checked for: its universe, contracts, recipe and snapshot. Set where
    /// the setup is built, never from the clock the chain is started on
    /// (LF-9 hardening): a setup checked at 23:59:59.999 IST and a chain
    /// started at 00:00:00.000 the next day must read as yesterday's.
    pub trading_day: i64,
}

/// The chain's tuning, from `[live_fill]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainParams {
    pub wait_ms: u64,
    pub open_wait_ms: u64,
    pub band_bps: u32,
    pub participation_bps: u32,
    pub max_fill_seconds: u32,
    /// When an option counts as updating, for a NEW entry in it. Built from
    /// the config this is always `Some`; `None` (never judged) is only for a
    /// chain put together by hand in a test or a bench.
    pub option_updates: Option<UpdateLimits>,
}

impl From<&tickvault_common::config::LiveFillConfig> for ChainParams {
    fn from(c: &tickvault_common::config::LiveFillConfig) -> Self {
        Self {
            wait_ms: c.wait_ms,
            open_wait_ms: c.open_wait_ms,
            band_bps: c.band_bps,
            participation_bps: c.participation_bps,
            max_fill_seconds: c.max_fill_seconds,
            option_updates: Some(UpdateLimits {
                max_quiet_secs: c.option_entry_max_quiet_secs,
                steady_secs: c.option_entry_steady_secs,
            }),
        }
    }
}

/// One paper order, fully worked out, for the order runtime. The runtime
/// places it on the dry-run OMS, applies the fill, cancels the remainder and
/// writes the Sent / Ack / Fill / Cancel (or Reject) rows from `base`.
#[derive(Debug, Clone)]
pub struct PaperExecution {
    /// The signal's row template (the runtime sets event, seq, ts and the
    /// order fields).
    pub base: LiveOrderEvent,
    /// The first `seq` the runtime may use.
    pub next_seq: i32,
    pub security_id: u64,
    pub segment: ExchangeSegment,
    pub side: Side,
    /// Shares ordered.
    pub qty: i64,
    pub lot_size: u32,
    /// The marketable limit, rupees.
    pub limit_price: f64,
    /// Shares the worst-case model filled, rounded down to whole lots.
    pub filled_qty: i64,
    /// Their average price, rupees (0 when nothing filled).
    pub avg_price: f64,
    /// The same, paise (the model price on the Fill row).
    pub avg_price_paise: Option<i64>,
    /// The strategy asked to EXIT: the runtime makes it reduce-only against
    /// the paper position it actually holds (never a reversal).
    pub exit: bool,
}

/// What the chain sends to the order runtime.
#[derive(Debug, Clone)]
pub enum PaperCmd {
    Execute(Box<PaperExecution>),
    /// A 1 s close for an instrument this chain holds a paper position in
    /// (owner rule: mark paper positions every second). The runtime applies
    /// it only while the risk engine still holds a position there.
    Mark {
        security_id: u64,
        segment: ExchangeSegment,
        price: f64,
    },
}

/// One item for the thread to send.
#[derive(Debug, Clone)]
pub enum ChainOutput {
    Event(Box<LiveOrderEvent>),
    Cmd(PaperCmd),
}

/// Why the chain could not be built.
#[derive(Debug, Clone, PartialEq)]
pub enum ChainError {
    /// The strategy engine refused its configuration.
    Engine(String),
    /// The candle book refused its configuration.
    Book(String),
    /// More candle sizes than a `u8` frame index holds.
    TooManyFrames(usize),
    /// The recipe's `session` block does not fit its candle sizes.
    Session(String),
    /// The recipe's exit rules could not be used (exit watch only).
    ExitRules(String),
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(e) => write!(f, "the strategy engine refused its configuration: {e}"),
            Self::Book(e) => write!(f, "the candle book refused its configuration: {e}"),
            Self::TooManyFrames(n) => write!(f, "{n} candle sizes, at most 255"),
            Self::Session(e) => write!(f, "the recipe's session does not fit: {e}"),
            Self::ExitRules(e) => write!(f, "the recipe's exit rules were refused: {e}"),
        }
    }
}

impl std::error::Error for ChainError {}

/// What the order runtime booked for one paper Execute (LF-9 finding 2),
/// sent back to the chain so its position follows the runtime's paper book:
/// a refused entry, an exit cut to what the runtime held, or an exit given up
/// after its retries no longer leaves the chain sizing later exits against a
/// position the runtime does not hold. `Copy`, no heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionReport {
    /// The signal of the Execute this answers; `None` for a report about no
    /// Execute (a position the runtime already held).
    pub signal_id: Option<i64>,
    pub security_id: u64,
    pub segment: u8,
    /// Signed shares the chain counted for this Execute when it sent it (its
    /// model fill, whole lots).
    pub expected_shares: i64,
    /// Signed shares the runtime holds for the instrument once it has booked
    /// (or refused) this Execute.
    pub runtime_net_shares: i64,
    /// Signed shares it held just before it worked on this Execute; `None`
    /// when the sender did not look. Read only by the strategies' books.
    pub runtime_before_shares: Option<i64>,
    /// The average price it booked this Execute at, paise: not the chain's own
    /// for an exit sent late. `None` for no Execute or no fill. Read only by
    /// the strategies' books.
    pub booked_avg_paise: Option<i64>,
}

/// Counters the thread publishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChainCounters {
    pub ticks: u64,
    pub ticks_refused: u64,
    pub late_ticks: u64,
    pub bars_released: u64,
    pub bars_lost_queue_full: u64,
    pub intents: u64,
    pub refused: u64,
    pub held: u64,
    pub sent: u64,
    pub late_price_skipped: u64,
    pub clock_steps: u64,
    pub marks: u64,
    /// Marks folded into the same instrument's earlier mark of this pass
    /// (only the newest second's close is sent).
    pub marks_coalesced: u64,
    pub outbox_overflow: u64,
    /// Filled paper orders that could not be queued (the outbox was full):
    /// the chain's own position count was left unchanged.
    pub executions_lost: u64,
    /// Day rolls with no setup loaded for the new trading day (LF-9 finding
    /// 12): from each, the chain decides nothing until one is loaded.
    pub day_rolls_without_setup: u64,
    /// Strategy candles not handed to the engine because the setup is
    /// yesterday's (LF-9 finding 12).
    pub bars_unfed_stale_setup: u64,
    /// Position reports applied from the order runtime (LF-9 finding 2).
    pub position_reports: u64,
    /// Reports that moved the chain's position (the runtime booked less than
    /// the chain counted, or closed it).
    pub position_resyncs: u64,
    /// Executes the runtime's channel refused, taken back off the chain's
    /// position.
    pub executes_unsent: u64,
    /// Shares of dropped tapped ticks NOT added to a later bar because that
    /// bar lies outside every tainted stretch (LF-9 review, finding 3): added
    /// there they would make an untrusted volume look trusted.
    pub missed_volume_discarded: u64,
    /// Instruments whose day volume became unknown (LF-9 review, findings 3
    /// and 9): their entries are refused `day_volume_unknown` for the day
    /// (exits still go out).
    pub volume_unknown_marked: u64,
    /// Counter restarts read on a dropped tick and carried to the
    /// instrument's next trade (`note_cumulative`): each breaks the chain's
    /// bars as the fold's own restart does. Not a metric.
    pub dropped_tick_restarts: u64,
    /// New entries refused because today's feed-time alarm is on (plan item
    /// UTC-SAFETY, §28.7): gate A at decide, gate B for an entry already
    /// held. Each also counts in `refused`.
    pub entries_blocked_feed_time: u64,
    /// Strategy orders past the per-call sink ([`INTENT_SINK_CAPACITY`]):
    /// refused by the sink before any row exists. Read from the sink when
    /// the counters are read, so it costs nothing per tick or per bar.
    pub intents_overflowed: u64,
    /// Candle times the engine was told are finished for everyone.
    pub candle_ends: u64,
    /// Of those, the ones whose coverage was under the recipe's floor (their
    /// entries are refused).
    pub candle_ends_unusable: u64,
    /// Times three unusable candle ends came in a row.
    pub candle_end_unusable_runs: u64,
    /// Closing orders asked for at the recipe's square-off time.
    pub square_off_orders: u64,
    /// New entries refused because their fill window does not end before
    /// their contract stops trading, or its closing time is not known. Each
    /// also counts in `refused`. 0 while the gate is off.
    pub entries_blocked_contract_close: u64,
}

/// Context carried with a held order, for its rows.
#[derive(Debug, Clone)]
struct OrderMeta {
    base: LiveOrderEvent,
    lot_size: u32,
    limit_paise: i64,
    exit: bool,
    /// The stop and target of a watched entry (exit watch only).
    levels: EntryLevels,
    /// The exit watch sent it, not the strategy.
    watched: bool,
    /// The intent as asked, for an exit a market halt left unfilled.
    intent: OrderIntent,
}

/// Last best quote per instrument (from the tap's Full packets).
#[derive(Debug, Clone, Copy, Default)]
struct Quote {
    bid: f32,
    ask: f32,
    bid_qty: u32,
    ask_qty: u32,
    /// Receipt of the packet that carried it, IST nanoseconds.
    at_ns: i64,
}

/// The newest released 1 s bar per instrument.
#[derive(Debug, Clone, Copy)]
struct LastSecond {
    bar: SecondBar,
    /// Receipt of its last tick, IST ns.
    receipt_ns: i64,
    /// Its close, rupees.
    close: f64,
}

/// Fixed-size bounded set of the newest late-tick bucket opens per
/// `(instrument, frame)`. Sized (`8`) to cover the maximum bars waiting in
/// [`ReleaseQueue`] per key (`bars_waiting_per_key`), so concurrent late ticks
/// for distinct queued buckets `B1 < B2` in either arrival order never mask
/// `B1`'s `skip:late_price` refusal. O(1) memory and time, zero allocation.
const LATE_BUCKET_RING_LEN: usize = 8;

#[derive(Debug, Clone, Copy)]
struct LateBucketRing {
    buckets: [i64; LATE_BUCKET_RING_LEN],
}

impl LateBucketRing {
    const EMPTY: Self = Self {
        buckets: [i64::MIN; LATE_BUCKET_RING_LEN],
    };

    #[inline]
    fn record(&mut self, open: i64) {
        if self.buckets.contains(&open) {
            return;
        }
        // Replace the smallest (empty `i64::MIN` or oldest) slot if `open` is
        // newer, so both `(B1, B2)` and `(B2, B1)` arrival orders are kept and
        // an ancient stray tick cannot evict currently waiting recent buckets.
        let mut min_idx = 0;
        let mut min_val = self.buckets[0];
        for (i, &v) in self.buckets.iter().enumerate().skip(1) {
            if v < min_val {
                min_val = v;
                min_idx = i;
            }
        }
        if open > min_val {
            self.buckets[min_idx] = open;
        }
    }

    #[inline]
    fn contains(&self, open: i64) -> bool {
        self.buckets.contains(&open)
    }
}

/// See the module docs.
#[derive(Debug)]
pub struct LiveFillChain<E: StrategyEngine> {
    engine: E,
    setup: ChainSetup,
    params: ChainParams,
    /// Book frames: index 0 is the hidden 1 s frame.
    frames_secs: Vec<u32>,
    /// Engine timeframe index per book frame.
    engine_tf: Vec<Option<u8>>,
    book: LiveCandleBook,
    clock: BookClock,
    queue: ReleaseQueue,
    closed: ClosedBars,
    released: Vec<ClosedBar>,
    index: HashMap<InstrumentKey, u32, ahash::RandomState>,
    /// Per (instrument, frame): fixed-size ring of recent bucket opens (IST s)
    /// that received a late price; `i64::MIN` slots mean empty.
    late_bucket: Vec<LateBucketRing>,
    quotes: Vec<Quote>,
    /// Per instrument: when its packets arrive; read once per entry order.
    option_updates: OptionUpdates,
    last_second: Vec<Option<LastSecond>>,
    /// The day's strike lists; `None` refuses every entry named by a rule.
    strikes: Option<StrikeBook>,
    /// The contracts opened by rule today, so the exit closes those.
    rule_legs: Vec<rule_orders::RuleLeg>,
    /// The instrument whose candle raised the order named by rule being
    /// decided: the strategy's memory is judged there, not on the option the
    /// rule picked. `None` for every other order.
    signal_ki: Option<u32>,
    /// Signed shares this chain's paper fills hold, per instrument, as sent:
    /// the runtime may book less (a refusal), so this only sizes an exit
    /// early; the runtime's own clamp is the authority.
    net_shares: Vec<i64>,
    /// Per instrument: signed shares of the Executes sent whose position
    /// report has not come back yet (LF-9 finding 2). `net_shares` is the
    /// runtime's last reported position plus these.
    inflight: Vec<i64>,
    /// Per instrument: an Execute that filled something was sent today. Its
    /// 1 s closes are marked from then on (the runtime ignores a mark for a
    /// flat position), so a refused closing order cannot stop the marks.
    traded_today: Vec<bool>,
    /// Per instrument: the IST second its first tapped packet (of any kind)
    /// was received, `i64::MIN` when that was inside the session's opening
    /// release window (listening from the open), `i64::MAX` before any packet.
    /// A bar opening before it was built from part of its bucket only
    /// (`first_bar_partial`; LF-6b review round 2, finding 2). After a
    /// mid-session start it moves again, to the second after a trade that only
    /// set the fold's volume baseline or may carry downtime volume (`on_tap`,
    /// 2026-12-25).
    first_seen_secs: Vec<i64>,
    /// Per instrument: the raw cumulative and `drop_seq` of its newest
    /// non-stale tapped tick (LF-9 review), to find the volume of tapped
    /// ticks the tap ring dropped after the fold had already counted them.
    cum_seen: Vec<Option<(u32, u32)>>,
    /// Per instrument: volume of such dropped ticks not yet added to a bar;
    /// the instrument's next trade carries it, so the day's total stays the
    /// fold's.
    missed_volume: Vec<u64>,
    /// Per instrument: its bars are short of the fold's by an amount the
    /// chain cannot place (LF-9 review, findings 3 and 9), so its entries are
    /// refused `day_volume_unknown` for the rest of the day (exits still go
    /// out: the bars are only ever short, so their fills are capped low).
    volume_unknown: Vec<bool>,
    /// Per instrument: a counter restart the fold re-anchored on a tapped
    /// tick the tap ring dropped (LF-9 review, second pass). The
    /// instrument's next trade carries it as a restart, so each frame's next
    /// bar adds nothing for its opening tick, as the fold's does.
    restart_pending: Vec<bool>,
    /// Per instrument: its newest cumulative may be an old copy's, after a
    /// mid-session start; until its next trade the fold trusts (2026-12-25).
    volume_doubtful: Vec<bool>,
    /// The tap's loss count at 09:15:00 (or when a later start began): an
    /// instrument first tapped after a loss of the same session, whose first
    /// tapped tick is not credited with its whole cumulative, may have lost
    /// volume before it (finding 9). See [`Self::judge_losses_before_open`].
    day_drop_base: u32,
    /// The loss count at the end of the last pass before 09:15:00.
    pre_open_drop_seq: u32,
    /// A pass of this day ran at or after 09:15:00, or the day began later.
    /// Never taken back by a clock step.
    open_reached: bool,
    /// The newest tapped tick's receipt trailed the last pass's wall clock by
    /// more than the wait: the frame drain is behind, so passes run on the
    /// newest receipt, not the wall (round 2, finding 5).
    stream_lagging: bool,
    taints: TaintRanges,
    watch: StreamWatch,
    pending: PendingBook<OrderMeta>,
    sink: IntentSink,
    ready: Vec<usize>,
    outbox: Vec<ChainOutput>,
    outbox_cap: usize,
    /// Per instrument: the outbox position of its newest mark, `u32::MAX` for
    /// none. Valid only at or above `pass_floor` and while that slot still
    /// holds a mark for the same instrument.
    mark_slot: Vec<u32>,
    /// The outbox length when this pass began: a mark is folded only into one
    /// queued by the same pass, so it never moves ahead of an earlier pass's
    /// Execute.
    pass_floor: usize,
    day: i64,
    /// Cached active IST day session schedule (1 or 2 legs for 2-part drills
    /// and dual-session Muhurat days), refreshed at construction and day roll.
    session: DaySessionSchedule,
    /// The IST day number the loaded setup (universe, contracts, recipe,
    /// snapshot) was built for (`ChainSetup::trading_day`). While the
    /// chain's own day differs from it the chain decides nothing, until
    /// [`Self::reload_for_day`] (LF-9 finding 12).
    setup_day: i64,
    signal_base: i64,
    signal_next: i64,
    now_ns: i64,
    /// How far this pass has read the feed: the wall clock, or the newest
    /// receipt while ticks are still queued ([`Self::on_pass_bounded`]).
    stream_ns: i64,
    counters: ChainCounters,
    /// The trade-safety switch (UTC-SAFETY, §28.7): `trade_safety::SWITCH`
    /// in production; read by gates A and B only for entries.
    safety: &'static SafetySwitch,
    /// NSE's F&O ban list gate (`fno_ban::GATE` in production, off by
    /// default); read once per entry order, never per tick.
    ban: &'static crate::fno_ban::BanGate,
    /// The session bells, for a recipe with a `session` block.
    bells: Option<bells::SessionBells>,
    /// What rang for the order being decided (`trigger=...`), written as the
    /// reason of its Decision and Built rows. `None` for an ordinary candle.
    trigger_note: Option<String>,
    /// Today's contract closing times, read for entries only. `None` (the
    /// default) asks nothing: `[live_fill] contract_close_gate = false`.
    contract_clock: Option<&'static ContractClockBook>,
    /// The per-instrument data gate for new entries, off unless
    /// `[contract_quality] gate_enabled` (2026-12-24).
    quality: &'static QualityGate,
    /// The exit watch; empty (and everything as without it) unless enabled.
    exits: ExitLink,
    /// The market-wide halt: entry refusals and exits owed after it.
    halt: halt::HaltGate,
    /// What changed overnight (`overnight_changes::GATE` in production, off by
    /// default); read once per entry order, never per tick.
    overnight: &'static crate::overnight_changes::OvernightGate,
    /// The limit price of each order, with the exchange's price rules when
    /// `[price_bands]` turns them on (off by default).
    price_limits: PaperPriceLimits,
    /// Trades handed over after a restart; empty unless `restart_safe`.
    restart: RestartLink,
    /// Contracts of the universe the engine was given. Any after them are
    /// there only because a paper trade still holds them (`new_holding`).
    engine_keys: usize,
    /// What `[special_sessions]` allows today: open on an ordinary day and
    /// while its order rule is off. Read only for entries.
    special_day: EntryGate,
    /// The owner's stop and pause buttons, read beside `safety`, only for
    /// entries, and this strategy's slot in it (`button_slot` with a desk).
    owner: &'static OwnerControl,
    owner_slot: Option<usize>,
    /// The owner asked to close everything (one load per pass).
    owner_close: bool,
    /// True while [`Self::decide`] runs an owner-close exit, for its rows.
    owner_closing: bool,
    /// Per instrument: the first second its next owner-close exit may use.
    owner_close_next: Vec<i64>,
    /// Each strategy's own positions, score and stop, and the answers to its
    /// orders (`[strategy_books]`). `None` = off: nothing below reads it.
    books: Option<Box<StrategyBooks>>,
    /// The strategy slot of the intent being decided (0 without a desk).
    slot: u8,
    /// The intent being decided came from the strategy (or, by rule, from its
    /// intent), not from the chain itself; read by [`Self::adopt_holder`].
    asked_by_strategy: bool,
    /// The strategy-memory light (`warm_gate`): off unless
    /// [`Self::with_warm_gate`]. Read for entries only.
    warm: WarmGate,
}

impl<E: StrategyEngine> LiveFillChain<E> {
    // O(1) EXEMPT: begin — cold path: built once per trading day before the session; it is where every buffer the chain uses is sized.
    /// Configures the engine and sizes every buffer. Cold; the chain's only
    /// allocations besides event rows.
    ///
    /// # Errors
    /// The engine or the candle book refused, or too many candle sizes.
    pub fn new(
        engine: E,
        setup: ChainSetup,
        params: ChainParams,
        now_ist_ns: i64,
    ) -> Result<Self, ChainError> {
        Self::new_holding(engine, setup, &[], params, now_ist_ns)
    }

    /// [`Self::new`] plus `held`: contracts outside today's list that a paper
    /// trade still holds. They get prices, marks and exits; the engine is
    /// never told of them, so its own list stays the approved one.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn new_holding(
        mut engine: E,
        mut setup: ChainSetup,
        held: &[InstrumentKey],
        params: ChainParams,
        now_ist_ns: i64,
    ) -> Result<Self, ChainError> {
        engine
            .configure(&setup.recipe, setup.snapshot.as_ref(), &setup.universe)
            .map_err(|e| ChainError::Engine(e.to_string()))?;
        let engine_keys = setup.universe.len();
        for k in held {
            if !setup.universe.contains(k) {
                setup.universe.push(*k);
            }
        }
        let mut frames_secs: Vec<u32> = Vec::with_capacity(setup.engine_frames_secs.len() + 1);
        frames_secs.push(1);
        for &f in &setup.engine_frames_secs {
            if !frames_secs.contains(&f) {
                frames_secs.push(f);
            }
        }
        if frames_secs.len() > 255 {
            return Err(ChainError::TooManyFrames(frames_secs.len()));
        }
        let mut engine_tf = vec![None; frames_secs.len()];
        for (tf, &f) in setup.engine_frames_secs.iter().enumerate() {
            if let Some(fi) = frames_secs.iter().position(|&x| x == f)
                && engine_tf[fi].is_none()
            {
                engine_tf[fi] = u8::try_from(tf).ok();
            }
        }
        let bells = bells::SessionBells::from_setup(&setup, params.wait_ms, now_ist_ns)
            .map_err(ChainError::Session)?;
        let book = bells::configure_book(bells.as_ref(), &setup.universe, &frames_secs)
            .map_err(|e| ChainError::Book(e.to_string()))?;
        let keys = setup.universe.len();
        let nf = frames_secs.len();
        let bar_cap = keys
            .saturating_mul(bars_waiting_per_key(&frames_secs, params.open_wait_ms))
            .max(1);
        let mut index = HashMap::with_capacity_and_hasher(keys, ahash::RandomState::new());
        for (i, k) in setup.universe.iter().enumerate() {
            index.insert(*k, u32::try_from(i).unwrap_or(u32::MAX));
        }
        // Outbox: one mark per instrument (a pass folds an instrument's marks
        // into one), plus the room kept for decision rows and finished orders.
        let outbox_cap = keys.saturating_add(OUTBOX_ORDER_ROOM);
        let owner = crate::owner_trading::default_control();
        let owner_slot = owner.register_strategy(&setup.recipe.name);
        let day = ist_day_of_ist_nanos(now_ist_ns);
        let session = DaySessionSchedule::for_day(day);
        let clock = if bells.is_some() {
            bells::book_clock(bells.as_ref(), &frames_secs, &params)
        } else {
            BookClock::new_for_schedule(&frames_secs, session, params.wait_ms, params.open_wait_ms)
        };
        let mut chain = Self {
            clock,
            queue: ReleaseQueue::with_capacity(bar_cap),
            closed: ClosedBars::with_capacity(bar_cap),
            released: Vec::with_capacity(bar_cap),
            late_bucket: vec![LateBucketRing::EMPTY; keys * nf],
            quotes: vec![Quote::default(); keys],
            option_updates: OptionUpdates::new(params.option_updates, keys),
            last_second: vec![None; keys],
            strikes: None,
            rule_legs: Vec::with_capacity(rule_orders::MAX_RULE_LEGS),
            signal_ki: None,
            net_shares: vec![0; keys],
            inflight: vec![0; keys],
            traded_today: vec![false; keys],
            first_seen_secs: vec![i64::MAX; keys],
            cum_seen: vec![None; keys],
            missed_volume: vec![0; keys],
            volume_unknown: vec![false; keys],
            restart_pending: vec![false; keys],
            volume_doubtful: vec![false; keys],
            day_drop_base: 0,
            pre_open_drop_seq: 0,
            open_reached: now_ist_ns >= session_open_ns_at(now_ist_ns, session.first_open_sod()),
            stream_lagging: false,
            taints: TaintRanges::new(),
            watch: StreamWatch::new(),
            pending: PendingBook::new(params.max_fill_seconds, keys),
            sink: IntentSink::with_capacity(INTENT_SINK_CAPACITY),
            ready: Vec::with_capacity(MAX_PENDING_ORDERS),
            outbox: Vec::with_capacity(outbox_cap),
            outbox_cap,
            mark_slot: vec![u32::MAX; keys],
            pass_floor: 0,
            day,
            session,
            // The day the setup was checked for, not the start clock's (LF-9
            // hardening): a start just past midnight on a setup checked the
            // evening before stays inert until a setup for today is loaded.
            setup_day: setup.trading_day,
            signal_base: now_ist_ns.max(0),
            signal_next: 0,
            now_ns: now_ist_ns,
            stream_ns: now_ist_ns,
            counters: ChainCounters::default(),
            safety: crate::trade_safety::default_switch(),
            ban: crate::fno_ban::default_gate(),
            bells,
            trigger_note: None,
            contract_clock: None,
            quality: crate::contract_quality::gate::default_gate(),
            exits: ExitLink::default(),
            halt: halt::HaltGate::new(day),
            overnight: crate::overnight_changes::default_gate(),
            price_limits: PaperPriceLimits::new(crate::price_bands::default_gate(), keys, day),
            restart: RestartLink::default(),
            engine_keys,
            special_day: super::special_day_gate::gate_for(day, &setup.recipe.name),
            owner,
            owner_slot,
            owner_close: false,
            owner_closing: false,
            owner_close_next: vec![i64::MIN; keys],
            books: None,
            slot: 0,
            asked_by_strategy: false,
            warm: WarmGate::off(),
            engine,
            setup,
            params,
            frames_secs,
            engine_tf,
            book,
            index,
        };
        chain.taint_chain_start(now_ist_ns);
        Ok(chain)
    }

    /// Turns the contract-close gate on (`[live_fill] contract_close_gate`):
    /// a new entry must have its whole fill window end before its own
    /// contract stops trading. Exits never read the book. O(1).
    pub fn set_contract_clock(&mut self, book: &'static ContractClockBook) {
        self.contract_clock = Some(book);
    }

    /// Turns on the strategies' own books (`[strategy_books]`). Positions
    /// they carry from earlier today count as held here too, so an exit after
    /// a restart is not refused as "nothing held"; the order runtime still
    /// clamps it to what it really holds. Cold, once, before the first tick.
    pub fn attach_strategy_books(&mut self, books: StrategyBooks) {
        for (ki, shares) in books.positions() {
            let k = ki as usize;
            if let Some(n) = self.net_shares.get_mut(k) {
                *n = shares;
            }
            if let Some(t) = self.traded_today.get_mut(k) {
                *t = true;
            }
        }
        // The buttons know every strategy by its own name.
        for slot in 0..MAX_STRATEGIES {
            if let Some((name, _)) = u8::try_from(slot).ok().and_then(|s| books.recipe_of(s)) {
                self.owner.register_strategy(name);
            }
        }
        self.books = Some(Box::new(books));
    }

    /// The strategies' books, when on (tests).
    #[cfg(test)]
    pub(crate) fn strategy_books(&self) -> Option<&StrategyBooks> {
        self.books.as_deref()
    }

    /// Turns on the strategy-memory light (`warm_gate`), all red: with
    /// `require_warm` every entry is refused until `warm_up` (`warm_start`)
    /// fed the history and the engine reports ready. Cold.
    #[must_use]
    pub fn with_warm_gate(mut self, require_warm: bool, refuse_dirty: bool) -> Self {
        self.warm = if require_warm || refuse_dirty {
            WarmGate::new(
                // The engine's own list: a contract that is only held takes no
                // entry and is never fed, so it must not read as "not ready".
                self.engine_keys,
                self.setup.engine_frames_secs.len(),
                self.engine_tf.iter().flatten().count(),
                require_warm,
                refuse_dirty,
            )
        } else {
            WarmGate::off()
        };
        if self.warm.active() {
            // A start after 09:15 already tainted the session's first stretch.
            self.apply_fresh_taints();
        }
        self
    }

    /// `(ready, total)` instruments, `None` when no light is required. O(1).
    #[must_use]
    pub fn warm_counts(&self) -> Option<(u32, u32)> {
        self.warm.counts()
    }

    /// The parts the warm-up needs (`warm_start`), the last one the engine's
    /// own list: contracts that are only held are not in it. Cold.
    #[allow(clippy::type_complexity)] // APPROVED: disjoint borrows for one caller
    pub(super) fn warm_parts(
        &mut self,
    ) -> (
        &mut E,
        &ChainSetup,
        &[Option<u8>],
        &mut WarmGate,
        &[InstrumentKey],
    ) {
        (
            &mut self.engine,
            &self.setup,
            &self.engine_tf,
            &mut self.warm,
            &self.setup.universe[..self.engine_keys],
        )
    }

    /// The chain's trade-safety switch (tests engage it; production reads
    /// `trade_safety::SWITCH` through it).
    #[cfg(test)]
    pub(crate) fn safety_switch(&self) -> &'static SafetySwitch {
        self.safety
    }

    /// The chain's owner buttons (tests press them).
    #[cfg(test)]
    // TEST-EXEMPT: test seam, used by the chain's owner tests
    pub(crate) fn owner_control(&self) -> &'static OwnerControl {
        self.owner
    }

    /// Whether a bar lies inside any active leg of today's cached session
    /// schedule. O(1).
    #[inline]
    pub(super) fn bar_in_day_session(&self, bucket_open_secs: i64, bucket_end_secs: i64) -> bool {
        self.session
            .bar_in_session(bucket_open_secs, bucket_end_secs)
    }

    /// Overrides the cached session window in unit tests so special/Muhurat
    /// sessions (e.g. `2026-11-08 14:05–15:40`, evening Muhurat `18:00–19:15`)
    /// can be exercised deterministically without mutating the process-wide
    /// calendar `OnceLock`.
    #[cfg(test)]
    // TEST-EXEMPT: Wave 42 test helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
    pub(crate) fn set_session_window_for_test(&mut self, open_sod: u32, close_sod: u32) {
        self.set_session_schedule_for_test(DaySessionSchedule::from_calendar_parts(
            Some((open_sod, close_sod)),
            None,
            None,
        ));
    }

    /// Overrides the full 1-leg or 2-leg [`DaySessionSchedule`] in unit tests
    /// (for 2-part drill breaks and dual-session Muhurat days).
    #[cfg(test)]
    fn set_session_schedule_for_test(&mut self, schedule: DaySessionSchedule) {
        self.session = schedule;
        if self.bells.is_none() {
            self.clock = BookClock::new_for_schedule(
                &self.frames_secs,
                schedule,
                self.params.wait_ms,
                self.params.open_wait_ms,
            );
        }
        self.open_reached =
            self.now_ns >= session_open_ns_at(self.now_ns, schedule.first_open_sod());
        self.taints.clear();
        self.taint_chain_start(self.now_ns);
    }

    /// A start after the session open (a restart): every first bar is partial and
    /// the volume baseline swallows the first tick, so the stretch up to the end
    /// of the longest bucket open now is untrusted (`chain_start`). O(frames).
    fn taint_chain_start(&mut self, now_ist_ns: i64) {
        // The grid `bells::configure_book` cuts the candles on.
        let grid = self.bells.as_ref().map_or(0, bells::SessionBells::open_sod);
        let sod = now_ist_ns
            .div_euclid(NANOS_PER_SEC)
            .rem_euclid(SECS_PER_DAY);
        if let Some((open_sod, close_sod)) = self.session.session_window_at(sod)
            && let Some((lo, hi)) = chain_start_taint_in_window(
                now_ist_ns,
                &self.frames_secs,
                grid,
                open_sod,
                close_sod,
            )
        {
            self.taints.add(lo, hi, TaintReason::ChainStart);
        }
    }

    /// A new trading day: a fresh candle book (the vendor's cumulative volume
    /// restarts), every held order and taint dropped. The engine is configured
    /// again only when the loaded setup was built for this day; otherwise the
    /// setup is yesterday's (its universe, lot and tick sizes, recipe and
    /// parameter snapshot were checked for another day), so the chain stops
    /// deciding until [`Self::reload_for_day`] loads one (LF-9 finding 12):
    /// no candle reaches the engine and no order is held. Cold.
    ///
    /// # Errors
    /// The engine or the book refused.
    pub fn new_day(&mut self, now_ist_ns: i64) -> Result<usize, ChainError> {
        let day = ist_day_of_ist_nanos(now_ist_ns);
        self.session = DaySessionSchedule::for_day(day);
        if day == self.setup_day {
            self.engine
                .configure(
                    &self.setup.recipe,
                    self.setup.snapshot.as_ref(),
                    &self.setup.universe[..self.engine_keys],
                )
                .map_err(|e| ChainError::Engine(e.to_string()))?;
            self.bells =
                bells::SessionBells::from_setup(&self.setup, self.params.wait_ms, now_ist_ns)
                    .map_err(ChainError::Session)?;
        } else if day != self.day {
            self.counters.day_rolls_without_setup =
                self.counters.day_rolls_without_setup.saturating_add(1);
        }
        self.book =
            bells::configure_book(self.bells.as_ref(), &self.setup.universe, &self.frames_secs)
                .map_err(|e| ChainError::Book(e.to_string()))?;
        self.clock = if self.bells.is_some() {
            bells::book_clock(self.bells.as_ref(), &self.frames_secs, &self.params)
        } else {
            BookClock::new_for_schedule(
                &self.frames_secs,
                self.session,
                self.params.wait_ms,
                self.params.open_wait_ms,
            )
        };
        let mut drained = Vec::with_capacity(self.released.capacity());
        self.queue.release_due(i64::MAX, &mut drained);
        self.late_bucket
            .iter_mut()
            .for_each(|v| *v = LateBucketRing::EMPTY);
        self.quotes.iter_mut().for_each(|q| *q = Quote::default());
        self.option_updates.clear();
        self.last_second.iter_mut().for_each(|s| *s = None);
        self.rule_legs.clear();
        self.net_shares.iter_mut().for_each(|n| *n = 0);
        self.inflight.iter_mut().for_each(|n| *n = 0);
        self.traded_today.iter_mut().for_each(|t| *t = false);
        self.first_seen_secs.iter_mut().for_each(|s| *s = i64::MAX);
        self.cum_seen.iter_mut().for_each(|c| *c = None);
        self.missed_volume.iter_mut().for_each(|m| *m = 0);
        self.volume_unknown.iter_mut().for_each(|v| *v = false);
        self.restart_pending.iter_mut().for_each(|v| *v = false);
        self.volume_doubtful.iter_mut().for_each(|v| *v = false);
        self.owner_close_next.iter_mut().for_each(|s| *s = i64::MIN);
        self.stream_lagging = false;
        self.taints.clear();
        // The engine's memory is gone (or yesterday's): every light red.
        self.warm.reset();
        self.watch.reset();
        self.day_drop_base = self.watch.drop_seq();
        self.pre_open_drop_seq = self.day_drop_base;
        self.open_reached =
            now_ist_ns >= session_open_ns_at(now_ist_ns, self.session.first_open_sod());
        self.day = day;
        self.price_limits.new_day(day);
        self.special_day = super::special_day_gate::gate_for(day, &self.setup.recipe.name);
        if let Some(b) = self.books.as_deref_mut() {
            b.start_day(day);
        }
        let dropped = self.pending.clear();
        self.exits.clear();
        self.exits
            .set_times(|c| super::special_day_gate::exit_times_for(c, day));
        self.restart.clear();
        self.taint_chain_start(now_ist_ns);
        Ok(dropped)
    }

    /// A fresh chain for the trading day of `now_ist_ns`, built from a setup
    /// loaded and checked for that day (manifest, gates and replay as the rule
    /// file requires), keeping the engine (LF-9 finding 12). Cold.
    ///
    /// NO PRODUCTION CALLER today (LF-9 review): `run_live_fill_thread` never
    /// loads a new day's setup, so after an IST day roll the chain stays
    /// inert (`awaiting_day_setup`) until the process restarts. The box stops
    /// every evening, so in production this holds only while a drain hold
    /// keeps the process up past midnight. Only tests call this today.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn reload_for_day(self, setup: ChainSetup, now_ist_ns: i64) -> Result<Self, ChainError> {
        let watch = self.exits.base();
        let (require_warm, refuse_dirty) = self.warm.switches();
        let contract_clock = self.contract_clock;
        let mut chain = Self::new(self.engine, setup, self.params, now_ist_ns)?
            .with_warm_gate(require_warm, refuse_dirty);
        chain.contract_clock = contract_clock;
        if let Some(config) = watch {
            chain.enable_exit_watch(config)?;
        }
        Ok(chain)
    }
    // O(1) EXEMPT: end

    /// What the order runtime booked for one Execute (LF-9 finding 2): the
    /// Execute leaves the in-flight count and the chain's position becomes
    /// the runtime's, plus the Executes still in flight. One hash probe,
    /// O(1), no allocation.
    pub fn on_position_report(&mut self, r: &PositionReport) {
        let key = InstrumentKey {
            security_id: r.security_id,
            exchange_segment: r.segment,
        };
        let Some(ki) = self.key_index(&key) else {
            return;
        };
        // A report about no order of this chain (the owner's close, a square-off,
        // a restored position) answers nothing: an exit still waiting in the
        // runtime stays unanswered, so the watch keeps its position.
        if r.signal_id.is_some() || r.expected_shares != 0 {
            self.exits.order_answered(ki);
        }
        let ki = ki as usize;
        let inflight = self.inflight[ki].saturating_sub(r.expected_shares);
        self.inflight[ki] = inflight;
        let synced = r.runtime_net_shares.saturating_add(inflight);
        if synced != self.net_shares[ki] {
            self.counters.position_resyncs = self.counters.position_resyncs.saturating_add(1);
        }
        self.net_shares[ki] = synced;
        // A position the runtime holds needs its 1 s prices, whoever opened
        // it: after a restart the chain itself traded nothing yet.
        if r.runtime_net_shares != 0 {
            self.traded_today[ki] = true;
        }
        self.counters.position_reports = self.counters.position_reports.saturating_add(1);
        // What was really booked, to the strategy that asked. O(1).
        if let Some(b) = self.books.as_deref_mut() {
            let ki = u32::try_from(ki).unwrap_or(u32::MAX);
            if let Some(before) = r.runtime_before_shares {
                b.on_count(ki, before, self.now_ns);
            }
            if let (Some(id), Some(paise)) = (r.signal_id, r.booked_avg_paise) {
                b.on_booked_price(id, paise);
            }
            if let Some(n) = b.on_report(r.signal_id, ki, r.runtime_net_shares, self.now_ns) {
                self.engine.on_order_update(&n);
            }
        }
    }

    /// Order `signal_id` ended without reaching the order runtime's book: its
    /// strategy is told so. O(1); nothing while the books are off.
    pub fn order_ended_unbooked(&mut self, signal_id: i64) {
        if let Some(b) = self.books.as_deref_mut()
            && let Some(n) = b.on_ended(signal_id, self.now_ns)
        {
            self.engine.on_order_update(&n);
        }
    }

    /// An Execute the runtime's channel refused (`paper_queue_full`): its
    /// shares never reach the runtime, so they leave the chain's position and
    /// the in-flight count (LF-9 finding 2). One hash probe, O(1).
    pub fn forget_unsent(&mut self, security_id: u64, segment: u8, expected_shares: i64) {
        let key = InstrumentKey {
            security_id,
            exchange_segment: segment,
        };
        let Some(ki) = self.key_index(&key) else {
            return;
        };
        self.exits.order_answered(ki);
        let ki = ki as usize;
        self.inflight[ki] = self.inflight[ki].saturating_sub(expected_shares);
        self.net_shares[ki] = self.net_shares[ki].saturating_sub(expected_shares);
        self.counters.executes_unsent = self.counters.executes_unsent.saturating_add(1);
    }

    /// Whether the loaded setup is for another day than the chain's own, so
    /// nothing is decided (LF-9 finding 12). O(1).
    #[must_use]
    pub fn awaiting_day_setup(&self) -> bool {
        self.day != self.setup_day
    }

    /// The counters so far.
    #[must_use]
    pub fn counters(&self) -> ChainCounters {
        ChainCounters {
            intents_overflowed: self.sink.overflowed(),
            ..self.counters
        }
    }

    /// Orders held now.
    #[must_use]
    pub fn held_orders(&self) -> usize {
        self.pending.held()
    }

    /// The taint ranges added per reason, in [`TaintReason::ALL`] order.
    #[must_use]
    pub fn taints_added(&self) -> [u64; TaintReason::COUNT] {
        self.taints.added()
    }

    /// The IST day the chain is on.
    #[must_use]
    pub fn day(&self) -> i64 {
        self.day
    }

    /// The setup it runs on; its list also holds the contracts a paper trade
    /// carried over a restart ([`Self::new_holding`]). O(1).
    #[must_use]
    pub fn setup(&self) -> &ChainSetup {
        &self.setup
    }

    /// The engine (tests and the thread's status line).
    #[must_use]
    pub fn engine(&self) -> &E {
        &self.engine
    }

    #[inline]
    fn key_index(&self, key: &InstrumentKey) -> Option<u32> {
        self.index.get(key).copied()
    }

    /// One tick from the tap. See the module docs for the cost.
    pub fn on_tap(&mut self, t: &TapTick) {
        self.counters.ticks = self.counters.ticks.saturating_add(1);
        let key = InstrumentKey {
            security_id: t.security_id,
            exchange_segment: t.segment,
        };
        let secs = i64::from(t.exchange_secs);
        let receipt = t.receipt_ist_ns;
        let sod = receipt.div_euclid(NANOS_PER_SEC).rem_euclid(SECS_PER_DAY);
        // The feed-gap watch runs only inside active trading legs (and their
        // post-close fill-window tail, never across a 2-part drill break).
        let watch_window = self.session.feed_watch_window_at(sod);
        let in_session = watch_window.is_some();
        let open_sod =
            watch_window.map_or_else(|| self.session.active_open_sod_at(sod), |(open, _)| open);
        self.watch.on_tick_at(
            t.drop_seq,
            secs,
            receipt,
            in_session,
            open_sod,
            &mut self.taints,
        );
        self.apply_fresh_taints();
        // The frame drain's lag behind this thread's last pass (finding 5).
        // O(1): one subtraction and one compare.
        self.stream_lagging = self.now_ns.saturating_sub(receipt) > self.wait_ns();
        // One hash probe, reused below.
        let ki = self.key_index(&key);
        if let Some(ki) = ki {
            self.note_first_seen(ki, receipt);
            // After a mid-session start an instrument's first trade only sets
            // the volume baseline (delta 0): every candle open at it is short
            // of that trade, and the fold withholds the same ones. `i64::MIN`:
            // heard from the open, so nothing is missing. When that trade may
            // itself have been an old copy, the next one that adds volume may
            // carry the downtime's, and the fold withholds its candles too
            // (`fold_untrusted_delta`; 2026-12-25), whatever was heard before.
            let baseline_only = (t.fold_seed || t.fold_gap_reseed) && t.volume_delta == 0;
            if (baseline_only || t.fold_untrusted_delta)
                && let Some(first) = self.first_seen_secs.get_mut(ki as usize)
                && (t.fold_untrusted_delta || *first != i64::MIN)
            {
                // The box clock can run behind the exchange's.
                *first = receipt
                    .div_euclid(NANOS_PER_SEC)
                    .max(secs)
                    .saturating_add(1);
                self.volume_doubtful[ki as usize] = true;
            }
            // Every packet counts, a repeat quote too: before the returns below.
            self.option_updates.note(ki, receipt);
            self.note_cumulative(ki, t);
        }
        if t.older_trade && !t.new_trade {
            self.on_older_trade(key, ki, t);
            return;
        }
        if !t.new_trade {
            // A repeat quote (the book moved, no trade) or a first packet
            // after a subscribe: its trade time, price and cumulative are OLD.
            // Folding it would count it late on a closed bucket and skip an
            // order on a candle no new price reached. Only its best bid/ask is
            // used: the volume comes from the fold's own per-tick delta (LF-9),
            // so no baseline is kept here. O(1): one hash probe.
            if let Some(ki) = ki {
                self.refresh_quote(ki, t);
            }
            return;
        }
        let ltp = f32_to_f64_clean(t.ltp);
        let volume = self.take_trade_volume(ki, t);
        self.closed.clear();
        let verdict =
            self.book
                .on_trade(key, t.exchange_secs, receipt, ltp, volume, &mut self.closed);
        let late = match verdict {
            TickVerdict::Accepted { late_frames } => late_frames > 0,
            _ => {
                self.counters.ticks_refused = self.counters.ticks_refused.saturating_add(1);
                return;
            }
        };
        if let Some(ki) = ki {
            self.refresh_quote(ki, t);
            if late {
                self.on_late(ki, secs, ltp);
            }
        }
        self.queue_closed();
        self.apply_fresh_taints();
        if self.awaiting_day_setup() {
            // Yesterday's setup: the engine sees nothing (LF-9 finding 12).
            return;
        }
        if ki.is_some_and(|k| self.held_only(k)) {
            // Here only because it is held: not in the engine's list.
            return;
        }
        self.sink.clear();
        let input = TickInput {
            key,
            exchange_time_ist_secs: t.exchange_secs,
            receipt_ns: receipt,
            ltp,
            cumulative_volume: u64::from(t.cum_volume),
            best_bid: QuoteSide::from_feed(t.best_bid, t.best_bid_qty),
            best_ask: QuoteSide::from_feed(t.best_ask, t.best_ask_qty),
            open_interest: None,
        };
        self.engine.on_tick(&input, &mut self.sink);
        if !self.sink.intents().is_empty() {
            // Orders are decided at candle close only (the backtest's rule);
            // a tick-time order is refused with a row.
            for i in 0..self.sink.intents().len() {
                let intent = self.sink.intents()[i];
                self.slot = self.sink.owner(i);
                self.counters.intents = self.counters.intents.saturating_add(1);
                // An order named by rule carries the underlying's id, so it
                // is never owed against the underlying's own position.
                let owed = self.sink.rule_of(i).is_none() && self.owe_tick_exit(&intent, secs);
                // The answer goes to the strategy that asked, not to whoever
                // holds the contract.
                self.asked_by_strategy = true;
                if owed {
                    // No order stands behind this ask itself (the watch sends
                    // its own), so its one answer is given now.
                    self.tell_refused(&intent);
                } else {
                    self.refuse_unplaced(&intent, None, "tick_intent_unsupported");
                }
                self.asked_by_strategy = false;
            }
            self.sink.clear();
        }
    }

    /// A real trade older than the newest one the fold has seen (a stale
    /// cumulative regression, a backup copy accepted late, an index tick at
    /// the same second with another price; LF-6b review finding 4). The candle
    /// book folds its price into the bar it belongs to, or counts it late on a
    /// closed bar, which skips an order on that candle (owner rule). Only a
    /// stale packet is kept off the close (LF-9 review): the rest move it when
    /// their second is at or past the close's, as the fold's close does. Never handed to the engine: its
    /// trade time is not the newest. O(1) hash probes plus O(frames).
    fn on_older_trade(&mut self, key: InstrumentKey, ki: Option<u32>, t: &TapTick) {
        let ltp = f32_to_f64_clean(t.ltp);
        let volume = self.take_trade_volume(ki, t);
        self.closed.clear();
        let verdict = self.book.on_trade(
            key,
            t.exchange_secs,
            t.receipt_ist_ns,
            ltp,
            volume,
            &mut self.closed,
        );
        let TickVerdict::Accepted { late_frames } = verdict else {
            self.counters.ticks_refused = self.counters.ticks_refused.saturating_add(1);
            return;
        };
        if let Some(ki) = ki {
            self.refresh_quote(ki, t);
            if late_frames > 0 {
                self.on_late(ki, i64::from(t.exchange_secs), ltp);
            }
        }
        self.queue_closed();
        self.apply_fresh_taints();
    }

    /// The tap's loss total, read out of band by the thread before each pass
    /// (LF-6b review finding 3): a loss behind ticks still queued taints the
    /// stretch it touched before anything is released. O(1).
    pub fn note_tap_loss(&mut self, total: u64) {
        // APPROVED: the low 32 bits are the `drop_seq` the ticks carry.
        #[allow(clippy::cast_possible_truncation)]
        let seq = total as u32;
        self.watch.on_loss_total(seq, &mut self.taints);
        self.apply_fresh_taints();
    }

    /// The configured wait after a candle's end, nanoseconds. O(1).
    #[inline]
    fn wait_ns(&self) -> i64 {
        i64::try_from(self.params.wait_ms)
            .unwrap_or(i64::MAX / 2)
            .saturating_mul(1_000_000)
    }

    /// Finds the volume of this instrument's tapped ticks the tap ring dropped
    /// (LF-9 review): the fold had counted them, so the chain's bars would
    /// stay short for the rest of the day. Only after a loss (`drop_seq`
    /// moved since the instrument's last tapped tick): the raw cumulative
    /// difference less what this tick's own delta credits is kept and added
    /// to the instrument's next trade. A stale packet is skipped (the fold
    /// keeps its high mark), a counter restart re-anchors, and a difference
    /// across a `u32` wrap is not counted (one wrap per several billion
    /// shares; the bars stay short there, a limit). O(1), two array reads.
    ///
    /// LF-9 review, finding 9: the instrument's FIRST tapped tick has no
    /// earlier cumulative to difference against. When the tap counted a loss
    /// earlier the same day and the fold did not credit this tick with the
    /// whole cumulative (on a pre-market boot the fold's first trade carries
    /// it all, so nothing before it can be missing), the volume of a dropped
    /// earlier tick of this instrument cannot be found: its day volume is
    /// marked unknown and its orders are refused for the day. The loss count
    /// also moves for losses the fold never saw (a frame shed before the
    /// drain), so this refuses more than strictly needed, never fewer.
    ///
    /// LF-9 review (second pass): a first tapped tick that is the fold's own
    /// SEED (`fold_seed`) is never marked: the fold credited nothing before
    /// it, so nothing can be missing, whatever its delta. That is the first
    /// trade of an instrument the boot replay did not see (delta 0) and the
    /// 09:15 first trade of a cash equity on a pre-market boot (its first
    /// session bucket opens on the pre-open auction volume, so its delta is
    /// below the cumulative). Before, both were refused for the day after
    /// any loss.
    ///
    /// ⚠ CORRECTED, LF-9 review, third pass: the paragraph above said this
    /// covered "every first trade of a mid-session boot". It did not. A
    /// mid-session boot re-folds the WAL tail the applied watermark has not
    /// passed (at least about 60 s), which seeds the slot of every instrument
    /// that traded there; its first LIVE tick then ends the replay gap
    /// instead (`fold_gap_reseed`, delta 0, `fold_seed` false), and was marked
    /// unknown for the day after any tap loss. That tick is exempt too: the
    /// fold credited no earlier live tick of the instrument, and the chain
    /// never sees replayed ones.
    ///
    /// LF-9 review (second pass): a tick below the instrument's last tapped
    /// cumulative after a loss, neither stale nor flagged as a restart, means
    /// the fold re-anchored a counter restart (or a `u32` wrap) on a tick the
    /// tap ring dropped. That tick's `cumulative_restarted` never reached the
    /// chain, so the chain would add each frame's next opening tick where
    /// the fold adds nothing. It is carried to the instrument's next trade as
    /// a restart (`restart_pending`), which keeps the chain's bars at or
    /// below the stored candles, and the day volume is marked unknown (the
    /// dropped ticks' volume cannot be placed). O(1).
    ///
    /// LF-9 hardening: a step from the top of the `u32` range to the bottom
    /// is a WRAP, read by the fold's own rule (`forward_cumulative`): the
    /// fold counts it forward exactly, so the chain counts the forward
    /// difference too. Before, a wrap on a tapped tick after any loss
    /// anywhere (the loss count is global) read as a restart on a dropped
    /// tick and marked the instrument's volume unknown for the day.
    ///
    /// Audit 2026-11-14 (finding 2): the fold reads a counter restart as a
    /// fall below its high mark, so a restart tick carries `stale_packet`
    /// AND `cumulative_restarted`. It was skipped as stale, `cum_seen` kept
    /// the pre-restart cumulative, and the next tick after any later loss
    /// (the loss count is global) read as a restart on a dropped tick:
    /// `restart_pending`, day volume unknown, entries refused for the day.
    /// A restart tick is now recorded (its new cumulative and `drop_seq`);
    /// only a stale packet that is not a restart is skipped. When the loss
    /// count moved between the instrument's last tapped tick and its restart
    /// tick, ticks dropped before the restart had volume the fold counted
    /// that no forward difference can find, so the day volume is marked
    /// unknown (as the old reading did, without the false restart). O(1).
    #[inline]
    fn note_cumulative(&mut self, ki: u32, t: &TapTick) {
        let k = ki as usize;
        if k >= self.cum_seen.len() || (t.stale_packet && !t.cumulative_restarted) {
            return;
        }
        if t.cumulative_restarted
            && let Some((_, seq)) = self.cum_seen[k]
            && seq != t.drop_seq
        {
            self.mark_volume_unknown(k);
        }
        if self.cum_seen[k].is_none()
            && !t.fold_seed
            && !t.fold_gap_reseed
            && t.drop_seq != self.day_drop_base
            && u64::from(t.volume_delta.max(t.first_bucket_volume_delta)) < u64::from(t.cum_volume)
        {
            self.mark_volume_unknown(k);
        }
        if !t.cumulative_restarted
            && let Some((last, seq)) = self.cum_seen[k]
            && seq != t.drop_seq
        {
            if let Some(raw) = forward_cumulative(last, t.cum_volume) {
                let missed = raw.saturating_sub(u64::from(t.volume_delta));
                if self.volume_doubtful[k] {
                    // Counted from a baseline that may be an old copy: it may
                    // hold downtime volume, and every candle it could belong
                    // to is refused (the drop's taint, `first_seen_secs`).
                    self.counters.missed_volume_discarded =
                        self.counters.missed_volume_discarded.saturating_add(missed);
                } else {
                    self.missed_volume[k] = self.missed_volume[k].saturating_add(missed);
                }
            } else {
                self.restart_pending[k] = true;
                self.counters.dropped_tick_restarts =
                    self.counters.dropped_tick_restarts.saturating_add(1);
                self.mark_volume_unknown(k);
            }
        }
        self.cum_seen[k] = Some((t.cum_volume, t.drop_seq));
        if t.volume_delta > 0 && !t.fold_untrusted_delta {
            self.volume_doubtful[k] = false;
        }
    }

    /// The volume a trade adds to the chain's bars: the fold's own
    /// ([`trade_volume`]) plus any volume of dropped tapped ticks kept for
    /// the instrument ([`Self::note_cumulative`]), which it takes.
    ///
    /// LF-9 review, finding 3: the kept volume belongs to the bars of the
    /// dropped ticks, which the drop tainted. It is added only when this
    /// trade's second lies in a tainted stretch too (its bars are refused for
    /// orders anyway, and the day's total stays the fold's). Added to a bar
    /// outside every tainted stretch it would make that bar's volume, and the
    /// participation cap of a held order filling on it, larger than the
    /// stored candle's while reading as trusted, so it is dropped instead,
    /// counted (`missed_volume_discarded`), and the instrument's day volume
    /// is marked unknown. O(1), plus one O(256) taint lookup on the one trade
    /// that carries a kept volume (once per instrument per drop).
    #[inline]
    fn take_trade_volume(&mut self, ki: Option<u32>, t: &TapTick) -> TradeVolume {
        let mut v = trade_volume(t);
        let Some(k) = ki.map(|ki| ki as usize) else {
            return v;
        };
        // A counter restart on a dropped tick (`note_cumulative`). One read.
        if let Some(r) = self.restart_pending.get_mut(k)
            && *r
        {
            *r = false;
            v.restart = true;
        }
        let m = self.missed_volume.get(k).copied().unwrap_or(0);
        if m == 0 {
            return v;
        }
        self.missed_volume[k] = 0;
        let sec = i64::from(t.exchange_secs);
        if self.taints.taint_of(sec, sec.saturating_add(1)).is_some() {
            v.delta = v.delta.saturating_add(m);
            v.first_session_delta = v.first_session_delta.saturating_add(m);
        } else {
            self.counters.missed_volume_discarded =
                self.counters.missed_volume_discarded.saturating_add(m);
            self.mark_volume_unknown(k);
        }
        v
    }

    /// Marks instrument `k`'s day volume unknown (findings 3 and 9). O(1).
    #[inline]
    fn mark_volume_unknown(&mut self, k: usize) {
        if let Some(u) = self.volume_unknown.get_mut(k)
            && !*u
        {
            *u = true;
            self.counters.volume_unknown_marked =
                self.counters.volume_unknown_marked.saturating_add(1);
        }
    }

    /// Records instrument `ki`'s first tapped packet of the day (LF-6b review
    /// round 2, finding 2): one array read, plus one write on the first
    /// packet. A packet received inside the opening release window (09:15:00
    /// plus one second plus `open_wait`) means the instrument was subscribed
    /// before the open, so nothing it traded was missed. O(1).
    #[inline]
    fn note_first_seen(&mut self, ki: u32, receipt_ns: i64) {
        let Some(slot) = self.first_seen_secs.get_mut(ki as usize) else {
            return;
        };
        if *slot != i64::MAX {
            return;
        }
        let open_wait_ns = i64::try_from(self.params.open_wait_ms)
            .unwrap_or(i64::MAX / 2)
            .saturating_mul(1_000_000);
        let sod = receipt_ns
            .div_euclid(NANOS_PER_SEC)
            .rem_euclid(SECS_PER_DAY);
        let from_open = session_open_ns_at(receipt_ns, self.session.active_open_sod_at(sod))
            .saturating_add(NANOS_PER_SEC)
            .saturating_add(open_wait_ns);
        *slot = if receipt_ns <= from_open {
            i64::MIN
        } else {
            receipt_ns.div_euclid(NANOS_PER_SEC)
        };
    }

    /// The tick's best bid/ask, when its packet carried depth. O(1).
    #[inline]
    fn refresh_quote(&mut self, ki: u32, t: &TapTick) {
        if (t.best_bid > 0.0 || t.best_ask > 0.0)
            && let Some(q) = self.quotes.get_mut(ki as usize)
        {
            *q = Quote {
                bid: t.best_bid,
                ask: t.best_ask,
                bid_qty: t.best_bid_qty,
                ask_qty: t.best_ask_qty,
                at_ns: t.receipt_ist_ns,
            };
        }
    }

    /// Hands every stretch tainted since the last call to the held orders, so
    /// a drop, gap or step learned AFTER a decision still refuses an order
    /// whose candle or fill seconds it touches. O(1) when nothing is new, else
    /// O(64).
    #[inline]
    fn apply_fresh_taints(&mut self) {
        let only_drops = self.taints.fresh_only_drops();
        if let Some((lo, hi, reason)) = self.taints.take_fresh() {
            self.pending.on_taint(lo, hi, reason);
            // A lost stretch of today's session reaches the engine through
            // every candle over it (`warm_gate`).
            let midnight = self.day.saturating_mul(SECS_PER_DAY);
            let open = midnight.saturating_add(self.session.first_open_sod());
            // A tick lost before the open: only `judge_losses_before_open` may
            // call the day lost. Its range still reaches past the open (the
            // 60 s margin), so the first candle and a held order stay refused.
            // A stretch that begins at or after the open (a session candle the
            // release queue lost) is never such a loss.
            let judged_later = !self.open_reached && only_drops && lo < open;
            if !judged_later && self.session.overlaps_session(lo, hi, midnight) {
                self.warm.mark_all_dirty();
            }
        }
    }

    /// Which lost ticks count against the whole day (owner, 2026-12-25,
    /// Quote 69 row 14): only a loss seen at or after the session open. No
    /// candle and no tapped trade is older than that, so an earlier loss took
    /// nothing from the day. The loss count is read just after a pass's clock,
    /// so a loss is proven early only when the pass BEFORE one that is still
    /// before the session open had counted it; anything newer counts as a
    /// session loss. Once a pass; one test after the open. O(1).
    #[inline]
    fn judge_losses_before_open(&mut self, wall_ist_ns: i64) {
        if self.open_reached {
            return;
        }
        if wall_ist_ns < session_open_ns_at(wall_ist_ns, self.session.first_open_sod()) {
            self.day_drop_base = self.pre_open_drop_seq;
            self.pre_open_drop_seq = self.watch.drop_seq();
            return;
        }
        self.open_reached = true;
        if self.watch.drop_seq() != self.day_drop_base {
            self.warm.mark_all_dirty();
        }
    }

    /// A late tick of instrument `ki` at exchange second `secs`: records the
    /// bucket it belonged to on each frame that counted it late. Rare.
    fn on_late(&mut self, ki: u32, secs: i64, ltp: f64) {
        self.counters.late_ticks = self.counters.late_ticks.saturating_add(1);
        let price_paise = rupees_to_paise(ltp).ok();
        let nf = self.frames_secs.len();
        for fi in 0..nf {
            if !self.book.last_tick_late(fi) {
                continue;
            }
            let open = self.note_late_candle(ki, secs, fi);
            self.late_bucket[ki as usize * nf + fi].record(open);
            // The strategy got, or will get, this candle without this price.
            // A candle it is never given (not wholly in session) marks nothing.
            if self.engine_tf.get(fi).copied().flatten().is_some()
                && self
                    .bar_in_day_session(open, open.saturating_add(i64::from(self.frames_secs[fi])))
            {
                self.warm.mark_dirty(ki as usize);
            }
            self.pending
                .on_late_tick(ki, u8::try_from(fi).unwrap_or(u8::MAX), secs, price_paise);
        }
    }

    /// Moves the bars the book just closed into the release queue. A bar the
    /// queue cannot hold taints its stretch, so no order is placed on what
    /// the strategy did not see.
    fn queue_closed(&mut self) {
        for i in 0..self.closed.bars().len() {
            let bar = self.closed.bars()[i];
            let rel = self
                .clock
                .release_ns(bar.bucket_open_secs, bar.bucket_end_secs);
            if !self.queue.push(bar, rel) {
                self.counters.bars_lost_queue_full =
                    self.counters.bars_lost_queue_full.saturating_add(1);
                self.taints.add(
                    bar.bucket_open_secs,
                    bar.bucket_end_secs.saturating_sub(1),
                    TaintReason::TickDropped,
                );
            }
        }
        self.closed.clear();
    }

    /// One pass of the thread: clocks in, due candles to the strategy, held
    /// orders finished. See the module docs for the cost.
    ///
    /// # Errors
    /// A day roll whose reconfiguration was refused (the chain then stops).
    pub fn on_pass(&mut self, wall_ist_ns: i64, mono_ns: i64) -> Result<(), ChainError> {
        self.on_pass_bounded(wall_ist_ns, mono_ns, false)
    }

    /// [`Self::on_pass`] for a thread that may have left ticks queued
    /// (`backlogged`: its last drain stopped at the per-pass cap). The book
    /// clock, the releases and the held orders' final seconds then run on the
    /// newest receipt read (never past the wall), not on the wall: the
    /// measured wait covers receipt to final price, not this thread's own
    /// backlog, so a second whose ticks are still queued is never closed,
    /// decided or filled (LF-6b review finding 3). O(1) more.
    ///
    /// The same holds when the FRAME DRAIN upstream is behind (round 2,
    /// finding 5): the tap ring is then empty, but the newest tick read
    /// trailed the last pass's wall by more than the wait, so its seconds may
    /// still be on their way. Until a tick arrives on time again, the pass
    /// runs on the newest receipt too, unless the stream has been silent for
    /// a feed gap: the gap watch has tainted that stretch, and the clock may
    /// move on the wall again.
    ///
    /// # Errors
    /// As [`Self::on_pass`].
    pub fn on_pass_bounded(
        &mut self,
        wall_ist_ns: i64,
        mono_ns: i64,
        backlogged: bool,
    ) -> Result<(), ChainError> {
        let day = ist_day_of_ist_nanos(wall_ist_ns);
        if day != self.day {
            self.new_day(wall_ist_ns)?;
        }
        self.pass_floor = self.outbox.len();
        self.now_ns = wall_ist_ns;
        self.owner_close = self.owner.close_pending().is_some();
        let wall_sod = wall_ist_ns
            .div_euclid(NANOS_PER_SEC)
            .rem_euclid(SECS_PER_DAY);
        let (watch_open, watch_close) = self
            .session
            .feed_watch_window_at(wall_sod)
            .unwrap_or((0, 0));
        if self.watch.on_pass_in_window(
            wall_ist_ns,
            mono_ns,
            watch_open,
            watch_close,
            &mut self.taints,
        ) {
            self.counters.clock_steps = self.counters.clock_steps.saturating_add(1);
        }
        let drain_behind = self.stream_lagging
            && self
                .watch
                .newest_receipt_ns()
                .is_some_and(|r| wall_ist_ns.saturating_sub(r) < FEED_GAP_NS);
        let stream_ns = if backlogged || drain_behind {
            self.watch
                .newest_receipt_ns()
                .map_or(wall_ist_ns, |r| r.min(wall_ist_ns))
        } else {
            wall_ist_ns
        };
        self.stream_ns = stream_ns;
        let c = self.clock.reading(stream_ns);
        self.closed.clear();
        self.book.on_clock(c, &mut self.closed);
        self.queue_closed();
        // Before any candle is decided: orders already held learn of this
        // pass's drops, gaps and steps; new decisions read them via `taint_of`.
        self.apply_fresh_taints();
        self.judge_losses_before_open(wall_ist_ns);
        self.queue.release_due(stream_ns, &mut self.released);
        for i in 0..self.released.len() {
            let bar = self.released[i];
            // Every candle time before this bar's is finished for everyone.
            self.ring_candle_ends(bar.bucket_end_secs.saturating_sub(1), stream_ns);
            self.on_released(&bar);
        }
        self.ring_candle_ends(i64::MAX, stream_ns);
        // On the wall clock, so a late or silent feed cannot delay an exit.
        self.ring_clock(wall_ist_ns);
        self.released.clear();
        self.pending
            .collect_ready(stream_ns, &self.clock, &mut self.ready);
        for r in 0..self.ready.len() {
            let slot = self.ready[r];
            if let Some(done) = self.pending.finish(slot) {
                self.on_finished(done);
            }
        }
        self.run_exit_watch(stream_ns);
        self.settle_owed_exits_at_close();
        if let Some(b) = self.books.as_deref_mut() {
            b.end_of_pass(wall_ist_ns);
        }
        Ok(())
    }

    /// A bar whose release instant has come.
    fn on_released(&mut self, bar: &ClosedBar) {
        self.counters.bars_released = self.counters.bars_released.saturating_add(1);
        let fi = bar.frame_index as usize;
        if fi == 0 {
            self.on_second_bar(bar);
            self.send_owed_exits(bar);
            if self.owner_close {
                self.close_for_owner(bar);
            }
        }
        let Some(tf) = self.engine_tf.get(fi).copied().flatten() else {
            return;
        };
        if !self.bar_in_day_session(bar.bucket_open_secs, bar.bucket_end_secs) {
            return;
        }
        if self.awaiting_day_setup() {
            // Never decide a new day on yesterday's setup (LF-9 finding 12).
            self.counters.bars_unfed_stale_setup =
                self.counters.bars_unfed_stale_setup.saturating_add(1);
            return;
        }
        // Before the candle-end count: a contract that is only held is not in
        // the engine's list, so its candle is not one of the list's.
        if self.engine_keys < self.setup.universe.len()
            && self.key_index(&bar.key).is_none_or(|k| self.held_only(k))
        {
            return;
        }
        if let Some(b) = self.bells.as_mut()
            && !b.hand_over(tf, bar)
        {
            return;
        }
        let mut input = bar.to_bar_input();
        input.timeframe = tf;
        self.sink.clear();
        self.engine.on_bar(&input, &mut self.sink);
        crate::trade_diary::note_bar(&self.engine, &input, bar.bucket_end_secs, &self.sink);
        self.note_engine_state(bar, tf);
        for i in 0..self.sink.intents().len() {
            let intent = self.sink.intents()[i];
            self.slot = self.sink.owner(i);
            self.counters.intents = self.counters.intents.saturating_add(1);
            self.asked_by_strategy = true;
            match self.sink.rule_of(i) {
                Some(rule) => self.decide_by_rule(&intent, rule, bar),
                None => self.decide_strategy_order(&intent, bar),
            }
            self.asked_by_strategy = false;
        }
        self.sink.clear();
    }

    /// One order the strategy asked for on `bar`, by the contract's own id:
    /// [`Self::decide`] through the exit watch, then a refused exit is owed to
    /// the first follower that is on: the watch, the restart, the halt. With
    /// all of them off it is `decide`. An exit of another strategy's trade is
    /// owed to nobody: sent again it would be the holder's own. O(64).
    fn decide_strategy_order(&mut self, intent: &OrderIntent, bar: &ClosedBar) {
        let refused = self.counters.refused;
        let held_before = self.counters.held;
        self.decide_strategy_intent(intent, bar);
        if self.closes_anothers(intent) {
            return;
        }
        self.restart_after_decide(intent, held_before);
        self.owe_refused_exit(intent, bar, refused);
    }

    /// Whether `intent` is an exit of a trade that belongs to another strategy
    /// than the one asking (`slot`). Always `false` with the books off. O(1).
    fn closes_anothers(&self, intent: &OrderIntent) -> bool {
        intent.kind == IntentKind::Exit
            && self.books.as_deref().is_some_and(|b| {
                self.key_index(&intent.key)
                    .is_some_and(|ki| b.judge_exit(self.slot, ki).is_err())
            })
    }

    /// Whether the exit watch or the restart follower already asks again for
    /// an exit of `ki` down to `keep` shares or fewer. O(1).
    fn followed_down_to(&self, ki: u32, keep: i64) -> bool {
        self.exits.owed_keep(ki).is_some_and(|k| k <= keep)
            || self.restart.owed_keep(ki).is_some_and(|k| k <= keep)
    }

    /// An exit the chain itself asks for (square-off, owner's close, a stop, a
    /// halt or restart follow-up) belongs to the strategy that holds the
    /// contract, not to whichever one asked last, so the one-owner rule never
    /// refuses it. O([`MAX_STRATEGIES`]), per such order; nothing while the
    /// books are off.
    fn adopt_holder(&mut self, intent: &OrderIntent) {
        if self.asked_by_strategy || intent.kind != IntentKind::Exit {
            return;
        }
        let (Some(b), Some(ki)) = (self.books.as_deref(), self.key_index(&intent.key)) else {
            return;
        };
        let holder = (0..MAX_STRATEGIES)
            .filter_map(|s| u8::try_from(s).ok())
            .find(|s| b.recipe_of(*s).is_some() && b.judge_exit(*s, ki).is_ok());
        if let Some(s) = holder {
            self.slot = s;
        }
    }

    /// The owner-button slot of the strategy that asked: its own one when
    /// several share the chain. O(32) name compares then, else one read; per
    /// entry order.
    fn button_slot(&self) -> Option<usize> {
        match self.books.as_deref() {
            None => self.owner_slot,
            Some(b) => b
                .recipe_of(self.slot)
                .and_then(|(name, _)| self.owner.strategy_slot(name)),
        }
    }

    /// Today's special-session gate of the strategy that asked: its own rule
    /// when several share the chain. Per entry order.
    fn special_day_of_slot(&self) -> EntryGate {
        self.books
            .as_deref()
            .and_then(|b| b.recipe_of(self.slot))
            .map_or(self.special_day, |(name, _)| {
                super::special_day_gate::gate_for(self.day, name)
            })
    }

    /// The reason text of an order's first rows: the owner's close, or what
    /// the exit watch notes (which a restart reads first), then what rang.
    /// `None` when none of them has anything to say. Allocates, per order.
    fn row_reason(&self, intent: &OrderIntent) -> Option<String> {
        if self.owner_closing {
            return Some(REASON_OWNER_CLOSE.to_owned());
        }
        // An exit the restart owes is not the strategy's, so the watch's note
        // for a strategy exit does not apply to it.
        let watch = if self.restart.is_sending() {
            None
        } else {
            self.exits.row_note(intent)
        };
        match (watch, self.trigger_note.as_deref()) {
            (Some(n), Some(t)) => Some(format!("{n};{t}")),
            (n, t) => n.or_else(|| t.map(str::to_owned)),
        }
    }

    /// After the engine took a candle: its ready answer for that instrument
    /// and timeframe, and whether the candle was partial (its first packet of
    /// the day came after it opened). Nothing while the light is off, else
    /// one hash probe, O(1).
    fn note_engine_state(&mut self, bar: &ClosedBar, tf: u8) {
        if !self.warm.active() {
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            return;
        };
        let ki = ki as usize;
        if bar.bucket_open_secs < self.first_seen_secs[ki] {
            self.warm.mark_dirty(ki);
        }
        if self.warm.requires_warm() {
            let ready = self.engine.ready(bar.key, tf) == Readiness::Ready;
            self.warm.note_ready(ki, usize::from(tf), ready);
        }
    }

    /// A final 1 s bar: the instrument's newest second, the held orders'
    /// fill seconds, and a mark for a paper position. One hash probe.
    fn on_second_bar(&mut self, bar: &ClosedBar) {
        // Wave-19A (SEBI CAS 2.0): cash equities enter CAS at the active
        // session close (15:30:00 IST on regular days, or the special/Muhurat
        // close); post-close NSE_EQ 1 s bars must not fill or mark paper
        // orders, while NSE_FNO held orders still receive post-close fill bars.
        if bar.key.exchange_segment == ExchangeSegment::NseEquity.binary_code()
            && !self.bar_in_day_session(bar.bucket_open_secs, bar.bucket_end_secs)
        {
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            return;
        };
        let (Ok(high), Ok(low)) = (rupees_to_paise(bar.high), rupees_to_paise(bar.low)) else {
            return;
        };
        let sb = SecondBar {
            sec: bar.bucket_open_secs,
            high_paise: high,
            low_paise: low,
            volume: bar.volume,
        };
        self.last_second[ki as usize] = Some(LastSecond {
            bar: sb,
            receipt_ns: bar.last_tick_receipt_ns,
            close: bar.close,
        });
        self.pending.on_second(ki, sb);
        self.watch_second(ki, &sb, bar);
        self.price_limits.on_second(ki, &sb);
        if self.traded_today[ki as usize]
            && let Some(segment) = ExchangeSegment::from_byte(bar.key.exchange_segment)
        {
            self.counters.marks = self.counters.marks.saturating_add(1);
            self.push_mark(ki, bar.key.security_id, segment, bar.close);
            if let Some(b) = self.books.as_deref_mut()
                && let Ok(close) = rupees_to_paise(bar.close)
            {
                b.on_mark(ki, close);
            }
        }
        self.restart_on_second(ki, &sb, bar);
    }

    /// The owner's close-everything button: an exit for all this chain holds
    /// in the bar's instrument, decided on its newest released second and
    /// filled by the same worst-case model as any other exit. Asked again
    /// every [`OWNER_CLOSE_RETRY_SECS`] until nothing is held, so a partial
    /// or refused exit is followed by another. An instrument with no live
    /// price gets no bar, so nothing is sent for it and it stays open.
    /// O(1) per released 1 s bar, only while a close is pending.
    fn close_for_owner(&mut self, bar: &ClosedBar) {
        if self.awaiting_day_setup()
            || !self.bar_in_day_session(bar.bucket_open_secs, bar.bucket_end_secs)
        {
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            return;
        };
        let k = ki as usize;
        let net = self.net_shares[k];
        if net == 0 || bar.bucket_open_secs < self.owner_close_next[k] || self.pending.has_held(ki)
        {
            return;
        }
        let Some(lot) = self.setup.contracts.get(&bar.key).map(|c| c.lot_size) else {
            return;
        };
        self.owner_close_next[k] = bar.bucket_end_secs.saturating_add(OWNER_CLOSE_RETRY_SECS);
        let lots = net.unsigned_abs().div_ceil(u64::from(lot.max(1)));
        let intent = OrderIntent {
            key: bar.key,
            timeframe: 0,
            kind: IntentKind::Exit,
            side: if net > 0 { Side::Sell } else { Side::Buy },
            qty_lots: u32::try_from(lots).unwrap_or(u32::MAX),
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 0,
            at_ist_secs: bar.bucket_end_secs,
        };
        self.owner_closing = true;
        self.decide(&intent, bar);
        self.owner_closing = false;
    }

    /// Queues a mark (LF-6b review round 3, finding 1). An instrument's
    /// earlier mark of this pass is overwritten with the newer close, so a
    /// pass queues at most one mark per instrument, and a mark never takes the
    /// slots kept for decision rows and finished orders: a pass that releases
    /// several seconds of many traded instruments cannot crowd out an
    /// Execute. O(1): one array read and one compare.
    fn push_mark(&mut self, ki: u32, security_id: u64, segment: ExchangeSegment, price: f64) {
        let pos = self.mark_slot[ki as usize] as usize;
        if pos >= self.pass_floor
            && let Some(ChainOutput::Cmd(PaperCmd::Mark {
                security_id: s,
                segment: g,
                price: p,
            })) = self.outbox.get_mut(pos)
            && *s == security_id
            && *g == segment
        {
            *p = price;
            self.counters.marks_coalesced = self.counters.marks_coalesced.saturating_add(1);
            return;
        }
        if self.outbox.len().saturating_add(OUTBOX_ORDER_ROOM) >= self.outbox_cap {
            // Only reachable when the outbox was not drained between passes;
            // the next second's mark supersedes this one.
            self.counters.outbox_overflow = self.counters.outbox_overflow.saturating_add(1);
            return;
        }
        self.mark_slot[ki as usize] = u32::try_from(self.outbox.len()).unwrap_or(u32::MAX);
        self.outbox.push(ChainOutput::Cmd(PaperCmd::Mark {
            security_id,
            segment,
            price,
        }));
    }

    /// Queues a decision row, keeping [`MAX_PENDING_ORDERS`] slots for the
    /// finished orders of the same pass. O(1).
    fn push_out(&mut self, o: ChainOutput) {
        if self.outbox.len().saturating_add(MAX_PENDING_ORDERS) >= self.outbox_cap {
            self.counters.outbox_overflow = self.counters.outbox_overflow.saturating_add(1);
            return;
        }
        self.outbox.push(o);
    }

    /// Queues a finished order's output (an Execute or its Reject row); it may
    /// use every slot. `false` when the outbox is full. O(1).
    fn push_finished(&mut self, o: ChainOutput) -> bool {
        if self.outbox.len() >= self.outbox_cap {
            self.counters.outbox_overflow = self.counters.outbox_overflow.saturating_add(1);
            return false;
        }
        self.outbox.push(o);
        true
    }

    fn next_signal_id(&mut self) -> i64 {
        let id = self.signal_base.saturating_add(self.signal_next);
        self.signal_next = self.signal_next.saturating_add(1);
        id
    }

    /// The row template for one intent on one candle (or on a tick, `None`).
    fn base_event(
        &mut self,
        intent: &OrderIntent,
        bar: Option<&ClosedBar>,
        qty: i64,
    ) -> Option<LiveOrderEvent> {
        let segment = ExchangeSegment::from_byte(intent.key.exchange_segment)?;
        let signal_id = self.next_signal_id();
        let symbol = self.setup.contracts.get(&intent.key).map_or_else(
            || LIVE_ORDER_EVENTS_SYMBOL_NA.to_owned(),
            |c| c.symbol.clone(),
        );
        let quote = self
            .key_index(&intent.key)
            .and_then(|ki| self.quotes.get(ki as usize).copied())
            .unwrap_or_default();
        let paise = |v: f32| {
            if v > 0.0 {
                rupees_to_paise(f32_to_f64_clean(v)).ok()
            } else {
                None
            }
        };
        let qty_of = |v: u32| if v > 0 { Some(i64::from(v)) } else { None };
        // The asking strategy's own recipe when several share the chain.
        let (recipe, version) = self
            .books
            .as_deref()
            .and_then(|b| b.recipe_of(self.slot))
            .unwrap_or((self.setup.recipe.name.as_str(), self.setup.recipe.version));
        Some(LiveOrderEvent {
            ts_ist_nanos: self.now_ns,
            event: LiveOrderEventKind::Decision,
            signal_id,
            seq: 0,
            feed: LIVE_ORDER_EVENTS_FEED_DHAN,
            mode: LiveOrderMode::Paper,
            recipe: recipe.to_owned(),
            recipe_version: i32::try_from(version).unwrap_or(i32::MAX),
            security_id: i64::try_from(intent.key.security_id).unwrap_or(i64::MAX),
            segment,
            symbol,
            side: match intent.side {
                Side::Buy => LiveOrderSide::Buy,
                Side::Sell => LiveOrderSide::Sell,
            },
            qty: qty.max(0),
            slot_paise: 0,
            candle_start_ist_nanos: bar.map(|b| b.bucket_open_secs.saturating_mul(NANOS_PER_SEC)),
            candle_end_ist_nanos: bar.map(|b| b.bucket_end_secs.saturating_mul(NANOS_PER_SEC)),
            last_tick_exchange_ist_nanos: bar
                .map(|b| b.last_tick_exchange_secs.saturating_mul(NANOS_PER_SEC)),
            last_tick_receipt_ist_nanos: bar.map(|b| b.last_tick_receipt_ns.max(0)),
            close_by: bar.map(|b| match b.close_by {
                CloseBy::Clock => LiveCandleCloseBy::Clock,
                CloseBy::Tick => LiveCandleCloseBy::Tick,
            }),
            decision_ist_nanos: Some(self.now_ns),
            best_bid_paise: paise(quote.bid),
            best_bid_qty: qty_of(quote.bid_qty),
            best_ask_paise: paise(quote.ask),
            best_ask_qty: qty_of(quote.ask_qty),
            ltp_paise: bar.and_then(|b| rupees_to_paise(b.close).ok()),
            second_volume: None,
            limit_paise: None,
            limit_bound: None,
            queue_wait_us: None,
            feed_lag_us: bar.map(|b| {
                b.last_tick_receipt_ns
                    .saturating_sub(b.last_tick_exchange_secs.saturating_mul(NANOS_PER_SEC))
                    / 1_000
            }),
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
            reason: self.row_reason(intent),
            charges_paise: None,
            tick_paise: None,
            lot_size: None,
            participation_bps: None,
            max_fill_seconds: None,
        })
    }

    /// Tells the strategy its intent was refused before any order existed.
    /// Nothing for an exit the chain asks for itself (square-off, owner's
    /// close, a stop, a halt or restart follow-up): the strategy never asked,
    /// or its ask was answered already. O(1); nothing while the books are off.
    fn tell_refused(&mut self, intent: &OrderIntent) {
        if !self.asked_by_strategy {
            return;
        }
        let ki = self.key_index(&intent.key);
        if let Some(b) = self.books.as_deref_mut() {
            let n = b.on_refused(self.slot, intent, ki, self.now_ns);
            self.engine.on_order_update(&n);
        }
    }

    /// Decision row, then a Reject row with `reason`. No paper order exists.
    fn refuse_unplaced(&mut self, intent: &OrderIntent, bar: Option<&ClosedBar>, reason: &str) {
        self.adopt_holder(intent);
        self.exits.refusal = Some(refusal_for_watch(reason));
        self.counters.refused = self.counters.refused.saturating_add(1);
        self.tell_refused(intent);
        let Some(base) = self.base_event(intent, bar, 0) else {
            return;
        };
        crate::trade_diary::note_decision(&base, intent);
        let mut reject = base.clone();
        reject.event = LiveOrderEventKind::Reject;
        reject.seq = 1;
        reject.reason = Some(reason.to_owned());
        self.push_out(ChainOutput::Event(Box::new(base)));
        self.push_out(ChainOutput::Event(Box::new(reject)));
    }

    /// One intent on one released candle: refused with a reason, or held
    /// while its fill is worked out.
    fn decide(&mut self, intent: &OrderIntent, bar: &ClosedBar) {
        self.adopt_holder(intent);
        if intent.key != bar.key {
            self.refuse_unplaced(intent, Some(bar), "intent_for_other_instrument");
            return;
        }
        // Gate A (UTC-SAFETY, §28.7): while today's feed-time alarm is on, no
        // NEW entry is held; an exit never reads the switch. First of the
        // order refusals, so every blocked entry carries this one reason and
        // the count is exact. One Acquire load and one compare.
        if intent.kind != IntentKind::Exit && self.safety.blocked_on(self.day).is_some() {
            self.counters.entries_blocked_feed_time =
                self.counters.entries_blocked_feed_time.saturating_add(1);
            self.refuse_unplaced(intent, Some(bar), REASON_FEED_TIME_ALARM);
            return;
        }
        // F&O ban list: no NEW position in a stock on the day's list, or in
        // any stock while the list is not known. Judged on the candle's end,
        // so every leg decided on it reads the same list. An exit never asks.
        if intent.kind != IntentKind::Exit
            && let Some(segment) = ExchangeSegment::from_byte(intent.key.exchange_segment)
            && let Some(refusal) =
                self.ban
                    .refuses(bar.bucket_end_secs, intent.key.security_id, segment)
        {
            crate::fno_ban::count_refusal(refusal, "chain");
            self.refuse_unplaced(intent, Some(bar), refusal.as_str());
            return;
        }
        // The recipe's last own order time: nothing new is opened from it on.
        // An exit always passes. One compare.
        if intent.kind != IntentKind::Exit
            && self
                .bells
                .as_ref()
                .is_some_and(|b| b.past_last_own_order(bar.bucket_end_secs))
        {
            self.refuse_unplaced(intent, Some(bar), bells::REASON_AFTER_LAST_OWN_ORDER);
            return;
        }
        // Is this instrument arriving now, and was its last session good? A
        // NEW entry only; an exit never asks. One load while the gate is off.
        if intent.kind != IntentKind::Exit
            && let Some(block) = self.quality.entry_block(
                (intent.key.security_id, intent.key.exchange_segment),
                self.day,
            )
        {
            self.refuse_unplaced(intent, Some(bar), block.as_str());
            return;
        }
        // Market-wide halt (`[market_halt]`, off by default): entries only.
        if intent.kind != IntentKind::Exit
            && let Some(why) = self.halt_refuses_entry(bar.bucket_open_secs, bar.bucket_end_secs)
        {
            self.refuse_unplaced(intent, Some(bar), why);
            return;
        }
        // No NEW position in a name that is not what it was at the last
        // session, or that nobody could compare. An exit never asks.
        if intent.kind != IntentKind::Exit
            && let Some(segment) = ExchangeSegment::from_byte(intent.key.exchange_segment)
            && let Some(refusal) =
                self.overnight
                    .refuses(bar.bucket_end_secs, intent.key.security_id, segment)
        {
            crate::overnight_changes::count_refusal(refusal);
            self.refuse_unplaced(intent, Some(bar), refusal.as_str());
            return;
        }
        // After a restart (`restart_safe`): no new entry before the paper book
        // is checked against today's rows. An exit is never asked.
        if intent.kind != IntentKind::Exit
            && let Some(why) = self.restart_entry_refusal(&bar.key)
        {
            self.refuse_unplaced(intent, Some(bar), why);
            return;
        }
        // An exit of a trade held across a restart may use a candle that
        // start cut short; every other untrusted stretch still refuses it.
        let closes_restored = self.closes_restored(intent);
        // The owner's stop and pause buttons: the same place, the same rule
        // (an exit never reads them). The signal's time is its candle's end,
        // so one decided before a resume never fires after it. Two loads.
        if intent.kind != IntentKind::Exit
            && let Some(b) = self.owner.entry_block(
                self.button_slot(),
                bar.bucket_end_secs.saturating_mul(NANOS_PER_SEC),
            )
        {
            self.refuse_unplaced(intent, Some(bar), chain_reason(b));
            return;
        }
        // The candle AND its whole fill window `[end, end + max_fill_seconds]`
        // (LF-6b review round 2, finding 3): a stretch tainted and handed out
        // to the held orders BEFORE this order existed (a feed gap starting
        // exactly at the candle's end, a lost 1 s bar of the first fill
        // second) is never re-offered to it, so it is checked here, the same
        // span `PendingBook::on_taint` checks later. O(256), once per order.
        let window_secs = self.fill_window_secs(intent.kind == IntentKind::Exit);
        let horizon_end = bar.bucket_end_secs.saturating_add(i64::from(window_secs));
        // The contract-close gate: an entry whose fill window runs past its
        // own contract's last second cannot fill in full, and one whose
        // closing time is unknown is refused, never guessed. An exit never
        // reads the book. One load and one probe per entry order, only when
        // the gate is on.
        if intent.kind != IntentKind::Exit
            && let Some(book) = self.contract_clock
            && let Some(segment) = ExchangeSegment::from_byte(bar.key.exchange_segment)
            && let Some(why) = book.entry_refusal(
                (bar.key.security_id, segment),
                self.day,
                bar.bucket_end_secs,
                horizon_end,
            )
        {
            self.counters.entries_blocked_contract_close = self
                .counters
                .entries_blocked_contract_close
                .saturating_add(1);
            self.refuse_unplaced(intent, Some(bar), &why.reason());
            return;
        }
        // Muhurat, drill and mock days (`[special_sessions]`): an entry the
        // day or the strategy's rule does not allow. An exit always passes.
        if intent.kind != IntentKind::Exit
            && let Some(reason) = self
                .special_day_of_slot()
                .refusal(bar.bucket_open_secs, horizon_end)
        {
            self.refuse_unplaced(intent, Some(bar), reason);
            return;
        }
        // A mid-session start makes CANDLES partial. Three exits pass over
        // that one reason: one of a trade held across the start, one that
        // stands on no candle (no ticks in its bar: the clock's, the
        // square-off's, the exit watch's), so a restart just before the
        // square-off does not hold it, and the owner's close, priced on 1 s
        // bars that opened after the start. A drop, gap or step over the same
        // seconds still refuses all three.
        let start_is_no_doubt = closes_restored
            || (intent.kind == IntentKind::Exit && (self.owner_closing || bar.tick_count == 0));
        if let Some(t) = self.taints.taint_of_except(
            bar.bucket_open_secs,
            horizon_end.saturating_add(1),
            start_is_no_doubt.then_some(TaintReason::ChainStart),
        ) {
            self.refuse_unplaced(intent, Some(bar), t.as_str());
            return;
        }
        let Some(ki) = self.key_index(&bar.key) else {
            self.refuse_unplaced(intent, Some(bar), "instrument_not_in_universe");
            return;
        };
        // The strategy's own stop, and whose contract this is. An exit is
        // refused only when another strategy owns the position. O(1).
        let refusal = self.books.as_deref().and_then(|b| {
            if intent.kind == IntentKind::Exit {
                b.judge_exit(self.slot, ki).err()
            } else {
                b.judge_entry(self.slot, ki).err()
            }
        });
        if let Some(why) = refusal {
            self.refuse_unplaced(intent, Some(bar), why);
            return;
        }
        // The instrument's first packet came after this bar opened (a late
        // subscribe, a widen or a resubscribe after the open): the bar holds
        // only the trades from then on (round 2, finding 2). One array read.
        if !closes_restored && bar.bucket_open_secs < self.first_seen_secs[ki as usize] {
            self.refuse_unplaced(intent, Some(bar), REASON_FIRST_BAR_PARTIAL);
            return;
        }
        // Its bars are short of the stored candles by volume the chain could
        // not place (LF-9 review, findings 3 and 9). One array read. Only NEW
        // risk is refused (LF-9 review, second pass): an exit still goes out.
        // The mark lasts the whole day, so refusing exits too left a paper
        // position opened before the mark open until the daily reset. Every
        // way a bar can differ from the stored candle while marked keeps the
        // chain's bar SHORT of it (dropped volume discarded, a dropped
        // counter restart read as a restart), so the exit's fill is capped on
        // less volume, never more.
        if intent.kind != IntentKind::Exit && self.volume_unknown[ki as usize] {
            self.refuse_unplaced(intent, Some(bar), REASON_DAY_VOLUME_UNKNOWN);
            return;
        }
        // An option whose price is not updating (owner, 2026-12-24): entries
        // only, an exit never asks. One array read.
        if let Some(reason) = self.option_entry_refusal(intent, ki) {
            self.refuse_unplaced(intent, Some(bar), &reason);
            return;
        }
        // The strategy's memory (`warm_gate`): not ready, or a damaged candle
        // reached it today. Entries only; an exit never asks. O(1).
        if intent.kind != IntentKind::Exit
            && let Some(reason) = self
                .warm
                .entry_refusal(self.signal_ki.unwrap_or(ki) as usize)
        {
            self.refuse_unplaced(intent, Some(bar), reason);
            return;
        }
        let nf = self.frames_secs.len();
        let fi = bar.frame_index as usize;
        if self.late_bucket[ki as usize * nf + fi].contains(bar.bucket_open_secs) {
            self.counters.late_price_skipped = self.counters.late_price_skipped.saturating_add(1);
            self.refuse_unplaced(intent, Some(bar), REASON_LATE_PRICE);
            return;
        }
        let Some(spec) = self.setup.contracts.get(&bar.key) else {
            self.refuse_unplaced(intent, Some(bar), REASON_NO_CONTRACT_SPEC);
            return;
        };
        let (tick_paise, lot_size) = (spec.tick_paise, spec.lot_size);
        let mut qty = u64::from(intent.qty_lots).saturating_mul(u64::from(lot_size));
        if qty == 0 {
            self.refuse_unplaced(intent, Some(bar), "zero_quantity");
            return;
        }
        // An exit is reduce-only against the paper position this chain sent
        // (LF-6b review finding 6); the runtime clamps again against what it
        // actually booked.
        let exit = intent.kind == IntentKind::Exit;
        if exit {
            // The position counted from sent Executes, plus what entries still
            // held will open (LF-9 review): an exit decided while its entry
            // still waits for volume is sized against the position the entry
            // makes, not refused. If the entry fills short, the runtime clamps
            // the exit and reports its position back. O(64).
            let entries = i64::try_from(self.pending.held_entry_qty(ki, Side::Buy))
                .unwrap_or(i64::MAX)
                .saturating_sub(
                    i64::try_from(self.pending.held_entry_qty(ki, Side::Sell)).unwrap_or(i64::MAX),
                );
            let held = self.net_shares[ki as usize].saturating_add(entries);
            let can = match intent.side {
                Side::Sell if held > 0 => held.unsigned_abs(),
                Side::Buy if held < 0 => held.unsigned_abs(),
                _ => 0,
            };
            if can == 0 {
                self.refuse_unplaced(intent, Some(bar), "exit_without_position");
                return;
            }
            // An exit overlapping an exit still held is NOT cut by it (LF-9
            // review, finding 7): the earlier one may fill short, fill nothing
            // or be refused, and a cut or refused later exit then left the
            // rest of the position open. Instead the held book finishes an
            // exit only after every earlier held order of the instrument
            // (`PendingBook::collect_ready`), so the runtime books those first
            // and clamps this one against what they left (and reports the
            // position back): two overlapping exits never both close the same
            // shares, and a short first exit is completed by the second.
            qty = qty.min(can);
        }
        let Ok(ltp_paise) = rupees_to_paise(bar.close) else {
            self.refuse_unplaced(intent, Some(bar), REASON_BAD_LAST_PRICE);
            return;
        };
        // Exit watch only: an entry it could not get out of again as asked is
        // refused; an exit is never looked at here.
        let levels = if exit {
            EntryLevels::default()
        } else {
            self.exits.set_asker(self.slot);
            match self.exits.judge_entry(ki, intent, ltp_paise, bar) {
                Ok(l) => l,
                Err(why) => {
                    self.refuse_unplaced(intent, Some(bar), why);
                    return;
                }
            }
        };
        let priced = match self.price_limits.price(&LimitAsk {
            key: bar.key,
            key_index: ki,
            side: intent.side,
            exit,
            last_paise: ltp_paise,
            band_bps: self.params.band_bps,
            tick_paise,
            qty,
            at_sec: bar.bucket_end_secs,
        }) {
            Ok(p) => p,
            Err(reason) => {
                self.refuse_unplaced(intent, Some(bar), reason);
                return;
            }
        };
        let (limit, tick_paise) = (priced.limit, priced.tick_paise);
        let decision_sec = bar.bucket_end_secs.saturating_sub(1);
        let decision_bar = match self.last_second[ki as usize] {
            Some(ls) if ls.bar.sec == decision_sec => ls.bar,
            // Nothing traded in the candle's last second: its worst price is
            // the candle's close.
            _ => SecondBar {
                sec: decision_sec,
                high_paise: ltp_paise,
                low_paise: ltp_paise,
                volume: 0,
            },
        };
        let quote = self.quotes[ki as usize];
        let book = match intent.side {
            Side::Buy if quote.ask > 0.0 && quote.ask_qty > 0 => {
                rupees_to_paise(f32_to_f64_clean(quote.ask))
                    .ok()
                    .map(|p| (p, u64::from(quote.ask_qty)))
            }
            Side::Sell if quote.bid > 0.0 && quote.bid_qty > 0 => {
                rupees_to_paise(f32_to_f64_clean(quote.bid))
                    .ok()
                    .map(|p| (p, u64::from(quote.bid_qty)))
            }
            _ => None,
        };
        let Some(mut base) =
            self.base_event(intent, Some(bar), i64::try_from(qty).unwrap_or(i64::MAX))
        else {
            return;
        };
        crate::trade_diary::note_decision(&base, intent);
        base.second_volume = i64::try_from(decision_bar.volume).ok();
        base.limit_paise = Some(limit.price_paise);
        base.limit_bound = Some(match limit.bound {
            LimitBound::Band => LiveLimitBound::Band,
            LimitBound::SlotCap => LiveLimitBound::SlotCap,
            LimitBound::Circuit => LiveLimitBound::Circuit,
        });
        let mut built = base.clone();
        built.event = LiveOrderEventKind::Built;
        built.seq = 1;
        // The stop, square-off or send-again row of a watched exit.
        let marker = self.exits.marker_row(&built);
        // What the price rules saw, beside whatever the row already says.
        built.reason = match (built.reason.take(), priced.note) {
            (Some(r), Some(n)) => Some(format!("{r};{n}")),
            (r, n) => r.or(n),
        };
        let template = base.clone();
        let signal_id = template.signal_id;
        // The pricing inputs go on the Decision row only (plan item LF-7): the
        // daily report re-prices the order from the stored seconds with them.
        // The Built row and every later row of the order keep them NULL (the
        // template is cloned before they are set, so no extra clone). O(1).
        let mut decision = base;
        decision.tick_paise = Some(tick_paise);
        decision.lot_size = Some(i64::from(lot_size));
        decision.participation_bps = i32::try_from(self.params.participation_bps).ok();
        decision.max_fill_seconds = i32::try_from(window_secs).ok();
        if let Some(note) = self.restart.note(intent) {
            // First: a later start reads the stop and target back from here.
            decision.reason = Some(match decision.reason.take() {
                Some(r) if r.starts_with(&note) => r,
                Some(r) => format!("{note};{r}"),
                None => note,
            });
        }
        let order = HeldOrder {
            key_index: ki,
            key: bar.key,
            frame_index: bar.frame_index,
            candle_open_secs: bar.bucket_open_secs,
            candle_end_secs: bar.bucket_end_secs,
            side: intent.side,
            qty,
            tick_paise,
            participation_bps: self.params.participation_bps,
            decision_bar,
            book,
            limit_paise: limit.price_paise,
            reduce_only: exit,
            meta: OrderMeta {
                base: template,
                lot_size,
                limit_paise: limit.price_paise,
                exit,
                levels,
                watched: self.exits.tag.is_some(),
                intent: *intent,
            },
        };
        match self.pending.insert_for(order, window_secs) {
            Ok(()) => {
                self.counters.held = self.counters.held.saturating_add(1);
                if let Some(b) = self.books.as_deref_mut() {
                    b.on_held(
                        signal_id,
                        OpenOrder {
                            owner: self.slot,
                            ki,
                            key: bar.key,
                            intent_id: intent.intent_id,
                            exit,
                            side: intent.side,
                            asked_lots: u32::try_from(qty / u64::from(lot_size.max(1)))
                                .unwrap_or(u32::MAX),
                            lot_size,
                        },
                    );
                }
                self.push_out(ChainOutput::Event(Box::new(decision)));
                self.push_out(ChainOutput::Event(Box::new(built)));
                if let Some(m) = marker {
                    self.push_out(ChainOutput::Event(m));
                }
                if !exit {
                    self.exits.entry_held(ki, intent.intent_id, bar);
                }
            }
            Err(held) => {
                self.exits.refusal = Some(REASON_HELD_ORDERS_FULL);
                self.counters.refused = self.counters.refused.saturating_add(1);
                self.tell_refused(intent);
                let mut reject = held.meta.base;
                reject.event = LiveOrderEventKind::Reject;
                reject.seq = 1;
                reject.reason = Some(REASON_HELD_ORDERS_FULL.to_owned());
                self.push_out(ChainOutput::Event(Box::new(decision)));
                self.push_out(ChainOutput::Event(Box::new(reject)));
            }
        }
    }

    /// An entry whose fill was worked out but which may no longer be opened
    /// (`why`): one Reject row, the same shape as `Tainted` plus the model
    /// price, so the daily re-pricing does not read it as diverged; its
    /// strategy is told. `priced` is the order's shares, its model price and
    /// the late prints it saw.
    fn refuse_held_entry(
        &mut self,
        base: LiveOrderEvent,
        priced: (u64, Option<i64>, u32),
        why: &str,
    ) {
        let (qty, model_price_paise, late_fill_ticks) = priced;
        self.counters.refused = self.counters.refused.saturating_add(1);
        self.order_ended_unbooked(base.signal_id);
        let mut reject = base;
        reject.ts_ist_nanos = self.now_ns;
        reject.event = LiveOrderEventKind::Reject;
        reject.seq = 2;
        reject.remainder_qty = i64::try_from(qty).ok();
        reject.model_price_paise = model_price_paise;
        // A late print the entry saw is kept on the row (review 2026-11-22):
        // the daily re-pricing then reads its share as unknown, as it would
        // for a filled entry, and never compares a later exit against a wrong
        // remainder.
        reject.reason = Some(match late_fill_ticks {
            0 => why.to_owned(),
            l => format!("{why};{LATE_FILL_TICKS_KEY}={l}"),
        });
        let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
    }

    /// A held order whose fill is worked out (or whose candle took a late
    /// price): the paper order goes to the runtime, or a Reject row.
    fn on_finished(&mut self, done: Finished<OrderMeta>) {
        self.watch_order_done(&done);
        self.restart_after_finished(&done);
        // Last: only what neither of them asks for again.
        self.owe_unfilled_exit(&done);
        match done {
            Finished::LatePrice { order } => {
                self.order_ended_unbooked(order.meta.base.signal_id);
                self.counters.late_price_skipped =
                    self.counters.late_price_skipped.saturating_add(1);
                let mut reject = order.meta.base;
                reject.ts_ist_nanos = self.now_ns;
                reject.event = LiveOrderEventKind::Reject;
                reject.seq = 2;
                reject.reason = Some(REASON_LATE_PRICE.to_owned());
                let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
            }
            Finished::LateFillPrice { order } => {
                self.order_ended_unbooked(order.meta.base.signal_id);
                self.counters.refused = self.counters.refused.saturating_add(1);
                let mut reject = order.meta.base;
                reject.ts_ist_nanos = self.now_ns;
                reject.event = LiveOrderEventKind::Reject;
                reject.seq = 2;
                reject.remainder_qty = i64::try_from(order.qty).ok();
                reject.reason = Some(REASON_LATE_FILL_PRICE.to_owned());
                let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
            }
            Finished::Tainted { order, reason } => {
                self.order_ended_unbooked(order.meta.base.signal_id);
                self.counters.refused = self.counters.refused.saturating_add(1);
                let mut reject = order.meta.base;
                reject.ts_ist_nanos = self.now_ns;
                reject.event = LiveOrderEventKind::Reject;
                reject.seq = 2;
                reject.remainder_qty = i64::try_from(order.qty).ok();
                reject.reason = Some(reason.as_str().to_owned());
                let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
            }
            Finished::Refused { order, refusal } => {
                self.order_ended_unbooked(order.meta.base.signal_id);
                self.counters.refused = self.counters.refused.saturating_add(1);
                let mut reject = order.meta.base;
                reject.ts_ist_nanos = self.now_ns;
                reject.event = LiveOrderEventKind::Reject;
                reject.seq = 2;
                reject.remainder_qty = i64::try_from(order.qty).ok();
                reject.reason = Some(format!("fill_model_refused:{refusal}"));
                let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
            }
            Finished::Filled {
                order,
                summary,
                late_fill_ticks,
                beyond_limit_qty,
                ..
            } => {
                // Gate B (UTC-SAFETY, §28.7): an entry already held when
                // today's feed-time alarm fired is refused here, before the
                // outbox check and before any position count moves. Same row
                // shape as `Tainted`, plus the model price so the daily
                // re-pricing does not read it as diverged. Exits pass.
                if !order.meta.exit && self.safety.blocked_on(self.day).is_some() {
                    self.counters.entries_blocked_feed_time =
                        self.counters.entries_blocked_feed_time.saturating_add(1);
                    self.refuse_held_entry(
                        order.meta.base,
                        (order.qty, summary.vwap_paise, late_fill_ticks),
                        REASON_FEED_TIME_ALARM,
                    );
                    return;
                }
                let signal_id = order.meta.base.signal_id;
                // The strategy's own stop fired while its entry was held: the
                // same refusal. `None` for an exit, always.
                if let Some(why) = self
                    .books
                    .as_deref()
                    .and_then(|b| b.held_entry_stop(signal_id))
                {
                    self.refuse_held_entry(
                        order.meta.base,
                        (order.qty, summary.vwap_paise, late_fill_ticks),
                        why,
                    );
                    return;
                }
                // An entry still held when the recipe's square-off time came
                // must not open what was just closed.
                if !order.meta.exit
                    && self
                        .bells
                        .as_ref()
                        .is_some_and(|b| b.square_off_reached(self.now_ns))
                {
                    self.refuse_held_at_square_off(
                        order.meta.base,
                        order.qty,
                        summary.vwap_paise,
                        late_fill_ticks,
                    );
                    return;
                }
                // The same for a market-wide halt: entries only.
                if !order.meta.exit
                    && let Some(why) =
                        self.halt_refuses_entry(order.candle_open_secs, order.candle_end_secs)
                {
                    self.refuse_held_entry_in_halt(
                        order.meta.base,
                        order.qty,
                        summary.vwap_paise,
                        late_fill_ticks,
                        why,
                    );
                    return;
                }
                // The owner's stop or pause pressed while this entry was
                // held: refused here the same way.
                if !order.meta.exit
                    && let Some(b) = self.owner.entry_block(
                        // Its own strategy's button, whoever asked last.
                        self.owner.strategy_slot(&order.meta.base.recipe),
                        order.meta.base.ts_ist_nanos,
                    )
                {
                    // Its strategy is told too, or its book keeps the order
                    // open and the contract busy for the rest of the day.
                    self.refuse_held_entry(
                        order.meta.base,
                        (order.qty, summary.vwap_paise, late_fill_ticks),
                        chain_reason(b),
                    );
                    return;
                }
                let Some(segment) = ExchangeSegment::from_byte(order.key.exchange_segment) else {
                    self.restart_owe_unbooked_exit(
                        order.key_index,
                        order.side,
                        order.qty,
                        order.reduce_only,
                    );
                    self.order_ended_unbooked(signal_id);
                    return;
                };
                // No room for the Execute (only when the outbox was not drained
                // between passes): nothing is counted as held, so a later exit
                // is never sized against a position the runtime never booked
                // (LF-6b review round 3, finding 1).
                if self.outbox.len() >= self.outbox_cap {
                    self.counters.outbox_overflow = self.counters.outbox_overflow.saturating_add(1);
                    self.counters.executions_lost = self.counters.executions_lost.saturating_add(1);
                    self.restart_owe_unbooked_exit(
                        order.key_index,
                        order.side,
                        order.qty,
                        order.reduce_only,
                    );
                    self.order_ended_unbooked(signal_id);
                    return;
                }
                let lot = u64::from(order.meta.lot_size.max(1));
                // The OMS books whole lots; the model's odd shares are part of
                // the cancelled remainder.
                let filled = (summary.filled_qty / lot) * lot;
                let filled_i = i64::try_from(filled).unwrap_or(i64::MAX);
                let avg_paise = if filled > 0 { summary.vwap_paise } else { None };
                let mut base = order.meta.base;
                base.ts_ist_nanos = self.now_ns;
                base.model_price_paise = summary.vwap_paise;
                base.reason = match (late_fill_ticks, beyond_limit_qty) {
                    (0, 0) => None,
                    (l, 0) => Some(format!("{LATE_FILL_TICKS_KEY}={l}")),
                    (0, b) => Some(format!("beyond_limit_qty={b}")),
                    (l, b) => Some(format!("{LATE_FILL_TICKS_KEY}={l};beyond_limit_qty={b}")),
                };
                let signed = match order.side {
                    Side::Buy => filled_i,
                    Side::Sell => filled_i.saturating_neg(),
                };
                let ki = order.key_index as usize;
                if let Some(n) = self.net_shares.get_mut(ki) {
                    *n = n.saturating_add(signed);
                }
                if let Some(b) = self.books.as_deref_mut() {
                    b.on_sent(signal_id, signed, avg_paise);
                }
                // Until the runtime reports what it booked (LF-9 finding 2).
                if let Some(n) = self.inflight.get_mut(ki) {
                    *n = n.saturating_add(signed);
                }
                if !order.meta.exit
                    && let Some(price) = avg_paise
                {
                    let first_sec = order.decision_bar.sec.saturating_add(1);
                    self.watch_entry_filled(
                        order.key_index,
                        signed,
                        price,
                        first_sec,
                        order.meta.levels,
                    );
                }
                if filled_i != 0
                    && let Some(t) = self.traded_today.get_mut(ki)
                {
                    *t = true;
                }
                self.exits.order_sent(order.key_index);
                self.counters.sent = self.counters.sent.saturating_add(1);
                let limit_price = paise_to_rupees(order.meta.limit_paise);
                let _queued = self.push_finished(ChainOutput::Cmd(PaperCmd::Execute(Box::new(
                    PaperExecution {
                        base,
                        next_seq: 2,
                        security_id: order.key.security_id,
                        segment,
                        side: order.side,
                        qty: i64::try_from(order.qty).unwrap_or(i64::MAX),
                        lot_size: order.meta.lot_size,
                        limit_price,
                        filled_qty: filled_i,
                        avg_price: avg_paise.map_or(0.0, paise_to_rupees),
                        avg_price_paise: avg_paise,
                        exit: order.meta.exit,
                    },
                ))));
            }
        }
    }

    /// A clean stop: one Reject row per order still held, so none vanishes.
    /// Nothing is sent for them. O(64), cold, once.
    pub fn refuse_held_at_shutdown(&mut self) {
        while let Some(order) = self.pending.take_held() {
            self.counters.refused = self.counters.refused.saturating_add(1);
            let mut reject = order.meta.base;
            reject.ts_ist_nanos = self.now_ns;
            reject.event = LiveOrderEventKind::Reject;
            reject.seq = 2;
            reject.remainder_qty = i64::try_from(order.qty).ok();
            reject.reason = Some(REASON_PROCESS_SHUTDOWN.to_owned());
            let _queued = self.push_finished(ChainOutput::Event(Box::new(reject)));
        }
    }

    /// Whether the strategies' books still miss what the runtime booked for a
    /// sent order. `false` with the books off. O(open orders), cold.
    pub(super) fn books_await_reports(&self) -> bool {
        self.books.as_deref().is_some_and(|b| b.awaits_report())
    }

    /// Hands changed books to their writer now, not at the next pass.
    pub(super) fn save_books(&mut self) {
        if let Some(b) = self.books.as_deref_mut() {
            b.end_of_pass(self.now_ns);
        }
    }

    /// Hands every queued output to `f`, in order, and empties the outbox.
    pub fn drain_outputs(&mut self, mut f: impl FnMut(ChainOutput)) {
        for o in self.outbox.drain(..) {
            f(o);
        }
    }

    /// Outputs waiting.
    #[must_use]
    pub fn outputs_waiting(&self) -> usize {
        self.outbox.len()
    }
}

/// The candle fold's volume for a tapped tick (LF-9 findings 8, 9, 10): the
/// chain's bars add exactly what the stored candles add. Only a stale packet
/// is kept off a close (LF-9 review): an older trade that is not stale (an
/// index tick at the same second with another price) moves the close, as the
/// fold's close does. A delta that may hold downtime volume adds nothing: no
/// stored candle has it, and it would raise the share a paper fill may take
/// of that second. O(1).
#[inline]
fn trade_volume(t: &TapTick) -> TradeVolume {
    let credited = |v: u32| {
        if t.fold_untrusted_delta {
            0
        } else {
            u64::from(v)
        }
    };
    TradeVolume {
        delta: credited(t.volume_delta),
        first_session_delta: credited(t.first_bucket_volume_delta),
        stale: t.stale_packet,
        restart: t.cumulative_restarted,
    }
}

/// The volume traded between two of an instrument's vendor `u32`
/// day-cumulatives `last` then `cum`, when the step forward is readable: the
/// plain difference when `cum` did not fall, or the wrapped difference when
/// `last` is near the top of the `u32` range and `cum` near the bottom (the
/// fold's own wrap rule, `CUMULATIVE_WRAP_WINDOW` at each end, so the chain
/// and the fold read the same step the same way). `None` for any other fall
/// (a counter restart). O(1).
#[inline]
#[must_use]
fn forward_cumulative(last: u32, cum: u32) -> Option<u64> {
    if cum >= last {
        return Some(u64::from(cum - last));
    }
    let top = CUMULATIVE_WRAP_SPAN - CUMULATIVE_WRAP_WINDOW;
    if u64::from(last) >= top && u64::from(cum) < CUMULATIVE_WRAP_WINDOW {
        Some(u64::from(cum.wrapping_sub(last)))
    } else {
        None
    }
}

/// `reason` as the exit watch reads a refusal: the ones that say nothing about
/// the candle by their own constant (it asks again), any other as one word. A
/// refusal text may be built per order, the watch keeps a constant. O(1).
fn refusal_for_watch(reason: &str) -> &'static str {
    match reason {
        REASON_NO_CONTRACT_SPEC => REASON_NO_CONTRACT_SPEC,
        REASON_BAD_LAST_PRICE => REASON_BAD_LAST_PRICE,
        REASON_LIMIT_REFUSED => REASON_LIMIT_REFUSED,
        REASON_HELD_ORDERS_FULL => REASON_HELD_ORDERS_FULL,
        _ => "refused",
    }
}

/// Bars one instrument can have waiting for release at once, over all
/// frames: per frame, the bars that close within the longest wait
/// (`ceil(open_wait / frame)`) plus two (the one being decided and the one
/// a tick just closed). Sizes the release queue. O(frames).
#[must_use]
pub fn bars_waiting_per_key(frames_secs: &[u32], open_wait_ms: u64) -> usize {
    frames_secs
        .iter()
        .map(|&f| {
            let f_ms = u64::from(f.max(1)).saturating_mul(1_000);
            usize::try_from(open_wait_ms.div_ceil(f_ms))
                .unwrap_or(usize::MAX)
                .saturating_add(2)
        })
        .fold(0usize, usize::saturating_add)
}

/// Bucket open (IST epoch seconds) of a second in a frame of `size` seconds,
/// on the candle book's midnight-aligned grid. O(1).
#[must_use]
pub fn bucket_open(secs: i64, size: u32) -> i64 {
    let size = i64::from(size.max(1));
    let day = secs.div_euclid(SECS_PER_DAY);
    let sod = secs.rem_euclid(SECS_PER_DAY);
    day * SECS_PER_DAY + (sod / size) * size
}

/// Paise to rupees for the OMS's `f64` price. O(1).
#[must_use]
pub fn paise_to_rupees(paise: i64) -> f64 {
    // Exact for every price below 2^53 paise; MAX_PRICE_PAISE is 10^15.
    // APPROVED: exact below 2^53 paise; MAX_PRICE_PAISE is 10^15.
    #[allow(clippy::cast_precision_loss)]
    let p = paise as f64;
    p / 100.0
}

#[cfg(test)]
#[path = "chain_tests.rs"]
mod tests;

#[cfg(test)]
mod wave45_tests {
    use std::sync::Arc;

    use super::super::exit_watch::{ExitWatch, ExitWhy, PositionNow, Step};
    use super::super::strategy_books::{
        BookMember, OpenOrder, REASON_SAME_SIDE_HELD, StrategyBooks,
    };
    use super::super::strategy_books_state::{SavedBooks, SavedHolding};
    use super::*;
    use crate::restart_holding::{Handback, HeldPosition};
    use tickvault_common::config::LiveFillExitWatchConfig;
    use tickvault_trading::brutex_host::Refusal;
    use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, TickInput};
    use tickvault_trading::brutex_host::worst_fill::{FillSummary, SecondBar};

    const DAY: i64 = 1_779_321_600;
    const NS: i64 = NANOS_PER_SEC;
    const OPEN: i64 = DAY + 33_300;

    #[derive(Debug, Default)]
    struct NoopEngine {
        cols: Vec<String>,
    }

    impl StrategyEngine for NoopEngine {
        fn configure(
            &mut self,
            _recipe: &Recipe,
            _params: Option<&ParamSnapshot>,
            _universe: &[InstrumentKey],
        ) -> Result<(), Refusal> {
            Ok(())
        }
        fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
        fn on_bar(&mut self, _bar: &BarInput, _out: &mut IntentSink) {}
        fn value_columns(&self) -> &[String] {
            &self.cols
        }
        fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
            false
        }
    }

    fn key_fno(id: u64) -> InstrumentKey {
        InstrumentKey {
            security_id: id,
            exchange_segment: ExchangeSegment::NseFno.binary_code(),
        }
    }

    fn make_setup(lot_size: u32, with_session: bool) -> ChainSetup {
        let session_part = if with_session {
            r#","session":{"open":"09:15:00","close":"15:30:00","last_own_order":"15:08:00","square_off":"15:10:00","last_candle":"keep_short","min_coverage_bps":1}"#
        } else {
            ""
        };
        let recipe: Recipe = serde_json::from_str(&format!(
            r#"{{"schema":"tickvault-strategy-recipe/1","name":"w45_toy","version":1,"status":"approved","approved_by":"test","approved_at_ist":"2026-05-21T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","timeframes":["1m"],"settings":{{}},"backtest":{{}}{session_part}}}"#
        ))
        .expect("recipe json");
        let k = key_fno(50_001);
        let mut contracts = HashMap::new();
        contracts.insert(
            k,
            ContractSpec {
                tick_paise: 5,
                lot_size,
                symbol: "NIFTY-TEST".to_owned(),
            },
        );
        ChainSetup {
            recipe,
            snapshot: None,
            engine_frames_secs: vec![60],
            universe: vec![k],
            contracts,
            trading_day: DAY / SECS_PER_DAY,
        }
    }

    fn make_params() -> ChainParams {
        ChainParams {
            wait_ms: 1_000,
            open_wait_ms: 2_500,
            band_bps: 1_000,
            participation_bps: 2_500,
            max_fill_seconds: 60,
            option_updates: None,
        }
    }

    fn make_tap(id: u64, secs: i64, receipt_ns: i64, ltp: f32, cum: u32) -> TapTick {
        TapTick {
            security_id: id,
            receipt_ist_ns: receipt_ns,
            ltp,
            exchange_secs: u32::try_from(secs).expect("fits"),
            cum_volume: cum,
            best_bid: ltp - 0.05,
            best_ask: ltp + 0.05,
            best_bid_qty: 100,
            best_ask_qty: 100,
            drop_seq: 0,
            segment: ExchangeSegment::NseFno.binary_code(),
            new_trade: true,
            older_trade: false,
            volume_delta: 0,
            first_bucket_volume_delta: 0,
            cumulative_restarted: false,
            stale_packet: false,
            fold_seed: false,
            fold_gap_reseed: false,
            fold_untrusted_delta: false,
        }
    }

    fn make_exit_order(
        chain: &mut LiveFillChain<NoopEngine>,
        qty: u64,
        lot_size: u32,
        sec: i64,
    ) -> HeldOrder<OrderMeta> {
        let k = key_fno(50_001);
        let intent = OrderIntent {
            key: k,
            timeframe: 0,
            kind: IntentKind::Exit,
            side: Side::Sell,
            qty_lots: u32::try_from(qty / u64::from(lot_size.max(1))).unwrap_or(1),
            entry_price: 100.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 7,
            at_ist_secs: sec,
        };
        let base = chain
            .base_event(&intent, None, i64::try_from(qty).unwrap_or(i64::MAX))
            .expect("base_event");
        HeldOrder {
            key_index: 0,
            key: k,
            frame_index: 0,
            candle_open_secs: sec - 60,
            candle_end_secs: sec,
            side: Side::Sell,
            qty,
            tick_paise: 5,
            participation_bps: 2_500,
            decision_bar: SecondBar {
                sec,
                high_paise: 10_000,
                low_paise: 10_000,
                volume: 1_000,
            },
            book: Some((10_000, 1_000)),
            limit_paise: 9_500,
            reduce_only: true,
            meta: OrderMeta {
                base,
                lot_size,
                limit_paise: 9_500,
                exit: true,
                levels: EntryLevels::default(),
                watched: false,
                intent,
            },
        }
    }

    #[test]
    fn test_wave45_exit_watch_fires_during_chain_start_and_restart_reowes_partial_exits() {
        // 1. P0: ExitWatch MUST fire when the ONLY active taint is ChainStart,
        //    and MUST remain fail-closed when a real FeedGap taint overlaps.
        let start_sec = OPEN + 600; // 09:25:00 IST (mid-session start -> ChainStart taint)
        let mut c = LiveFillChain::new(
            NoopEngine::default(),
            make_setup(75, false),
            make_params(),
            start_sec * NS,
        )
        .expect("chain");
        assert_eq!(
            c.taints.taint_of(start_sec, start_sec + 10),
            Some(TaintReason::ChainStart),
            "mid-session start must carry ChainStart taint"
        );
        assert!(
            c.trusts_second(0, start_sec),
            "ExitWatch must trust seconds tainted ONLY by ChainStart"
        );
        c.taints
            .add(start_sec + 5, start_sec + 6, TaintReason::FeedGap);
        assert!(
            !c.trusts_second(0, start_sec),
            "ExitWatch must remain fail-closed when a real FeedGap taint is present"
        );

        // 2. P1: Handed-over restart exit finishing with partial or zero Filled
        //    quantity re-owes the remaining open shares (keep = 0).
        let mut r = LiveFillChain::new(
            NoopEngine::default(),
            make_setup(75, false),
            make_params(),
            (OPEN - 60) * NS,
        )
        .expect("chain");
        let handback = Arc::new(Handback::default());
        r.enable_restart(Arc::clone(&handback));
        handback.begin_run(vec![HeldPosition {
            key: key_fno(50_001),
            net_shares: 150,
            avg_paise: Some(10_000),
        }]);
        r.apply_handback();
        assert_eq!(r.net_shares[0], 150);
        assert_eq!(r.restart.owed_keep(0), None);

        // Partial fill: asked 150 (2 lots), filled 75 (1 lot) -> must re-owe keep=0.
        let order_partial = make_exit_order(&mut r, 150, 75, OPEN + 120);
        r.on_finished(Finished::Filled {
            order: order_partial,
            summary: FillSummary {
                filled_qty: 75,
                vwap_paise: Some(10_000),
                unfilled_qty: 75,
                seconds_used: 60,
                depth_exhausted: false,
            },
            late_fill_ticks: 0,
            beyond_limit_qty: 0,
            beyond_limit_seconds: false,
        });
        assert_eq!(r.net_shares[0], 75);
        assert_eq!(
            r.restart.owed_keep(0),
            Some(0),
            "partial Finished::Filled restart exit must re-owe remaining open shares"
        );

        // 3. P1: Full fill that hits outbox overflow before booking must ALSO re-owe!
        let mut ov = LiveFillChain::new(
            NoopEngine::default(),
            make_setup(75, false),
            make_params(),
            (OPEN - 60) * NS,
        )
        .expect("chain");
        let hb2 = Arc::new(Handback::default());
        ov.enable_restart(Arc::clone(&hb2));
        hb2.begin_run(vec![HeldPosition {
            key: key_fno(50_001),
            net_shares: 75,
            avg_paise: Some(10_000),
        }]);
        ov.apply_handback();
        assert_eq!(ov.restart.owed_keep(0), None);
        // Saturate outbox capacity so on_finished hits the outbox_overflow branch.
        ov.outbox_cap = 0;
        let order_overflow = make_exit_order(&mut ov, 75, 75, OPEN + 120);
        ov.on_finished(Finished::Filled {
            order: order_overflow,
            summary: FillSummary {
                filled_qty: 75,
                vwap_paise: Some(10_000),
                unfilled_qty: 0,
                seconds_used: 1,
                depth_exhausted: false,
            },
            late_fill_ticks: 0,
            beyond_limit_qty: 0,
            beyond_limit_seconds: false,
        });
        assert_eq!(
            ov.net_shares[0], 75,
            "unbooked overflow exit leaves shares open"
        );
        assert_eq!(ov.counters.outbox_overflow, 1);
        assert_eq!(
            ov.restart.owed_keep(0),
            Some(0),
            "outbox-overflow restart exit must re-owe its shares instead of silently dropping them"
        );
    }

    #[test]
    fn test_wave45_live_fill_backward_ntp_two_part_drill_and_strategy_books_owner() {
        // 1. P1 Backward NTP jump #1: StreamWatch re-anchors last_receipt_ns so
        //    FeedGap still fires 2s after a 60s backward wall-clock step.
        let mut sw = StreamWatch::new();
        let mut tr = TaintRanges::new();
        let t10 = DAY + 36_000; // 10:00:00 IST
        sw.on_tick(0, t10, t10 * NS, true, &mut tr);
        assert!(!sw.on_pass(t10 * NS, 100 * NS, &mut tr));
        // Backward NTP step of 60s while monotonic advances 1s.
        assert!(sw.on_pass((t10 - 60) * NS, 101 * NS, &mut tr));
        assert_eq!(sw.newest_receipt_ns(), Some((t10 - 60) * NS));
        // 2 seconds later with no ticks -> FeedGap MUST fire immediately (not blind for 60s).
        assert!(!sw.on_pass((t10 - 58) * NS, 103 * NS, &mut tr));
        assert_eq!(
            tr.taint_of_except(t10 - 60, t10 - 58, Some(TaintReason::ClockStep)),
            Some(TaintReason::FeedGap),
            "StreamWatch must detect FeedGap immediately after backward NTP re-anchor"
        );

        // 2. P1 Backward NTP jump #2: SessionBells shifts square_off_next back.
        let s_bells = make_setup(75, true);
        let mut sb = bells::SessionBells::from_setup(&s_bells, 1_000, (OPEN - 60) * NS)
            .expect("bells")
            .expect("some bells");
        assert_eq!(sb.take_clock_for_test((t10 + 1) * NS), Some(t10));
        sb.set_square_off_next_for_test(0, t10 + 15);
        // Step wall clock back 60s -> take_clock rings and shifts square_off_next back 60s.
        assert_eq!(sb.take_clock_for_test((t10 - 59) * NS), Some(t10 - 60));
        assert_eq!(
            sb.square_off_next_for_test(0),
            Some(t10 + 15 - 60),
            "SessionBells square_off_next must shift back with backward NTP step"
        );

        // 3. P1 Backward NTP jump #3: ExitWatch::begin_round recovers on >= 5s step-back
        //    and shifts owed retry/stuck timers backward without breaking T0 - 1 jitter check.
        let mut ew = ExitWatch::new(LiveFillExitWatchConfig::default(), Vec::new(), 2, 60);
        ew.entry_held(0, 1, 100.0, t10 - 1, (t10 - 1) * NS);
        ew.entry_done(0);
        ew.entry_filled(0, (75, 75), 10_000, t10, EntryLevels::default());
        assert!(ew.begin_round(t10));
        assert!(!ew.begin_round(t10 - 1), "1s jitter must still be rejected");
        ew.owe(0, ExitWhy::SquareOff, 0, t10 + 10);
        // 60s backward NTP jump -> begin_round recovers and shifts next_sec from t10+10 to t10-50.
        assert!(
            ew.begin_round(t10 - 60),
            "ExitWatch::begin_round must recover on >= 5s backward NTP step"
        );
        let pos = PositionNow {
            net: 75,
            any_held: false,
            exit_held: false,
        };
        assert_eq!(
            ew.plan(0, t10 - 50, pos),
            Step::Send {
                side: Side::Sell,
                shares: 75,
            },
            "re-anchored ExitWatch must send owed exit after backward NTP jump"
        );

        // 4. P1 2-part drill break + dual-session Muhurat in DaySessionSchedule & LiveFillChain.
        //    Part 1: 09:15..10:00 (33_300..36_000), Break: 10:00..11:30, Part 2: 11:30..12:30.
        let drill = DaySessionSchedule::from_calendar_parts(
            Some((33_300, 45_000)),
            Some((36_000, 41_400)),
            None,
        );
        assert_eq!(drill.first, (33_300, 36_000, 36_000));
        assert_eq!(drill.second, Some((41_400, 45_000, 45_900)));
        let mut dc = LiveFillChain::new(
            NoopEngine::default(),
            make_setup(75, false),
            make_params(),
            (OPEN - 10) * NS,
        )
        .expect("drill chain");
        dc.warm = WarmGate::new(1, 1, 1, false, true);
        dc.set_session_schedule_for_test(drill);
        assert!(dc.bar_in_day_session(DAY + 33_300, DAY + 33_360));
        assert!(
            !dc.bar_in_day_session(DAY + 36_600, DAY + 36_660),
            "break bar rejected"
        );
        assert!(
            dc.bar_in_day_session(DAY + 41_400, DAY + 41_460),
            "Part 2 bar admitted"
        );

        // Feed a complete gap-free Part 1 session (09:15:00..=09:59:59) with periodic
        // passes to drain closed bars, run silent passes across the 90m break, then
        // resume cleanly at Part 2 open (11:30:00..=11:30:01).
        let boot_sec = OPEN - 10;
        let mut cum_vol: u32 = 1;
        for s in 33_300..=35_999_i64 {
            let ts = DAY + s;
            dc.on_tap(&make_tap(50_001, ts, ts * NS, 100.0, cum_vol));
            cum_vol += 1;
            dc.on_pass_bounded(ts * NS, (ts - boot_sec) * NS, false)
                .expect("p1 pass");
        }
        let mid_break = DAY + 38_000;
        dc.on_pass_bounded(mid_break * NS, (mid_break - boot_sec) * NS, false)
            .expect("break pass");
        let p2_open = DAY + 41_400;
        dc.on_tap(&make_tap(50_001, p2_open, p2_open * NS, 101.0, cum_vol));
        cum_vol += 1;
        let p2 = DAY + 41_401;
        dc.on_tap(&make_tap(50_001, p2, p2 * NS, 101.0, cum_vol));
        dc.on_pass_bounded(p2 * NS, (p2 - boot_sec) * NS, false)
            .expect("p2 pass");
        assert_eq!(
            dc.taints.taint_of(DAY + 33_300, p2),
            None,
            "2-part drill break must not fire FeedGap or taint Part 2"
        );
        assert_eq!(
            dc.warm.entry_refusal(0),
            None,
            "2-part drill break must not poison WarmGate for Part 2"
        );

        // Dual-session weekday + evening Muhurat (18:00..19:00): both legs active & opening waits.
        let dual = DaySessionSchedule::from_calendar_parts(None, None, Some((64_800, 68_400)));
        assert!(dual.bar_in_session(DAY + 33_300, DAY + 33_360));
        assert!(!dual.bar_in_session(DAY + 60_000, DAY + 60_060));
        assert!(dual.bar_in_session(DAY + 64_800, DAY + 64_860));
        let dual_clock = BookClock::new_for_schedule(&[60], dual, 1_000, 2_500);
        assert_eq!(dual_clock.release_wait_ns(DAY + 33_300), 2_500_000_000);
        assert_eq!(dual_clock.release_wait_ns(DAY + 64_800), 2_500_000_000);
        assert_eq!(dual_clock.release_wait_ns(DAY + 64_860), 1_000_000_000);

        // 5. P2 StrategyBooks NO_OWNER group recovery when mixed group drops back to one strategy.
        let ce1 = key_fno(61_001);
        let ce2 = key_fno(61_002);
        let ce3 = key_fno(61_003);
        let member = |name: &str| BookMember {
            name: name.to_owned(),
            version: 1,
            daily_loss_limit_rupees: 50_000,
            entries_off: false,
        };
        let mut books = StrategyBooks::new(
            &[member("alpha"), member("beta")],
            &[ce1, ce2, ce3],
            |k| match k.security_id {
                61_001 => Some("NIFTY-25Jun2026-25000-CE"),
                61_002 => Some("NIFTY-25Jun2026-25050-CE"),
                61_003 => Some("NIFTY-25Jun2026-25100-CE"),
                _ => None,
            },
            20_500,
        );
        books.restore(&SavedBooks {
            day: 20_500,
            strategies: vec![],
            holdings: vec![
                SavedHolding {
                    security_id: ce1.security_id,
                    segment: ce1.exchange_segment,
                    owner: Some("alpha".to_owned()),
                    shares: 75,
                    cost_paise: 75 * 10_000,
                    lot_size: 75,
                    mark_paise: 10_000,
                },
                SavedHolding {
                    security_id: ce2.security_id,
                    segment: ce2.exchange_segment,
                    owner: Some("beta".to_owned()),
                    shares: 75,
                    cost_paise: 75 * 10_000,
                    lot_size: 75,
                    mark_paise: 10_000,
                },
            ],
        });
        // Mixed-owner group blocks both alpha (0) and beta (1) from entering ce3 (ki=2).
        assert_eq!(books.judge_entry(0, 2), Err(REASON_SAME_SIDE_HELD));
        assert_eq!(books.judge_entry(1, 2), Err(REASON_SAME_SIDE_HELD));
        // Close alpha's ce1 -> group recovers sole remaining owner beta (1)!
        books.on_held(
            901,
            OpenOrder {
                owner: 0,
                ki: 0,
                key: ce1,
                intent_id: 1,
                exit: true,
                side: Side::Sell,
                asked_lots: 1,
                lot_size: 75,
            },
        );
        books.on_sent(901, -75, Some(10_500));
        books.on_report(Some(901), 0, 0, 1_000);
        assert_eq!(
            books.judge_entry(1, 2),
            Ok(()),
            "sole remaining strategy beta must recover group ownership after alpha exits"
        );
        assert_eq!(
            books.judge_entry(0, 2),
            Err(REASON_SAME_SIDE_HELD),
            "alpha must remain blocked while beta owns the group"
        );
    }
}
