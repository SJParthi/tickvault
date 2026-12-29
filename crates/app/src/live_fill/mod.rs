//! The live PAPER fill chain (plan item LF-6b; owner rules of 2026-11-12 in
//! the Quote 57 addendum).
//!
//! ```text
//! frame drain ──tap (try_send, never waits)──▶ tv-live-fill thread
//!   live ticks the fold accepted                 strategy candles (LF-1)
//!                                                approved brutex engine
//!                                                held order + worst fill (LF-2)
//!                     ◀──PaperCmd (bounded)──────┘
//! order runtime (dry-run OMS): place PAPER-n, fill, cancel the rest
//! every step ──LiveOrderEvent (bounded)──▶ live_order_events table (LF-5)
//! ```
//!
//! # Safety
//!
//! PAPER ONLY. The chain's single way out is [`chain::PaperCmd`], and the
//! order runtime refuses it unless its OMS is dry-run (whose `dry_run` is
//! hard-wired true). Nothing here calls a broker, builds an HTTP request or
//! flips a live switch.
//!
//! tickvault has no strategy of its own (`brutex-strategy-host-2026-10-29.md`).
//! [`select_engine`] returns `None` until brutex's approved strategy crate is
//! a dependency of this build and its recipe verified, so in production the
//! chain idles: with `[live_fill] enabled = true` only the event writer runs
//! (it drains any leftover spill files) and one coded `info!` says why.
//!
//! # Threads and complexity
//!
//! One OS thread, `tv-live-fill`, owns the chain. It busy-polls the tap's ring
//! with `try_recv` (at most 4,096 ticks per pass), reads the tap's loss total
//! out of band (one relaxed load), then runs one pass (bounded by the newest
//! receipt read when the cap left ticks queued), then
//! sends what the pass produced with `try_send` (a full channel is counted and
//! logged, never waited on). When no tick came it parks until the tap queues
//! one (the tap unparks it on that idle-to-busy edge, §28.6, owner card
//! 2026-11-13) or for at most 1 ms (5 ms after 50 idle passes), the nap it
//! slept before; position reports and clock-driven releases do not wake it,
//! so they wait at most that bound, as before. Per-tick and per-pass costs
//! are in [`chain`].

pub mod chain;
pub mod event_loss;
// The exit watch (`[live_fill.exit_watch]`, OFF): stops, targets, trails and
// time exits of open paper positions, sent again until filled.
pub mod exit_rules;
pub mod exit_watch;
pub mod fill_window;
pub mod session_bells;
pub(crate) mod special_day_gate;
pub mod taint;
pub mod timing;
// Strategy warm-up: the green light, the history feed, and where the stored
// candles come from (all off unless `[live_fill] require_warm_history`).
pub mod warm_gate;
pub mod warm_source;
pub mod warm_start;
// Plan item LF-8: the paper order rows, shared by the order runtime and the
// offline replay; and the replay itself (never on the live path: a source
// scan, `live_fill_replay_isolation_guard.rs`, keeps it there).
pub mod paper_rows;
pub mod replay;
// Each strategy's own positions, score and stop, and several strategies on
// one chain (`[strategy_books]`, default off).
pub mod strategy_books;
pub mod strategy_books_state;
pub mod strategy_desk;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tickvault_common::config::{ApplicationConfig, LiveFillConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::frame_ring::{
    FrameRingReceiver, FrameRingSender, frame_ring, frame_ring_poll_only,
};
use tickvault_storage::live_order_events_persistence::{LiveOrderEvent, LiveOrderEventKind};
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, StrategyEngine, TickInput};
use tickvault_trading::brutex_host::live_candles::IST_OFFSET_NS;
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};
use tickvault_trading::brutex_host::strike_rule::StrikeBook;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::dhan_feed_stack::live_fill_tap::{ChainWake, TapLink, TapTick, live_fill_tap_ring};
use chain::{ChainOutput, ChainParams, ChainSetup, LiveFillChain, PaperCmd, PositionReport};
use taint::TaintReason;

/// Gauge: 1 while a strategy engine runs the chain, 0 otherwise.
pub const ENGINE_CONFIGURED_GAUGE: &str = "tv_live_fill_engine_configured";
/// Counter: paper commands the runtime channel had no room for.
pub const CMD_DROPPED_COUNTER: &str = "tv_live_fill_cmd_dropped_total";
/// Counter: event rows the event channel had no room for.
pub const EVENTS_DROPPED_COUNTER: &str = "tv_live_fill_events_dropped_total";
/// Counter: refused or skipped orders.
pub const ORDERS_REFUSED_COUNTER: &str = "tv_live_fill_orders_refused_total";
/// Counter: paper orders sent to the runtime.
pub const ORDERS_SENT_COUNTER: &str = "tv_live_fill_orders_sent_total";
/// Counter: ticks the candle book counted late.
pub const LATE_TICKS_COUNTER: &str = "tv_live_fill_late_ticks_total";
/// Counter: untrusted stretches, by reason.
pub const TAINT_COUNTER: &str = "tv_live_fill_taint_total";

/// Counter: what the chain lost or could not use, by `kind` (local
/// `/metrics` only; 2026-12-24, these were counted in memory and shown
/// nowhere). One series per [`CHAIN_LOSS_KINDS`] entry, registered at 0.
pub const CHAIN_LOSS_COUNTER: &str = "tv_live_fill_chain_loss_total";
/// The `kind` labels of [`CHAIN_LOSS_COUNTER`]. `volume_discarded` counts
/// shares; every other kind counts events.
pub const CHAIN_LOSS_KINDS: [&str; 6] = [
    "intents_over_sink",
    "ticks_refused",
    "bars_queue_full",
    "executes_unsent",
    "volume_discarded",
    "volume_unknown_instruments",
];

/// The totals behind [`CHAIN_LOSS_COUNTER`], in [`CHAIN_LOSS_KINDS`] order.
/// O(1).
const fn chain_losses(c: &chain::ChainCounters) -> [u64; CHAIN_LOSS_KINDS.len()] {
    [
        c.intents_overflowed,
        c.ticks_refused,
        c.bars_lost_queue_full,
        c.executes_unsent,
        c.missed_volume_discarded,
        c.volume_unknown_marked,
    ]
}

/// The Reject reason when the order runtime's channel had no room for a
/// priced order: the chain had worked its fill out (the daily re-pricing
/// reads its share of the seconds as known, LF-9).
pub const PAPER_QUEUE_FULL_REASON: &str = "paper_queue_full";

/// The key of the count of late 1 s prints the chain saw inside a priced
/// order's fill window, on that order's rows (`late_fill_ticks=N` in the
/// reason). The daily re-pricing reads an order carrying it as one whose
/// share of the seconds is not known (LF-9 review, third pass): the late
/// print can have changed the stored volume of a second the chain had
/// already settled.
pub const LATE_FILL_TICKS_KEY: &str = "late_fill_ticks";

/// On the rows of an exit the order runtime sent late
/// ([`paper_rows::price_late_exit`]): the wait in seconds, and the price the
/// chain first worked out, which the daily report judges.
pub const LATE_EXIT_WAIT_KEY: &str = "late_exit_wait_s";
pub const LATE_EXIT_FIRST_PRICE_KEY: &str = "first_price_paise";

/// Ticks one pass takes from the ring at most.
pub const MAX_TICKS_PER_PASS: usize = 4_096;
const IDLE_PASSES_BEFORE_SLOW_SLEEP: u32 = 50;
/// Upper bound of the idle park while ticks are recent, and after 50 idle
/// passes, ms (the old nap, §28.6).
const IDLE_SLEEP_MS: u64 = 1;
const SLOW_IDLE_SLEEP_MS: u64 = 5;
/// How often the thread publishes its counters, seconds.
const COUNTER_PUBLISH_INTERVAL_SECS: u64 = 1;

/// The order runtime's half of the chain: its commands and the event channel
/// it writes Sent / Ack / Fill / Cancel / Reject rows on.
#[derive(Debug)]
pub struct PaperLink {
    /// A pre-allocated ring (LF-9 finding 5): a tokio channel grew 32-slot
    /// blocks while the runtime lagged, an allocation per pass on this
    /// thread.
    pub cmds: FrameRingReceiver<PaperCmd>,
    pub events: mpsc::Sender<LiveOrderEvent>,
    /// What the runtime booked for each Execute, back to the chain (LF-9
    /// finding 2): a pre-allocated ring the chain thread busy-polls.
    pub positions: FrameRingSender<PositionReport>,
    /// What the runtime closes when the chain's own square-off could not;
    /// `None` unless `[live_fill] session_bells` runs a recipe's session.
    pub square_off: Option<session_bells::SquareOffPlan>,
}

static TAP_SLOT: Mutex<Option<TapLink>> = Mutex::new(None);
static PAPER_SLOT: Mutex<Option<PaperLink>> = Mutex::new(None);
/// Set once, when the process stops: the chain thread then writes down what
/// it holds and ends.
static CHAIN_STOP: AtomicBool = AtomicBool::new(false);
/// The event writer's task, for its last flush at shutdown.
static EVENT_WRITER: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Asks the chain thread to stop (seen within its idle bound, a few ms). A
/// no-op without a chain. One store.
pub(crate) fn request_chain_stop() {
    CHAIN_STOP.store(true, Ordering::Release);
}

/// Whether the chain thread must write down what it holds and end: it was asked
/// to, or the process began to stop. The process says so before it closes the
/// feed sockets, so an exit still held is written down as cut off by the stop
/// (the next start sends it again), not as refused for a gap in the prices
/// the stop itself made. One load.
fn chain_must_stop(process_stopping: bool) -> bool {
    process_stopping || CHAIN_STOP.load(Ordering::Acquire)
}

/// Waits at most `budget` for the event writer to end, which it does after
/// its last flush once every sender is gone. `true` when it ended or never
/// ran. Never aborts it.
pub(crate) async fn wait_event_writer(budget: Duration) -> bool {
    let handle = EVENT_WRITER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    wait_writer(handle, budget).await
}

async fn wait_writer(handle: Option<tokio::task::JoinHandle<()>>, budget: Duration) -> bool {
    match handle {
        Some(h) if !h.is_finished() => tokio::time::timeout(budget, h).await.is_ok(),
        _ => true,
    }
}

/// The tap's sender and shared loss total, once, for the frame drain. `None`
/// unless the boot built the chain (never today). O(1), cold.
#[must_use]
pub fn take_tap_sender() -> Option<TapLink> {
    TAP_SLOT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

/// The runtime's link, once, for the order runtime spawn. `None` unless the
/// boot built the chain (never today). O(1), cold.
#[must_use]
pub fn take_paper_link() -> Option<PaperLink> {
    PAPER_SLOT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

/// There is no approved strategy engine in this build. Uninhabited: it can
/// never be constructed, so [`select_engine`] can only answer `None`. When
/// brutex's strategy crate becomes a pinned dependency, its adapter replaces
/// this type here and nowhere else.
#[derive(Debug)]
pub enum NoApprovedEngine {}

impl StrategyEngine for NoApprovedEngine {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        match *self {}
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {
        match *self {}
    }
    fn on_bar(&mut self, _bar: &BarInput, _out: &mut IntentSink) {
        match *self {}
    }
    fn value_columns(&self) -> &[String] {
        match *self {}
    }
    fn bar_values(&self, _key: InstrumentKey, _timeframe: u8, _out: &mut [f64]) -> bool {
        match *self {}
    }
}

/// The approved strategy engine and its day setup, or `None`.
///
/// Rule `brutex-strategy-host-2026-10-29.md`: tickvault runs only brutex's own
/// strategy crate, pinned to the approved commit, after its recipe, gates and
/// replay check pass, swapped only before 09:00 IST. That crate does not exist
/// yet, so this answers `None` and the chain idles. O(1).
#[must_use]
pub fn select_engine() -> Option<(NoApprovedEngine, ChainSetup)> {
    None
}

/// Registers every live-fill metric at 0 so an absent series never reads as
/// healthy. Cold.
pub fn register_metrics() {
    metrics::gauge!(ENGINE_CONFIGURED_GAUGE).set(0.0);
    metrics::counter!(CMD_DROPPED_COUNTER).increment(0);
    metrics::counter!(EVENTS_DROPPED_COUNTER).increment(0);
    metrics::counter!(ORDERS_REFUSED_COUNTER).increment(0);
    metrics::counter!(ORDERS_SENT_COUNTER).increment(0);
    metrics::counter!(LATE_TICKS_COUNTER).increment(0);
    metrics::counter!(crate::order_runtime::LIVE_FILL_EXIT_RETRIES_COUNTER).increment(0);
    metrics::counter!(crate::order_runtime::POSITION_REPORTS_DROPPED).increment(0);
    warm_source::publish_light(0, 0);
    for r in TaintReason::ALL {
        metrics::counter!(TAINT_COUNTER, "reason" => r.as_str()).increment(0);
    }
    for kind in CHAIN_LOSS_KINDS {
        metrics::counter!(CHAIN_LOSS_COUNTER, "kind" => kind).increment(0);
    }
    exit_watch::register_exit_metrics();
    crate::trade_diary::register_given_up_rows_metrics();
}

/// What the boot decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootOutcome {
    /// `[live_fill] enabled = false`.
    Off,
    /// Enabled, but `[order_runtime]` is off: nothing could take the orders.
    RefusedNoOrderRuntime,
    /// Enabled; the event writer runs; no approved engine, so no chain.
    IdleNoEngine,
    /// The chain runs.
    Running,
}

/// The boot decision, pure. O(1).
#[must_use]
pub fn boot_decision(
    live_fill_enabled: bool,
    order_runtime_enabled: bool,
    engine: bool,
) -> BootOutcome {
    if !live_fill_enabled {
        BootOutcome::Off
    } else if !order_runtime_enabled {
        BootOutcome::RefusedNoOrderRuntime
    } else if engine {
        BootOutcome::Running
    } else {
        BootOutcome::IdleNoEngine
    }
}

/// Boots the chain, once, from `dhan_rest_stack::spawn_dhan_rest_stack`, which
/// `main` calls before it spawns the feed stack (needs a tokio runtime for the
/// event writer).
/// Off by default; see [`BootOutcome`]. Cold, once per process.
// TEST-EXEMPT: boot glue — every decision is the pure `boot_decision` (tested); the chain start is `start_chain` (tested with test-double engines); the writer has its own source-scan ratchet.
pub fn boot(config: &ApplicationConfig) -> BootOutcome {
    register_metrics();
    // Read-only, on every outcome: the morning strike lists against the last
    // ones and against the fixed grid.
    crate::strike_rules_boot::spawn_daily_strike_check(&config.strike_rules);
    // UTC-SAFETY (§28.7): seed today's trade-safety switch from the day's
    // feed-time latch markers on EVERY boot outcome, before the order
    // runtime and the drain start (fail closed on an unreadable marker).
    crate::trade_safety::register_metrics();
    crate::trade_safety::seed_from_markers(
        crate::trade_safety::default_switch(),
        crate::trade_safety::ist_day_now(),
    );
    special_day_gate::install_rules(&config.special_sessions);
    // The owner's saved stop and pauses, before the first order too.
    crate::owner_trading::boot(config);
    let engine = select_engine();
    crate::trade_diary::boot(config, engine.as_ref().map(|(_, setup)| setup));
    let mut outcome = boot_decision(
        config.live_fill.enabled,
        config.order_runtime.enabled,
        engine.is_some(),
    );
    match outcome {
        BootOutcome::Off => {
            info!("live paper fill chain: off ([live_fill] enabled = false)");
        }
        BootOutcome::RefusedNoOrderRuntime => {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_requires_order_runtime",
                "live paper fill chain: [live_fill] is enabled but [order_runtime] is not, so \
                 nothing could take its paper orders; the chain stays OFF this process"
            );
        }
        BootOutcome::IdleNoEngine | BootOutcome::Running => {
            let cap = config.live_fill.event_channel_capacity;
            let (events_tx, events_rx) = mpsc::channel::<LiveOrderEvent>(cap);
            let writer = crate::live_order_events_boot::spawn_live_order_events_writer(
                config.questdb.clone(),
                events_rx,
            );
            *EVENT_WRITER.lock().unwrap_or_else(PoisonError::into_inner) = Some(writer);
            match engine {
                None => info!(
                    "live fill chain idle: no approved strategy engine (no brutex strategy \
                     crate in this build); the event writer runs, no tap, no thread"
                ),
                Some((mut engine, setup)) => {
                    let wall = wall_ist_ns();
                    let sheet = crate::contract_facts_boot::hand_over_contract_sheet(
                        &mut engine,
                        &setup,
                        config,
                    );
                    let started = sheet.and_then(|()| {
                        if config.strategy_books.enabled {
                            desk_may_run(
                                setup.recipe.session.is_some() || config.live_fill.session_bells,
                                config.strike_rules.enabled,
                                config.live_fill.require_warm_history,
                                config.live_fill.restart_safe,
                            )?;
                            return strategy_desk::start_desk(
                                vec![(engine, setup)],
                                &config.live_fill,
                                &config.strategy_books,
                                events_tx,
                                wall,
                            );
                        }
                        let strikes = crate::strike_rules_boot::strike_book_for(
                            &config.strike_rules,
                            setup.trading_day,
                        );
                        let warm = warm_source::WarmJob::from_config(config);
                        start_chain(
                            engine,
                            setup,
                            &config.live_fill,
                            strikes,
                            events_tx,
                            wall,
                            warm,
                        )
                    });
                    match started {
                        Ok(()) => metrics::gauge!(ENGINE_CONFIGURED_GAUGE).set(1.0),
                        Err(e) => {
                            error!(
                                code = ErrorCode::OrderReady01GateRefused.code_str(),
                                source = "live_fill_chain_refused",
                                error = %e,
                                "live paper fill chain: could not start; it stays OFF this process"
                            );
                            outcome = BootOutcome::Off;
                        }
                    }
                }
            }
        }
    }
    record_boot_outcome(outcome);
    outcome
}

/// Whether a strategy may run on the strategy desk (`[strategy_books]`). The
/// desk hands on ticks and candles only: an engine behind it would never hear
/// the candle-end and clock bells, gets no strike lists for orders named by
/// rule, and is never fed its history nor asked whether it is ready, so every
/// entry would be refused `not_warm` all day. Without the restart check its
/// saved positions are never settled with the paper book. Such a start is
/// refused, never run half deaf. Pure, O(1).
///
/// # Errors
/// Which switch does not fit, as text.
fn desk_may_run(
    session_recipe: bool,
    strike_rules: bool,
    warm_history: bool,
    restart_safe: bool,
) -> anyhow::Result<()> {
    if session_recipe {
        anyhow::bail!(
            "[strategy_books] does not pass the candle-end and clock bells on yet, so a recipe \
             with a session block (or [live_fill] session_bells) cannot run with it"
        );
    }
    if strike_rules {
        anyhow::bail!(
            "[strategy_books] does not pass orders named by a strike rule on yet, so \
             [strike_rules] cannot be on with it"
        );
    }
    if !restart_safe {
        anyhow::bail!(
            "[strategy_books] keeps its own positions across a restart, and only [live_fill] \
             restart_safe settles them with the paper book: without it a position sold \
             meanwhile stays one strategy's for the day and closes that contract to all others"
        );
    }
    if warm_history {
        anyhow::bail!(
            "[strategy_books] does not warm a strategy up yet, so [live_fill] \
             require_warm_history cannot be on with it"
        );
    }
    Ok(())
}

/// The boot outcome of this process, for the daily calibration report (plan
/// item LF-7): 0 = not booted yet, else `1 + BootOutcome as u8`. One store,
/// once per process.
static LIVE_FILL_BOOT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Records `outcome` for [`last_boot_outcome`]. One relaxed store.
fn record_boot_outcome(outcome: BootOutcome) {
    LIVE_FILL_BOOT.store(
        boot_outcome_code(outcome),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The stored code of an outcome (never 0). O(1).
const fn boot_outcome_code(outcome: BootOutcome) -> u8 {
    match outcome {
        BootOutcome::Off => 1,
        BootOutcome::RefusedNoOrderRuntime => 2,
        BootOutcome::IdleNoEngine => 3,
        BootOutcome::Running => 4,
    }
}

/// The outcome of a stored code; `None` for 0 (not booted) or an unknown code. O(1).
const fn boot_outcome_of_code(code: u8) -> Option<BootOutcome> {
    match code {
        1 => Some(BootOutcome::Off),
        2 => Some(BootOutcome::RefusedNoOrderRuntime),
        3 => Some(BootOutcome::IdleNoEngine),
        4 => Some(BootOutcome::Running),
        _ => None,
    }
}

/// What [`boot`] decided in this process, or `None` before it ran. Read by
/// the daily calibration report to say why a day had no orders. One relaxed
/// load.
#[must_use]
pub fn last_boot_outcome() -> Option<BootOutcome> {
    boot_outcome_of_code(LIVE_FILL_BOOT.load(std::sync::atomic::Ordering::Relaxed))
}

/// Builds the chain, spawns `tv-live-fill` (which first runs the strategy
/// warm-up `warm`, when given), and publishes the tap sender and
/// runtime link in their slots only after the thread spawn succeeds. Cold.
///
/// # Errors
/// The recipe's session cannot be honoured ([`session_bells::session_gate`]),
/// the chain refused its setup, or the thread could not be spawned.
pub fn start_chain<E: StrategyEngine + Send + 'static>(
    engine: E,
    setup: ChainSetup,
    config: &LiveFillConfig,
    strikes: Option<StrikeBook>,
    events_tx: mpsc::Sender<LiveOrderEvent>,
    now_ist_ns: i64,
    warm: Option<warm_source::WarmJob>,
) -> anyhow::Result<()> {
    let params = ChainParams::from(config);
    let held = held_from_last_run(config, &setup.universe, now_ist_ns);
    let mut chain = LiveFillChain::new_holding(engine, setup, &held, params, now_ist_ns)?;
    chain.set_strike_book(strikes);
    launch_chain(chain, config, events_tx, warm)
}

/// `restart_safe`: what the last process still held keeps its prices even when
/// it is not in today's list, and the order runtime hands it over
/// (`crate::restart_holding`). None with the switch off. One small file read.
fn held_from_last_run(
    config: &LiveFillConfig,
    universe: &[tickvault_trading::brutex_host::InstrumentKey],
    now_ist_ns: i64,
) -> Vec<tickvault_trading::brutex_host::InstrumentKey> {
    if !config.restart_safe {
        return Vec::new();
    }
    crate::restart_holding::load_held_outside(
        universe,
        std::path::Path::new(tickvault_trading::safety_state::DEFAULT_SAFETY_STATE_PATH),
        now_ist_ns,
    )
}

/// [`start_chain`] for a chain already built. Cold.
///
/// # Errors
/// As [`start_chain`].
fn start_built_chain<E: StrategyEngine + Send + 'static>(
    chain: LiveFillChain<E>,
    config: &LiveFillConfig,
    events_tx: mpsc::Sender<LiveOrderEvent>,
) -> anyhow::Result<()> {
    launch_chain(chain, config, events_tx, None)
}

/// Turns on what `[live_fill]` asks for, then the rings, the thread and the
/// slots: the shared end of [`start_chain`] and [`start_built_chain`], so a
/// switch never works on one of them only. Cold.
fn launch_chain<E: StrategyEngine + Send + 'static>(
    mut chain: LiveFillChain<E>,
    config: &LiveFillConfig,
    events_tx: mpsc::Sender<LiveOrderEvent>,
    warm: Option<warm_source::WarmJob>,
) -> anyhow::Result<()> {
    let params = ChainParams::from(config);
    // Everything that can refuse the start comes before anything process-wide
    // is told of it.
    let setup = chain.setup();
    let square_off = session_bells::session_gate(
        config.session_bells,
        setup,
        session_bells::date_of_day(setup.trading_day)
            .and_then(tickvault_common::market_hours::installed_calendar_says_muhurat),
        i64::from(params.max_fill_seconds)
            .saturating_add(i64::try_from(params.open_wait_ms.div_ceil(1_000)).unwrap_or(0)),
    )
    .map_err(|e| anyhow::anyhow!("session refused: {e}"))?;
    session_bells::watch_fits_session(square_off.as_ref(), &config.exit_watch)
        .map_err(|e| anyhow::anyhow!("session refused: {e}"))?;
    if config.exit_watch.enabled {
        chain.enable_exit_watch(config.exit_watch)?;
    }
    if config.contract_close_gate {
        chain.set_contract_clock(crate::contract_clock_book::global());
    }
    let mut chain = chain.with_warm_gate(
        config.require_warm_history,
        config.refuse_dirty_indicator_state,
    );
    if config.restart_safe {
        let handback = Arc::new(crate::restart_holding::Handback::default());
        chain.enable_restart(Arc::clone(&handback));
        crate::restart_holding::install_handback(handback);
    }
    // Contracts still held from before a restart included, so one that stops
    // arriving is named.
    let setup = chain.setup();
    crate::contract_quality::needs::register_needed(
        &setup.recipe.name,
        setup.recipe.version,
        &setup.universe,
        chain.engine_key_count(),
    );
    let (tap_tx, tap_rx) = live_fill_tap_ring(config.tap_capacity);
    let tap_loss = Arc::new(AtomicU64::new(0));
    let wake = Arc::new(ChainWake::new());
    let (cmd_tx, cmd_rx) = frame_ring::<PaperCmd>(config.event_channel_capacity.max(1));
    // Every Execute in flight gets one report: the command channel, the
    // runtime's exit retry queue and one pass of finished orders bound them.
    let (pos_tx, pos_rx) = frame_ring_poll_only::<PositionReport>(position_ring_capacity(
        config.event_channel_capacity,
    ));
    let tap_link = TapLink {
        tx: tap_tx,
        loss: Arc::clone(&tap_loss),
        wake: Arc::clone(&wake),
    };
    let paper_link = PaperLink {
        cmds: cmd_rx,
        events: events_tx.clone(),
        positions: pos_tx,
        square_off,
    };
    std::thread::Builder::new()
        .name("tv-live-fill".to_owned())
        .spawn(move || {
            let ends = LoopEnds {
                tap_rx,
                pos_rx,
                cmd_tx,
                events_tx,
            };
            // After the chain's last `configure`, before its first tick.
            if let Some(job) = warm {
                job.run(&mut chain);
            }
            run_live_fill_thread(chain, ends, &tap_loss, wake);
        })?;
    *TAP_SLOT.lock().unwrap_or_else(PoisonError::into_inner) = Some(tap_link);
    *PAPER_SLOT.lock().unwrap_or_else(PoisonError::into_inner) = Some(paper_link);
    Ok(())
}

/// Slots of the position-report ring (LF-9 finding 2): every Execute that can
/// be in flight at once (the command channel, the runtime's exit retry queue,
/// one pass of finished orders), so a report is never dropped while the chain
/// thread keeps up. O(1).
#[must_use]
pub fn position_ring_capacity(cmd_capacity: usize) -> usize {
    cmd_capacity
        .saturating_add(fill_window::MAX_PENDING_ORDERS * 4)
        .saturating_add(fill_window::MAX_PENDING_ORDERS)
}

/// The wall clock, IST epoch nanoseconds. O(1).
#[must_use]
pub fn wall_ist_ns() -> i64 {
    let utc = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    utc.saturating_add(IST_OFFSET_NS)
}

/// Hands one chain output to its channel. Never waits: a full channel is
/// counted and logged (at powers of two, so a stall cannot flood the log).
/// O(1) apart from the row itself.
/// Returns the report of an Execute the command channel refused (`expected`
/// shares, nothing booked), so the chain can take its shares back (LF-9
/// finding 2).
pub fn send_output(
    o: ChainOutput,
    cmd_tx: &FrameRingSender<PaperCmd>,
    events_tx: &mpsc::Sender<LiveOrderEvent>,
    drops: &mut SendDrops,
) -> Option<PositionReport> {
    match o {
        ChainOutput::Event(e) => {
            if events_tx.try_send(*e).is_err() {
                drops.events = drops.events.saturating_add(1);
                event_loss::inc_events_dropped(|| metrics::counter!(EVENTS_DROPPED_COUNTER));
                event_loss::note_event_rows_lost(1);
                if drops.events.is_power_of_two() {
                    error!(
                        code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                        stage = "live_fill_event_channel",
                        dropped = drops.events,
                        "AUDIT-06: live_order_events row dropped — the event channel was full \
                         or closed (paper chain only; no order is affected)"
                    );
                }
            }
        }
        ChainOutput::Cmd(cmd) => {
            let is_exec = matches!(cmd, PaperCmd::Execute(_));
            match cmd_tx.try_send(cmd) {
                Ok(()) => {
                    if is_exec {
                        event_loss::inc_orders_sent(|| metrics::counter!(ORDERS_SENT_COUNTER));
                    }
                }
                Err(
                    tickvault_core::websocket::frame_ring::FrameRingTrySendError::Full(rejected)
                    | tickvault_core::websocket::frame_ring::FrameRingTrySendError::Closed(rejected),
                ) => {
                    drops.cmds = drops.cmds.saturating_add(1);
                    event_loss::inc_cmd_dropped(|| metrics::counter!(CMD_DROPPED_COUNTER));
                    if drops.cmds.is_power_of_two() {
                        error!(
                            code = ErrorCode::OrderReady01GateRefused.code_str(),
                            source = "live_fill_cmd_queue_full",
                            dropped = drops.cmds,
                            "live paper fill chain: a paper command was dropped — the order \
                             runtime's channel was full or closed"
                        );
                    }
                    if let PaperCmd::Execute(x) = rejected {
                        let unsent = paper_rows::position_report(&x, 0);
                        let mut row = x.base;
                        row.event = LiveOrderEventKind::Reject;
                        row.seq = 2;
                        row.ts_ist_nanos = wall_ist_ns();
                        row.reason = Some(PAPER_QUEUE_FULL_REASON.to_owned());
                        if events_tx.try_send(row).is_err() {
                            drops.events = drops.events.saturating_add(1);
                            event_loss::inc_events_dropped(|| {
                                metrics::counter!(EVENTS_DROPPED_COUNTER)
                            });
                            event_loss::note_event_rows_lost(1);
                        }
                        return Some(unsent);
                    }
                }
            }
        }
    }
    None
}

/// The thread's once-a-second counter publish (LF-9 finding 5). Every metric
/// handle is resolved once, at construction: a `counter!` with a non-literal
/// label value builds its label list on the heap at EVERY call (the
/// allocating arm of the `metrics` macro), so the taint counters used to
/// allocate four times a second on this thread. A publish now allocates
/// nothing unless it logs a loss line (rare). O(`TaintReason::COUNT`).
pub struct CounterPublisher {
    refused: metrics::Counter,
    late: metrics::Counter,
    /// `tv_live_fill_entries_blocked_feed_time_total` (UTC-SAFETY gates A and
    /// B), resolved once.
    entries_blocked: metrics::Counter,
    /// [`CHAIN_LOSS_COUNTER`], one handle per kind.
    losses: [metrics::Counter; CHAIN_LOSS_KINDS.len()],
    taints: [metrics::Counter; TaintReason::COUNT],
    published: chain::ChainCounters,
    taints_published: [u64; TaintReason::COUNT],
    /// `tv_live_fill_engine_configured`, resolved once (LF-9 review, finding
    /// 5).
    configured: metrics::Gauge,
    /// Whether the chain was inert (`awaiting_day_setup`) at the last pass.
    inert: bool,
}

impl CounterPublisher {
    /// Resolves the handles and takes `c` and `t` as published. Cold.
    #[must_use]
    pub fn new(c: chain::ChainCounters, t: [u64; TaintReason::COUNT]) -> Self {
        Self {
            refused: metrics::counter!(ORDERS_REFUSED_COUNTER),
            late: metrics::counter!(LATE_TICKS_COUNTER),
            entries_blocked: metrics::counter!(crate::trade_safety::CHAIN_BLOCKED_COUNTER),
            losses: CHAIN_LOSS_KINDS
                .map(|kind| metrics::counter!(CHAIN_LOSS_COUNTER, "kind" => kind)),
            taints: std::array::from_fn(
                |i| metrics::counter!(TAINT_COUNTER, "reason" => TaintReason::ALL[i].as_str()),
            ),
            published: c,
            taints_published: t,
            configured: metrics::gauge!(ENGINE_CONFIGURED_GAUGE),
            inert: false,
        }
    }

    /// The chain's inert state after a pass (LF-9 review, finding 5): when a
    /// day roll leaves it on yesterday's setup it decides nothing, so the
    /// engine-configured gauge goes to 0 at that edge (it read 1 all day
    /// before, a false OK). Local `/metrics` only, no page or alarm. O(1):
    /// one compare, one gauge store on the edge only.
    pub fn note_inert(&mut self, inert: bool) {
        if inert != self.inert {
            self.inert = inert;
            self.configured.set(if inert { 0.0 } else { 1.0 });
        }
    }

    /// Adds what moved since the last publish, and logs once per moved loss
    /// or stale-setup count. O(`TaintReason::COUNT`).
    pub fn publish(&mut self, c: chain::ChainCounters, t: [u64; TaintReason::COUNT]) {
        let published = self.published;
        self.refused
            .increment(c.refused.saturating_sub(published.refused));
        self.late
            .increment(c.late_ticks.saturating_sub(published.late_ticks));
        self.entries_blocked.increment(
            c.entries_blocked_feed_time
                .saturating_sub(published.entries_blocked_feed_time),
        );
        for (i, counter) in self.taints.iter().enumerate() {
            counter.increment(t[i].saturating_sub(self.taints_published[i]));
        }
        let (now, before) = (chain_losses(&c), chain_losses(&published));
        for (counter, (n, b)) in self.losses.iter().zip(now.iter().zip(before)) {
            counter.increment(n.saturating_sub(b));
        }
        if c.intents_overflowed > published.intents_overflowed {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_intents_over_sink",
                lost = c.intents_overflowed - published.intents_overflowed,
                "live paper fill chain: the strategy returned more orders for one candle \
                 than the chain takes; the extra ones were dropped with no row (paper only)"
            );
        }
        if c.outbox_overflow > published.outbox_overflow {
            warn!(
                lost = c.outbox_overflow - published.outbox_overflow,
                "live paper fill chain: outputs over the per-pass outbox were lost"
            );
        }
        if c.candle_end_unusable_runs > published.candle_end_unusable_runs {
            // Once per run of three, never per candle.
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_candle_end_incomplete",
                candle_ends = c.candle_ends,
                unusable = c.candle_ends_unusable,
                "live paper fill chain: three candle times in a row were not complete for \
                 enough of the list, so no entry was allowed on them (paper only; exits \
                 still go out)"
            );
        }
        if c.day_rolls_without_setup > published.day_rolls_without_setup {
            // Once per day roll (LF-9 finding 12), never per bar.
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_setup_stale",
                "live paper fill chain: a new trading day began while the loaded setup \
                 is the previous day's; the chain decides nothing until the process \
                 restarts and loads a setup checked for today (paper only, no order is \
                 placed)"
            );
        }
        if c.executions_lost > published.executions_lost {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_execution_not_queued",
                lost = c.executions_lost - published.executions_lost,
                "live paper fill chain: a filled paper order could not be queued (the \
                 outbox was full); the chain did not count it as held (paper only)"
            );
        }
        self.published = c;
        self.taints_published = t;
    }
}

/// Drop tallies of [`send_output`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendDrops {
    pub cmds: u64,
    pub events: u64,
}

/// Hands every position report the runtime sent since the last pass to the
/// chain (LF-9 finding 2). The thread's own step, split out so a test drives
/// the exact code the thread runs (LF-9 review). O(reports), no allocation.
fn apply_position_reports<E: StrategyEngine>(
    chain: &mut LiveFillChain<E>,
    pos_rx: &mut FrameRingReceiver<PositionReport>,
) {
    // First what the runtime held at its start, then what it booked since.
    chain.apply_handback();
    while let Some(r) = pos_rx.try_recv() {
        chain.on_position_report(&r);
    }
}

/// The longest wait at a clean stop for what the runtime booked last, inside
/// the 500 ms it gives this thread's own last commands.
const STOP_REPORTS_WAIT_MS: u64 = 300;
/// How often that wait looks.
const STOP_REPORTS_POLL_MS: u64 = 1;

/// A clean stop with `[strategy_books]` on: an order sent just before it is
/// still booked by the runtime, so its report is waited for and the books are
/// saved once more. Otherwise the next start finds a position nobody owns.
/// No wait with the books off or nothing in flight. Cold, once.
fn settle_books_at_stop<E: StrategyEngine>(
    chain: &mut LiveFillChain<E>,
    pos_rx: &mut FrameRingReceiver<PositionReport>,
) {
    let end = Instant::now() + Duration::from_millis(STOP_REPORTS_WAIT_MS);
    while chain.books_await_reports() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(STOP_REPORTS_POLL_MS));
        apply_position_reports(chain, pos_rx);
    }
    chain.save_books();
}

/// Sends the chain's outputs and takes back the shares of every Execute the
/// command channel refused (`forget_unsent`, LF-9 finding 2). `unsent` is the
/// thread's pre-sized scratch, left empty. The thread's own step, split out
/// for the same reason as [`apply_position_reports`]. O(outputs), no
/// allocation within the scratch's capacity.
fn forward_outputs<E: StrategyEngine>(
    chain: &mut LiveFillChain<E>,
    cmd_tx: &FrameRingSender<PaperCmd>,
    events_tx: &mpsc::Sender<LiveOrderEvent>,
    drops: &mut SendDrops,
    unsent: &mut Vec<PositionReport>,
) {
    chain.drain_outputs(|o| {
        if let Some(r) = send_output(o, cmd_tx, events_tx, drops)
            && unsent.len() < unsent.capacity()
        {
            unsent.push(r);
        }
    });
    for r in unsent.drain(..) {
        chain.forget_unsent(r.security_id, r.segment, r.expected_shares);
        if let Some(id) = r.signal_id {
            chain.order_ended_unbooked(id);
        }
    }
}

/// One pass of the thread and its inert-state report (LF-9 review, finding
/// 5): the thread's own step, split out so a test drives the exact code it
/// runs. O(1) more than the pass.
///
/// # Errors
/// As [`LiveFillChain::on_pass_bounded`].
fn pass_step<E: StrategyEngine>(
    chain: &mut LiveFillChain<E>,
    publisher: &mut CounterPublisher,
    wall_ist_ns: i64,
    mono_ns: i64,
    backlogged: bool,
) -> Result<(), chain::ChainError> {
    chain.on_pass_bounded(wall_ist_ns, mono_ns, backlogged)?;
    publisher.note_inert(chain.awaiting_day_setup());
    Ok(())
}

/// How the thread waits after a pass that took no tick (§28.6). The bound is
/// the old nap: a pass driven by the clock or a position report (neither
/// wakes the thread) is never later than before.
trait IdleWait {
    fn idle(
        &self,
        tap_rx: &FrameRingReceiver<TapTick>,
        pos_rx: &FrameRingReceiver<PositionReport>,
        bound: Duration,
    );
}

/// The production wait (owner card 2026-11-13, "Yes, instant wake
/// (Recommended)"): park until the tap queues a tick, or the bound. O(1).
struct ParkWait(Arc<ChainWake>);

impl IdleWait for ParkWait {
    fn idle(
        &self,
        tap_rx: &FrameRingReceiver<TapTick>,
        pos_rx: &FrameRingReceiver<PositionReport>,
        bound: Duration,
    ) {
        self.0
            .park_unless(|| tap_rx.is_empty() && pos_rx.is_empty(), bound);
    }
}

/// The wait before 2026-11-13: a plain nap a tick cannot end. TEST ONLY, the
/// old side of the old-vs-new identical-output test.
#[cfg(test)]
struct SleepWait;

#[cfg(test)]
impl IdleWait for SleepWait {
    fn idle(
        &self,
        _tap_rx: &FrameRingReceiver<TapTick>,
        _pos_rx: &FrameRingReceiver<PositionReport>,
        bound: Duration,
    ) {
        std::thread::sleep(bound);
    }
}

/// The thread's channel ends.
struct LoopEnds {
    tap_rx: FrameRingReceiver<TapTick>,
    pos_rx: FrameRingReceiver<PositionReport>,
    cmd_tx: FrameRingSender<PaperCmd>,
    events_tx: mpsc::Sender<LiveOrderEvent>,
}

/// The `tv-live-fill` thread (see the module docs). Runs until the process
/// stops ([`request_chain_stop`]) or a day roll cannot reconfigure the chain.
fn run_live_fill_thread<E: StrategyEngine>(
    chain: LiveFillChain<E>,
    ends: LoopEnds,
    tap_loss: &AtomicU64,
    wake: Arc<ChainWake>,
) {
    wake.register_current_thread();
    let start = Instant::now();
    info!("live paper fill chain: thread running (paper only)");
    run_chain_loop(chain, ends, tap_loss, &ParkWait(wake), || {
        if chain_must_stop(tickvault_storage::hot_path_telemetry::is_shutting_down()) {
            return None;
        }
        let mono = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
        Some((wall_ist_ns(), mono))
    });
}

/// The thread's loop. `clock` gives each pass its (wall IST, monotonic)
/// nanoseconds; `None` ends the loop (the process is stopping), after a
/// Reject row for every order still held. Returns when `clock` ends it or a
/// day roll is refused.
fn run_chain_loop<E: StrategyEngine, W: IdleWait>(
    mut chain: LiveFillChain<E>,
    mut ends: LoopEnds,
    tap_loss: &AtomicU64,
    wait: &W,
    mut clock: impl FnMut() -> Option<(i64, i64)>,
) {
    // Busy-polled: producers never take the ring's own wake path; the tap
    // wakes this thread through `ChainWake` instead (§28.6).
    ends.tap_rx.set_busy_polling(true);
    ends.pos_rx.set_busy_polling(true);
    // Executes the command channel refused in one pass: at most one pass of
    // finished orders, sized once (LF-9 finding 2).
    let mut unsent: Vec<PositionReport> = Vec::with_capacity(fill_window::MAX_PENDING_ORDERS * 4);
    let mut idle: u32 = 0;
    let mut drops = SendDrops::default();
    let mut publisher = CounterPublisher::new(chain.counters(), chain.taints_added());
    let mut exits = exit_watch::ExitPublisher::default();
    let mut last_publish = Instant::now();
    let mut light = warm_source::WarmLight::default();
    loop {
        let mut n = 0usize;
        while n < MAX_TICKS_PER_PASS {
            match ends.tap_rx.try_recv() {
                Some(t) => {
                    chain.on_tap(&t);
                    n += 1;
                }
                None => break,
            }
        }
        // What the runtime booked since the last pass (LF-9 finding 2).
        apply_position_reports(&mut chain, &mut ends.pos_rx);
        let Some((wall, mono)) = clock() else {
            chain.refuse_held_at_shutdown();
            forward_outputs(
                &mut chain,
                &ends.cmd_tx,
                &ends.events_tx,
                &mut drops,
                &mut unsent,
            );
            // The runtime's last drain ends once this sender is gone.
            drop(ends.cmd_tx);
            settle_books_at_stop(&mut chain, &mut ends.pos_rx);
            publisher.publish(chain.counters(), chain.taints_added());
            return;
        };
        // Losses the tap counted, read out of band: a tick dropped behind the
        // ones still queued taints before this pass releases anything.
        chain.note_tap_loss(tap_loss.load(Ordering::Relaxed));
        // A pass that stopped at the per-pass cap left ticks queued: the book
        // clock must not run past the stream it has read.
        let backlogged = n >= MAX_TICKS_PER_PASS;
        if let Err(e) = pass_step(&mut chain, &mut publisher, wall, mono, backlogged) {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_day_roll_refused",
                error = %e,
                "live paper fill chain: the new trading day could not be configured; the \
                 chain stops this process"
            );
            metrics::gauge!(ENGINE_CONFIGURED_GAUGE).set(0.0);
            return;
        }
        forward_outputs(
            &mut chain,
            &ends.cmd_tx,
            &ends.events_tx,
            &mut drops,
            &mut unsent,
        );
        if last_publish.elapsed() >= Duration::from_secs(COUNTER_PUBLISH_INTERVAL_SECS) {
            last_publish = Instant::now();
            publisher.publish(chain.counters(), chain.taints_added());
            if let Some(c) = chain.exit_counters() {
                exits.publish(c);
            }
            light.tick(chain.warm_counts(), wall);
        }
        if n == 0 {
            idle = idle.saturating_add(1);
            let nap = if idle > IDLE_PASSES_BEFORE_SLOW_SLEEP {
                SLOW_IDLE_SLEEP_MS
            } else {
                IDLE_SLEEP_MS
            };
            wait.idle(&ends.tap_rx, &ends.pos_rx, Duration::from_millis(nap));
        } else {
            idle = 0;
        }
    }
}

#[cfg(test)]
#[path = "wake_tests.rs"]
mod wake_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_select_engine_returns_none_until_an_approved_crate_exists() {
        assert!(select_engine().is_none());
    }

    #[test]
    fn test_desk_may_run_refuses_what_the_desk_does_not_pass_on() {
        assert!(desk_may_run(false, false, false, true).is_ok());
        assert!(desk_may_run(true, false, false, true).is_err());
        assert!(desk_may_run(false, true, false, true).is_err());
        // Every entry would be refused `not_warm` for the whole day.
        assert!(desk_may_run(false, false, true, true).is_err());
        // A saved position the paper book no longer holds would never clear.
        assert!(desk_may_run(false, false, false, false).is_err());
    }

    /// A planned stop ends the chain before the feed sockets close: held exits
    /// used to be refused as `feed_gap`, which the next start never sends again.
    /// The order in `main` is pinned by `shutdown_sequence_guard.rs`.
    #[test]
    fn test_regression_the_chain_stops_when_the_process_begins_to() {
        assert!(chain_must_stop(true));
        assert!(chain::REASON_PROCESS_SHUTDOWN.ends_with(crate::restart_holding::PROCESS_SHUTDOWN));
    }

    #[test]
    fn test_boot_decision_needs_both_switches_and_an_engine() {
        assert_eq!(boot_decision(false, true, true), BootOutcome::Off);
        assert_eq!(boot_decision(false, false, false), BootOutcome::Off);
        assert_eq!(
            boot_decision(true, false, true),
            BootOutcome::RefusedNoOrderRuntime
        );
        assert_eq!(boot_decision(true, true, false), BootOutcome::IdleNoEngine);
        assert_eq!(boot_decision(true, true, true), BootOutcome::Running);
    }

    /// LF-7: the boot outcome round-trips through its stored code; 0 and an
    /// unknown code read as not booted.
    #[test]
    fn test_last_boot_outcome_round_trips_every_outcome() {
        for o in [
            BootOutcome::Off,
            BootOutcome::RefusedNoOrderRuntime,
            BootOutcome::IdleNoEngine,
            BootOutcome::Running,
        ] {
            assert_ne!(boot_outcome_code(o), 0);
            assert_eq!(boot_outcome_of_code(boot_outcome_code(o)), Some(o));
        }
        assert_eq!(boot_outcome_of_code(0), None);
        assert_eq!(boot_outcome_of_code(9), None);
        record_boot_outcome(BootOutcome::IdleNoEngine);
        assert_eq!(last_boot_outcome(), Some(BootOutcome::IdleNoEngine));
    }

    #[test]
    fn test_register_metrics_and_wall_ist_ns() {
        register_metrics();
        let w = wall_ist_ns();
        assert!(w > IST_OFFSET_NS);
    }

    /// Regression (2026-12-24): these six counts went up in memory and were
    /// shown nowhere. Each reaches its own `kind` series, once per move.
    #[test]
    fn test_regression_counter_publisher_publish_exports_every_chain_loss_kind() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let taints = [0u64; TaintReason::COUNT];
            let mut publisher = CounterPublisher::new(chain::ChainCounters::default(), taints);
            let c = chain::ChainCounters {
                intents_overflowed: 1,
                ticks_refused: 2,
                bars_lost_queue_full: 3,
                executes_unsent: 4,
                missed_volume_discarded: 5,
                volume_unknown_marked: 6,
                ..chain::ChainCounters::default()
            };
            publisher.publish(c, taints);
            publisher.publish(c, taints);
        });
        let text = handle.render();
        for (i, kind) in CHAIN_LOSS_KINDS.iter().enumerate() {
            let line = format!("{CHAIN_LOSS_COUNTER}{{kind=\"{kind}\"}} {}", i + 1);
            assert!(text.contains(&line), "missing {line} in:\n{text}");
        }
    }

    /// An absent series cannot be told from "not watched", so the runtime's
    /// two paper counters exist from boot.
    #[test]
    fn test_register_metrics_shows_the_runtime_counters_at_zero() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, register_metrics);
        let shown = handle.render();
        for name in [
            "tv_live_fill_exit_retries_total 0",
            "tv_live_fill_position_reports_dropped_total 0",
        ] {
            assert!(shown.contains(name), "{name} missing:\n{shown}");
        }
    }

    /// Shutdown waits for the event writer's last flush, within its budget,
    /// and never aborts it.
    #[tokio::test]
    async fn test_wait_event_writer_waits_within_its_budget() {
        assert!(wait_event_writer(Duration::ZERO).await, "never started");
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let quick = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            flag.store(true, Ordering::SeqCst);
        });
        assert!(wait_writer(Some(quick), Duration::from_secs(10)).await);
        assert!(done.load(Ordering::SeqCst), "its last work was waited for");
        let flag = Arc::new(AtomicBool::new(false));
        let late = Arc::clone(&flag);
        let slow = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            late.store(true, Ordering::SeqCst);
        });
        assert!(!wait_writer(Some(slow), Duration::from_millis(5)).await);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(flag.load(Ordering::SeqCst), "it kept running");
    }

    #[tokio::test]
    async fn test_send_output_counts_full_channels_writes_a_reject_row_and_position_ring_capacity()
    {
        let (cmd_tx, mut cmd_rx) = frame_ring::<PaperCmd>(1);
        let (ev_tx, mut ev_rx) = mpsc::channel::<LiveOrderEvent>(4);
        let mut drops = SendDrops::default();
        let mark = || {
            ChainOutput::Cmd(PaperCmd::Mark {
                security_id: 1,
                segment: tickvault_common::types::ExchangeSegment::NseEquity,
                price: 10.0,
            })
        };
        send_output(mark(), &cmd_tx, &ev_tx, &mut drops);
        send_output(mark(), &cmd_tx, &ev_tx, &mut drops);
        assert_eq!(drops.cmds, 1);
        assert!(cmd_rx.try_recv().is_some());
        assert!(ev_rx.try_recv().is_err(), "a dropped mark writes no row");
        drop(ev_rx);
        let ev = test_support::event();
        send_output(
            ChainOutput::Event(Box::new(ev)),
            &cmd_tx,
            &ev_tx,
            &mut drops,
        );
        assert_eq!(drops.events, 1);
        // LF-9 finding 2: an Execute the command channel refuses comes back
        // as the shares the chain must take off its position.
        let (cmd_tx, _cmd_rx) = frame_ring::<PaperCmd>(1);
        let (ev_tx, _ev_rx) = mpsc::channel::<LiveOrderEvent>(4);
        assert!(send_output(mark(), &cmd_tx, &ev_tx, &mut drops).is_none());
        let x = chain::PaperExecution {
            base: test_support::event(),
            next_seq: 2,
            security_id: 9,
            segment: tickvault_common::types::ExchangeSegment::NseEquity,
            side: tickvault_trading::brutex_host::engine::Side::Sell,
            qty: 20,
            lot_size: 1,
            limit_price: 10.0,
            filled_qty: 20,
            avg_price: 10.0,
            avg_price_paise: Some(1_000),
            exit: true,
        };
        let unsent = send_output(
            ChainOutput::Cmd(PaperCmd::Execute(Box::new(x))),
            &cmd_tx,
            &ev_tx,
            &mut drops,
        )
        .expect("refused");
        assert_eq!((unsent.security_id, unsent.expected_shares), (9, -20));
        assert!(position_ring_capacity(8) > fill_window::MAX_PENDING_ORDERS * 4);
    }

    /// One test owns the process-wide slots (tests run in parallel), so the
    /// empty-slot check and the start share it. The same test, for the same
    /// reason, checks that `request_chain_stop` ends the thread.
    #[tokio::test]
    async fn test_start_chain_spawns_the_thread_and_take_tap_sender_take_paper_link() {
        use tickvault_trading::brutex_host::engine::ReferenceDouble;
        assert!(take_tap_sender().is_none(), "empty without a chain");
        assert!(take_paper_link().is_none(), "empty without a chain");
        let config = LiveFillConfig {
            enabled: true,
            ..LiveFillConfig::default()
        };
        let (ev_tx, _ev_rx) = mpsc::channel::<LiveOrderEvent>(64);
        let setup = test_support::setup();
        start_chain(
            ReferenceDouble::new(),
            setup,
            &config,
            None,
            ev_tx,
            wall_ist_ns(),
            None,
        )
        .expect("start");
        let tap = take_tap_sender().expect("tap slot filled");
        let link = take_paper_link().expect("paper slot filled");
        assert!(take_tap_sender().is_none(), "taken once");
        // §28.6 wiring: the tap's wake is the one the chain thread parks on.
        // Only the spawned `tv-live-fill` thread ever declares itself parked,
        // so a fresh `ChainWake` handed to the thread (not the link's) leaves
        // this one unparked forever and fails here.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !tap.wake.is_parked() {
            assert!(
                Instant::now() < deadline,
                "the chain thread never parked on the tap link's wake: start_chain \
                 must hand the SAME Arc<ChainWake> to TapLink and to the thread"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            Arc::strong_count(&tap.wake),
            2,
            "the link and the running thread share one wake"
        );
        // A clean stop ends the thread, which lets go of its wake and closes
        // the paper command channel (the runtime's shutdown waits for that).
        request_chain_stop();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&tap.wake) > 1 {
            assert!(
                Instant::now() < deadline,
                "test: request_chain_stop did not end the chain thread"
            );
            std::thread::yield_now();
        }
        let mut cmds = link.cmds;
        while cmds.recv().await.is_some() {}
        drop(tap);
    }

    #[test]
    fn test_wave50_send_output_counters_record_orders_and_drops() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let make_exec = || {
            ChainOutput::Cmd(PaperCmd::Execute(Box::new(chain::PaperExecution {
                base: test_support::event(),
                next_seq: 2,
                security_id: 42,
                segment: tickvault_common::types::ExchangeSegment::NseEquity,
                side: tickvault_trading::brutex_host::engine::Side::Buy,
                qty: 10,
                lot_size: 1,
                limit_price: 100.0,
                filled_qty: 10,
                avg_price: 100.0,
                avg_price_paise: Some(10_000),
                exit: false,
            })))
        };

        let day = crate::trade_safety::ist_day_now();
        let lost_before = event_loss::event_rows_lost_on(day);
        metrics::with_local_recorder(&recorder, || {
            let (cmd_tx, _cmd_rx) = frame_ring::<PaperCmd>(1);
            let (ev_tx, ev_rx) = mpsc::channel::<LiveOrderEvent>(1);
            let mut drops = SendDrops::default();

            // 1. Successful Execute increments ORDERS_SENT_COUNTER.
            assert!(send_output(make_exec(), &cmd_tx, &ev_tx, &mut drops).is_none());

            // 2. Closed event channel drops ChainOutput::Event (+1 events dropped).
            drop(ev_rx);
            assert!(
                send_output(
                    ChainOutput::Event(Box::new(test_support::event())),
                    &cmd_tx,
                    &ev_tx,
                    &mut drops,
                )
                .is_none()
            );

            // 3. Full cmd_tx drops Execute (+1 cmd dropped) and closed ev_tx drops
            //    its Reject row (+1 events dropped).
            let unsent = send_output(make_exec(), &cmd_tx, &ev_tx, &mut drops)
                .expect("full cmd channel returns unsent position report");
            assert_eq!(unsent.security_id, 42);
            assert_eq!(drops.cmds, 1);
            assert_eq!(drops.events, 2);

            // 4. Centralized note_event_row_dropped also increments EVENTS_DROPPED_COUNTER.
            event_loss::note_event_row_dropped("wave50_test");
        });

        let rendered = handle.render();
        assert!(
            rendered.contains(&format!("{ORDERS_SENT_COUNTER} 1")),
            "expected ORDERS_SENT_COUNTER == 1 in:\n{rendered}"
        );
        assert!(
            rendered.contains(&format!("{CMD_DROPPED_COUNTER} 1")),
            "expected CMD_DROPPED_COUNTER == 1 in:\n{rendered}"
        );
        assert!(
            rendered.contains(&format!("{EVENTS_DROPPED_COUNTER} 3")),
            "expected EVENTS_DROPPED_COUNTER == 3 in:\n{rendered}"
        );
        assert!(
            event_loss::event_rows_lost_on(day) >= lost_before + 3
                || crate::trade_safety::ist_day_now() != day,
            "all three dropped event rows must reach the daily loss counter"
        );
    }
}

/// Fixtures shared by the live-fill tests (this module and the order
/// runtime's arm). TEST ONLY.
#[cfg(test)]
pub(crate) mod test_support {
    use super::chain::{ChainSetup, ContractSpec};
    use std::collections::HashMap;
    use tickvault_common::types::ExchangeSegment;
    use tickvault_storage::live_order_events_persistence::{
        LiveOrderEvent, LiveOrderEventKind, LiveOrderMode, LiveOrderSide,
    };
    use tickvault_trading::brutex_host::InstrumentKey;

    pub fn setup() -> ChainSetup {
        let key = InstrumentKey {
            security_id: 2885,
            exchange_segment: 1,
        };
        let recipe = serde_json::from_str(
            r#"{"schema":"tickvault-strategy-recipe/1","name":"toy","version":1,"status":"approved","approved_by":"test","approved_at_ist":"2026-11-12T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","timeframes":["1m"],"settings":{},"backtest":{}}"#,
        )
        .expect("recipe");
        let mut contracts = HashMap::new();
        contracts.insert(
            key,
            ContractSpec {
                tick_paise: 5,
                lot_size: 1,
                symbol: "X".to_owned(),
            },
        );
        ChainSetup {
            recipe,
            snapshot: None,
            engine_frames_secs: vec![60],
            universe: vec![key],
            contracts,
            trading_day: super::wall_ist_ns()
                .div_euclid(1_000_000_000)
                .div_euclid(86_400),
        }
    }

    pub fn event() -> LiveOrderEvent {
        LiveOrderEvent {
            ts_ist_nanos: 1,
            event: LiveOrderEventKind::Decision,
            signal_id: 1,
            seq: 0,
            feed: "dhan",
            mode: LiveOrderMode::Paper,
            recipe: "toy".to_owned(),
            recipe_version: 1,
            security_id: 1,
            segment: ExchangeSegment::NseEquity,
            symbol: "X".to_owned(),
            side: LiveOrderSide::Buy,
            qty: 1,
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
}
