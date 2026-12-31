//! Order runtime (dry-run) — the single-owner task that finally gives the
//! order machinery real inputs. (CORRECTED 2026-08-26: this said "on the
//! prod (dhan-off, groww-on) profile" — prod has been dhan-ON since the
//! 2026-08-11 flip, and the Groww feed was removed entirely on 2026-08-21.)
//!
//! Cluster A, operator directive 2026-07-14
//! (`.claude/plans/active-plan-order-runtime-dryrun.md`). Before this module,
//! NO OMS or RiskEngine instance existed in a dhan-off process: order-update
//! events were counted + DISCARDED by the rest-stack drain, `record_fill` /
//! `update_market_price` had zero production callers, and both alert sinks
//! were never wired — the daily-loss halt, position tracking, and P&L were
//! structurally dead (audit Rule 13).
//!
//! # What runs here
//! ONE supervised tokio task owning:
//! - the paper OMS (`dry_run` hard-true — no live-order path exists) fed by
//!   the rest-stack's order-update broadcast (Source=="P" filtered at this
//!   consumer boundary). SOCKET-FREE shape (2026-07-14 operator Dhan noise
//!   lock): the broadcast has ZERO producers today — no order-update WS is
//!   spawned and no order-event frames are WAL-captured; the gated live
//!   re-arm (fresh dated quote per dhan-rest-only-noise-lock-2026-07-14 §3)
//!   re-attaches the socket + WAL producers to this SAME channel,
//! - the RiskEngine fed by [`FillEvent`]s (the widened `handle_order_update`
//!   return) and by marks (the zero-alloc [`MarkForwarder`] tap → bounded
//!   mpsc → `update_market_price`). ⚠ CORRECTED TWICE, and the second
//!   correction is the one that is live:
//!
//!   2026-09-13 — this said "Groww marks", stale since the 2026-08-21 Groww
//!   removal, and named `dhan_cadence_executor` as the producer.
//!
//!   ⚠ 2026-09-18 — that producer NO LONGER EXISTS. The operator's
//!   SOCKETS-ONLY narrowing (`no-rest-except-live-feed-2026-06-27.md` §12.10)
//!   removed the per-minute REST legs on 2026-09-16, and `CadenceExecutor`
//!   declared exactly the three removed fetch methods, so the executor, its
//!   boot and the scheduler went with them. `cadence_mark_source_guard`'s
//!   pins 1-4 were RETIRED in that change for the same reason.
//!
//!   So `mark_forward` has **ZERO production call sites** today — verified,
//!   not assumed: every remaining caller is a `#[cfg(test)]` one in this
//!   file. The paper book therefore runs UNMARKED, which §12.10.7(a) records
//!   and which `main.rs` makes AUDIBLE by explicitly dropping
//!   `order_runtime_mark_forwarder` so the channel CLOSES and the
//!   producer-less warn can actually fire. Re-arming a mark producer is the
//!   follow-up; naming a deleted module as the live source would be exactly
//!   the reassuring-direction staleness the 2026-09-13 note was written to
//!   complain about,
//! - the next-mark PAPER FILLER (a pending `PAPER-n` order fills at the next
//!   mark for its sid — fill-once, terminal orders never re-fill, finite>0
//!   mark required, else deferred + counted),
//! - the ≤1/sec mark-to-market `evaluate_daily_loss_halt` (a drawdown with
//!   no new signal now halts),
//! - the reconcile scheduler (honest dry-run heartbeat — "broker reconcile
//!   SKIPPED" — plus the REAL local Σfills==net_lots invariant),
//! - the 15:30 IST pending-paper-order sweep + 16:00 IST daily reset,
//! - the once-daily gated paper SELF-TEST (place → mark → fill → P&L →
//!   close → flat) proving the chain end-to-end.
//!
//! # Safety rails
//! - Spawned ONLY from `dhan_rest_stack` Phase 5b (the dhan-OFF arm) — the
//!   dhan-ON trading_pipeline owns its own OMS, so a second runtime there
//!   would be a dual-OMS split-brain (ratcheted: zero `spawn_order_runtime(`
//!   in main.rs).
//! - §28 boundary: this module never constructs IndicatorEngine /
//!   StrategyInstance — there is NO signal source; the only order producer
//!   is the gated self-test.
//! - I-P1-11: OMS/Risk maps stay sid-keyed (u64) — the first-seen-segment
//!   TRIPWIRE converts a cross-segment sid collision into a LOUD skip
//!   (`RISK-GAP-02`) instead of a silent P&L merge; the composite `(u64,u8)`
//!   rewrite is a MANDATORY pre-live follow-up (see
//!   `.claude/rules/project/order-runtime-dryrun.md`).
//!
//! # Panic honesty (TICK-FLUSH-01 precedent)
//! The release profile sets `panic = "abort"` — the supervisor respawn arms
//! engage in UNWIND (dev/test) builds only; in prod a panic aborts the
//! process and recovery is the external restart + WAL replay.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{Notify, broadcast, mpsc};
use tracing::{debug, error, info, warn};

use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::order_types::{
    OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::auth::token_manager::TokenHandle;
use tickvault_core::notification::{NotificationEvent, NotificationService};
use tickvault_trading::oms::engine::{OmsAlert, OmsAlertSink};
use tickvault_trading::oms::{
    FillEvent, ManagedOrder, OrderApiClient, OrderManagementSystem, OrderRateLimiter,
    PlaceOrderRequest, SEGMENT_CODE_UNKNOWN,
};
use tickvault_trading::risk::engine::{RiskAlertSink, RiskEngine};

use crate::oms_wiring::TokenHandleBridge;

// ---------------------------------------------------------------------------
// Constants (module-scoped, named per rust-code.md "no hardcoded values")
// ---------------------------------------------------------------------------

/// Supervisor respawn backoff BASE after an abnormal inner exit (WS-GAP-05
/// house pattern; unwind builds only — see the module panic-honesty note).
/// E8 (fix-round 2026-07-14): consecutive abnormal exits DOUBLE the backoff
/// up to [`ORDER_RUNTIME_RESPAWN_BACKOFF_CAP_SECS`] so a permanently-closed
/// channel can never become a ~17K-errors/day respawn storm.
const ORDER_RUNTIME_RESPAWN_BACKOFF_SECS: u64 = 5;
/// E8 respawn backoff ceiling (the WS-GAP-05 300s cap).
const ORDER_RUNTIME_RESPAWN_BACKOFF_CAP_SECS: u64 = 300;
/// E8 stability window: an inner run that survives this long resets the
/// backoff ladder (the WS-GAP-10 stability-window precedent).
const ORDER_RUNTIME_RESPAWN_STABILITY_SECS: u64 = 60;
/// Boot-once reconcile delay: first cycle fires this long after spawn.
const ORDER_RUNTIME_BOOT_RECONCILE_DELAY_SECS: u64 = 60;
/// Reconcile scheduler window END (15:35 IST — 5 min past close so the
/// final session state is reconciled once after 15:30).
const RECONCILE_WINDOW_END_SECS_OF_DAY_IST: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST + 5 * 60;
/// Daily reset instant (16:00 IST — mirrors the trading_pipeline reset).
const DAILY_RESET_SECS_OF_DAY_IST: u32 = 16 * 3600;
/// Self-test window: [09:20, 15:00) IST (F17 — never at the open auction,
/// never near the close sweep).
const SELF_TEST_WINDOW_START_SECS_OF_DAY_IST: u32 = 9 * 3600 + 20 * 60;
const SELF_TEST_WINDOW_END_SECS_OF_DAY_IST: u32 = 15 * 3600;
/// Self-test end-to-end deadline: a cycle stuck longer than this fails
/// loudly and latches for the day (no retry storm).
const SELF_TEST_TIMEOUT_SECS: u64 = 180;
/// Max marks drained per select! wake (bounds one arm's hold on the task).
const MARK_BATCH_MAX: usize = 256;
/// Broadcast-lag escalation threshold (mirrors the trading_pipeline
/// template — beyond this, fills were likely missed).
const ORDER_UPDATE_LAG_ERROR_THRESHOLD: u64 = 1_000;
/// Housekeeping cadence: reconcile/reset/close/self-test timers + the
/// mark-to-market halt evaluation all ride one 1s cold-path tick.
const HOUSEKEEPING_TICK_SECS: u64 = 1;

// ---------------------------------------------------------------------------
// Mark forwarding (the DHAN per-minute REST-leg tap — re-homed 2026-07-16;
// broker corrected 2026-09-13, see the module header)
// ---------------------------------------------------------------------------

/// A mark-to-market price update. `Copy`, 16 bytes — sent from the Dhan
/// per-minute REST legs at each persist-confirm choke point (own-fire
/// just-closed 1m candle closes: ≤4 spot indices + the bounded ~30-contract
/// selection per minute; 2026-07-17 truth-sync — the "per-tick" live-bridge
/// source died with #1581) via a lock-free `try_send` (no await; the
/// disarmed and drop arms are strictly zero-alloc — accepted sends carry
/// tokio mpsc's AMORTIZED block-reuse alloc profile, see [`MarkForwarder`]).
#[derive(Clone, Copy, Debug)]
pub struct MarkUpdate {
    /// Feed-native security id — Dhan `security_id` today. The Groww token
    /// space this doc used to name went with the feed (PR #1796).
    pub security_id: u64,
    /// Numeric `ExchangeSegment` code of the tick.
    pub segment_code: u8,
    /// Last traded price.
    ///
    /// `f64`, matching BOTH ends of the pipe. It was `f32` on the premise
    /// "f32 as delivered" — true while a live WS bridge delivered f32 ticks,
    /// and false since that source died with #1581. Every remaining caller is
    /// a REST leg delivering `f64` (`candle.close`; `leg.last_price`), and the
    /// far end, `RiskEngine::update_market_price_in_segment`, takes `f64` and
    /// feeds the daily-loss auto-halt. Narrowing in between bought nothing and
    /// cost precision above 131,072, where f32's step (0.0156) is coarser than
    /// a paisa. No current price reaches that, so widening removes a latent
    /// class rather than fixing a live defect.
    pub price: f64,
}

/// The hot-path-grade side of the mark bridge, cloned into the Groww
/// per-minute REST legs (spot + contract; 2026-07-17 truth-sync — was
/// "cloned into the Groww bridge" before the #1581 retirement).
///
/// Dominant path (no positions, no pending paper orders): ONE `Relaxed`
/// atomic load and nothing else. When armed, a bounded `try_send` of a
/// `Copy` struct — a full channel DROPS the mark (counted; the NEXT MINUTE
/// CLOSE supersedes it, ~60s — prices are idempotent, positions stay
/// exact; the honest recovery latency is a minute, not "the next tick").
///
/// # Alloc honesty (HP-1, mirrors the DHAT file's own wording)
/// The DISARMED and ARMED+FULL (drop) arms are strictly zero-alloc
/// (DHAT-proven, `dhat_mark_forward.rs`). ARMED+ACCEPTED sends have an
/// AMORTIZED block-reuse alloc profile — tokio's mpsc grows/reuses its
/// 32-slot block list as queue depth changes — budgeted by the Criterion
/// bench (`order_gate/mark_forward_armed_accept`), never claimed zero.
#[derive(Clone)]
pub struct MarkForwarder {
    /// Armed by the runtime whenever a position / pending paper order /
    /// active self-test needs marks; `false` = the tap is a single load.
    pub marks_wanted: Arc<AtomicBool>,
    /// Bounded channel into the runtime's mark arm.
    pub tx: mpsc::Sender<MarkUpdate>,
    /// Marks dropped because the channel was full, cumulative for the
    /// process. Shared with the runtime so the reconcile heartbeat can
    /// REPORT them — see [`MarkForwarder::mark_forward`] for why the
    /// reporting lives there and not at the drop site.
    pub dropped: Arc<AtomicU64>,
}

impl MarkForwarder {
    /// Forward one mark if the runtime wants marks. Lock-free, never
    /// blocks, never awaits — hot-path-grade by design so a future
    /// higher-rate mark source needs no redesign (today's callers are the
    /// per-minute REST legs' persist-confirm points; alloc profile per the
    /// struct-level honesty note).
    #[inline]
    pub fn mark_forward(&self, security_id: u64, segment_code: u8, price: f64) {
        if !self.marks_wanted.load(Ordering::Relaxed) {
            return;
        }
        if self
            .tx
            .try_send(MarkUpdate {
                security_id,
                segment_code,
                price,
            })
            .is_err()
        {
            // The handle is kept from the first drop: `counter!` builds a new
            // one on the heap (32 bytes) at every call once the production
            // recorder is installed, which `dhat_mark_forward` could not see
            // until 2026-12-24. Not taken at construction: the forwarder is
            // built before the recorder is.
            static DROPPED: std::sync::OnceLock<metrics::Counter> = std::sync::OnceLock::new();
            DROPPED
                .get_or_init(|| metrics::counter!("tv_mark_forward_dropped_total"))
                .increment(1);
            // Counted here, REPORTED from the reconcile heartbeat.
            //
            // Until 2026-08-12 this site had the counter and nothing else:
            // no log line at any level, and no alarm on the metric. A
            // dropped mark means the risk engine and the daily-loss halt
            // are deciding on a stale price, so a path that can do that
            // with no operator-visible trace is the false-OK class — and
            // it was the only TRULY silent one left in the runtime.
            //
            // The obvious fix — log right here — is the wrong one. This
            // function is `#[inline]` and hot-path-grade by contract, with
            // a DHAT budget of <=1 KiB / <=8 blocks across 10,000 calls
            // that drives THIS EXACT drop arm, plus a <=100ns Criterion
            // budget. A `warn!` with fields allocates; even throttled to
            // powers of two it would fire ~14 times inside that DHAT run
            // and blow the block budget. Trading a proven zero-alloc
            // guarantee for a log line is a bad trade when a cold path is
            // already running that can carry the same information.
            //
            // So the hot path pays one Relaxed `fetch_add` (~1ns, no
            // allocation, both budgets intact) and the reconcile heartbeat
            // — which already wakes on a timer and already logs — reports
            // the delta. Same visibility, no hot-path cost.
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// ---------------------------------------------------------------------------
// Alert sink — the FIRST production implementer of both alert traits
// ---------------------------------------------------------------------------

/// Seconds without an order rate-limit refusal that end an episode: the
/// Telegram page fires once per episode, the coded log line on every refusal
/// (LF-6b review round 3, finding 3: a burst of paper exits refused by the
/// 10-a-second limiter paged once per refusal, at the Immediate lane).
const RATE_LIMIT_PAGE_EPISODE_GAP_SECS: i64 = 60;

/// Wall second (UTC epoch) of the newest order rate-limit refusal the sink
/// saw, `i64::MIN` for none. One per process: there is one order runtime.
static RATE_LIMIT_LAST_REFUSAL_SECS: AtomicI64 = AtomicI64::new(i64::MIN);

/// Records a rate-limit refusal at `now_secs` in `last` and says whether it
/// starts a new episode (no refusal in the previous
/// [`RATE_LIMIT_PAGE_EPISODE_GAP_SECS`], or the clock stepped back), the only
/// refusal that pages. O(1): one atomic swap.
fn rate_limit_refusal_starts_episode(last: &AtomicI64, now_secs: i64) -> bool {
    let prev = last.swap(now_secs, Ordering::Relaxed);
    prev == i64::MIN
        || now_secs < prev
        || now_secs.saturating_sub(prev) >= RATE_LIMIT_PAGE_EPISODE_GAP_SECS
}

/// Bridges OMS + Risk alerts to `NotificationService` (Telegram). `notify()`
/// is sync fire-and-forget (service.rs — F19: never blocks this task).
pub struct NotifierAlertSink(pub Arc<NotificationService>);

/// Pure OMS alert -> Telegram `NotificationEvent` mapping used by
/// [`NotifierAlertSink::fire`]. Cluster-F variants and suppressed rate-limit
/// repeats map to `None` (log-sink-only by contract).
fn notifier_event_for_oms_alert(
    alert: OmsAlert,
    page_rate_limit: bool,
) -> Option<NotificationEvent> {
    match alert {
        OmsAlert::OrderRejected {
            correlation_id,
            reason,
        } => Some(NotificationEvent::OrderRejected {
            correlation_id,
            reason,
        }),
        OmsAlert::CircuitBreakerOpened {
            consecutive_failures,
        } => Some(NotificationEvent::CircuitBreakerOpened {
            consecutive_failures,
        }),
        OmsAlert::CircuitBreakerClosed => Some(NotificationEvent::CircuitBreakerClosed),
        OmsAlert::RateLimitExhausted { limit_type } => {
            page_rate_limit.then_some(NotificationEvent::RateLimitExhausted { limit_type })
        }
        OmsAlert::OrderReadinessRefused { .. }
        | OmsAlert::OmsHalted { .. }
        | OmsAlert::Dh904LadderExhausted { .. }
        | OmsAlert::OrderApiStopAll { .. } => None,
    }
}

/// Pure risk halt -> Telegram `NotificationEvent` mapping used by
/// [`NotifierAlertSink::fire_risk_halt`].
fn notifier_event_for_risk_halt(reason: &'static str) -> NotificationEvent {
    NotificationEvent::RiskHalt {
        reason: reason.to_string(),
    }
}

impl OmsAlertSink for NotifierAlertSink {
    fn fire(&self, alert: OmsAlert) {
        let mut page_rate_limit = false;
        match &alert {
            OmsAlert::OrderRejected {
                correlation_id,
                reason,
            } => {
                error!(
                    code = ErrorCode::OmsGapStateMachine.code_str(),
                    correlation_id = %correlation_id,
                    reason = %reason,
                    "OMS-GAP-01: order rejected (lifecycle event routed to Telegram)"
                );
            }
            OmsAlert::CircuitBreakerOpened {
                consecutive_failures,
            } => {
                error!(
                    code = ErrorCode::OmsGapCircuitBreaker.code_str(),
                    consecutive_failures,
                    "OMS-GAP-03: order circuit breaker OPENED — order API calls halted"
                );
            }
            OmsAlert::CircuitBreakerClosed => {
                info!("order circuit breaker closed — order API calls resumed");
            }
            OmsAlert::RateLimitExhausted { limit_type } => {
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
                page_rate_limit =
                    rate_limit_refusal_starts_episode(&RATE_LIMIT_LAST_REFUSAL_SECS, now_secs);
                error!(
                    code = ErrorCode::OmsGapRateLimit.code_str(),
                    limit_type = %limit_type,
                    paged = page_rate_limit,
                    "OMS-GAP-04: order rate limit exhausted — order rejected"
                );
            }
            // Cluster-F alert classes (#1558: readiness refusal / OMS halt /
            // DH-904 ladder exhaustion / DATA-805 stop-all) are
            // LOG-SINK-ONLY by contract (order-readiness-error-codes.md §3 +
            // the Dhan noise lock §2 — no Telegram family row exists for
            // them). The engine already emits the coded, edge-latched
            // `error!` at each fire site, so the sink deliberately routes
            // NOTHING here — a notify() would be an unauthorized new Dhan
            // page class; a second error! would double-log the same episode.
            OmsAlert::OrderReadinessRefused { .. }
            | OmsAlert::OmsHalted { .. }
            | OmsAlert::Dh904LadderExhausted { .. }
            | OmsAlert::OrderApiStopAll { .. } => {
                debug!(
                    message = %alert.operator_message(),
                    "cluster-F OMS alert observed by the sink — log-sink-only \
                     by contract (engine already emitted the coded error)"
                );
            }
        }
        if let Some(event) = notifier_event_for_oms_alert(alert, page_rate_limit) {
            self.0.notify(event);
        }
    }
}

impl RiskAlertSink for NotifierAlertSink {
    fn fire_risk_halt(&self, reason: &'static str) {
        error!(
            code = ErrorCode::RiskGapPreTrade.code_str(),
            reason, "RISK-GAP-01: risk halt fired — routing Critical Telegram"
        );
        self.0.notify(notifier_event_for_risk_halt(reason));
    }
}

// ---------------------------------------------------------------------------
// Runtime params + spawn
// ---------------------------------------------------------------------------

/// Everything the runtime needs — assembled by `dhan_rest_stack` Phase 5b.
pub struct OrderRuntimeParams {
    /// Immutable boot config snapshot.
    pub config: Arc<ApplicationConfig>,
    /// Telegram dispatcher (alert sinks + heartbeats).
    pub notifier: Arc<NotificationService>,
    /// Trading calendar (self-test trading-day gate).
    pub calendar: Arc<TradingCalendar>,
    /// The stack-local order-update broadcast sender — held for the process
    /// lifetime (keeps the WS send arm quiet, M1) + respawn re-subscribe.
    pub order_update_sender: broadcast::Sender<OrderUpdate>,
    /// The FIRST receiver (the channel-construction receiver — no earlier
    /// producer exists in the socket-free shape; the gated live re-arm's
    /// socket/WAL drain must keep subscribing BEFORE any producer starts).
    pub first_order_update_rx: broadcast::Receiver<OrderUpdate>,
    /// Bounded mark channel (the DHAN per-minute REST legs' tap → this
    /// runtime; re-homed 2026-07-16, broker corrected 2026-09-13).
    pub mark_rx: mpsc::Receiver<MarkUpdate>,
    /// Shared arm flag (the hot-path gate half of the mark bridge).
    pub marks_wanted: Arc<AtomicBool>,
    /// Shared drop counter from the mark tap. The hot path only increments
    /// it; the reconcile heartbeat reads it and reports the delta, which is
    /// what makes a dropped mark visible without putting a log line on a
    /// DHAT-budgeted path.
    pub marks_dropped: Arc<AtomicU64>,
    /// Live token handle (dry-run never uses it for HTTP; wired for parity
    /// with the future live path).
    pub token_handle: TokenHandle,
    /// Dhan client id (fetched by the stack's Phase 4).
    pub client_id: String,
    /// The stack's order-update auth signal (fires ONCE per process on the
    /// first successful WS auth) — triggers an immediate reconcile cycle.
    pub auth_notify: Arc<Notify>,
    /// Order-leg P&L sink (None = feature OFF; byte-identical no-op path).
    pub leg_pnl_tx: Option<mpsc::Sender<LegPnlEvent>>,
    /// The live paper fill chain's commands and event channel (plan item
    /// LF-6b). `None` unless the chain runs, which needs an approved strategy
    /// engine: never today.
    pub live_fill: Option<crate::live_fill::PaperLink>,
    /// Crash-safe daily persistence path for `RiskEngine` + `OrderBudget` +
    /// active `ManagedOrder`s (`None` in disk-isolated unit/E2E tests).
    pub safety_state_path: Option<std::path::PathBuf>,
}

/// Bounded wall-clock budget for cleanly shutting down the order runtime
/// and flushing its crash-safe [`SafetyStateWriter`] checkpoint before exit
/// (Wave-12). Counted in `shutdown_budget_fits_systemd_guard.rs`.
pub const ORDER_RUNTIME_SHUTDOWN_BUDGET_SECS: u64 = 2;

/// [`ORDER_RUNTIME_SHUTDOWN_BUDGET_SECS`] as a `Duration`.
pub const ORDER_RUNTIME_SHUTDOWN_BUDGET: Duration =
    Duration::from_secs(ORDER_RUNTIME_SHUTDOWN_BUDGET_SECS);

/// Process-wide shutdown sender + registered supervisor handle for the single
/// production order runtime (Wave-12).
static ORDER_RUNTIME_SHUTDOWN_TX: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>> =
    std::sync::Mutex::new(None);
static ORDER_RUNTIME_SUPERVISOR_HANDLE: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Registers the production supervisor handle returned by [`spawn_order_runtime`]
/// so graceful shutdown can signal it and await its final safety-state flush.
pub fn register_order_runtime_handle(handle: tokio::task::JoinHandle<()>) {
    *ORDER_RUNTIME_SUPERVISOR_HANDLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
}

/// Signals the registered order runtime to flush its final safety checkpoint
/// and exit cleanly within `budget`. Returns `true` if no runtime was running
/// or if it exited cleanly within `budget`.
///
/// The live paper fill chain is asked to stop first, so the orders it holds
/// and the commands on their way are written down before the runtime goes; the
/// event writer then gets what is left of `budget` for its last flush (it is
/// never aborted: a flush still running keeps going until the process exits).
pub async fn shutdown_order_runtime(budget: Duration) -> bool {
    let started = std::time::Instant::now();
    crate::live_fill::request_chain_stop();
    let exited = stop_registered_order_runtime(budget).await;
    let left = budget.saturating_sub(started.elapsed());
    if !crate::live_fill::wait_event_writer(left).await {
        warn!(
            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
            stage = "live_order_events_shutdown",
            "AUDIT-06: the paper order event writer had not finished its last flush inside the \
             shutdown budget; it keeps running until the process exits"
        );
    }
    exited
}

/// Stops the registered supervisor within `budget`.
async fn stop_registered_order_runtime(budget: Duration) -> bool {
    let tx = ORDER_RUNTIME_SHUTDOWN_TX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let handle = ORDER_RUNTIME_SUPERVISOR_HANDLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match (tx, handle) {
        (Some(tx), Some(handle)) => shutdown_order_runtime_with(tx, handle, budget).await,
        (Some(tx), None) => {
            if tx.send(true).is_err() {
                tracing::debug!("order_runtime shutdown receiver already dropped");
            }
            true
        }
        (None, Some(handle)) => {
            handle.abort();
            tokio::time::timeout(budget, handle).await.is_ok()
        }
        (None, None) => true,
    }
}

/// Pure testable core of [`shutdown_order_runtime`]: signals `tx` and awaits
/// `handle` within `budget`, aborting on timeout so exit never stalls.
pub async fn shutdown_order_runtime_with(
    tx: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    budget: Duration,
) -> bool {
    if tx.send(true).is_err() {
        tracing::debug!("order_runtime shutdown receiver already dropped");
    }
    let abort_handle = handle.abort_handle();
    if tokio::time::timeout(budget, handle).await.is_ok() {
        true
    } else {
        abort_handle.abort();
        false
    }
}

/// Spawn the supervised order runtime. Returns the SUPERVISOR handle.
// TEST-EXEMPT: orchestration spawn (supervisor loop around live channels); the pure helpers + state machine below are unit-tested, wiring pinned by test_rest_stack_wires_order_runtime
pub fn spawn_order_runtime(params: OrderRuntimeParams) -> tokio::task::JoinHandle<()> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    *ORDER_RUNTIME_SHUTDOWN_TX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown_tx);
    spawn_order_runtime_with_shutdown(params, shutdown_rx)
}

fn spawn_order_runtime_with_shutdown(
    params: OrderRuntimeParams,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let OrderRuntimeParams {
            config,
            notifier,
            calendar,
            order_update_sender,
            first_order_update_rx,
            mark_rx,
            marks_wanted,
            marks_dropped,
            token_handle,
            client_id,
            auth_notify,
            leg_pnl_tx,
            live_fill,
            safety_state_path,
        } = params;
        // LF-6b: like the mark receiver, the paper-command receiver survives
        // inner respawns behind a tokio Mutex.
        let (live_fill_rx, live_fill_events, live_fill_positions, square_off) = match live_fill {
            Some(link) => (
                Some(Arc::new(tokio::sync::Mutex::new(link.cmds))),
                Some(link.events),
                Some(link.positions),
                link.square_off.map(Arc::new),
            ),
            None => (None, None, None, None),
        };
        // Settles paper options still held on their expiry day (records only).
        crate::expiry_settlement::spawn(
            &config,
            safety_state_path.as_deref(),
            live_fill_events.as_ref(),
        );
        // The mark receiver survives inner respawns behind a tokio Mutex —
        // the inner run holds the guard for its lifetime; an (unwind-build)
        // death releases it for the respawn.
        let mark_rx = Arc::new(tokio::sync::Mutex::new(mark_rx));
        let mut pending_first_rx = Some(first_order_update_rx);
        // E8: consecutive-abnormal-exit counter drives an escalating backoff
        // (5s → 300s cap) so a permanently-broken channel cannot storm.
        let mut consecutive_abnormal_exits: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                metrics::gauge!("tv_order_runtime_up").set(0.0);
                return;
            }
            let order_rx = match pending_first_rx.take() {
                Some(rx) => rx,
                // Respawn path: re-subscribe (events during the dead window
                // are lost — unwind-build-only, honest).
                None => order_update_sender.subscribe(),
            };
            let ctx = RuntimeCtx {
                config: Arc::clone(&config),
                notifier: Arc::clone(&notifier),
                calendar: Arc::clone(&calendar),
                marks_wanted: Arc::clone(&marks_wanted),
                marks_dropped: Arc::clone(&marks_dropped),
                token_handle: token_handle.clone(),
                client_id: client_id.clone(),
                auth_notify: Arc::clone(&auth_notify),
                leg_pnl_tx: leg_pnl_tx.clone(),
                live_fill_events: live_fill_events.clone(),
                live_fill_positions: live_fill_positions.clone(),
                square_off: square_off.clone(),
                safety: crate::trade_safety::default_switch(),
                ban: crate::fno_ban::default_gate(),
                owner: crate::owner_trading::default_control(),
                safety_state_path: safety_state_path.clone(),
            };
            let mark_rx_shared = Arc::clone(&mark_rx);
            let live_fill_shared = live_fill_rx.clone();
            let inner_shutdown = shutdown_rx.clone();
            let run_started = std::time::Instant::now();
            let inner = tokio::spawn(async move {
                run_order_runtime(
                    ctx,
                    order_rx,
                    mark_rx_shared,
                    live_fill_shared,
                    inner_shutdown,
                )
                .await
            });
            let reason = match inner.await {
                Ok(()) if *shutdown_rx.borrow() => {
                    info!("order runtime supervisor: graceful shutdown complete");
                    metrics::gauge!("tv_order_runtime_up").set(0.0);
                    return;
                }
                // The inner loop is infinite; a clean return without shutdown means
                // the order-update broadcast CLOSED — structurally impossible
                // while this supervisor holds a sender clone, so treat it
                // as an abnormal exit (WS-GAP-05 semantics).
                Ok(()) => "clean_exit",
                Err(err) if err.is_panic() => "panic",
                // Cancelled = the runtime is shutting down — exit quietly,
                // never respawn onto a dying runtime.
                Err(_) => {
                    info!("order runtime supervisor: inner task cancelled — shutting down");
                    metrics::gauge!("tv_order_runtime_up").set(0.0);
                    return;
                }
            };
            metrics::gauge!("tv_order_runtime_up").set(0.0);
            metrics::counter!("tv_order_runtime_respawn_total", "reason" => reason).increment(1);
            // E8: a run that survived ≥60s resets the ladder (the WS-GAP-10
            // stability-window precedent) — only rapid flapping escalates.
            if run_started.elapsed() >= Duration::from_secs(ORDER_RUNTIME_RESPAWN_STABILITY_SECS) {
                consecutive_abnormal_exits = 0;
            }
            // E8: escalating backoff — doubles per consecutive abnormal exit,
            // capped at 300s (WS-GAP-05 pattern).
            consecutive_abnormal_exits = consecutive_abnormal_exits.saturating_add(1);
            let backoff_secs = ORDER_RUNTIME_RESPAWN_BACKOFF_SECS
                .saturating_mul(1_u64 << consecutive_abnormal_exits.saturating_sub(1).min(8))
                .min(ORDER_RUNTIME_RESPAWN_BACKOFF_CAP_SECS);
            // E2 honesty: PAPER fills / self-test orders never traverse the
            // broadcast, so nothing replays them. The respawned run restores
            // the paper book, day P&L, halt and open orders from the safety
            // file (same day only); what was booked after the file's last
            // write is lost, and a missing file starts an empty book. Once
            // the gated live re-arm lands, replayed REAL-account fill frames
            // for untracked orders surface as loud orphan warns.
            error!(
                code = ErrorCode::OmsGapDryRunSafety.code_str(),
                // The ONE OMS-GAP-06 site that pages: the CloudWatch filter
                // `oms-gap-06` matches `$.source = "runtime_respawn"` only,
                // because the other three sites are self-test diagnostics.
                // Renaming this value silences the page — keep it in lockstep.
                source = "runtime_respawn",
                reason,
                backoff_secs,
                consecutive_abnormal_exits,
                "OMS-GAP-06: order runtime task died — respawning. PAPER positions and day \
                 P&L are restored from the last saved safety file of today; a fill booked \
                 after that save is lost, and with no file the book starts empty. Replayed \
                 REAL-account fill frames for untracked orders surface as loud orphan warns"
            );
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
            }
        }
    })
}

/// Per-run construction context (Arc clones; cheap).
struct RuntimeCtx {
    config: Arc<ApplicationConfig>,
    notifier: Arc<NotificationService>,
    calendar: Arc<TradingCalendar>,
    marks_wanted: Arc<AtomicBool>,
    /// Read-only view of the mark tap's drop counter (the tap owns the
    /// increment side). Read once per reconcile heartbeat.
    marks_dropped: Arc<AtomicU64>,
    token_handle: TokenHandle,
    client_id: String,
    auth_notify: Arc<Notify>,
    /// Order-leg P&L sink (None = feature OFF; byte-identical no-op path).
    leg_pnl_tx: Option<mpsc::Sender<LegPnlEvent>>,
    /// LF-6b: where the live paper fill arm writes its order event rows.
    live_fill_events:
        Option<mpsc::Sender<tickvault_storage::live_order_events_persistence::LiveOrderEvent>>,
    /// LF-9 finding 2: where the arm reports what it booked for each paper
    /// Execute, so the chain's position follows the paper book.
    live_fill_positions: Option<
        tickvault_core::websocket::frame_ring::FrameRingSender<
            crate::live_fill::chain::PositionReport,
        >,
    >,
    /// The strategy's square-off, for what the chain could not close.
    square_off: Option<Arc<crate::live_fill::session_bells::SquareOffPlan>>,
    /// The trade-safety switch (UTC-SAFETY, §28.7): gates C and D read it
    /// for entries only. `trade_safety::SWITCH` in production.
    safety: &'static crate::trade_safety::SafetySwitch,
    /// NSE's F&O ban list gate, read for entries only (`fno_ban::GATE` in
    /// production, off by default).
    ban: &'static crate::fno_ban::BanGate,
    /// The owner's stop, pause and close buttons.
    owner: &'static tickvault_common::owner_control::OwnerControl,
    /// Optional on-disk crash-safe daily persistence path.
    safety_state_path: Option<std::path::PathBuf>,
}

// LF-6b: the live paper fill chain's arm (paper commands → dry-run OMS).
#[path = "order_runtime_live_fill.rs"]
mod live_fill_arm;

// Closes what the chain's square-off could not, and reports what the daily
// reset wipes.
#[path = "order_runtime_square_off.rs"]
mod square_off_arm;

// The owner's trading buttons: stop, resume and close everything.
#[path = "order_runtime_owner.rs"]
mod owner_arm;

// H4b: follows every open order; cancels and re-sends one open 30 s.
#[path = "order_runtime_tracker.rs"]
mod tracker;

// What is still held: price freshness, book agreement, the reset's record.
#[path = "order_runtime_book_watch.rs"]
mod book_watch;

// The order_audit row of every trading stop and its end.
#[path = "order_runtime_halt_audit.rs"]
mod halt_audit;

// The day's P&L row, and order rows no other table keeps.
#[path = "order_runtime_day_audit.rs"]
mod day_audit;

pub(crate) use live_fill_arm::{LIVE_FILL_EXIT_RETRIES_COUNTER, POSITION_REPORTS_DROPPED};

// Restart with a paper trade open, and rows for positions a reset forgets.
#[path = "order_runtime_restart.rs"]
mod restart;

// ---------------------------------------------------------------------------
// Time helpers (pure)
// ---------------------------------------------------------------------------

/// IST seconds-of-day for an epoch-seconds instant.
fn ist_secs_of_day(now_utc_secs: i64) -> u32 {
    let now_ist = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    (now_ist.rem_euclid(i64::from(SECONDS_PER_DAY))) as u32
}

/// IST day ordinal (days since epoch, IST wall clock) — the once-per-day
/// latch key for reset/close/self-test.
fn ist_day_number(now_utc_secs: i64) -> i64 {
    let now_ist = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    now_ist.div_euclid(i64::from(SECONDS_PER_DAY))
}

/// Whether a mark-channel close at `now_utc_secs` happened mid-session
/// (before Choice B MCX persist end `mcx_persist_end_secs_of_day_ist(date)` —
/// `23:34 IST` summer / `23:59 IST` winter), so an unexpected mark-producer
/// death during `15:45–23:55 IST` emits `OMS-GAP-02` + metric instead of
/// downgrading to a benign post-close `warn!`. Captures one instant for both
/// date and second-of-day. Pure, O(1).
#[must_use]
pub fn mark_channel_close_is_mid_session(now_utc_secs: i64) -> bool {
    use tickvault_common::market_hours as mh;
    let now_ist_secs = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let secs_of_day =
        u32::try_from(now_ist_secs.rem_euclid(i64::from(SECONDS_PER_DAY))).unwrap_or(0);
    let Some(dt) = chrono::DateTime::from_timestamp(now_ist_secs, 0) else {
        return secs_of_day < mh::effective_fallback_persist_end_secs_ist();
    };
    let persist_end = |d: chrono::NaiveDate| {
        if mh::mcx_subscription_enabled() {
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(d)
        } else {
            mh::effective_session_persist_end_secs_ist(d)
        }
    };
    let date = dt.date_naive();
    let end_secs = match mh::installed_calendar_session_day(date) {
        Some(info) if !info.trading => {
            return info.muhurat_end_secs.is_some_and(|end| {
                mh::installed_muhurat_session_secs(date)
                    .map_or(secs_of_day < end, |(s, e)| (s..e).contains(&secs_of_day))
            });
        }
        Some(_) => {
            if let Ok(day_u32) = u32::try_from(date.to_epoch_days())
                && let Some((s, e)) = mh::own_session_on_ist_day(day_u32)
            {
                return (s..e).contains(&secs_of_day);
            }
            if mh::is_weekend_date(date) {
                TICK_PERSIST_END_SECS_OF_DAY_IST
            } else {
                persist_end(date)
            }
        }
        None if mh::is_weekend_date(date) => return false,
        None => persist_end(date),
    };
    secs_of_day < end_secs
}

/// Reconcile-window gate: [09:00, 15:35) IST (market hours + a 5-min tail
/// so the final session state reconciles once after close).
fn reconcile_window_ok(secs_of_day: u32) -> bool {
    (TICK_PERSIST_START_SECS_OF_DAY_IST..RECONCILE_WINDOW_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day)
}

/// Calendar- and Muhurat-aware reconcile-window gate.
///
/// Mirrors `TradingCalendar::own_session_secs`: a replacing special session
/// (holiday/weekend Muhurat, drill, or cut-short day) gates solely on
/// `SessionWindows::contains_with_tail(_, 300)` (preserving Part 1's 5-min
/// post-close tail on a two-part drill day), while a regular weekday carrying
/// an extra pre-09:15 or evening Muhurat window opens for BOTH `[09:00, 15:35)`
/// and the special window (+ 5 min tail). Weekend `FullDay` sessions (e.g.
/// Union Budget Saturday) cap at `RECONCILE_WINDOW_END_SECS_OF_DAY_IST`
/// (`15:50`) since MCX runs no evening session. O(1).
fn reconcile_window_ok_for_session(
    calendar: &TradingCalendar,
    now_utc_secs: i64,
    secs_of_day: u32,
) -> bool {
    let ist_secs = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let Some(date) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive()) else {
        return false;
    };
    let in_special = calendar
        .special_windows(date)
        .is_some_and(|w| w.contains_with_tail(secs_of_day, 300));
    if calendar.own_session_secs(date).is_some() {
        return in_special;
    }
    let regular_end = if !tickvault_common::market_hours::mcx_subscription_enabled()
        || tickvault_common::market_hours::is_weekend_date(date)
    {
        RECONCILE_WINDOW_END_SECS_OF_DAY_IST
    } else {
        let mcx_end_with_tail = tickvault_common::session_window::mcx_close_secs_of_day_ist(date)
            .saturating_add(5 * 60)
            .min(SECONDS_PER_DAY);
        RECONCILE_WINDOW_END_SECS_OF_DAY_IST.max(mcx_end_with_tail)
    };
    let in_regular = calendar.is_trading_day(date)
        && (reconcile_window_ok(secs_of_day)
            || (RECONCILE_WINDOW_END_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day));
    in_regular || in_special
}

/// 09:15:00 IST — regular continuous trading open, used to bound a pre-09:15
/// special session's close-sweep window so it cannot leak into regular hours.
const REGULAR_OPEN_SECS_OF_DAY_IST: u32 = 9 * 3600 + 15 * 60;

/// 15:30:00 IST — continuous equity/expiring-index close where the daily
/// close-sweep gate opens (Wave-19A: pinned to 15:30:00 rather than
/// `TICK_PERSIST_END_SECS_OF_DAY_IST`, which moved to 15:45:00 for SEBI CAS 2.0).
const CLOSE_SWEEP_START_SECS_OF_DAY_IST: u32 = 15 * 3600 + 30 * 60;

/// 15:30 IST close-sweep gate: inside [15:30, 16:00) IST, once per IST day,
/// TRADING DAYS ONLY — mirrors the reconcile scheduler's trading-day gate
/// (E5 sibling): a weekend/holiday housekeeping tick must never fire the
/// close sweep.
fn close_sweep_due(
    secs_of_day: u32,
    today: i64,
    last_sweep_day: i64,
    is_trading_day: bool,
) -> bool {
    is_trading_day
        && (CLOSE_SWEEP_START_SECS_OF_DAY_IST..DAILY_RESET_SECS_OF_DAY_IST).contains(&secs_of_day)
        && last_sweep_day != today
}

/// Active close-sweep window key (`sweep_start_secs`) for `now_utc_secs` /
/// `secs_of_day`, mirroring `TradingCalendar::own_session_secs`.
///
/// - When `own_session_secs(date)` is `Some((_, end))` (holiday/weekend
///   Muhurat, drill, or cut-short day replacing ordinary hours): fires in
///   `[break_start, break_end)` after Part 1 of a two-part drill day and in
///   `[end - 10m, daily_reset)` at the final session close.
/// - Otherwise (ordinary trading day, closed day, or dual-session weekday with
///   an extra pre-09:15 or evening Muhurat window): evaluates BOTH the extra
///   special session's close window (capped at 09:15 IST for pre-09:15
///   sessions) AND the regular `[15:30, min(16:00, evening_start))` window on
///   trading days. O(1).
fn active_close_sweep_window(
    calendar: &TradingCalendar,
    now_utc_secs: i64,
    secs_of_day: u32,
) -> Option<u32> {
    let ist_secs = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let date = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive())?;
    let reset_secs = daily_reset_secs_for_date(calendar, date);

    if let Some((start, end)) = calendar.own_session_secs(date) {
        let mut final_window_start = start;
        if let Some((break_start, break_end)) =
            calendar.special_windows(date).and_then(|w| w.pause())
        {
            if (break_start..break_end).contains(&secs_of_day) {
                return Some(break_start);
            }
            final_window_start = break_end;
        }
        let sweep_start = end.saturating_sub(600).max(final_window_start);
        return (sweep_start..reset_secs)
            .contains(&secs_of_day)
            .then_some(sweep_start);
    }

    if let Some((spec_start, spec_end)) = calendar.muhurat_session_secs(date) {
        let spec_sweep_start = spec_end.saturating_sub(600).max(spec_start);
        let spec_sweep_end = if spec_end <= REGULAR_OPEN_SECS_OF_DAY_IST {
            spec_end
                .saturating_add(MUHURAT_DAILY_RESET_MARGIN_SECS)
                .min(REGULAR_OPEN_SECS_OF_DAY_IST)
        } else {
            reset_secs
        };
        if (spec_sweep_start..spec_sweep_end).contains(&secs_of_day) {
            return Some(spec_sweep_start);
        }
        if calendar.is_trading_day(date) {
            let regular_end = if spec_start >= CLOSE_SWEEP_START_SECS_OF_DAY_IST {
                DAILY_RESET_SECS_OF_DAY_IST.min(spec_start)
            } else {
                DAILY_RESET_SECS_OF_DAY_IST
            };
            if (CLOSE_SWEEP_START_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day) {
                return Some(CLOSE_SWEEP_START_SECS_OF_DAY_IST);
            }
        }
        return None;
    }

    if close_sweep_due(secs_of_day, 0, -1, calendar.is_trading_day(date)) {
        return Some(CLOSE_SWEEP_START_SECS_OF_DAY_IST);
    }
    None
}

/// Calendar- and session-aware close-sweep gate: returns
/// `Some((today, window_start_secs))` when a session close sweep is due and
/// not yet latched by `last_sweep_window`, so dual-session weekdays and
/// two-part drill days sweep once at each session close. O(1).
fn close_sweep_due_for_session(
    calendar: &TradingCalendar,
    now_utc_secs: i64,
    secs_of_day: u32,
    today: i64,
    last_sweep_window: Option<(i64, u32)>,
) -> Option<(i64, u32)> {
    let window_key = active_close_sweep_window(calendar, now_utc_secs, secs_of_day)?;
    let key = (today, window_key);
    (last_sweep_window != Some(key)).then_some(key)
}

/// Self-test window gate: [09:20, 15:00) IST (F17).
fn self_test_window_ok(secs_of_day: u32) -> bool {
    (SELF_TEST_WINDOW_START_SECS_OF_DAY_IST..SELF_TEST_WINDOW_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day)
}

/// E1 (fix-round 2026-07-14): the 16:00-IST RESET EPOCH — the IST day
/// ordinal of the most recent 16:00 boundary already passed. The reset
/// fires whenever the observed epoch ADVANCES past the last-reset epoch,
/// so a process suspended across [16:00, midnight) still resets on its
/// first tick of the new day (the old same-day-keyed gate carried day-1
/// positions + a latched HALT through day-2's entire session).
fn reset_epoch(secs_of_day: u32, today: i64) -> i64 {
    if secs_of_day >= DAILY_RESET_SECS_OF_DAY_IST {
        today
    } else {
        today.saturating_sub(1)
    }
}

/// Post-Muhurat buffer before the daily risk/OMS reset fires (30 min after
/// Muhurat session end, mirroring the regular 15:30 -> 16:00 gap).
const MUHURAT_DAILY_RESET_MARGIN_SECS: u32 = 30 * 60;

/// Wave-12 + Wave-48: returns the IST seconds-of-day when the daily reset
/// should fire for `date`.
///
/// - On a regular trading day (without `own_session_secs`), defers past MCX
///   persist end (`mcx_persist_end_secs_of_day_ist(date) + 60`, clamped to
///   `SECONDS_PER_DAY`: `23:35` summer = `84_900`, `00:00` winter = `86_400`)
///   so a 16:00 reset never wipes live evening MCX positions or daily-loss
///   latches.
/// - On a replacing special session (`own_session_secs`) or weekend/holiday
///   Diwali Muhurat trading day, defers to `session_end + 30m` (clamped to
///   `[16:00, 86_400]`; `86_400` if Muhurat times are unpublished).
/// - On a closed weekend/holiday without Muhurat, returns
///   [`DAILY_RESET_SECS_OF_DAY_IST`] (16:00 IST). O(1).
#[must_use]
pub fn daily_reset_secs_for_date(calendar: &TradingCalendar, date: chrono::NaiveDate) -> u32 {
    if let Some((_start, end)) = calendar.own_session_secs(date) {
        return end
            .saturating_add(MUHURAT_DAILY_RESET_MARGIN_SECS)
            .clamp(DAILY_RESET_SECS_OF_DAY_IST, SECONDS_PER_DAY);
    }
    if calendar.is_trading_day(date) {
        let mcx_reset = if !tickvault_common::market_hours::mcx_subscription_enabled()
            || tickvault_common::market_hours::is_weekend_date(date)
        {
            DAILY_RESET_SECS_OF_DAY_IST
        } else {
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date)
                .saturating_add(60)
                .min(SECONDS_PER_DAY)
        };
        if calendar.is_muhurat_trading_day(date) {
            return match calendar.muhurat_session_secs(date) {
                Some((_start, end)) => end
                    .saturating_add(MUHURAT_DAILY_RESET_MARGIN_SECS)
                    .max(mcx_reset)
                    .clamp(DAILY_RESET_SECS_OF_DAY_IST, SECONDS_PER_DAY),
                None => SECONDS_PER_DAY,
            };
        }
        return DAILY_RESET_SECS_OF_DAY_IST.max(mcx_reset);
    }
    if !calendar.is_muhurat_trading_day(date) {
        return DAILY_RESET_SECS_OF_DAY_IST;
    }
    match calendar.muhurat_session_secs(date) {
        Some((_start, end)) => end
            .saturating_add(MUHURAT_DAILY_RESET_MARGIN_SECS)
            .clamp(DAILY_RESET_SECS_OF_DAY_IST, SECONDS_PER_DAY),
        None => SECONDS_PER_DAY,
    }
}

/// Calendar- and Muhurat-aware reset epoch for `now_utc_secs`. O(1).
#[must_use]
pub fn reset_epoch_at(calendar: &TradingCalendar, now_utc_secs: i64) -> i64 {
    let secs_of_day = ist_secs_of_day(now_utc_secs);
    let today = ist_day_number(now_utc_secs);
    let ist_secs = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let reset_secs = chrono::DateTime::from_timestamp(ist_secs, 0)
        .map_or(DAILY_RESET_SECS_OF_DAY_IST, |dt| {
            daily_reset_secs_for_date(calendar, dt.date_naive())
        });
    if reset_secs == DAILY_RESET_SECS_OF_DAY_IST {
        return reset_epoch(secs_of_day, today);
    }
    if secs_of_day >= reset_secs {
        today
    } else {
        today.saturating_sub(1)
    }
}

// ---------------------------------------------------------------------------
// Paper fill synthesis (pure)
// ---------------------------------------------------------------------------

/// Reverse of `parse_segment_chars` for synthetic updates — best-effort
/// wire chars for a numeric segment code (unknown → empty, tolerated).
fn segment_code_to_chars(segment_code: u8) -> (&'static str, &'static str) {
    use tickvault_common::types::ExchangeSegment as Seg;
    match Seg::from_byte(segment_code) {
        Some(Seg::NseFno) => ("NSE", "D"),
        Some(Seg::BseFno) => ("BSE", "D"),
        Some(Seg::NseEquity) => ("NSE", "E"),
        Some(Seg::BseEquity) => ("BSE", "E"),
        Some(Seg::IdxI) => ("NSE", "I"),
        Some(Seg::McxComm) => ("MCX", "M"),
        _ => ("", ""),
    }
}

/// Cluster H3 (2026-11-28): whether a paper LIMIT order may fill at `mark`.
/// A BUY fills only at a mark at or below its limit, a SELL only at or above
/// it, as on the exchange; until then the order rests and is retried on the
/// next mark. Before H3 every paper order filled at any mark. Other order
/// types (STOP_LOSS, and the MARKET/SLM the OMS now refuses) keep the old
/// behaviour.
fn paper_limit_reached(order: &ManagedOrder, mark: f64) -> bool {
    if order.order_type != OrderType::Limit {
        return true;
    }
    match order.transaction_type {
        TransactionType::Buy => mark <= order.price,
        TransactionType::Sell => mark >= order.price,
    }
}

/// The order-type label the vendor's order-update feed uses ("LMT", "MKT",
/// "SL", "SLM"), stamped on a synthetic paper fill so it names the order it
/// fills. Before Cluster H2 every paper fill was stamped "MKT".
fn paper_order_type_label(order_type: OrderType) -> &'static str {
    match order_type {
        OrderType::Limit => "LMT",
        OrderType::Market => "MKT",
        OrderType::StopLoss => "SL",
        OrderType::StopLossMarket => "SLM",
    }
}

/// Builds the synthetic TRADED update for a pending paper order at `mark`.
///
/// Returns `None` unless the mark is finite and > 0 (F20 — NEVER fabricate
/// a price; the caller counts the deferral and retries on the next mark).
fn synthesize_paper_fill(order: &ManagedOrder, mark: f64, segment_code: u8) -> Option<OrderUpdate> {
    if !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let (exchange, segment) = segment_code_to_chars(segment_code);
    let txn = match order.transaction_type {
        TransactionType::Buy => "B",
        TransactionType::Sell => "S",
    };
    Some(OrderUpdate {
        exchange: exchange.to_string(),
        segment: segment.to_string(),
        security_id: order.security_id.to_string(),
        client_id: String::new(),
        order_no: order.order_id.clone(),
        exch_order_no: String::new(),
        product: "I".to_string(),
        txn_type: txn.to_string(),
        // The order's own type, as the vendor's order-update feed labels it.
        order_type: paper_order_type_label(order.order_type).to_string(),
        validity: "DAY".to_string(),
        quantity: order.quantity,
        traded_qty: order.quantity,
        remaining_quantity: 0,
        price: order.price,
        trigger_price: 0.0,
        traded_price: mark,
        avg_traded_price: mark,
        status: "TRADED".to_string(),
        symbol: String::new(),
        display_name: String::new(),
        correlation_id: order.correlation_id.clone(),
        remarks: String::new(),
        reason_description: String::new(),
        order_date_time: String::new(),
        exch_order_time: String::new(),
        last_updated_time: String::new(),
        instrument: String::new(),
        lot_size: i64::from(order.lot_size),
        strike_price: 0.0,
        expiry_date: String::new(),
        opt_type: String::new(),
        isin: String::new(),
        disc_quantity: 0,
        disc_qty_rem: 0,
        leg_no: 0,
        product_name: String::new(),
        ref_ltp: 0.0,
        tick_size: 0.0,
        // Synthetic paper fills are OUR OWN orders (rule 7 semantics).
        source: "P".to_string(),
        off_mkt_flag: String::new(),
        algo_ord_no: String::new(),
        mkt_type: String::new(),
        series: String::new(),
        good_till_days_date: String::new(),
        algo_id: String::new(),
        multiplier: 0,
    })
}

// ---------------------------------------------------------------------------
// Local reconcile invariant (pure over engine views)
// ---------------------------------------------------------------------------

/// Result of the dry-run LOCAL invariant check (F14 — a real check, never
/// fabricated assurance).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LocalReconcileReport {
    sids_checked: usize,
    divergences: usize,
    /// C7 second leg: per-sid Σ signed order `traded_qty` lots vs the risk
    /// engine — catches a fill LOST between the engine and `record_fill`
    /// (e.g. a broadcast-lag drop), which the mirror leg structurally
    /// cannot (mirror + risk are mutated together in `apply_fill`).
    order_fold_divergences: usize,
}

/// The working sets [`local_reconcile`] fills on each run, kept between runs
/// so a heartbeat clears them instead of allocating them again (audit PR18,
/// plan row 213).
///
/// Cleared, never shrunk: after the first runs they hold the capacity the
/// largest book needed and a later run allocates nothing until the book grows
/// past it. Bounded by the book itself (`BookState::MAX_TRACKED_SIDS`
/// instruments, `MAX_TRACKED_ORDERS` orders), and emptied with the book at
/// the daily reset.
#[derive(Debug, Default)]
struct ReconcileScratch {
    /// The union of instrument keys one leg compares over.
    keys: HashSet<(u64, ExchangeSegment)>,
    /// Leg 2: per-instrument signed fold of order `traded_qty` lots.
    folded: HashMap<(u64, ExchangeSegment), i64>,
}

impl ReconcileScratch {
    fn clear(&mut self) {
        self.keys.clear();
        self.folded.clear();
    }
}

/// Compares (leg 1) the runtime's FillEvent-folded net-lots mirror against
/// the risk engine's positions over the UNION of both key sets, and
/// (leg 2, C7) the per-instrument signed fold of every tracked order's
/// cumulative `traded_qty` lots against the risk engine's net lots.
///
/// Leg-2 honesty: valid for the DRY-RUN book (PAPER order ids never
/// re-index, so `all_orders()` holds one entry per order); the live-mode
/// correlation re-index keeps a stale clone under the old order_no and
/// would double-count — the caller only runs this in dry-run.
///
/// # I-P1-11 coverage (audit M7, 2026-10-04)
/// Both legs compare per COMPOSITE `(security_id, segment)` instrument: the
/// mirror is keyed on the segment `apply_fill` books to, and every
/// `ManagedOrder` now records the segment it was placed in. So a fill booked
/// to the wrong segment row now shows as a divergence on both rows. Until
/// 2026-10-04 both legs compared bare-sid sums (`ManagedOrder` had no segment
/// field), which a cross-segment mis-booking left unchanged.
///
/// # Performance
/// O(mirror + positions + orders), cold: runs on the reconcile heartbeat.
/// Its working sets live in `scratch` and are cleared, not rebuilt, so a run
/// allocates only while the book is larger than on any earlier run.
fn local_reconcile_with_baseline(
    oms: &OrderManagementSystem,
    risk: &RiskEngine,
    mirror: &HashMap<(u64, ExchangeSegment), i64>,
    restored_order_fold_baseline: Option<&HashMap<(u64, ExchangeSegment), i64>>,
    scratch: &mut ReconcileScratch,
) -> LocalReconcileReport {
    let mut report = LocalReconcileReport::default();
    scratch.clear();
    let ReconcileScratch { keys, folded } = scratch;
    // Leg 1: mirror vs risk over the UNION of keys (C7 — a risk-side
    // position absent from the mirror is a divergence too).
    keys.extend(mirror.keys().copied());
    keys.extend(risk.position_keys());
    for &(sid, segment) in keys.iter() {
        report.sids_checked += 1;
        let mirror_lots = mirror.get(&(sid, segment)).copied().unwrap_or(0);
        if i64::from(risk.net_lots_for_in_segment(sid, segment)) != mirror_lots {
            report.divergences += 1;
        }
    }
    // Leg 2: per-instrument signed order fold (floor of cumulatives — the
    // same math the engine's fill delta uses) + restored pre-restart baseline
    // (for terminal orders filled before a crash restart) vs risk net lots.
    if let Some(baseline) = restored_order_fold_baseline {
        for (&key, &lots) in baseline {
            let entry = folded.entry(key).or_insert(0);
            *entry = entry.saturating_add(lots);
        }
    }
    for order in oms.all_orders().values() {
        let lot = i64::from(order.lot_size.max(1));
        let lots = order.traded_qty.max(0) / lot;
        let signed = match order.transaction_type {
            TransactionType::Buy => lots,
            TransactionType::Sell => -lots,
        };
        let entry = folded
            .entry((order.security_id, order.exchange_segment))
            .or_insert(0);
        *entry = entry.saturating_add(signed);
    }
    // The same set is reused for leg 2's union of keys.
    keys.clear();
    keys.extend(folded.keys().copied());
    keys.extend(risk.position_keys());
    for &(sid, segment) in keys.iter() {
        let fold_lots = folded.get(&(sid, segment)).copied().unwrap_or(0);
        if i64::from(risk.net_lots_for_in_segment(sid, segment)) != fold_lots {
            report.order_fold_divergences += 1;
        }
    }
    report
}

// ---------------------------------------------------------------------------
// Self-test state machine
// ---------------------------------------------------------------------------

/// The skip text when no live price mark is available.
const SKIP_TEXT_NO_MARK: &str = "no live price mark is available, so the order machinery was \
     not exercised (this is not a failure of the machinery)";
/// The skip text when today's feed-time alarm blocks new entries (UTC-SAFETY
/// gate D).
const SKIP_TEXT_FEED_TIME: &str = "new paper entries are paused today because Dhan feed times \
     are flagged wrong (this is not a failure of the machinery)";
/// The `tv_paper_selftest_total{outcome}` label of a gate-D skip.
const SKIP_OUTCOME_FEED_TIME: &str = "skipped_feed_time_alarm";
/// The same for a day the owner stopped new trades.
const SKIP_TEXT_OWNER_STOP: &str = "the owner stopped new paper trades (this is not a failure \
     of the machinery)";
const SKIP_OUTCOME_OWNER_STOP: &str = "skipped_owner_stop";

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelfTestPhase {
    Idle,
    /// Armed; waiting for the first mark to pick a sid.
    AwaitingMark,
    AwaitingEntryFill {
        order_id: String,
        sid: u64,
    },
    AwaitingCloseFill {
        order_id: String,
        sid: u64,
    },
}

struct SelfTestState {
    phase: SelfTestPhase,
    /// IST day ordinal of the last completed (or failed) run — the
    /// once-per-day latch (F12/F17).
    last_run_day: i64,
    started_at: std::time::Instant,
}

impl SelfTestState {
    fn new() -> Self {
        Self {
            phase: SelfTestPhase::Idle,
            last_run_day: i64::MIN,
            started_at: std::time::Instant::now(),
        }
    }

    /// The self-test could not RUN, which is not the same as it FAILING
    /// (2026-09-23). With no live mark producer (the per-minute REST legs
    /// were removed on 2026-09-16, so the mark channel closes at boot) the
    /// cycle has nothing to price its paper order against. Reporting that as
    /// an `OMS-GAP-06` failure paged every trading morning for a machine that
    /// was never exercised. It is a coded `warn!` plus
    /// `tv_paper_selftest_total{outcome}` instead, latched once per day.
    fn skip(&mut self, today: i64, outcome: &'static str) {
        self.skip_with(today, outcome, SKIP_TEXT_NO_MARK);
    }

    /// [`Self::skip`] with its own reason text (UTC-SAFETY gate D: the
    /// feed-time alarm, not a missing mark). Same counter, same day latch.
    fn skip_with(&mut self, today: i64, outcome: &'static str, why: &'static str) {
        warn!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            source = "selftest_skipped",
            outcome,
            "paper self-test did not run today: {why}"
        );
        metrics::counter!("tv_paper_selftest_total", "outcome" => outcome).increment(1);
        self.phase = SelfTestPhase::Idle;
        self.last_run_day = today;
    }

    fn fail(&mut self, today: i64, stage: &'static str) {
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            stage,
            "OMS-GAP-06: paper self-test FAILED — the order machinery did not \
             complete the place→fill→P&L→close chain today; investigate before \
             trusting the paper book"
        );
        metrics::counter!("tv_paper_selftest_total", "outcome" => "failed").increment(1);
        self.phase = SelfTestPhase::Idle;
        self.last_run_day = today;
    }
}

// ---------------------------------------------------------------------------
// The runtime loop
// ---------------------------------------------------------------------------

/// Pre-resolved O(1) counter handles owned by [`BookState`] (resolved per
/// runtime instance rather than global `OnceLock`, so unit tests with local
/// recorders observe every increment cleanly).
struct OrderRuntimeMetrics {
    order_update_foreign_source: metrics::Counter,
    order_update_consumed: metrics::Counter,
    orphan_fill_updates: metrics::Counter,
    unmappable_segment_marks: metrics::Counter,
    paper_fills_resting: metrics::Counter,
    paper_fills_deferred: metrics::Counter,
    paper_fills_synthesized: metrics::Counter,
}

impl OrderRuntimeMetrics {
    fn new() -> Self {
        Self {
            order_update_foreign_source: metrics::counter!(
                "tv_order_update_events_total",
                "outcome" => "foreign_source"
            ),
            order_update_consumed: metrics::counter!(
                "tv_order_update_events_total",
                "outcome" => "consumed"
            ),
            orphan_fill_updates: metrics::counter!("tv_oms_orphan_fill_updates_total"),
            unmappable_segment_marks: metrics::counter!(
                "tv_order_runtime_unmappable_segment_marks_total"
            ),
            paper_fills_resting: metrics::counter!("tv_paper_fills_resting_total"),
            paper_fills_deferred: metrics::counter!("tv_paper_fills_deferred_total"),
            paper_fills_synthesized: metrics::counter!("tv_paper_fills_synthesized_total"),
        }
    }
}

/// Book-side runtime state folded by the loop arms.
struct BookState {
    /// Σ FillEvent net-lots mirror per COMPOSITE `(security_id, segment)`
    /// instrument (the local reconcile invariant). Keyed on the same row the
    /// risk engine books the fill to, so a fill on one segment can never
    /// balance a position on another (I-P1-11, audit M7 2026-10-04; it was
    /// keyed on the bare sid until then).
    mirror: HashMap<(u64, ExchangeSegment), i64>,
    /// First-seen segment code per sid (the I-P1-11 tripwire). Footprint
    /// (HP-6): while armed, EVERY sid the tap forwards gets an entry — the
    /// mark source is the DHAN per-minute REST legs (≤4 spot indices + the
    /// bounded ~30-contract selection per minute; 2026-07-17 truth-sync of
    /// the stale "~770-sid watch universe" live-bridge bound), so the map
    /// stays trivially small and is cleared at the daily reset.
    // APPROVED: bare id on purpose — the I-P1-11 tripwire: the first segment seen per sid, to detect a second.
    tripwire: HashMap<u64, u8>,
    /// HP-3/E3 edge latch: sids whose divergence has already fired the
    /// coded `error!` this episode (cleared at the daily reset). The
    /// counter keeps counting per event; the LOG fires once per sid per
    /// day (audit-findings Rule 4 — edge-triggered alerts only).
    // APPROVED: bare id on purpose — the I-P1-11 tripwire latch: one entry per sid seen on two segments.
    tripwire_reported: HashSet<u64>,
    /// HP-2: composite `(security_id, segment)` → pending PAPER order ids —
    /// the O(1) per-mark filler index. Composite since audit M7 (2026-10-04):
    /// `ManagedOrder` records its segment, so a mark on another segment of the
    /// same numeric id finds nothing to fill. Maintained incrementally via
    /// [`Self::insert_pending_paper`] / [`Self::remove_pending_paper`] /
    /// [`Self::sync_pending_paper_order`] on single-order mutations, with
    /// [`Self::rebuild_pending_paper`] (reusing bucket `Vec` buffers) reserved
    /// for bulk boot/reconcile/sweep passes; per-mark reads are one HashMap
    /// lookup, zero alloc on the no-pending path.
    pending_paper: HashMap<(u64, ExchangeSegment), Vec<Arc<str>>, ahash::RandomState>,
    /// Reusable scratch buffer for `process_mark`'s paper-fill loop so even the
    /// fill-triggering slow-path performs zero heap allocation (C2 companion).
    pending_scratch: Vec<Arc<str>>,
    /// The local reconcile's working sets, kept between heartbeats (PR18).
    reconcile_scratch: ReconcileScratch,
    /// When each open position was last priced and whether the books agree:
    /// what decides if new risk is allowed. Bounded by the open positions.
    held: book_watch::HeldWatch,
    /// LF-6b: live paper fill exits a time-rolling OMS gate refused, resent
    /// on the 1 s housekeeping tick (bounded by
    /// `live_fill_arm::LIVE_FILL_EXIT_RETRY_CAPACITY`; emptied at the daily
    /// reset).
    live_fill_exit_retry: Vec<live_fill_arm::ExitRetry>,
    /// Per-instrument net-lot delta carried over from terminal orders filled
    /// before a crash restart (only active orders are persisted in the OMS
    /// checkpoint), keeping `local_reconcile` Leg 2 exact after recovery.
    restored_order_fold_baseline: HashMap<(u64, ExchangeSegment), i64>,
    /// Count of new security ids refused by [`Self::can_admit_sid`] after
    /// hitting [`Self::MAX_TRACKED_SIDS`] today (cleared at the daily reset).
    /// Gates the `RISK-GAP-02` `error!` log on power-of-two counts so >25k
    /// saturation cannot storm `errors.log` while the counter stays exact.
    sid_refused_count: u64,
    /// Diagnostic count of full `rebuild_pending_paper` passes since boot/daily reset.
    rebuild_pending_paper_calls: u64,
    /// Pre-resolved O(1) counter handles for hot order-update & mark paths.
    metrics: OrderRuntimeMetrics,
}

impl BookState {
    /// Hard ceiling on distinct security ids this book tracks per day.
    ///
    /// # Why this exists (added 2026-08-22)
    ///
    /// `mirror`, `tripwire` and `tripwire_reported` had no cap. The
    /// `with_capacity` figures above are pre-sizes, not bounds, and the doc on
    /// `tripwire` reasons about how small the set *should* stay -- a statement
    /// about the caller, not a property of the code. `clear()` at the daily
    /// reset was the only thing holding them, and the box being switched off
    /// at 17:30 was the backstop behind that.
    ///
    /// `pending_paper` is deliberately NOT checked here: it mirrors the OMS
    /// active-order book (maintained incrementally on single-order paths and
    /// rebuilt on bulk paths), so capping
    /// `OrderManagementSystem::MAX_TRACKED_ORDERS` bounds it transitively. A
    /// second check would suggest a second source of growth that does not
    /// exist.
    ///
    /// Refusal is the safe direction on THIS path, and only this path. The
    /// tripwire's job is to make a cross-segment collision LOUD; a refused new
    /// sid simply is not watched, and it is counted and logged rather than
    /// dropped in silence. The fill itself still flows — `tripwire_ok` returns
    /// `true` on refusal, because dropping a fill would hide a leg we hold.
    ///
    /// **AMENDED 2026-08-25 — this ceiling no longer touches the mirror.** It
    /// did from 2026-08-22, and that was wrong: `risk.record_fill` is
    /// unconditional, so a refused mirror key left risk holding a position the
    /// mirror read as `0`, which `local_reconcile` reports as a permanent
    /// divergence — manufacturing the exact signal the reconcile exists to
    /// detect. The mirror gains a key only where risk gains one, so it is
    /// bounded transitively by `RiskEngine::MAX_TRACKED_POSITIONS` and the
    /// `PositionCapacityExhausted` halt that stops the inflow.
    ///
    /// Set to 25,000, matching every other per-entity ceiling in the
    /// workspace.
    const MAX_TRACKED_SIDS: usize = 25_000;

    /// `true` when a NEW sid can still be admitted to the TRIPWIRE.
    ///
    /// Already-tracked sids are never refused: the check runs only where a
    /// fresh key would be created.
    ///
    /// Counts the tripwire ALONE (2026-08-25). It used to take
    /// `tripwire.len().max(mirror.len())`, which — now that the mirror grows
    /// freely with risk — would let the mirror's size refuse tripwire slots
    /// the tripwire has room for. Two maps with different growth axes need
    /// their own bounds; conflating them is the mistake `oms/engine.rs`
    /// already had to revert once.
    fn can_admit_sid(&mut self, sid: u64) -> bool {
        if self.tripwire.contains_key(&sid) {
            return true;
        }
        let tracked = self.tripwire.len();
        if tracked >= Self::MAX_TRACKED_SIDS {
            metrics::counter!("tv_order_runtime_sid_refused_total").increment(1);
            self.sid_refused_count = self.sid_refused_count.saturating_add(1);
            if self.sid_refused_count.is_power_of_two() {
                error!(
                    code = ErrorCode::RiskGapPositionPnl.code_str(),
                    security_id = sid,
                    tracked,
                    max = Self::MAX_TRACKED_SIDS,
                    refused_total = self.sid_refused_count,
                    "paper book is FULL - refusing a new security id for the segment \
                     tripwire. Its fills are still recorded and mirrored; what is lost \
                     is the I-P1-11 cross-segment check for this id today. Already \
                     tracked ids are unaffected; cleared by the daily reset."
                );
            }
            return false;
        }
        true
    }

    fn new() -> Self {
        Self {
            mirror: HashMap::with_capacity(64),
            tripwire: HashMap::with_capacity(64),
            tripwire_reported: HashSet::with_capacity(8),
            pending_paper: HashMap::with_capacity_and_hasher(8, ahash::RandomState::new()),
            pending_scratch: Vec::with_capacity(8),
            reconcile_scratch: ReconcileScratch::default(),
            held: book_watch::HeldWatch::default(),
            live_fill_exit_retry: Vec::new(),
            restored_order_fold_baseline: HashMap::new(),
            sid_refused_count: 0,
            rebuild_pending_paper_calls: 0,
            metrics: OrderRuntimeMetrics::new(),
        }
    }

    fn clear(&mut self) {
        debug!(
            rebuild_pending_paper_calls = self.rebuild_pending_paper_calls,
            "order_runtime book state cleared for daily reset"
        );
        self.mirror.clear();
        self.tripwire.clear();
        self.tripwire_reported.clear();
        self.pending_paper.clear();
        self.pending_scratch.clear();
        self.reconcile_scratch.clear();
        self.held.clear();
        self.live_fill_exit_retry.clear();
        self.restored_order_fold_baseline.clear();
        self.sid_refused_count = 0;
        self.rebuild_pending_paper_calls = 0;
    }

    /// Rebuilds the `(security_id, segment)` → pending-PAPER-order index from
    /// the OMS active set, reusing existing bucket `Vec` allocations in place
    /// instead of dropping and reallocating them on every bulk refresh.
    /// Empty buckets are pruned via `retain` so [`Self::has_pending_paper`]
    /// (`contains_key`) stays exact.
    fn rebuild_pending_paper(&mut self, oms: &OrderManagementSystem) {
        self.rebuild_pending_paper_calls = self.rebuild_pending_paper_calls.saturating_add(1);
        for ids in self.pending_paper.values_mut() {
            ids.clear();
        }
        for (key_arc, order) in oms.active_order_entries() {
            if key_arc.starts_with("PAPER-") {
                self.pending_paper
                    .entry((order.security_id, order.exchange_segment))
                    .or_default()
                    .push(Arc::clone(key_arc));
            }
        }
        self.pending_paper.retain(|_, ids| !ids.is_empty());
    }

    /// O(bucket_len) incremental insert of one active `PAPER-` order into
    /// `pending_paper`. Idempotent: a duplicate id in the same bucket is ignored.
    fn insert_pending_paper(&mut self, key: (u64, ExchangeSegment), key_arc: Arc<str>) {
        if !key_arc.starts_with("PAPER-") {
            return;
        }
        let ids = self.pending_paper.entry(key).or_default();
        if !ids
            .iter()
            .any(|existing| existing.as_ref() == key_arc.as_ref())
        {
            ids.push(key_arc);
        }
    }

    /// O(bucket_len) incremental removal of one order id from `pending_paper`,
    /// pruning the instrument key when its bucket empties so
    /// [`Self::has_pending_paper`] (`contains_key`) stays exact.
    fn remove_pending_paper(&mut self, key: (u64, ExchangeSegment), order_id: &str) {
        let remove_bucket = if let Some(ids) = self.pending_paper.get_mut(&key) {
            if let Some(pos) = ids.iter().position(|id| id.as_ref() == order_id) {
                ids.swap_remove(pos);
            }
            ids.is_empty()
        } else {
            false
        };
        if remove_bucket {
            self.pending_paper.remove(&key);
        }
    }

    /// O(bucket_len) incremental sync of a single order id (canonical or broker
    /// alias) against the OMS book, replacing full [`Self::rebuild_pending_paper`]
    /// on single-order paths. Always normalises through `order.order_id` so
    /// alias- or correlation-resolved updates never strand a terminal `PAPER-`
    /// order in `pending_paper`.
    fn sync_pending_paper_order(
        &mut self,
        oms: &OrderManagementSystem,
        order_id: &str,
        fallback_key: Option<(u64, ExchangeSegment)>,
    ) {
        if let Some(order) = oms.order(order_id) {
            let key = (order.security_id, order.exchange_segment);
            let canonical_id = order.order_id.as_str();
            if let Some(fk) = fallback_key
                && fk != key
            {
                self.remove_pending_paper(fk, canonical_id);
                if order_id != canonical_id {
                    self.remove_pending_paper(fk, order_id);
                }
            }
            if canonical_id.starts_with("PAPER-") && !order.is_terminal() {
                if let Some(key_arc) = oms.order_key_arc(canonical_id) {
                    self.insert_pending_paper(key, key_arc);
                }
            } else {
                self.remove_pending_paper(key, canonical_id);
                if order_id != canonical_id {
                    self.remove_pending_paper(key, order_id);
                }
            }
        } else if let Some(key) = fallback_key {
            self.remove_pending_paper(key, order_id);
        }
    }

    /// O(1) per-mark check: does this composite instrument have a pending
    /// paper order?
    fn has_pending_paper(&self, sid: u64, segment: ExchangeSegment) -> bool {
        // Entries are non-empty by construction (maintained by incremental
        // insert/remove and `retain` in `rebuild_pending_paper`).
        self.pending_paper.contains_key(&(sid, segment))
    }

    /// Records the segment this numeric `security_id` was seen in, and reports
    /// a cross-segment collision. ALWAYS returns — it never refuses an event.
    ///
    /// # What changed on 2026-08-29, and why the refusal is gone
    /// This was `tripwire_ok`, and it returned `false` on a divergent segment
    /// so the caller would DROP the fill. That was the correct call while the
    /// risk engine was reached through its segment-less overloads: every fill
    /// landed on `(sid, IdxI)` whatever its real segment, so admitting a second
    /// segment meant a long in one and a short in another NETTING to zero in
    /// one row — a position-limit check that approves an order actually in
    /// breach, and a daily-loss halt measuring a fabricated number.
    ///
    /// Dropping the fill bought that safety at a price the risk engine's own
    /// `MAX_TRACKED_POSITIONS` doc forbids paying: *"refusing a fill would hide
    /// a leg we actually hold"*. And it hid it thoroughly — the OMS had already
    /// advanced the order to PART_TRADED/TRADED before the drop, so the order
    /// book believed the fill while the risk engine and the mirror never learned
    /// it, and the caller discarded the `false` without a word.
    ///
    /// The callers now pass the segment through to `*_in_segment`, so the engine
    /// keys the composite `(security_id, segment)` row the collision needed all
    /// along. Two segments no longer net, so there is nothing left to refuse:
    /// both legs are recorded, and this stays as the OBSERVABILITY of a real
    /// data-quality signal — the same counter, the same edge-latched line.
    ///
    /// # Performance
    /// O(1) — one hash lookup, plus one insert on a sid's first sighting.
    fn observe_segment(&mut self, sid: u64, segment_code: u8) {
        if segment_code == SEGMENT_CODE_UNKNOWN {
            return;
        }
        match self.tripwire.get(&sid) {
            None => {
                // 2026-08-22: refuse a NEW sid once the book is full. Counted
                // and logged in `can_admit_sid`, never silent. What is refused
                // is the permanent per-sid observability slot, never the event
                // — and since 2026-08-29 never the fill either, because the
                // engine's composite key no longer depends on this map being
                // complete. Before that it did, and a full book therefore
                // turned this into a permanent blind spot for every new sid:
                // an un-inserted sid re-entered this same arm on every later
                // event, so its cross-segment fills netted unchecked.
                if self.can_admit_sid(sid) {
                    self.tripwire.insert(sid, segment_code);
                }
            }
            Some(&first) if first == segment_code => {}
            Some(&first) => {
                // HP-3/E3: counter EVERY event; error! on the RISING EDGE
                // only — a colliding sid ticking 1-4/s for hours must never
                // become an error-per-event flood (audit Rule 4).
                metrics::counter!("tv_oms_sid_segment_collisions_total").increment(1);
                if self.tripwire_reported.insert(sid) {
                    error!(
                        code = ErrorCode::RiskGapPositionPnl.code_str(),
                        security_id = sid,
                        first_seen_segment = first,
                        conflicting_segment = segment_code,
                        reason = "sid_segment_collision",
                        "RISK-GAP-02: cross-segment security_id collision — BOTH legs \
                         are recorded against their own composite (security_id, \
                         segment) row and do NOT net (counted per event; logged once \
                         per episode). I-P1-11. Until 2026-08-29 the divergent leg was \
                         dropped here instead; it no longer is"
                    );
                }
            }
        }
    }
}

/// M3: the arm-1 consumer-boundary Source filter (F18) — a PRODUCTION pure
/// fn so the test exercises the real predicate, never a replica. Manual
/// Dhan-app events (Source=N) and unknown sources never touch the paper
/// book; empty Source is tolerated (every wire field is serde-default; our
/// synthetic paper updates always stamp "P").
fn is_foreign_source(source: &str) -> bool {
    !source.is_empty() && source != "P"
}

/// S3: bounded + sanitized broker string for log interpolation — strips
/// control/BiDi chars and caps the length so a crafted multi-KB `order_no`
/// cannot amplify `errors.log` (cold error-path alloc is fine).
fn log_safe_id(raw: &str) -> String {
    tickvault_common::sanitize::sanitize_audit_string(raw)
        .chars()
        .take(64)
        .collect()
}

// ==== OPTION-CONTRACT LEG P&L (order-leg-pnl Item 2) ====

/// FNO binary segment codes (NSE_FNO / BSE_FNO) — the only segments the
/// leg-P&L capture emits for (option-contract legs live here).
const LEG_PNL_FNO_SEGMENT_CODES: [u8; 2] = [2, 8];

/// Producer-side sink-drop episode latch: the first drop of an episode is
/// a loud coded error, later drops are debug-only; a successful send
/// re-arms the latch.
static LEG_PNL_SINK_DROP_LATCHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Which seam produced a leg-P&L observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegPnlKind {
    /// A per-minute option-contract mark reached the risk engine.
    Mark,
    /// A (paper) fill reached the risk engine.
    Fill,
}

/// One per-leg P&L observation for an OPTION CONTRACT leg (dry-run order
/// runtime). `Copy`, fixed-size, string-free — nothing allocates at the
/// emit seams; identity strings are resolved consumer-side.
/// `event_seq` is deliberately ABSENT here: it is stamped exactly once,
/// CONSUMER-side, per persisted row.
#[derive(Debug, Clone, Copy)]
pub struct LegPnlEvent {
    pub ts_utc_ns: i64,
    pub sid: u64,
    pub segment_code: u8,
    pub event_kind: LegPnlKind,
    pub net_lots: i32,
    pub lot_size: u32,
    pub avg_entry_price: f64,
    pub mark_price: f64,
    pub realized_pnl: f64,
    pub unrealized_pnl: f64,
    /// Fees and profit after fees; `None` when charges are off or unknown.
    pub charges: Option<tickvault_storage::order_leg_pnl_persistence::LegChargeColumns>,
}

/// Emit one leg-P&L observation from a fill/mark seam.
///
/// O(1) time AND space per call: one `position()` hash lookup + the
/// single-leg `unrealized_at` formula + a bounded `try_send` of a `Copy`
/// value. FNO-only (codes 2/8). A `None` sender (feature OFF or not yet
/// wired) is a no-op — the OFF path is byte-identical. A sid with no
/// position entry (e.g. a pending-paper-only mark) emits NOTHING.
fn emit_leg_pnl(
    leg_pnl_tx: Option<&mpsc::Sender<LegPnlEvent>>,
    risk: &RiskEngine,
    security_id: u64,
    segment_code: u8,
    event_kind: LegPnlKind,
    mark_price: f64,
) {
    let Some(tx) = leg_pnl_tx else { return };
    if !LEG_PNL_FNO_SEGMENT_CODES.contains(&segment_code) {
        return;
    }
    // Read the position from the leg's OWN composite row. Until 2026-08-29
    // this was `risk.position(security_id)`, which resolves to `(sid, IdxI)` —
    // so an NSE_FNO leg's P&L row was stamped `segment_code = 2` while its
    // numbers came from an IdxI row. Those two agreed only because the fill
    // side was equally segment-blind; the moment fills became composite this
    // read had to move with them, or every FNO leg would silently emit nothing.
    let Some(leg_segment) = ExchangeSegment::from_byte(segment_code) else {
        return;
    };
    let Some(pos) = risk.position_in_segment(security_id, leg_segment) else {
        return;
    };
    let event = LegPnlEvent {
        ts_utc_ns: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
        sid: security_id,
        segment_code,
        event_kind,
        net_lots: pos.net_lots,
        lot_size: pos.lot_size,
        avg_entry_price: pos.avg_entry_price,
        mark_price,
        realized_pnl: pos.realized_pnl,
        unrealized_pnl: pos.unrealized_at(mark_price),
        charges: crate::order_charges::leg_columns(
            risk,
            (security_id, leg_segment),
            pos.realized_pnl + pos.unrealized_at(mark_price),
            event_kind == LegPnlKind::Fill,
        ),
    };
    match tx.try_send(event) {
        Ok(()) => {
            LEG_PNL_SINK_DROP_LATCHED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        Err(err) => {
            let reason = match err {
                mpsc::error::TrySendError::Full(_) => "full",
                mpsc::error::TrySendError::Closed(_) => "closed",
            };
            metrics::counter!("tv_order_leg_pnl_dropped_total", "reason" => reason).increment(1);
            if !LEG_PNL_SINK_DROP_LATCHED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                error!(
                    code = ErrorCode::OrderPnl01PersistFailed.code_str(),
                    stage = "sink_drop",
                    reason,
                    security_id,
                    "order leg P&L event dropped at the producer sink — this event's capture row is lost (bounded channel; capture is best-effort)"
                );
            } else {
                debug!(
                    reason,
                    security_id, "order leg P&L event dropped (episode already latched)"
                );
            }
        }
    }
}

/// Applies one FillEvent to the risk engine + mirror. Returns whether the
/// fill was applied (tripwire / unknown-segment guard may refuse).
fn apply_fill(
    risk: &mut RiskEngine,
    book: &mut BookState,
    fill: &FillEvent,
    leg_pnl_tx: Option<&mpsc::Sender<LegPnlEvent>>,
) -> bool {
    // S2 (fix-round 2026-07-14): a fill whose segment chars were UNMAPPABLE
    // was refused here because it could not be partition-checked. The reason
    // has changed, the refusal has not — see below.
    // The segment is resolved ONCE here and carried into the engine, so the
    // position lands on its real composite `(security_id, segment)` row.
    //
    // `from_byte` rather than a `!= SEGMENT_CODE_UNKNOWN` compare: the sentinel
    // is `u8::MAX`, and the Dhan annexure has a GAP at code 6 — so a `6` passed
    // the old inequality and was then keyed as if it were a real segment. There
    // is exactly one definition of "mappable", and this is it.
    let Some(fill_segment) = ExchangeSegment::from_byte(fill.segment_code) else {
        error!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            security_id = fill.security_id,
            order_id = %log_safe_id(&fill.order_id),
            segment_code = fill.segment_code,
            reason = "unknown_segment_fill",
            "RISK-GAP-02: fill with an UNMAPPABLE exchange/segment refused — \
             it cannot be keyed on the I-P1-11 composite (security_id, segment)"
        );
        metrics::counter!("tv_oms_unknown_segment_fills_refused_total").increment(1);
        return false;
    };
    book.observe_segment(fill.security_id, fill.segment_code);
    risk.record_fill_in_segment(
        fill.security_id,
        fill_segment,
        fill.fill_lots,
        fill.avg_price,
        fill.lot_size,
    );
    crate::order_charges::book_fill(risk, fill, fill_segment);
    // 2026-08-25 — the `can_admit_sid` gate that sat here from 2026-08-22 is
    // REMOVED, because it manufactured the exact divergence the reconcile
    // exists to detect.
    //
    // `risk.record_fill` above is UNCONDITIONAL — deliberately, per
    // `RiskEngine::MAX_TRACKED_POSITIONS`: refusing a fill would hide a leg we
    // actually hold. So past the ceiling risk held the position while the
    // mirror was refused a key, and `local_reconcile` reads a missing mirror
    // key as `0` against a non-zero `net_lots_for` — a PERMANENT self-inflicted
    // divergence for the rest of the day, firing OMS-GAP-02 on every reconcile
    // cycle and raising a floor that would mask a genuinely lost fill.
    //
    // It also broke the invariant this file states at `LocalReconcileReport`:
    // "mirror + risk are mutated together in `apply_fill`" — the property leg 1
    // depends on for its meaning.
    //
    // The mirror needs no independent bound. It gains a key ONLY where risk
    // gains one, so it is bounded transitively at `MAX_TRACKED_POSITIONS +
    // in-flight`, and risk halts with `PositionCapacityExhausted` at the
    // ceiling, which stops the inflow. `can_admit_sid` still bounds the
    // tripwire, whose growth axis is different (every cadence-fetched contract
    // id, fill or no fill).
    let mirror_entry = book
        .mirror
        .entry((fill.security_id, fill_segment))
        .or_insert(0);
    *mirror_entry = mirror_entry.saturating_add(i64::from(fill.fill_lots));
    // Literal labels on both arms: a non-literal label value sends the macro
    // down its allocating arm (a label `Vec` per fill, 2026-10-30). Same
    // metric name and labels as before.
    if fill.order_id.starts_with("PAPER-") {
        metrics::counter!("tv_risk_fills_recorded_total", "kind" => "paper").increment(1);
    } else {
        metrics::counter!("tv_risk_fills_recorded_total", "kind" => "live").increment(1);
    }
    emit_leg_pnl(
        leg_pnl_tx,
        risk,
        fill.security_id,
        fill.segment_code,
        LegPnlKind::Fill,
        fill.avg_price,
    );
    true
}

/// O(1) combined revision key covering both `RiskEngine` and `OrderManagementSystem`.
type SafetyStateRevision = (u64, (u64, u64, u64, u32, usize, bool));

fn current_safety_revision(risk: &RiskEngine, oms: &OrderManagementSystem) -> SafetyStateRevision {
    (risk.state_revision(), oms.safety_state_revision_tuple())
}

/// Applies the result of loading the on-disk safety checkpoint at boot.
///
/// Returns `(allow_writes, initial_reset_epoch)`:
/// - `allow_writes == true` on `Absent` or cleanly `Loaded`; `false` on `Corrupt`
///   (fail-closed: halts both `RiskEngine` and `OMS` and locks out writes so the
///   corrupted file is preserved intact for forensics).
/// - `initial_reset_epoch` anchors `last_reset_epoch` at boot so booting just
///   before 16:00 IST still triggers the 16:00 daily reset, while a minor
///   backward NTP jump across 16:00 preserves the restored session state.
fn apply_safety_boot_outcome(
    outcome: tickvault_trading::safety_state::SafetyLoadOutcome,
    risk: &mut RiskEngine,
    oms: &mut OrderManagementSystem,
    book: &mut BookState,
    calendar: &TradingCalendar,
    now_utc_secs: i64,
) -> (bool, i64) {
    use tickvault_trading::risk::types::RiskBreach;
    use tickvault_trading::safety_state::SafetyLoadOutcome;

    let now_u64 = u64::try_from(now_utc_secs).unwrap_or(0);
    let current_epoch = reset_epoch_at(calendar, now_utc_secs);

    let fail_closed = |reason: &str, risk: &mut RiskEngine, oms: &mut OrderManagementSystem| {
        error!(
            code = ErrorCode::RiskGapPreTrade.code_str(),
            reason,
            "RISK-GAP-01 CRITICAL: on-disk trading safety checkpoint is CORRUPT — \
             failing CLOSED (halting RiskEngine + OMS, exhausting daily order budget, \
             and preserving the corrupt checkpoint file untouched for inspection)"
        );
        risk.force_halt_corrupt_state();
        oms.force_halt_corrupt_state(now_u64);
    };

    match outcome {
        SafetyLoadOutcome::Absent => (true, current_epoch),
        SafetyLoadOutcome::Corrupt { reason } => {
            fail_closed(&reason, risk, oms);
            (false, current_epoch)
        }
        SafetyLoadOutcome::Loaded(snap) => {
            // Far-future epoch (> 1 day ahead of wall clock) indicates severe
            // clock/file corruption — fail closed rather than silently resetting.
            if snap.reset_epoch > current_epoch.saturating_add(1) {
                fail_closed("safety_state_reset_epoch_far_in_future", risk, oms);
                return (false, current_epoch);
            }
            // Preserve intraday state on exact epoch match OR a minor backward
            // NTP step across 16:00 IST (`snap.reset_epoch == current_epoch + 1`).
            let restore_intraday = snap.reset_epoch >= current_epoch;
            if let Err(err) = oms.restore_safety_state(&snap.oms, now_u64, restore_intraday) {
                fail_closed(err, risk, oms);
                return (false, current_epoch);
            }
            if restore_intraday {
                if let Err(err) = risk.restore_safety_state(&snap.risk) {
                    fail_closed(err, risk, oms);
                    return (false, current_epoch);
                }
                // Populate mirror + Leg-2 restored order-fold baseline so
                // `local_reconcile_with_baseline` stays exact across restart.
                let mut active_fold: HashMap<(u64, ExchangeSegment), i64> = HashMap::new();
                for order in oms.all_orders().values() {
                    let lot = i64::from(order.lot_size.max(1));
                    let lots = order.traded_qty.max(0) / lot;
                    let signed = match order.transaction_type {
                        TransactionType::Buy => lots,
                        TransactionType::Sell => -lots,
                    };
                    let entry = active_fold
                        .entry((order.security_id, order.exchange_segment))
                        .or_insert(0);
                    *entry = entry.saturating_add(signed);
                }
                // Compute baseline over `risk.position_keys() ∪ active_fold.keys()`
                // in O(N + M) via a pre-sized hash set so a flat position (absent
                // from `risk.position_keys()`) with an active partially-filled order
                // gets `baseline = -active_lots` instead of a permanent false
                // `BooksDisagree`.
                let mut baseline_keys: std::collections::HashSet<
                    (u64, ExchangeSegment),
                    ahash::RandomState,
                > = std::collections::HashSet::with_capacity_and_hasher(
                    risk.position_keys()
                        .size_hint()
                        .0
                        .saturating_add(active_fold.len()),
                    ahash::RandomState::new(),
                );
                baseline_keys.extend(risk.position_keys());
                baseline_keys.extend(active_fold.keys().copied());
                for key in baseline_keys {
                    let net = i64::from(risk.net_lots_for_in_segment(key.0, key.1));
                    if risk.position_in_segment(key.0, key.1).is_some() {
                        book.mirror.insert(key, net);
                    }
                    if net != 0 {
                        book.held.note_restored(key);
                    }
                    let active_lots = active_fold.get(&key).copied().unwrap_or(0);
                    let baseline = net.saturating_sub(active_lots);
                    if baseline != 0 {
                        book.restored_order_fold_baseline.insert(key, baseline);
                    }
                }
                book.rebuild_pending_paper(oms);
                risk.set_entry_block(book.held.entry_block());
            } else if snap.risk.halt_reason == Some(RiskBreach::CorruptSafetyState) {
                risk.force_halt_corrupt_state();
            }
            (true, snap.reset_epoch.max(current_epoch))
        }
    }
}

/// Wave-12: fail-closed runtime ENOSPC / disk-write halt check.
///
/// O(1) — single `AtomicBool::load(Acquire)` on [`SafetyStateWriter::has_write_failure`].
/// While the newest checkpoint could not be written, halts BOTH [`RiskEngine`]
/// (`CorruptSafetyState`) AND [`OrderManagementSystem`]
/// (`SAFETY_STATE_WRITE_FAILED`, which preserves live open orders in RAM for
/// exit/reconciliation while blocking every new placement). The writer keeps
/// retrying; once a write succeeds the next call ends both halts (2026-12-24),
/// and any halt they covered is back in force. A corrupt file found at boot is
/// not one of these: it has no writer, so its halt stays.
pub fn enforce_safety_writer_halt(
    writer: Option<&tickvault_trading::safety_state::SafetyStateWriter>,
    risk: &mut RiskEngine,
    oms: &mut OrderManagementSystem,
) -> bool {
    let Some(writer) = writer else { return false };
    if writer.has_write_failure() {
        risk.halt_safety_state_write_failed();
        oms.halt_safety_state_write_failed();
        return true;
    }
    let risk_ended = risk.clear_safety_state_write_failed();
    let oms_ended = oms.clear_safety_state_write_failed();
    if risk_ended || oms_ended {
        info!(
            risk_halted = risk.is_halted(),
            oms_halted = oms.is_order_halted(),
            "trading safety file is written again — the failed-write halt has ended"
        );
    }
    false
}

/// O(1) revision check; publishes a fresh snapshot to the dedicated
/// `tv-safety-state` writer thread ONLY when risk or OMS state changed.
fn maybe_publish_safety_state(
    writer: Option<&tickvault_trading::safety_state::SafetyStateWriter>,
    last_rev: &mut SafetyStateRevision,
    risk: &RiskEngine,
    oms: &OrderManagementSystem,
    calendar: &TradingCalendar,
    now_utc_secs: i64,
) {
    let Some(writer) = writer else { return };
    let cur = current_safety_revision(risk, oms);
    if cur == *last_rev {
        return;
    }
    *last_rev = cur;
    let today = ist_day_number(now_utc_secs);
    writer.publish(tickvault_trading::safety_state::TradingSafetyState {
        schema_version: tickvault_trading::safety_state::SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: today,
        reset_epoch: reset_epoch_at(calendar, now_utc_secs),
        saved_at_epoch_secs: u64::try_from(now_utc_secs).unwrap_or(0),
        risk: risk.snapshot_safety_state(),
        oms: oms.snapshot_safety_state(),
    });
}

// APPROVED: single-owner task orchestration — every helper is unit-tested; the loop is exercised by order_runtime_e2e
#[allow(clippy::too_many_lines)]
async fn run_order_runtime(
    ctx: RuntimeCtx,
    mut order_rx: broadcast::Receiver<OrderUpdate>,
    mark_rx_shared: Arc<tokio::sync::Mutex<mpsc::Receiver<MarkUpdate>>>,
    live_fill_shared: Option<
        Arc<
            tokio::sync::Mutex<
                tickvault_core::websocket::frame_ring::FrameRingReceiver<
                    crate::live_fill::chain::PaperCmd,
                >,
            >,
        >,
    >,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let config = &ctx.config;
    // ---- Construction (the proven trading_pipeline template) ----
    // HTTP-CLIENT-01 degrade (post-#1562 audit, 2026-07-17): a builder
    // failure (fd/TLS/resolver pressure) SKIPS this spawn attempt — the
    // coded error! + counter fire inside build_oms_http_client, and the
    // supervisor's escalating-backoff respawn retries once pressure
    // subsides. Never a panic/abort for a dry-run client that issues no
    // HTTP (the pre-fix `.unwrap_or_default()` aborted the WHOLE process,
    // REST capture legs included, under `panic = "abort"`).
    // No-rest rule §12.16 (default OFF): with the order-host pre-warm on, the
    // client shares its TLS session store with the 09:14 pre-warm.
    let built = crate::order_prewarm::order_runtime_http_client(
        config.order_runtime.prewarm_order_connection,
        &config.dhan.rest_api_base_url,
        Arc::clone(&ctx.calendar),
    );
    let Ok(http_client) = built else {
        return;
    };
    let api_client = OrderApiClient::new(
        http_client,
        config.dhan.rest_api_base_url.clone(),
        ctx.client_id.clone(),
    );
    let rate_limiter = OrderRateLimiter::new(config.trading.max_orders_per_second);
    let token_bridge = Box::new(TokenHandleBridge {
        handle: ctx.token_handle.clone(),
    });
    let mut oms = OrderManagementSystem::new(
        api_client,
        rate_limiter,
        token_bridge,
        ctx.client_id.clone(),
    );
    let mut risk = RiskEngine::new(
        config.risk.max_daily_loss_percent,
        config.risk.max_position_size_lots,
        config.strategy.capital,
    );
    // FIRST production wiring of both alert sinks (the stale "wired at
    // boot" comments in the engines are finally true).
    oms.set_alert_sink(Box::new(NotifierAlertSink(Arc::clone(&ctx.notifier))));
    risk.set_alert_sink(Box::new(NotifierAlertSink(Arc::clone(&ctx.notifier))));
    // Before the checkpoint restore below, which brings today's fees back.
    crate::order_charges::arm(&mut risk, &config.charges);

    let mut freeze_loader = crate::freeze_limits::FreezeLoader::start(
        &config.freeze_limits,
        &mut oms,
        chrono::Utc::now().timestamp(),
    );

    let mut book = BookState::new();
    let mut self_test = SelfTestState::new();
    let mut order_tracker = tracker::OrderTracker::new();
    let mut owner_sync = owner_arm::OwnerSync::default();

    // Crash-safe daily persistence restore (disk read offloaded off Tokio worker).
    let now_boot = chrono::Utc::now().timestamp();
    let default_boot_epoch = reset_epoch_at(&ctx.calendar, now_boot);
    // Whether the saved file still lists positions a missed daily reset ended.
    let mut file_needs_rewrite = false;
    let (mut safety_writer, boot_reset_epoch) = if let Some(ref path) = ctx.safety_state_path {
        let load_path = path.clone();
        let outcome = match tokio::task::spawn_blocking(move || {
            tickvault_trading::safety_state::load_safety_state(&load_path)
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => tickvault_trading::safety_state::SafetyLoadOutcome::Corrupt {
                reason: format!("spawn_blocking safety state load join error: {err}"),
            },
        };
        // One `square_off` row per position the missed reset ended, and the
        // restart's own `position` row: two kinds, never two of one kind.
        let reset_while_off = book_watch::positions_reset_while_off(&outcome, default_boot_epoch);
        crate::expiry_settlement::note_not_carried(config, path, &outcome, default_boot_epoch);
        restart::note_not_carried(&ctx, &outcome, default_boot_epoch);
        let (allow_writes, initial_epoch) = apply_safety_boot_outcome(
            outcome,
            &mut risk,
            &mut oms,
            &mut book,
            &ctx.calendar,
            now_boot,
        );
        if allow_writes && !reset_while_off.is_empty() {
            book_watch::record_reset_while_off(&reset_while_off, &ctx);
            file_needs_rewrite = true;
        }
        let writer = if allow_writes {
            let alert_sink: Arc<dyn RiskAlertSink> =
                Arc::new(NotifierAlertSink(Arc::clone(&ctx.notifier)));
            match tickvault_trading::safety_state::SafetyStateWriter::spawn_with_alert_sink(
                path.clone(),
                Some(alert_sink),
            ) {
                Ok(writer) => Some(writer),
                Err(reason) => {
                    error!(
                        code = ErrorCode::RiskGapPreTrade.code_str(),
                        path = %path.display(),
                        %reason,
                        "RISK-GAP-01 CRITICAL: failed to spawn tv-safety-state writer thread — \
                         failing CLOSED (halting RiskEngine + OMS and exhausting daily order budget)"
                    );
                    risk.force_halt_corrupt_state();
                    oms.force_halt_corrupt_state(u64::try_from(now_boot).unwrap_or(0));
                    book.clear();
                    None
                }
            }
        } else {
            None
        };
        (writer, initial_epoch)
    } else {
        (None, default_boot_epoch)
    };
    // The live paper fill chain starts empty: tell it what is held, so it
    // sends prices for it and can sell it.
    live_fill_arm::report_restored_positions(&risk, &ctx);
    book_watch::register_metrics();
    day_audit::ensure_table_at_start(&ctx);
    let mut halt_watch = halt_audit::HaltWatch::new();
    let mut last_persisted_rev = current_safety_revision(&risk, &oms);
    if file_needs_rewrite {
        // Saved on the first tick, so the next start does not write the same
        // positions down again.
        last_persisted_rev.0 = u64::MAX;
    }
    republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
    restart::begin(
        &ctx,
        &risk,
        now_boot,
        crate::restart_holding::current_handback(),
    );

    // UTC-SAFETY: the edge log and gauge of the trade-safety switch, on this
    // 1 s tick (never the frame drain).
    let mut safety_edge = crate::trade_safety::EdgePublisher::new();
    // Says so when a paper position nears its own contract's close (log only).
    let mut close_watch =
        crate::contract_clock_watch::PositionCloseWatch::new(crate::contract_clock_book::global());
    let mut mark_rx = mark_rx_shared.lock().await;
    // LF-6b: held for this run's lifetime, released on a respawn.
    let mut live_fill_rx = match live_fill_shared.as_ref() {
        Some(m) => Some(m.lock().await),
        None => None,
    };
    let mut live_fill_open = live_fill_rx.is_some();
    let mut square_off = square_off_arm::SquareOffArm::new(ctx.square_off.clone());

    let reconcile_interval = config.order_runtime.reconcile_interval_secs.max(60);
    let mut next_reconcile =
        std::time::Instant::now() + Duration::from_secs(ORDER_RUNTIME_BOOT_RECONCILE_DELAY_SECS);
    let mut last_reset_epoch: i64 = boot_reset_epoch;
    let mut last_close_sweep_window: Option<(i64, u32)> = None;
    // High-water mark of reported mark drops, so each heartbeat reports the
    // DELTA rather than re-reporting a cumulative total forever.
    let mut marks_dropped_reported: u64 = 0;
    // Fix F (2026-07-17 respawn flap): the mark producers are DAY-SCOPED —
    // the DHAN per-minute REST legs' supervisors exit at day completion
    // ("day complete — supervisor exiting", ~15:31 IST after the
    // post-session sweep) and drop the last MarkForwarder clones, CLOSING
    // the mark mpsc for the rest of the process lifetime. That is a
    // legitimate steady state, not a death — this flag disarms Arm 2 once
    // the close is observed so the loop keeps running (pre-fix the arm
    // `return`ed, and the supervisor's clean_exit respawn re-read the same
    // closed channel instantly: a permanent flap that reset the paper book
    // at every backoff step from 15:31 through post-close).
    let mut mark_channel_open = true;
    // 2026-07-18: distinguishes the legit day-complete close from a
    // producer-less boot (the PR #1624 class — every mark_forward call
    // site config-dead, sole sender dropped at boot, channel closed
    // before the first mark) AND, since the MED-1 fold-in, from an
    // abnormal MID-SESSION producer death (coded OMS-GAP-02 below).
    // Extended bool -> u64 count (count > 0 == saw-any-mark) so the
    // abnormal-death error can name N. Control flow is identical
    // (Fix F's disarm-and-continue stands; no clean_exit respawn flap).
    let mut marks_seen: u64 = 0;
    let mut housekeeping = tokio::time::interval(Duration::from_secs(HOUSEKEEPING_TICK_SECS));
    housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    metrics::gauge!("tv_order_runtime_up").set(1.0);
    info!(
        dry_run = oms.is_dry_run(),
        paper_fill = config.order_runtime.paper_fill,
        self_test = config.order_runtime.self_test,
        reconcile_interval_secs = reconcile_interval,
        safety_persistence_armed = safety_writer.is_some(),
        restored_open_positions = risk.open_position_count(),
        restored_active_orders = oms.active_order_count(),
        "order runtime started (paper book live — order updates + Dhan marks now \
         reach the OMS/RiskEngine; alert sinks wired; crash-safe daily persistence active)"
    );

    loop {
        tokio::select! {
            // ---- Arm 0 (Wave-12): graceful shutdown + final SafetyStateWriter flush ----
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    live_fill_arm::drain_at_shutdown(
                        &mut live_fill_rx, &mut oms, &mut risk, &mut book, &ctx,
                    )
                    .await;
                    let now_utc = chrono::Utc::now().timestamp();
                    maybe_publish_safety_state(
                        safety_writer.as_ref(),
                        &mut last_persisted_rev,
                        &risk,
                        &oms,
                        &ctx.calendar,
                        now_utc,
                    );
                    if let Some(writer) = safety_writer.take()
                        && let Err(err) =
                            tokio::task::spawn_blocking(move || drop(writer)).await
                    {
                        error!(
                            code = ErrorCode::RiskGapPreTrade.code_str(),
                            ?err,
                            "RISK-GAP-01: order runtime safety writer shutdown flush join failed"
                        );
                    }
                    info!("order runtime: graceful shutdown — final safety checkpoint flushed");
                    return;
                }
            }

            // ---- Arm 1: order updates (Source=P filter at this boundary) ----
            update_result = order_rx.recv() => {
                match update_result {
                    Ok(update) => {
                        enforce_safety_writer_halt(safety_writer.as_ref(), &mut risk, &mut oms);
                        handle_order_update_event(
                            &mut oms, &mut risk, &mut book, &mut self_test,
                            &ctx, &update, config.order_runtime.paper_fill,
                        ).await;
                        republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
                        maybe_publish_safety_state(
                            safety_writer.as_ref(),
                            &mut last_persisted_rev,
                            &risk,
                            &oms,
                            &ctx.calendar,
                            chrono::Utc::now().timestamp(),
                        );
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        metrics::counter!("tv_order_update_receiver_lagged_total")
                            .increment(skipped);
                        if skipped >= ORDER_UPDATE_LAG_ERROR_THRESHOLD {
                            // C7 honesty: the MIRROR leg cannot see a lagged
                            // drop (mirror + risk are mutated together); the
                            // ORDER-FOLD leg of the local reconcile catches
                            // it for TRACKED orders only — fills for orders
                            // this book never tracked are lost silently.
                            error!(
                                code = ErrorCode::OmsGapReconciliation.code_str(),
                                skipped,
                                "OMS-GAP-02: order runtime receiver SEVERE lag — fills \
                                 likely missed; the local reconcile's order-fold leg \
                                 flags divergence for TRACKED orders (untracked fills \
                                 are lost)"
                            );
                        } else {
                            warn!(skipped, "order runtime receiver lagged — events skipped");
                        }
                        // PR14 (2026-10-11): check the book now rather than at
                        // the next heartbeat (up to `reconcile_interval_secs`
                        // later). The order-fold leg flags a skipped fill of a
                        // tracked order; the reconcile is not gated on market
                        // hours here, since a lag is itself the signal.
                        run_reconcile_cycle(&mut oms, &risk, &mut book).await;
                        maybe_publish_safety_state(
                            safety_writer.as_ref(),
                            &mut last_persisted_rev,
                            &risk,
                            &oms,
                            &ctx.calendar,
                            chrono::Utc::now().timestamp(),
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Structurally unreachable (the supervisor holds a
                        // sender clone); surface loudly via the supervisor's
                        // clean_exit respawn arm. Offload writer drop off the
                        // Tokio worker so its bounded flush never blocks runtime threads.
                        warn!("order runtime: order-update broadcast closed");
                        if let Some(writer) = safety_writer.take()
                            && let Err(err) =
                                tokio::task::spawn_blocking(move || drop(writer)).await
                        {
                            error!(
                                code = ErrorCode::RiskGapPreTrade.code_str(),
                                ?err,
                                "RISK-GAP-01: order runtime safety writer shutdown flush join failed"
                            );
                        }
                        return;
                    }
                }
            }

            // ---- Arm 2: marks (batch-drained, bounded; disarmed after the
            // day-scoped producers close the channel — Fix F) ----
            mark = mark_rx.recv(), if mark_channel_open => {
                let Some(first) = mark else {
                    let saw_any_mark = marks_seen > 0;
                    // MED-1 (2026-07-18) + Wave 49: a close AFTER marks flowed
                    // but BEFORE Choice B MCX persist end
                    // (`mcx_persist_end_secs_of_day_ist(date)` — `23:34` summer /
                    // `23:59` winter IST) is neither the benign day-complete exit
                    // nor a producer-less boot — the mark producer died abnormally
                    // mid-session (including during evening MCX hours).
                    let in_session =
                        mark_channel_close_is_mid_session(chrono::Utc::now().timestamp());
                    if saw_any_mark && in_session {
                        metrics::counter!("tv_order_runtime_mark_producer_lost_total")
                            .increment(1);
                        error!(
                            code = ErrorCode::OmsGapReconciliation.code_str(),
                            marks_seen,
                            "OMS-GAP-02: mark channel closed MID-SESSION after \
                             {marks_seen} marks — the mark producer died \
                             abnormally; paper fills and P&L marks are frozen \
                             for the rest of the session (order updates, \
                             reconcile, 15:30 sweep and 16:00 reset keep \
                             running; marks resume at the next process boot)"
                        );
                    } else if saw_any_mark {
                        warn!(
                            "order runtime: mark channel closed (day-scoped mark \
                             producers finished) — mark arm disarmed; the runtime \
                             stays live (order updates, reconcile, 15:30 sweep and \
                             16:00 reset keep running; marks resume at the next \
                             process boot)"
                        );
                    } else {
                        // 2026-07-18: zero marks EVER arrived — this is a
                        // producer-less configuration (no live mark source
                        // wired), NOT the benign ~15:31 day-complete close.
                        warn!(
                            "order runtime: mark channel closed before any mark \
                             arrived — no live mark producer is configured; paper \
                             fills and P&L marks will not update (order updates, \
                             reconcile, 15:30 sweep and 16:00 reset keep running)"
                        );
                    }
                    mark_channel_open = false;
                    continue;
                };
                enforce_safety_writer_halt(safety_writer.as_ref(), &mut risk, &mut oms);
                let mut processed = 0usize;
                let mut next = Some(first);
                while let Some(m) = next {
                    process_mark(
                        &mut oms, &mut risk, &mut book, &mut self_test, &ctx, m,
                        config.order_runtime.paper_fill,
                        ctx.leg_pnl_tx.as_ref(),
                    )
                    .await;
                    processed += 1;
                    if processed >= MARK_BATCH_MAX {
                        break;
                    }
                    next = mark_rx.try_recv().ok();
                }
                marks_seen = marks_seen.saturating_add(processed as u64);
                // H4b: each mark batch checks the open orders when a check is
                // due (one compare otherwise).
                let now_us = chrono::Utc::now().timestamp_micros();
                if order_tracker.due(now_us) {
                    let secs_of_day = ist_secs_of_day(now_us.div_euclid(1_000_000));
                    tracker::drive_order_tracker_due_only(
                        &mut order_tracker, &mut oms, &mut risk, &mut book, &mut self_test, &ctx,
                        now_us, secs_of_day,
                    )
                    .await;
                }
                // Mark-to-market halt evaluation after the batch (≤1/sec by
                // the batching + the housekeeping tick backstop).
                risk.evaluate_daily_loss_halt();
                republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
                maybe_publish_safety_state(
                    safety_writer.as_ref(),
                    &mut last_persisted_rev,
                    &risk,
                    &oms,
                    &ctx.calendar,
                    now_us.div_euclid(1_000_000),
                );
            }

            // ---- Arm 2b (LF-6b): live paper fill commands (dry-run only) ----
            cmd = live_fill_arm::recv_live_fill(&mut live_fill_rx), if live_fill_open => {
                match cmd {
                    Some(cmd) => {
                        enforce_safety_writer_halt(safety_writer.as_ref(), &mut risk, &mut oms);
                        square_off.note_cmd(&cmd, chrono::Utc::now().timestamp());
                        // LF-9 finding 4: a Mark changes no order and no
                        // position, so it skips the O(orders) republish scan
                        // (one per marked second per traded instrument).
                        let changes_orders = live_fill_arm::handle_live_fill_cmd(
                            &mut oms, &mut risk, &mut book, &ctx, cmd,
                        )
                        .await;
                        if changes_orders {
                            republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
                        }
                        // Run unconditionally after handle_live_fill_cmd so a rising-edge
                        // MaxDailyLossExceeded halt triggered by PaperCmd::Mark persists
                        // immediately; unchanged marks pay only an O(1) revision compare.
                        maybe_publish_safety_state(
                            safety_writer.as_ref(),
                            &mut last_persisted_rev,
                            &risk,
                            &oms,
                            &ctx.calendar,
                            chrono::Utc::now().timestamp(),
                        );
                    }
                    None => {
                        warn!("order runtime: live paper fill channel closed — arm disarmed");
                        live_fill_open = false;
                    }
                }
            }

            // ---- Arm 3: one-shot reconcile on first WS auth ----
            _ = ctx.auth_notify.notified() => {
                info!("order runtime: order-update WS authenticated — running reconcile cycle");
                run_reconcile_cycle(&mut oms, &risk, &mut book).await;
                maybe_publish_safety_state(
                    safety_writer.as_ref(),
                    &mut last_persisted_rev,
                    &risk,
                    &oms,
                    &ctx.calendar,
                    chrono::Utc::now().timestamp(),
                );
            }

            // ---- Arm 4: 1s housekeeping (timers ride one cold tick) ----
            _ = housekeeping.tick() => {
                let now_utc = chrono::Utc::now().timestamp();
                let secs_of_day = ist_secs_of_day(now_utc);
                let today = ist_day_number(now_utc);

                enforce_safety_writer_halt(safety_writer.as_ref(), &mut risk, &mut oms);
                freeze_loader.tick(&mut oms, &ctx.calendar, now_utc).await;

                // Reconcile scheduler (market-hours gated + boot-once).
                // E5: trading-day gated too — no weekend/holiday heartbeats.
                if std::time::Instant::now() >= next_reconcile {
                    next_reconcile = std::time::Instant::now()
                        + Duration::from_secs(reconcile_interval);
                    if reconcile_window_ok_for_session(&ctx.calendar, now_utc, secs_of_day) {
                        run_reconcile_cycle(&mut oms, &risk, &mut book).await;
                        // Rides the SAME market-hours + trading-day gate as
                        // the reconcile (audit Rule 3): a drop outside the
                        // session is not an operator signal, and reporting
                        // one would be the evening-noise class the depth
                        // rebalancer was fixed for.
                        report_marks_dropped(&ctx.marks_dropped, &mut marks_dropped_reported);
                    }
                }

                // Mark-to-market halt backstop (marks may be idle).
                risk.evaluate_daily_loss_halt();
                halt_watch.observe(&risk, oms.is_dry_run(), &ctx);

                // New risk waits while a held position has no fresh price or
                // the books disagree; what shrinks a position passes.
                let now_mono = std::time::Instant::now();
                book.held.refresh(
                    &risk,
                    now_mono,
                    book_watch::prices_expected(&ctx.calendar, now_utc, secs_of_day),
                );
                risk.set_entry_block(book.held.entry_block());
                if book
                    .held
                    .checkpoint_due(risk.open_position_count() > 0, now_mono)
                {
                    // Prices do not move the revision: ask for a write, so a
                    // restart reads back a price at most a minute old.
                    last_persisted_rev.0 = u64::MAX;
                }

                // The owner's buttons: one load while switched off.
                owner_arm::drive_owner(
                    &mut owner_sync, &mut oms, &mut risk, &mut book, &ctx, now_utc,
                )
                .await;

                // H4b: find new orders, check open ones, cancel and re-send
                // one open 30 s as MARKET (at most twice).
                // Both from one clock read (review: the 15:30 check uses the
                // same instant as the order ages).
                let tracker_now_us = chrono::Utc::now().timestamp_micros();
                tracker::drive_order_tracker(
                    &mut order_tracker, &mut oms, &mut risk, &mut book, &mut self_test, &ctx,
                    tracker_now_us,
                    ist_secs_of_day(tracker_now_us.div_euclid(1_000_000)),
                )
                .await;

                // LF-6b: paper exits a rate or budget gate refused, sent
                // again (O(1) when none wait).
                live_fill_arm::retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
                square_off
                    .tick_at(&mut oms, &mut risk, &mut book, &ctx, now_utc, now_mono)
                    .await;

                // Placement-duration buckets to `/metrics` (cold, O(14) loads, a
                // no-op when nothing was placed this second).
                oms.publish_placement_latency();

                // Close sweep: cancel pending paper orders (15:30 IST regular,
                // muhurat_end - 10m on configured Diwali Muhurat sessions, and
                // each session close on dual-session or two-part drill days).
                if let Some(sweep_key) = close_sweep_due_for_session(
                    &ctx.calendar,
                    now_utc,
                    secs_of_day,
                    today,
                    last_close_sweep_window,
                ) {
                    last_close_sweep_window = Some(sweep_key);
                    market_close_sweep(&mut oms, &mut book).await;
                    republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
                }

                // 16:00 IST daily reset (deferred past Muhurat close + 30m on
                // Diwali Muhurat trading days) — ONE block clears risk + oms +
                // mirror + tripwire + the marks gate (F16: single-task
                // serialization makes this atomic vs in-flight fills).
                let epoch = reset_epoch_at(&ctx.calendar, now_utc);
                if last_reset_epoch == i64::MIN {
                    // Boot: initialize the epoch only (empty book — nothing
                    // to reset; today's 16:00 boundary still fires).
                    last_reset_epoch = epoch;
                } else if epoch > last_reset_epoch {
                    crate::expiry_settlement::note_reset(
                        config, ctx.safety_state_path.as_deref(), &risk, last_reset_epoch,
                    );
                    last_reset_epoch = epoch;
                    // All three write down what the reset is about to wipe.
                    restart::note_open_at_reset(&ctx, &risk);
                    square_off.before_daily_reset(&risk, &ctx);
                    book_watch::reset_day(
                        &mut risk, &mut oms, &mut book, &mut self_test, &ctx,
                    );
                    owner_sync.on_daily_reset();
                    owner_arm::drive_owner(
                        &mut owner_sync, &mut oms, &mut risk, &mut book, &ctx, now_utc,
                    )
                    .await;
                    halt_watch.observe(&risk, oms.is_dry_run(), &ctx);
                    order_tracker.clear();
                }

                // Self-test arm/start + timeout (F17 gates; C6 timeout
                // cleanup cancels the outstanding self-test order).
                drive_self_test_timers(
                    &mut self_test, &ctx, &mut oms, &risk, &mut book, secs_of_day, today,
                    SelfTestGates {
                        enabled: config.order_runtime.self_test,
                        marks_available: mark_channel_open,
                    },
                ).await;
                republish_marks_wanted(&ctx.marks_wanted, &oms, &risk, &self_test);
                safety_edge.tick(ctx.safety, today);
                close_watch.tick(
                    now_utc.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS)),
                    risk.open_position_count(),
                    risk.open_position_keys(),
                );
                maybe_publish_safety_state(
                    safety_writer.as_ref(),
                    &mut last_persisted_rev,
                    &risk,
                    &oms,
                    &ctx.calendar,
                    now_utc,
                );
            }
        }
    }
}

/// Arm-1 body: Source filter → engine → fill bridge → orphan visibility →
/// self-test advancement.
async fn handle_order_update_event(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    update: &OrderUpdate,
    paper_fill: bool,
) {
    // F18: manual Dhan-app events (Source=N) never touch the paper book.
    // Empty Source is tolerated (every wire field is serde-default; our
    // synthetic paper updates always stamp "P"). M3: the predicate is the
    // production `is_foreign_source` (unit-tested directly, no replica).
    if is_foreign_source(&update.source) {
        book.metrics.order_update_foreign_source.increment(1);
        return;
    }
    book.metrics.order_update_consumed.increment(1);
    let active_before = oms.active_order_count();
    let mut filled_canonical_id: Option<String> = None;
    let mut placed_close: Option<String> = None;
    let mut handled_ok = false;
    match oms.handle_order_update(update) {
        Ok(Some(fill)) => {
            handled_ok = true;
            let order_id = fill.order_id.clone();
            if apply_fill(risk, book, &fill, ctx.leg_pnl_tx.as_ref()) {
                placed_close =
                    advance_self_test_on_fill(oms, risk, self_test, ctx, &order_id, paper_fill)
                        .await;
            }
            filled_canonical_id = Some(order_id);
        }
        Ok(None) => {
            handled_ok = true;
            // F3: a replayed/foreign fill-carrying update on an EMPTY book —
            // never silent (the engine's unknown-order arm stays debug).
            if update.traded_qty > 0 && oms.order(&update.order_no).is_none() {
                warn!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    order_no = %log_safe_id(&update.order_no),
                    traded_qty = update.traded_qty,
                    reason = "orphan_fill_update",
                    "OMS-GAP-02: fill-carrying update for an order this (fresh) book \
                     does not track — an externally injected event (e.g. a future \
                     live re-arm's WAL replay across a restart); the fill is NOT \
                     applied"
                );
                book.metrics.orphan_fill_updates.increment(1);
            }
        }
        Err(err) => {
            // InvalidTransition is already error!-coded inside the engine.
            debug!(?err, order_no = %log_safe_id(&update.order_no), "order update handling error");
        }
    }
    // HP-2 / O(1) F7: sync the affected order(s) incrementally in O(1).
    // Unknown/untracked broker updates (`Ok(None)` with `oms.order(&order_no)`
    // still `None` and `active_order_count()` unchanged) and `Err(_)` mutate
    // zero orders in `pending_paper`, so we skip any rebuild in O(1). The
    // fallback rebuild runs only when a correlation-resolved terminal
    // transition mutated an active order whose `order_no` was empty or refused
    // by a full alias table (`active_order_count() != active_before`).
    if let Some(canonical_id) = filled_canonical_id {
        book.sync_pending_paper_order(oms, &canonical_id, None);
    } else if handled_ok && oms.order(&update.order_no).is_some() {
        book.sync_pending_paper_order(oms, &update.order_no, None);
    } else if handled_ok
        && oms.active_order_count() != active_before
        && !book.pending_paper.is_empty()
    {
        book.rebuild_pending_paper(oms);
    }
    if let Some(close_id) = placed_close {
        book.sync_pending_paper_order(oms, &close_id, None);
    }
}

/// Arm-2 body: tripwire → self-test sid pick → mark apply → paper filler.
async fn process_mark(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    mark: MarkUpdate,
    paper_fill: bool,
    leg_pnl_tx: Option<&mpsc::Sender<LegPnlEvent>>,
) {
    // A mark whose segment is unmappable cannot address a composite position
    // row, so it is dropped here rather than silently marking `(sid, IdxI)` —
    // which is what the segment-less overload did for EVERY mark until
    // 2026-08-29, whatever segment the mark actually carried.
    let Some(mark_segment) = ExchangeSegment::from_byte(mark.segment_code) else {
        book.metrics.unmappable_segment_marks.increment(1);
        return;
    };
    book.observe_segment(mark.security_id, mark.segment_code);
    // No widening step: the mark is `f64` end to end. Until 2026-08-23 this
    // read `f32_to_f64_clean(mark.price)` — correct for an f32 field (plain
    // `f64::from` carries the IEEE 754 artifact, 10.2f32 → 10.19999980926514,
    // into every paper fill and P&L line) and pointless once the field stopped
    // being f32. The C14 rule it served still binds wherever an f32 genuinely
    // arrives from a wire.
    let price = mark.price;

    // Self-test sid pick: the first usable INDEX-SPOT mark starts the
    // cycle. E4: restricted to IDX_I (segment 0) — index spots tick ~1/s,
    // so the close leg's second mark always lands inside the 180s timeout;
    // an arbitrary sid could be a far-month future with MINUTES of
    // legitimate silence (daily-universe §36.4) → a daily false FAIL.
    if self_test.phase == SelfTestPhase::AwaitingMark
        && mark.segment_code == tickvault_common::types::ExchangeSegment::IdxI.binary_code()
        && price.is_finite()
        && price > 0.0
    {
        // Gate D, second half (UTC-SAFETY): the alarm fired after the cycle
        // armed. The entry is not placed; the day is skipped, not failed. A
        // cycle already past its entry finishes (its close is an exit).
        // The mark still prices positions below (no early return).
        let today = crate::trade_safety::ist_day_now();
        if ctx.safety.blocked_on(today).is_some() {
            self_test.skip_with(today, SKIP_OUTCOME_FEED_TIME, SKIP_TEXT_FEED_TIME);
        } else if ctx.owner.is_stopped() {
            self_test.skip_with(today, SKIP_OUTCOME_OWNER_STOP, SKIP_TEXT_OWNER_STOP);
        } else if let Some(entry_id) =
            start_self_test_entry(oms, self_test, mark.security_id, mark.segment_code).await
        {
            // HP-2: O(1) incremental insert of the new self-test entry order.
            book.sync_pending_paper_order(oms, &entry_id, None);
            day_audit::note_placed(ctx, oms, &entry_id);
        }
    }

    // Runtime-side filter: only sids with a position or a pending paper
    // order reach the risk engine's market_prices map (keeps it small).
    // HP-2: both checks are O(1) lookups — NO per-mark scan/alloc over the
    // whole order book (the pending index is maintained on order events).
    // Composite lookups (audit M7): a position or pending order on another
    // segment of the same numeric id is a different instrument and must not
    // admit this mark.
    let has_position = risk.net_lots_for_in_segment(mark.security_id, mark_segment) != 0;
    let has_pending_paper = book.has_pending_paper(mark.security_id, mark_segment);
    if !(has_position || has_pending_paper) {
        return;
    }
    risk.update_market_price_in_segment(mark.security_id, mark_segment, price);
    let mark_accepted = risk.last_mark_in_segment(mark.security_id, mark_segment) == Some(price);
    if has_position && mark_accepted {
        book.held.note_price(
            (mark.security_id, mark_segment),
            chrono::Utc::now().timestamp(),
            std::time::Instant::now(),
        );
    }
    if mark_accepted {
        emit_leg_pnl(
            leg_pnl_tx,
            risk,
            mark.security_id,
            mark.segment_code,
            LegPnlKind::Mark,
            price,
        );
    }

    // Next-mark paper filler (F12 fill-once: the pending index holds
    // non-terminal PAPER orders only, and a filled order goes terminal
    // Traded + drops out on sync).
    // `pending_paper` is keyed on the composite `(security_id, segment)` since
    // audit M7 (2026-10-04), so a mark on a DIFFERENT segment of the same
    // numeric id finds no pending order here and cannot fill one placed on
    // another segment (`synthesize_paper_fill` stamps the MARK's segment).
    // Until then the index was bare-sid and `segment_matches_first_seen`
    // closed that path; the key now closes it by construction.
    if paper_fill && oms.is_dry_run() && has_pending_paper {
        let bucket_key = (mark.security_id, mark_segment);
        // C1 O(1)/zero-alloc fast path: if every pending order on this
        // instrument is a resting PAPER- LIMIT whose trigger price the mark has
        // not reached, count resting ticks without allocating or cloning a Vec.
        let Some(ids) = book.pending_paper.get(&bucket_key) else {
            return;
        };
        let all_resting = mark.price.is_finite()
            && mark.price > 0.0
            && ids.iter().all(|id| {
                id.starts_with("PAPER-")
                    && oms
                        .order(id)
                        .is_some_and(|o| !o.is_terminal() && !paper_limit_reached(o, mark.price))
            });
        if all_resting {
            book.metrics.paper_fills_resting.increment(ids.len() as u64);
            return;
        }
        let mut pending = std::mem::take(&mut book.pending_scratch);
        pending.clear();
        if let Some(ids) = book.pending_paper.get(&bucket_key) {
            pending.extend(ids.iter().cloned());
        }
        for order_id in &pending {
            let (changed, placed_close) = fill_paper_order(
                oms,
                risk,
                book,
                self_test,
                ctx,
                order_id,
                price,
                mark.segment_code,
            )
            .await;
            if changed {
                book.sync_pending_paper_order(oms, order_id, Some(bucket_key));
                if let Some(close_id) = placed_close {
                    book.sync_pending_paper_order(oms, &close_id, None);
                }
            }
        }
        pending.clear();
        book.pending_scratch = pending;
    }
}

/// Synthesize + route one paper fill through the CANONICAL arm-1 path
/// (state machine, metrics, and fill code all exercised identically).
/// Returns `(changed, placed_close)` where `changed` is `true` when
/// `pending_paper` should sync `order_id` (fill synthesized, or a stale
/// missing/terminal id needs pruning) and `placed_close` carries any self-test
/// close order id newly placed during fill advancement.
// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
async fn fill_paper_order(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    order_id: &str,
    mark: f64,
    segment_code: u8,
) -> (bool, Option<String>) {
    // PAPER-prefix assertion (F12): a non-paper id in this path is a logic
    // bug — drop loudly, never synthesize a fill for a real order id.
    if !order_id.starts_with("PAPER-") {
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            order_id,
            "OMS-GAP-06: paper filler reached a NON-PAPER order id — dropping \
             (synthetic fills are only ever produced for PAPER-n orders)"
        );
        return (true, None);
    }
    let Some(order_ref) = oms.order(order_id) else {
        return (true, None);
    };
    // Cluster H3: a LIMIT whose price the mark has not reached rests (no
    // fill); it is retried on the next mark. Not a deferral (the mark is
    // fine), counted on its own. Checked on the borrowed order, so a resting
    // order costs no copy per mark.
    if mark.is_finite() && mark > 0.0 && !paper_limit_reached(order_ref, mark) {
        book.metrics.paper_fills_resting.increment(1);
        return (false, None);
    }
    let order = order_ref.clone();
    let Some(synthetic) = synthesize_paper_fill(&order, mark, segment_code) else {
        // F20: zero/absent/non-finite mark — defer, retry on the next mark.
        book.metrics.paper_fills_deferred.increment(1);
        return (false, None);
    };
    match oms.handle_order_update(&synthetic) {
        Ok(Some(fill)) => {
            book.metrics.paper_fills_synthesized.increment(1);
            let filled_order_id = fill.order_id.clone();
            let placed_close = if apply_fill(risk, book, &fill, ctx.leg_pnl_tx.as_ref()) {
                day_audit::note_filled(ctx, oms.is_dry_run(), &order, &fill);
                advance_self_test_on_fill(oms, risk, self_test, ctx, &filled_order_id, true).await
            } else {
                None
            };
            (true, placed_close)
        }
        Ok(None) => {
            book.metrics.paper_fills_deferred.increment(1);
            (true, None)
        }
        Err(err) => {
            debug!(
                ?err,
                order_id, "paper fill synthesis rejected by state machine"
            );
            (true, None)
        }
    }
}

/// Republish the hot-path marks gate: marks are wanted while ANY position,
/// pending paper order, or active self-test needs them.
fn republish_marks_wanted(
    marks_wanted: &AtomicBool,
    oms: &OrderManagementSystem,
    risk: &RiskEngine,
    self_test: &SelfTestState,
) {
    // HP-2: active_order_count() is alloc-free (per-event cold path).
    let wanted = risk.open_position_count() > 0
        || oms.active_order_count() > 0
        || self_test.phase != SelfTestPhase::Idle;
    marks_wanted.store(wanted, Ordering::Release);
}

/// Reconcile cycle: honest dry-run heartbeat + the REAL local invariant
/// (F14); live mode (future) delegates to `oms.reconcile()`.
/// Reports marks dropped since the previous heartbeat.
///
/// The mark tap can only count drops — it is `#[inline]`, DHAT-budgeted and
/// Criterion-budgeted, so it cannot afford a log line (see
/// [`MarkForwarder::mark_forward`]). This is the other half: a cold-path
/// reader that turns the counter into something an operator actually sees.
///
/// `warn!` rather than `error!` deliberately. Marks are best-effort BY
/// DESIGN — the next minute close supersedes a dropped one, so the honest
/// recovery latency is ~60s and positions stay exact. What a drop does mean
/// is that the daily-loss halt evaluated on a stale price for up to a
/// minute, which is worth seeing and is not worth paging on.
///
/// Reports the DELTA, not the total: a single cumulative number climbing in
/// the background reads the same whether it moved once an hour ago or is
/// moving right now, and it is the second of those that matters.
fn report_marks_dropped(marks_dropped: &AtomicU64, last_reported: &mut u64) {
    let total = marks_dropped.load(Ordering::Relaxed);
    let delta = total.saturating_sub(*last_reported);
    if delta == 0 {
        return;
    }
    *last_reported = total;
    warn!(
        dropped_since_last_heartbeat = delta,
        dropped_total = total,
        "mark channel FULL — {delta} price mark(s) dropped since the last \
         heartbeat. Marks are best-effort: the next minute close supersedes a \
         dropped one, so positions stay exact, but unrealized P&L and the \
         daily-loss halt evaluated on a stale price until it arrived"
    );
}

async fn run_reconcile_cycle(
    oms: &mut OrderManagementSystem,
    risk: &RiskEngine,
    book: &mut BookState,
) {
    if oms.is_dry_run() {
        metrics::counter!("tv_oms_reconcile_runs_total", "mode" => "paper_noop").increment(1);
        let report = local_reconcile_with_baseline(
            oms,
            risk,
            &book.mirror,
            Some(&book.restored_order_fold_baseline),
            &mut book.reconcile_scratch,
        );
        let disagree = report.divergences > 0 || report.order_fold_divergences > 0;
        // Read by the next housekeeping tick: new risk waits, exits pass.
        book.held.set_books_disagree(disagree);
        if disagree {
            error!(
                code = ErrorCode::OmsGapReconciliation.code_str(),
                divergences = report.divergences,
                order_fold_divergences = report.order_fold_divergences,
                sids_checked = report.sids_checked,
                "OMS-GAP-02: LOCAL reconcile invariant DIVERGED — the FillEvent \
                 mirror and/or the per-order traded_qty fold disagree with the \
                 risk engine's net lots (fills were double-applied, lost, or \
                 refused inside this process)"
            );
            metrics::counter!(book_watch::RECONCILE_DIVERGENCE_COUNTER)
                .increment((report.divergences + report.order_fold_divergences) as u64);
        } else {
            info!(
                open_paper_orders = oms.active_order_count(),
                open_positions = risk.open_position_count(),
                sids_checked = report.sids_checked,
                realized_pnl = risk.total_realized_pnl(),
                "paper mode — broker reconcile SKIPPED; local Σfills==net_lots \
                 invariant HELD on both legs (heartbeat, not a broker \
                 reconciliation)"
            );
        }
    } else {
        // Live mode (future — unreachable today: dry_run is hard-true).
        metrics::counter!("tv_oms_reconcile_runs_total", "mode" => "live").increment(1);
        match oms.reconcile().await {
            Ok(report) if report.mismatches_found > 0 => {
                error!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    mismatches = report.mismatches_found,
                    "OMS-GAP-02: broker reconcile found mismatches"
                );
            }
            Ok(_) => {}
            Err(err) => {
                error!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    ?err,
                    "OMS-GAP-02: broker reconcile FAILED"
                );
            }
        }
    }
}

/// 15:30 IST sweep: cancel every pending paper order (mirrors the
/// trading_pipeline market-close sweep).
///
/// The OMS cancel runs the order budget, the per-second limit and the
/// circuit breaker before its dry-run arm, and this sweep runs once a day,
/// so before 2026-12-24 it closed about ten orders and left the rest open
/// until the 16:00 reset. The first refusal means those shared gates are
/// closed, so that order and every one after it is closed locally through
/// the OMS state machine (`close_paper_remainder`: dry-run only, no HTTP,
/// no gate). Anything still open afterwards is one coded error.
/// O(open orders), once a day.
async fn market_close_sweep(oms: &mut OrderManagementSystem, book: &mut BookState) {
    let pending: Vec<(String, u8)> = oms
        .active_orders()
        .iter()
        .map(|o| (o.order_id.clone(), o.exchange_segment.binary_code()))
        .collect();
    if pending.is_empty() {
        return;
    }
    info!(
        pending = pending.len(),
        "market close — cancelling pending paper orders"
    );
    // Paper only: a live order is always sent its own cancel.
    let paper = oms.is_dry_run();
    let mut gates_closed = false;
    let mut closed_locally: usize = 0;
    let mut left_open: usize = 0;
    for (order_id, segment_code) in &pending {
        if !gates_closed {
            match oms.cancel_order(order_id).await {
                Ok(()) => continue,
                Err(err) => {
                    gates_closed = paper;
                    warn!(?err, order_id = %order_id, paper, "market close — cancel refused");
                }
            }
        }
        match live_fill_arm::close_paper_remainder(oms, order_id, *segment_code) {
            Ok(()) => closed_locally = closed_locally.saturating_add(1),
            Err(why) => {
                left_open = left_open.saturating_add(1);
                warn!(order_id = %order_id, why = %why, "market close — order not closed");
            }
        }
    }
    info!(
        pending = pending.len(),
        closed_locally, left_open, "market close — paper order sweep done"
    );
    if left_open > 0 {
        error!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            source = "market_close_sweep_left_open",
            left_open,
            "OMS-GAP-01: orders are still open after the market-close sweep; they stay in \
             the book until the daily reset"
        );
    }
    // HP-2: every order the sweep closed leaves the pending set.
    book.rebuild_pending_paper(oms);
}

/// The 16:00 IST daily reset body — ONE block clears risk + oms + mirror +
/// tripwire (+ latch + pending index) + the marks gate. Extracted (M7,
/// fix-round 2026-07-14) so the unit test drives THIS production fn instead
/// of re-enacting the loop arm; F16 atomicity comes from the single-owner
/// task serialization at the call site.
fn perform_daily_reset(
    risk: &mut RiskEngine,
    oms: &mut OrderManagementSystem,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    marks_wanted: &AtomicBool,
) {
    info!(
        orders_placed = oms.total_placed(),
        realized_pnl = risk.total_realized_pnl(),
        open_pnl = risk.total_unrealized_pnl(),
        day_pnl = risk.total_realized_pnl() + risk.total_unrealized_pnl(),
        open_positions = risk.open_position_count(),
        charges_paise = risk.charge_ledger().map(|l| l.booked_paise()),
        charges_unknown_fills = risk.charge_ledger().map(|l| l.refused()),
        net_pnl_if_closed = risk.net_pnl_if_closed(),
        "order runtime daily reset — zeroing paper book + risk state"
    );
    risk.reset_daily();
    oms.reset_daily();
    book.clear();
    self_test.phase = SelfTestPhase::Idle;
    marks_wanted.store(false, Ordering::Release);
}

// ---------------------------------------------------------------------------
// Self-test driving
// ---------------------------------------------------------------------------

/// C6 (fix-round 2026-07-14): a failed/timed-out self-test can leave the
/// entry position OPEN with nothing watching it (`marks_wanted` stays armed
/// all day for the ghost). Report it loudly — the position still shows in
/// every reconcile heartbeat and is cleared by the 16:00 reset.
fn report_dangling_self_test_position(risk: &RiskEngine, sid: u64, stage: &'static str) {
    // The self-test places and closes on an IDX_I mark only (see the E4 gate in
    // `process_mark`), so the composite row it touches is `(sid, IdxI)`. Naming
    // that segment explicitly is what makes this correct rather than merely
    // lucky: the legacy `net_lots_for` read the same row, but only because its
    // hardcoded default happened to be the one the self-test uses.
    let net = risk.net_lots_for_in_segment(sid, ExchangeSegment::IdxI);
    if net != 0 {
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            security_id = sid,
            net_lots = net,
            stage,
            "OMS-GAP-06: self-test failure left a DANGLING paper position — no \
             close leg is watching it; it persists until the 16:00 IST reset \
             (visible in every reconcile heartbeat)"
        );
    }
}

/// The two switches that decide whether the daily self-test may arm this
/// tick. Bundled so the timer driver stays under the argument budget.
#[derive(Debug, Clone, Copy)]
struct SelfTestGates {
    /// `[order_runtime] self_test` — the operator switch.
    enabled: bool,
    /// The mark channel still has a producer. When it has closed, arming
    /// would only wait out the timeout, so the day is skipped instead.
    marks_available: bool,
}

/// Housekeeping-tick half: arm the daily cycle when gates pass; time out a
/// stuck cycle (F17). C6 (fix-round 2026-07-14): the timeout path CANCELS
/// the outstanding self-test order (previously a still-active entry order
/// could be filled by the paper filler LATER, opening a ghost position no
/// state machine watched) and loudly reports any dangling position.
async fn drive_self_test_timers(
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    oms: &mut OrderManagementSystem,
    risk: &RiskEngine,
    book: &mut BookState,
    secs_of_day: u32,
    today: i64,
    gates: SelfTestGates,
) {
    let SelfTestGates {
        enabled,
        marks_available,
    } = gates;
    // Timeout first: a stuck cycle fails loudly + latches for the day.
    if self_test.phase != SelfTestPhase::Idle
        && self_test.started_at.elapsed() > Duration::from_secs(SELF_TEST_TIMEOUT_SECS)
    {
        // No mark ever arrived: nothing was placed, so nothing failed. The
        // machinery was simply never exercised — say so without paging.
        if self_test.phase == SelfTestPhase::AwaitingMark {
            self_test.skip(today, "no_mark");
            return;
        }
        // C6 cleanup: cancel the outstanding self-test order so the filler
        // can never fill it after the state machine stopped watching.
        let outstanding = match &self_test.phase {
            SelfTestPhase::AwaitingEntryFill { order_id, sid }
            | SelfTestPhase::AwaitingCloseFill { order_id, sid } => Some((order_id.clone(), *sid)),
            _ => None,
        };
        // The owner stopped new trades while the entry was open (his stop
        // cancels it): the test was called off, it did not fail.
        let called_off = matches!(
            &self_test.phase,
            SelfTestPhase::AwaitingEntryFill { sid, .. }
                if ctx.owner.is_stopped()
                    && risk.net_lots_for_in_segment(*sid, ExchangeSegment::IdxI) == 0
        );
        if let Some((order_id, sid)) = outstanding {
            if let Err(err) = oms.cancel_order(&order_id).await {
                // Already terminal (e.g. filled just before the timeout) —
                // benign; the dangling-position check below still fires.
                debug!(?err, order_id = %order_id, "self-test timeout cancel refused");
            }
            book.sync_pending_paper_order(oms, &order_id, None);
            report_dangling_self_test_position(risk, sid, "timeout");
        }
        if called_off {
            self_test.skip_with(today, SKIP_OUTCOME_OWNER_STOP, SKIP_TEXT_OWNER_STOP);
            return;
        }
        self_test.fail(today, "timeout");
        return;
    }
    if !enabled
        || self_test.phase != SelfTestPhase::Idle
        || self_test.last_run_day == today
        || !self_test_window_ok(secs_of_day)
        || !oms.is_dry_run()
        || !ctx.calendar.is_trading_day_today()
    {
        return;
    }
    // Gate D (UTC-SAFETY, §28.7): the self-test places an ENTRY, so on a day
    // the feed-time alarm is on it is skipped, never failed. Seeds today from
    // the markers once a day (the drain may be gone). Cold.
    crate::trade_safety::ensure_seeded(ctx.safety, today);
    if ctx.safety.blocked_on(today).is_some() {
        self_test.skip_with(today, SKIP_OUTCOME_FEED_TIME, SKIP_TEXT_FEED_TIME);
        return;
    }
    if ctx.owner.is_stopped() {
        self_test.skip_with(today, SKIP_OUTCOME_OWNER_STOP, SKIP_TEXT_OWNER_STOP);
        return;
    }
    if !marks_available {
        // The mark channel is closed (no producer): arming would only wait out
        // the timeout. Skip once for the day instead.
        self_test.skip(today, "skipped_no_marks");
        return;
    }
    info!("paper self-test armed — waiting for the first Dhan mark to pick a sid");
    self_test.phase = SelfTestPhase::AwaitingMark;
    self_test.started_at = std::time::Instant::now();
}

/// Mark-arm half: the first usable mark picks the sid and places the entry
/// paper order (qty 1 unit, lot_size 1 → 1 lot). Returns the placed order id
/// so the caller can update `pending_paper` in O(1).
///
/// Cluster H4a (2026-11-28, owner: "always it shodu leb amrket roder"): a
/// MARKET order at price 0. Dhan converts an API MARKET order to a LIMIT with
/// market price protection; the paper filler fills it on the mark that placed
/// it (process_mark fills pending orders with that same mark).
async fn start_self_test_entry(
    oms: &mut OrderManagementSystem,
    self_test: &mut SelfTestState,
    sid: u64,
    _segment_code: u8,
) -> Option<String> {
    let request = PlaceOrderRequest {
        security_id: sid,
        exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Market,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 1,
        price: 0.0,
        trigger_price: 0.0,
        lot_size: 1,
        expiry_date: None,
    };
    match oms.place_order(request).await {
        Ok(order_id) => {
            info!(order_id = %order_id, security_id = sid, "paper self-test entry order placed");
            let placed = order_id.clone();
            self_test.phase = SelfTestPhase::AwaitingEntryFill { order_id, sid };
            Some(placed)
        }
        Err(err) => {
            warn!(
                ?err,
                security_id = sid,
                "paper self-test entry placement failed"
            );
            // Leave AwaitingMark; the timeout latches the day if it never
            // succeeds (a halted risk engine is irrelevant here — the
            // self-test bypasses check_order by design: it exercises the
            // OMS/fill chain, not the pre-trade gate).
            None
        }
    }
}

/// Fill-path half: advance the state machine when one of OUR self-test
/// orders fills. Returns the newly placed close order id (if any) so the
/// caller can update `pending_paper` in O(1).
async fn advance_self_test_on_fill(
    oms: &mut OrderManagementSystem,
    risk: &RiskEngine,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    filled_order_id: &str,
    paper_fill_enabled: bool,
) -> Option<String> {
    let today = ist_day_number(chrono::Utc::now().timestamp());
    match &self_test.phase {
        SelfTestPhase::AwaitingEntryFill { order_id, sid } if order_id == filled_order_id => {
            let sid = *sid;
            // IDX_I by the E4 self-test gate — see `report_dangling_self_test_position`.
            if risk.net_lots_for_in_segment(sid, ExchangeSegment::IdxI) == 0 {
                self_test.fail(today, "entry_fill_net_lots_zero");
                return None;
            }
            if !paper_fill_enabled {
                // Without the filler the close leg can never fill — end
                // honestly rather than dangle until timeout.
                self_test.fail(today, "paper_fill_disabled_mid_cycle");
                return None;
            }
            // Place the close (opposite side, same 1-lot size).
            let request = PlaceOrderRequest {
                security_id: sid,
                exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
                transaction_type: TransactionType::Sell,
                order_type: OrderType::Market,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 1,
                price: 0.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            };
            match oms.place_order(request).await {
                Ok(close_id) => {
                    info!(order_id = %close_id, security_id = sid, "paper self-test close order placed");
                    day_audit::note_placed(ctx, oms, &close_id);
                    let placed = close_id.clone();
                    self_test.phase = SelfTestPhase::AwaitingCloseFill {
                        order_id: close_id,
                        sid,
                    };
                    Some(placed)
                }
                Err(err) => {
                    warn!(?err, "paper self-test close placement failed");
                    // C6: the entry already FILLED (+1 lot) — a failed close
                    // placement leaves that position dangling for the rest
                    // of the day. Loud, never silent.
                    report_dangling_self_test_position(risk, sid, "close_placement_failed");
                    self_test.fail(today, "close_placement_failed");
                    None
                }
            }
        }
        SelfTestPhase::AwaitingCloseFill { order_id, sid } if order_id == filled_order_id => {
            let sid = *sid;
            // IDX_I by the E4 self-test gate — see `report_dangling_self_test_position`.
            let flat = risk.net_lots_for_in_segment(sid, ExchangeSegment::IdxI) == 0;
            let pnl_finite = risk.total_realized_pnl().is_finite();
            if flat && pnl_finite {
                info!(
                    security_id = sid,
                    realized_pnl = risk.total_realized_pnl(),
                    "paper self-test PASSED — order machinery verified end-to-end today \
                     (place → mark → fill → P&L → close → flat)"
                );
                metrics::counter!("tv_paper_selftest_total", "outcome" => "ok").increment(1);
                self_test.phase = SelfTestPhase::Idle;
                self_test.last_run_day = today;
            } else {
                self_test.fail(
                    today,
                    if flat {
                        "pnl_not_finite"
                    } else {
                        "close_fill_not_flat"
                    },
                );
            }
            None
        }
        _ => {
            let _ = (oms, ctx); // non-self-test fills need no advancement
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::SecretString;
    use tickvault_trading::oms::{OmsError, TokenProvider};

    fn local_reconcile(
        oms: &OrderManagementSystem,
        risk: &RiskEngine,
        mirror: &HashMap<(u64, ExchangeSegment), i64>,
        scratch: &mut ReconcileScratch,
    ) -> LocalReconcileReport {
        local_reconcile_with_baseline(oms, risk, mirror, None, scratch)
    }

    struct TestTokenProvider;
    impl TokenProvider for TestTokenProvider {
        fn get_access_token(&self) -> Result<SecretString, OmsError> {
            Ok(SecretString::from("test-token"))
        }
    }

    pub(super) fn make_oms() -> OrderManagementSystem {
        make_oms_with_rate(10)
    }

    fn make_oms_with_rate(per_second: u32) -> OrderManagementSystem {
        let api_client = OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        );
        OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(per_second),
            Box::new(TestTokenProvider),
            "100".to_owned(),
        )
    }

    fn make_risk() -> RiskEngine {
        RiskEngine::new(2.0, 100, 1_000_000.0)
    }

    /// Real boot config (unit tests run with cwd = the crate dir).
    fn load_test_config() -> Arc<ApplicationConfig> {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = if std::path::Path::new("config/base.toml").exists() {
            "config/base.toml"
        } else {
            "../../config/base.toml"
        };
        Arc::new(
            Figment::new()
                .merge(Toml::file(path))
                .extract()
                .expect("config/base.toml must parse"), // APPROVED: test
        )
    }

    /// A REAL RuntimeCtx (disabled notifier, real calendar, empty token
    /// handle) so tests drive the actual production arm bodies —
    /// `process_mark` / `handle_order_update_event` — never replicas.
    pub(super) fn make_ctx() -> RuntimeCtx {
        let config = load_test_config();
        let calendar = Arc::new(
            TradingCalendar::from_config(&config.trading).expect("calendar builds"), // APPROVED: test
        );
        RuntimeCtx {
            config,
            notifier: NotificationService::disabled(),
            calendar,
            marks_wanted: Arc::new(AtomicBool::new(false)),
            marks_dropped: Arc::new(AtomicU64::new(0)),
            token_handle: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            client_id: "100".to_string(),
            auth_notify: Arc::new(Notify::new()),
            leg_pnl_tx: None,
            live_fill_events: None,
            live_fill_positions: None,
            square_off: None,
            safety: crate::trade_safety::default_switch(),
            ban: crate::fno_ban::default_gate(),
            owner: crate::owner_trading::default_control(),
            safety_state_path: None,
        }
    }

    /// Orphan / wire-shaped OrderUpdate via serde defaults.
    fn wire_update(order_no: &str, traded_qty: i64, source: &str) -> OrderUpdate {
        let mut update: OrderUpdate =
            serde_json::from_str("{}").expect("OrderUpdate fields are serde-default"); // APPROVED: test
        update.exchange = "NSE".to_string();
        update.segment = "D".to_string();
        update.order_no = order_no.to_string();
        update.status = "TRADED".to_string();
        update.traded_qty = traded_qty;
        update.avg_traded_price = 123.45;
        update.source = source.to_string();
        update
    }

    async fn place_paper(
        oms: &mut OrderManagementSystem,
        sid: u64,
        side: TransactionType,
    ) -> String {
        oms.place_order(PlaceOrderRequest {
            security_id: sid,
            exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
            transaction_type: side,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 1,
            price: 100.0,
            trigger_price: 0.0,
            lot_size: 1,
            expiry_date: None,
        })
        .await
        .expect("paper placement never fails") // APPROVED: test
    }

    // -------------------------------------------------------------------
    // Mark forwarder (F9/F10) — hot-path gate semantics
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_mark_forward_skips_send_when_marks_wanted_false() {
        let (tx, mut rx) = mpsc::channel::<MarkUpdate>(4);
        let fwd = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(false)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        fwd.mark_forward(13, 0, 23_146.45);
        assert!(
            rx.try_recv().is_err(),
            "marks_wanted=false must skip the send entirely"
        );
        assert_eq!(
            fwd.dropped.load(Ordering::Relaxed),
            0,
            "a disarmed skip is not a DROP — counting it would make the \
             heartbeat report losses that never happened"
        );
    }

    #[tokio::test]
    async fn test_mark_forward_sends_when_armed() {
        let (tx, mut rx) = mpsc::channel::<MarkUpdate>(4);
        let fwd = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        fwd.mark_forward(13, 0, 23_146.45);
        let m = rx.try_recv().expect("armed forwarder must send"); // APPROVED: test
        assert_eq!(m.security_id, 13);
        assert_eq!(m.segment_code, 0);
        assert_eq!(
            fwd.dropped.load(Ordering::Relaxed),
            0,
            "an ACCEPTED mark must never be counted as dropped"
        );
    }

    /// L1 (fix-round 2026-07-14): renamed honestly — the drop-arm COUNTER
    /// increment was not assertable without a metrics recorder in this test
    /// process; what this pinned was the no-block / no-panic overflow
    /// contract.
    ///
    /// 2026-08-12: the drop is now ALSO recorded in a shared atomic that the
    /// reconcile heartbeat reads, so the count IS assertable — and asserted
    /// below. That is the whole point of the atomic: the Prometheus counter
    /// alone was invisible on this box (nothing scrapes `/metrics` in prod),
    /// so a full mark channel silently lost marks.
    #[tokio::test]
    async fn test_mark_forward_channel_full_counts_drops_and_never_blocks() {
        let (tx, _rx) = mpsc::channel::<MarkUpdate>(1);
        let fwd = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        // Fill the 1-slot channel, then overflow — must return immediately
        // (try_send), never block, never panic.
        fwd.mark_forward(13, 0, 1.0);
        fwd.mark_forward(13, 0, 2.0);
        fwd.mark_forward(13, 0, 3.0);
        assert_eq!(
            fwd.dropped.load(Ordering::Relaxed),
            2,
            "the 1-slot channel accepts one mark; the other two are drops \
             and must both be counted for the heartbeat to report them"
        );
    }

    /// The heartbeat reports a DELTA, so a persistent drop count must not
    /// re-report forever, and a later burst must still surface.
    #[test]
    fn test_report_marks_dropped_reports_delta_only() {
        let dropped = AtomicU64::new(0);
        let mut reported: u64 = 0;

        // Nothing dropped → nothing to report, watermark untouched.
        report_marks_dropped(&dropped, &mut reported);
        assert_eq!(reported, 0);

        // First burst → reported in full.
        dropped.store(7, Ordering::Relaxed);
        report_marks_dropped(&dropped, &mut reported);
        assert_eq!(reported, 7, "the whole first burst must be reported once");

        // Quiet heartbeat → watermark stays put (no re-report of the same 7).
        report_marks_dropped(&dropped, &mut reported);
        assert_eq!(reported, 7);

        // Second burst → only the NEW drops matter.
        dropped.store(10, Ordering::Relaxed);
        report_marks_dropped(&dropped, &mut reported);
        assert_eq!(reported, 10, "a later burst must still surface");
    }

    /// MarkUpdate stays a small Copy payload (the zero-alloc contract).
    ///
    /// The bound moved 16 → 24 on 2026-08-23 when `price` widened `f32` → `f64`
    /// (ITEM 11b): `u64 + u8 + f64` pads to 24. What this test protects is the
    /// CONTRACT — a `Copy` payload small enough to pass by value with no heap
    /// behind it — and that is intact; only the byte count moved, and it moved
    /// for a reason recorded at the field.
    ///
    /// The cost is measured, not waved through. The mark channel is bounded at
    /// `mark_channel_capacity` (default 8,192, config max 65,536), so 8 extra
    /// bytes per slot is +64 KiB at the default and +512 KiB at the ceiling —
    /// against a 32 GiB host, and against the alternative of narrowing every
    /// price to f32 and back on a path that is f64 at both ends.
    #[test]
    fn test_mark_update_is_copy_and_small() {
        fn assert_copy<T: Copy>() {}
        assert_copy::<MarkUpdate>();
        assert!(
            std::mem::size_of::<MarkUpdate>() <= 24,
            "MarkUpdate is {} bytes — it must stay a small by-value payload",
            std::mem::size_of::<MarkUpdate>()
        );
    }

    // -------------------------------------------------------------------
    // Fill application + tripwire (F1/F11)
    // -------------------------------------------------------------------

    #[test]
    fn test_apply_fill_reaches_risk_engine_net_lots_nonzero() {
        let mut risk = make_risk();
        let mut book = BookState::new();
        let fill = FillEvent {
            security_id: 13,
            segment_code: 0,
            fill_lots: 2,
            avg_price: 100.0,
            lot_size: 25,
            order_id: "PAPER-1".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk, &mut book, &fill, None));
        assert_eq!(risk.net_lots_for(13), 2, "fill must reach the risk engine");
        assert_eq!(book.mirror.get(&(13, ExchangeSegment::IdxI)), Some(&2));
    }

    /// 2026-10-30: `tv_risk_fills_recorded_total` moved from a label variable
    /// to one literal label per arm. Under the production recorder a PAPER-
    /// fill must count as `kind="paper"` and any other as `kind="live"`.
    #[test]
    fn test_apply_fill_counts_paper_and_live_under_their_literal_labels() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let mut risk = make_risk();
            let mut book = BookState::new();
            for (order_id, lots) in [("PAPER-1", 1), ("PAPER-2", 1), ("1234567", -1)] {
                let fill = FillEvent {
                    security_id: 13,
                    segment_code: 0,
                    fill_lots: lots,
                    avg_price: 100.0,
                    lot_size: 25,
                    order_id: order_id.to_owned(),
                    opens_order: true,
                };
                assert!(apply_fill(&mut risk, &mut book, &fill, None));
            }
        });
        let rendered = handle.render();
        assert!(
            rendered.contains("tv_risk_fills_recorded_total{kind=\"paper\"} 2"),
            "{rendered}"
        );
        assert!(
            rendered.contains("tv_risk_fills_recorded_total{kind=\"live\"} 1"),
            "{rendered}"
        );
    }
    /// I-P1-11 BITE TEST (2026-08-29): a long in one segment and a short in
    /// another, on the SAME numeric id, must not net.
    ///
    /// Until 2026-08-29 the second fill was DROPPED here — the position we
    /// actually held simply never reached the engine, which the engine's own
    /// `MAX_TRACKED_POSITIONS` doc forbids. It was dropped because both fills
    /// would otherwise have landed on `(27, IdxI)` and cancelled out. Now they
    /// land on their own composite rows, so both are recorded AND neither
    /// cancels the other.
    ///
    /// Revert `record_fill_in_segment` to `record_fill` here and this test
    /// fails on the `net_lots_for_in_segment` assertions: both rows read 0.
    #[test]
    fn a_long_and_a_short_on_one_id_in_two_segments_do_not_net() {
        let mut risk = make_risk();
        let mut book = BookState::new();
        let fill_a = FillEvent {
            security_id: 27,
            segment_code: 0, // IDX_I
            fill_lots: 1,
            avg_price: 100.0,
            lot_size: 1,
            order_id: "PAPER-1".to_string(),
            opens_order: true,
        };
        let fill_b = FillEvent {
            security_id: 27,
            segment_code: 1, // NSE_EQ — the FINNIFTY id=27 collision class
            fill_lots: -1,   // SHORT — nets to zero against fill_a if both share a row
            avg_price: 200.0,
            lot_size: 1,
            order_id: "PAPER-2".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk, &mut book, &fill_a, None));
        assert!(
            apply_fill(&mut risk, &mut book, &fill_b, None),
            "the divergent-segment leg is a position we ACTUALLY HOLD — it must \
             be recorded, not dropped"
        );
        assert_eq!(
            risk.net_lots_for_in_segment(27, ExchangeSegment::IdxI),
            1,
            "the IDX_I leg keeps its own long"
        );
        assert_eq!(
            risk.net_lots_for_in_segment(27, ExchangeSegment::NseEquity),
            -1,
            "the NSE_EQ leg keeps its own short — this reads 0 if the fills \
             collapse into one row"
        );
        assert_eq!(
            risk.net_lots_for_any_segment(27),
            0,
            "the BARE-SID sum is 0 — which is exactly why the reconcile's \
             bare-sid legs cannot see a cross-segment mis-booking, and why the \
             position limit must never be checked on this number"
        );
        assert!(
            book.tripwire_reported.contains(&27),
            "the collision is still REPORTED — disarming the refusal did not \
             disarm the signal"
        );
    }

    /// BITE TEST: a mark on segment B must not fill a paper order placed on
    /// segment A, because `synthesize_paper_fill` stamps the fill with the
    /// MARK's segment and would book the position to the wrong composite row.
    ///
    /// Since audit M7 (2026-10-04) `ManagedOrder` records its segment and
    /// `pending_paper` is keyed on `(security_id, segment)`, so the KEY keeps
    /// this path shut. The sid is deliberately NOT pre-observed on any segment:
    /// the old `segment_matches_first_seen` gate relied on that observation,
    /// and the key must hold without it. Key `pending_paper` on the bare sid
    /// again and this test fails: the NSE_EQ mark fills the IDX_I order.
    #[tokio::test]
    async fn a_mark_on_another_segment_must_not_fill_a_pending_paper_order() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();

        let order_id = oms
            .place_order(PlaceOrderRequest {
                security_id: 27,
                exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 1,
                price: 500.0, // marketable at the 500 mark (Cluster H3: a LIMIT fills only at its price)
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            })
            .await
            .expect("paper placement never fails"); // APPROVED: test
        book.rebuild_pending_paper(&oms);
        assert!(book.has_pending_paper(27, ExchangeSegment::IdxI));
        assert!(
            !book.has_pending_paper(27, ExchangeSegment::NseEquity),
            "the pending index is per composite instrument"
        );

        // A mark for the SAME numeric id on a DIFFERENT segment.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 27,
                segment_code: 1, // NSE_EQ — the documented id=27 collision class
                price: 500.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(
            oms.order(&order_id).map(|o| o.traded_qty),
            Some(0),
            "an NSE_EQ mark must NOT fill an IDX_I order"
        );
        assert_eq!(
            risk.net_lots_for_any_segment(27),
            0,
            "and no position may be booked on any segment"
        );

        // The order's OWN segment still fills it — the key blocks the wrong
        // segment, it does not break the right one.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 27,
                segment_code: 0,
                price: 500.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(
            risk.net_lots_for_in_segment(27, ExchangeSegment::IdxI),
            1,
            "the matching segment fills normally"
        );
    }

    #[test]
    fn test_unknown_segment_never_poisons_first_seen() {
        let mut book = BookState::new();
        book.observe_segment(13, SEGMENT_CODE_UNKNOWN);
        assert!(
            !book.tripwire.contains_key(&13),
            "an unknown code must not become the first-seen segment"
        );
        book.observe_segment(13, 0);
        assert_eq!(book.tripwire.get(&13), Some(&0));
    }

    // -------------------------------------------------------------------
    // Paper fill synthesis (F20/F12)
    // -------------------------------------------------------------------

    fn make_paper_order(order_id: &str, side: TransactionType) -> ManagedOrder {
        ManagedOrder {
            order_id: order_id.to_string(),
            correlation_id: "corr".to_string(),
            security_id: 13,
            exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
            transaction_type: side,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 1,
            price: 100.0,
            trigger_price: 0.0,
            status: tickvault_common::order_types::OrderStatus::Confirmed,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 1,
            created_at_us: 0,
            updated_at_us: 0,
            needs_reconciliation: false,
            modification_count: 0,
        }
    }

    #[test]
    fn test_paper_fill_deferred_until_finite_positive_mark() {
        let order = make_paper_order("PAPER-1", TransactionType::Buy);
        assert!(synthesize_paper_fill(&order, 0.0, 0).is_none());
        assert!(synthesize_paper_fill(&order, -1.0, 0).is_none());
        assert!(synthesize_paper_fill(&order, f64::NAN, 0).is_none());
        assert!(synthesize_paper_fill(&order, f64::INFINITY, 0).is_none());
        let update = synthesize_paper_fill(&order, 101.5, 0).expect("finite>0 fills"); // APPROVED: test
        assert_eq!(update.status, "TRADED");
        assert_eq!(update.traded_qty, 1);
        assert!((update.avg_traded_price - 101.5).abs() < f64::EPSILON);
        assert_eq!(update.source, "P", "synthetic fills are our own orders");
        assert_eq!(update.txn_type, "B");
    }

    #[tokio::test]
    async fn test_terminal_order_never_refilled() {
        let mut oms = make_oms();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        let first = oms.handle_order_update(&synthetic).ok().flatten();
        assert!(first.is_some(), "first fill applies");
        // The order is now terminal Traded → active_orders() excludes it
        // (the filler's candidate set), and a re-route is refused by the
        // state machine (terminal has no outgoing transitions).
        assert!(oms.active_orders().is_empty(), "terminal never re-listed");
        let refill = oms.handle_order_update(&synthetic);
        assert!(
            !matches!(refill, Ok(Some(_))),
            "a terminal order must never fill twice"
        );
    }

    // -------------------------------------------------------------------
    // Local reconcile invariant (F14)
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_local_reconcile_invariant_holds_and_diverges() {
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        // A real tracked order + its fill so BOTH legs (mirror + order fold)
        // hold on the clean path.
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        let fill = oms
            .handle_order_update(&synthetic)
            .ok()
            .flatten()
            .expect("fill event"); // APPROVED: test
        assert!(apply_fill(&mut risk, &mut book, &fill, None));
        let ok = local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default());
        assert_eq!(ok.sids_checked, 1);
        assert_eq!(ok.divergences, 0, "mirror==net_lots after a clean fill");
        assert_eq!(ok.order_fold_divergences, 0, "order fold matches too");
        // Poison the mirror → the mirror leg must flag it.
        book.mirror.insert((13, ExchangeSegment::IdxI), 99);
        let bad = local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default());
        assert_eq!(bad.divergences, 1, "a poisoned mirror must be flagged");
    }

    /// Audit PR18 (plan row 213): the reconcile's working sets are kept
    /// between runs. A reused scratch gives the same verdict as a fresh one,
    /// carries nothing over from the previous run, and keeps its capacity,
    /// so a later run over a book no larger allocates nothing.
    #[tokio::test]
    async fn test_local_reconcile_reuses_its_working_sets_between_runs() {
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        for sid in [13_u64, 25, 51] {
            let order_id = place_paper(&mut oms, sid, TransactionType::Buy).await;
            let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
            let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
            let fill = oms
                .handle_order_update(&synthetic)
                .ok()
                .flatten()
                .expect("fill event"); // APPROVED: test
            assert!(apply_fill(&mut risk, &mut book, &fill, None));
        }
        let mut scratch = ReconcileScratch::default();
        let first = local_reconcile(&oms, &risk, &book.mirror, &mut scratch);
        let keys_capacity = scratch.keys.capacity();
        let folded_capacity = scratch.folded.capacity();
        assert_eq!(first.sids_checked, 3);
        assert_eq!(first.divergences + first.order_fold_divergences, 0);

        // A divergence in one run must not leak into the next.
        book.mirror.insert((13, ExchangeSegment::IdxI), 99);
        let poisoned = local_reconcile(&oms, &risk, &book.mirror, &mut scratch);
        assert_eq!(poisoned.divergences, 1);
        book.mirror.insert((13, ExchangeSegment::IdxI), 1);
        let again = local_reconcile(&oms, &risk, &book.mirror, &mut scratch);
        assert_eq!(
            again, first,
            "a reused scratch gives the fresh-scratch verdict"
        );
        assert_eq!(
            again,
            local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default())
        );
        assert_eq!(scratch.keys.capacity(), keys_capacity, "kept, not regrown");
        assert_eq!(
            scratch.folded.capacity(),
            folded_capacity,
            "kept, not regrown"
        );

        // The daily reset empties the book and its scratch.
        book.clear();
        assert!(book.reconcile_scratch.keys.is_empty());
        assert!(book.reconcile_scratch.folded.is_empty());
    }

    /// Audit M7 (2026-10-04): a fill booked to the WRONG segment of the same
    /// numeric id is now a divergence. The order is placed on IDX_I; its fill
    /// arrives stamped NSE_EQ, so risk and the mirror book it to `(13, NSE_EQ)`.
    /// The order fold puts it on `(13, IDX_I)`, so both rows disagree.
    ///
    /// The old bare-sid reconcile summed every segment of id 13 on both sides
    /// (1 == 1) and reported zero divergences; key the order fold on the bare
    /// sid again and this test fails.
    #[tokio::test]
    async fn test_local_reconcile_catches_a_fill_booked_to_the_wrong_segment() {
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        assert_eq!(order.exchange_segment, ExchangeSegment::IdxI);
        // Segment code 1 = NSE_EQ: Wave 42 OMS hardening refuses to let a
        // mismatched wire segment overwrite the order's authoritative segment.
        let synthetic = synthesize_paper_fill(&order, 100.0, 1).expect("fill"); // APPROVED: test
        let mut fill = oms
            .handle_order_update(&synthetic)
            .ok()
            .flatten()
            .expect("fill event"); // APPROVED: test
        assert_eq!(
            fill.segment_code,
            ExchangeSegment::IdxI.binary_code(),
            "OMS preserves authoritative order segment against mismatched wire segment"
        );
        // Simulate downstream mis-booking to NSE_EQ (code 1) so local_reconcile's
        // order-fold detector is exercised end-to-end.
        fill.segment_code = ExchangeSegment::NseEquity.binary_code();
        assert!(apply_fill(&mut risk, &mut book, &fill, None));
        assert_eq!(
            risk.net_lots_for_in_segment(13, ExchangeSegment::NseEquity),
            1,
            "the fill is booked where its segment says"
        );
        let report = local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default());
        assert_eq!(
            report.divergences, 0,
            "mirror and risk move together, so leg 1 agrees"
        );
        assert_eq!(
            report.order_fold_divergences, 2,
            "the order's IDX_I row and the fill's NSE_EQ row both disagree"
        );
    }

    /// C7 second leg: a fill LOST between the engine and `record_fill` (the
    /// broadcast-lag drop shape — mirror and risk stay consistent at 0) is
    /// caught by the per-order traded_qty fold, which the mirror leg
    /// structurally cannot see.
    #[tokio::test]
    async fn test_local_reconcile_order_fold_catches_lost_fill() {
        let mut oms = make_oms();
        let risk = make_risk();
        let book = BookState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        // The engine records the fill on the ORDER — but the FillEvent is
        // "lost" (never applied to risk/mirror), as in a lagged drop.
        let _lost = oms
            .handle_order_update(&synthetic)
            .ok()
            .flatten()
            .expect("fill event produced then dropped"); // APPROVED: test
        let report = local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default());
        assert_eq!(
            report.divergences, 0,
            "mirror leg CANNOT see a lost fill (both sides 0)"
        );
        assert_eq!(
            report.order_fold_divergences, 1,
            "the order-fold leg MUST flag the lost fill for a tracked order"
        );
    }

    /// PR14: the order-update channel holds about 7 minutes of events at the
    /// 10-a-second order limit, and the REST stack sizes the channel from
    /// the constant rather than a literal.
    #[test]
    fn order_update_broadcast_capacity_is_4096() {
        assert_eq!(
            tickvault_common::constants::ORDER_UPDATE_BROADCAST_CAPACITY,
            4_096
        );
        let stack =
            tickvault_common::source_scan::production_region(include_str!("dhan_rest_stack.rs"))
                .expect("dhan_rest_stack.rs keeps its test module"); // APPROVED: test
        assert!(
            stack.contains("tickvault_common::constants::ORDER_UPDATE_BROADCAST_CAPACITY"),
            "the order-runtime channel must be sized by ORDER_UPDATE_BROADCAST_CAPACITY"
        );
        assert!(
            !stack.contains("OrderUpdate>(256)"),
            "the 256-slot literal is back on the order-runtime channel"
        );
    }

    /// PR14: a lagged receiver runs the reconcile at once, inside the
    /// `Lagged` arm, before the `Closed` arm.
    #[test]
    fn lag_triggers_reconcile() {
        let src =
            tickvault_common::source_scan::production_region(include_str!("order_runtime.rs"))
                .expect("order_runtime.rs keeps its test module"); // APPROVED: test
        let lagged = src
            .find("Err(broadcast::error::RecvError::Lagged(skipped)) => {")
            .expect("the Lagged arm exists"); // APPROVED: test
        let closed = src[lagged..]
            .find("Err(broadcast::error::RecvError::Closed) => {")
            .map(|i| lagged + i)
            .expect("the Closed arm follows the Lagged arm"); // APPROVED: test
        assert!(
            src[lagged..closed].contains("run_reconcile_cycle(&mut oms, &risk, &mut book).await;"),
            "the Lagged arm no longer runs the reconcile; a skipped fill would wait \
             for the next heartbeat"
        );
    }

    /// The reconcile the `Lagged` arm runs flags a fill the risk book never
    /// received, in paper mode.
    #[tokio::test]
    async fn lag_reconcile_flags_a_skipped_fill() {
        let mut oms = make_oms();
        let risk = make_risk();
        let mut book = BookState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        let _skipped = oms.handle_order_update(&synthetic);
        let before = local_reconcile(&oms, &risk, &book.mirror, &mut ReconcileScratch::default());
        assert_eq!(before.order_fold_divergences, 1);
        // Must not panic, and runs the paper (local) arm.
        run_reconcile_cycle(&mut oms, &risk, &mut book).await;
    }

    /// Property-style sweep: random signed fill sequences keep the mirror
    /// equal to the risk engine's net lots (prop_fill_mirror_matches_risk_net_lots).
    #[test]
    fn prop_fill_mirror_matches_risk_net_lots() {
        // Deterministic pseudo-random walk (no proptest dep in app crate):
        // an LCG drives sid/side/lots choices across 1,000 fills.
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..1_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let sid = 10 + (state >> 33) % 7;
            let lots = ((state >> 12) % 5) as i32 + 1;
            let signed = if state & 1 == 0 { lots } else { -lots };
            let fill = FillEvent {
                security_id: sid,
                segment_code: 0,
                fill_lots: signed,
                avg_price: 100.0 + (state % 100) as f64,
                lot_size: 25,
                order_id: "PAPER-x".to_string(),
                opens_order: true,
            };
            assert!(apply_fill(&mut risk, &mut book, &fill, None));
        }
        // Leg 1 only: this synthetic walk applies fills WITHOUT tracked
        // orders, so the order-fold leg legitimately diverges (empty book
        // vs positions) — it is asserted by its own dedicated test above.
        let report = local_reconcile(
            &make_oms(),
            &risk,
            &book.mirror,
            &mut ReconcileScratch::default(),
        );
        assert_eq!(
            report.divergences, 0,
            "after any fill sequence the mirror must equal risk net_lots"
        );
    }

    // -------------------------------------------------------------------
    // Reset atomicity (F16) + marks gate republish
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_daily_reset_clears_book_mirror_tripwire_flag_atomically() {
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let marks_wanted = Arc::new(AtomicBool::new(true));
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        if let Ok(Some(fill)) = oms.handle_order_update(&synthetic) {
            apply_fill(&mut risk, &mut book, &fill, None);
        }
        assert_eq!(risk.net_lots_for(13), 1);
        assert!(!book.mirror.is_empty());
        assert!(!book.tripwire.is_empty());
        // M7 (fix-round 2026-07-14): drive the PRODUCTION reset fn — the
        // same body arm-4 calls — never a re-enactment.
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        perform_daily_reset(
            &mut risk,
            &mut oms,
            &mut book,
            &mut self_test,
            &marks_wanted,
        );
        assert_eq!(risk.net_lots_for(13), 0);
        assert!(book.mirror.is_empty());
        assert!(book.tripwire.is_empty());
        assert!(book.pending_paper.is_empty());
        assert!(book.tripwire_reported.is_empty());
        assert!(oms.all_orders().is_empty());
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        assert!(!marks_wanted.load(Ordering::Acquire));
    }

    /// E1: the reset-epoch gate — the same-day 16:00 fire AND the new-day
    /// catch-up (a process suspended across [16:00, midnight) resets on its
    /// first tick of the new day; day-1 halt/positions never carry).
    #[test]
    fn test_reset_epoch_same_day_fire_and_new_day_catch_up() {
        // Before 16:00 the epoch is YESTERDAY's boundary; at/after, today's.
        assert_eq!(reset_epoch(DAILY_RESET_SECS_OF_DAY_IST - 1, 100), 99);
        assert_eq!(reset_epoch(DAILY_RESET_SECS_OF_DAY_IST, 100), 100);
        assert_eq!(reset_epoch(23 * 3600, 100), 100);
        // Normal day flow: reset at day-100 16:00 (epoch 100); overnight +
        // next morning stay epoch 100 (no double reset); day-101 16:00 → 101.
        assert_eq!(reset_epoch(6 * 3600, 101), 100);
        assert_eq!(reset_epoch(DAILY_RESET_SECS_OF_DAY_IST, 101), 101);
        // E1 suspend shape: last reset epoch 99 (day-99 16:00); the process
        // sleeps through day-100's 16:00; first tick day-101 06:00 → epoch
        // 100 > 99 → the catch-up arm fires BEFORE the session, never after.
        assert!(reset_epoch(6 * 3600, 101) > 99);
    }

    #[tokio::test]
    async fn test_republish_marks_wanted_tracks_book_state() {
        let mut oms = make_oms();
        let risk = make_risk();
        let self_test = SelfTestState::new();
        let flag = Arc::new(AtomicBool::new(false));
        republish_marks_wanted(&flag, &oms, &risk, &self_test);
        assert!(!flag.load(Ordering::Acquire), "empty book wants no marks");
        let _ = place_paper(&mut oms, 13, TransactionType::Buy).await;
        republish_marks_wanted(&flag, &oms, &risk, &self_test);
        assert!(
            flag.load(Ordering::Acquire),
            "a pending paper order arms the marks gate"
        );
    }

    // -------------------------------------------------------------------
    // Self-test gates (F17) + time helpers
    // -------------------------------------------------------------------

    /// L6 (fix-round 2026-07-14): renamed honestly — this pins the PURE
    /// time-of-day window only; the calendar/holiday gate lives in
    /// drive_self_test_timers (`ctx.calendar.is_trading_day_today()`,
    /// source-visible) and cannot be driven deterministically from a test
    /// running on an arbitrary real day.
    #[test]
    fn test_selftest_window_gate_boundaries() {
        // Window gate is pure: [09:20, 15:00) IST.
        assert!(!self_test_window_ok(9 * 3600)); // 09:00 — pre-window
        assert!(!self_test_window_ok(9 * 3600 + 19 * 60)); // 09:19
        assert!(self_test_window_ok(SELF_TEST_WINDOW_START_SECS_OF_DAY_IST));
        assert!(self_test_window_ok(12 * 3600));
        assert!(!self_test_window_ok(SELF_TEST_WINDOW_END_SECS_OF_DAY_IST)); // 15:00
        assert!(!self_test_window_ok(15 * 3600 + 30 * 60));
    }

    #[test]
    fn test_selftest_single_cycle_latched() {
        // fail() latches (no retry storm); the SUCCESS-path latch is driven
        // through the production advance path by
        // test_selftest_full_cycle_via_production_advance_latches_day (M6).
        let mut st = SelfTestState::new();
        let today = 20_000_i64;
        st.phase = SelfTestPhase::AwaitingMark;
        st.fail(today, "timeout");
        assert_eq!(st.phase, SelfTestPhase::Idle);
        assert_eq!(st.last_run_day, today);
    }

    /// M6 (fix-round 2026-07-14): the full self-test cycle through the
    /// PRODUCTION advance path — arm → index-spot mark picks the sid +
    /// places entry → entry fills → close placed → next mark fills the
    /// close → flat + PASSED + the day latches; a second arming attempt is
    /// refused by the latch (deterministic: the latch gate precedes the
    /// calendar gate in drive_self_test_timers).
    #[tokio::test]
    async fn test_selftest_full_cycle_via_production_advance_latches_day() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark; // the arm step
        self_test.started_at = std::time::Instant::now();
        // First INDEX-SPOT mark: picks the sid, places + fills the entry,
        // places the close (all through the real arm-2 body).
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 100.0,
            },
            true,
            None,
        )
        .await;
        assert!(
            matches!(self_test.phase, SelfTestPhase::AwaitingCloseFill { .. }),
            "entry must fill and the close must be placed, got {:?}",
            self_test.phase
        );
        assert_eq!(risk.net_lots_for(13), 1, "entry fill opened 1 lot");
        // Second mark fills the close → flat → PASSED → day latched.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 101.0,
            },
            true,
            None,
        )
        .await;
        let today = ist_day_number(chrono::Utc::now().timestamp());
        assert_eq!(self_test.phase, SelfTestPhase::Idle, "cycle completed");
        assert_eq!(
            self_test.last_run_day, today,
            "the SUCCESS path must latch the day"
        );
        assert_eq!(risk.net_lots_for(13), 0, "flat after the close fill");
        assert!(risk.total_realized_pnl().is_finite());
        // The once-per-day latch refuses a second run (latch gate fires
        // before the calendar gate — deterministic on any test day).
        drive_self_test_timers(
            &mut self_test,
            &ctx,
            &mut oms,
            &risk,
            &mut book,
            SELF_TEST_WINDOW_START_SECS_OF_DAY_IST,
            today,
            SelfTestGates {
                enabled: true,
                marks_available: true,
            },
        )
        .await;
        assert_eq!(
            self_test.phase,
            SelfTestPhase::Idle,
            "a second same-day run must be refused by the latch"
        );
    }

    /// Cluster H4a: the self-test sends MARKET orders only, entry and close,
    /// each at price 0 (Dhan converts MARKET to LIMIT with price protection).
    #[tokio::test]
    async fn test_selftest_entry_and_close_are_market_orders() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 23146.45,
            },
            true,
            None,
        )
        .await;
        assert!(
            matches!(self_test.phase, SelfTestPhase::AwaitingCloseFill { .. }),
            "got {:?}",
            self_test.phase
        );
        let orders = oms.all_orders();
        assert_eq!(orders.len(), 2, "entry + close");
        for order in orders.values() {
            assert_eq!(order.order_type, OrderType::Market, "no LIMIT order");
            assert_eq!(order.price, 0.0, "a MARKET order carries price 0");
        }
        let sides: Vec<TransactionType> = orders.values().map(|o| o.transaction_type).collect();
        assert!(sides.contains(&TransactionType::Buy) && sides.contains(&TransactionType::Sell));
    }

    /// Cluster H3: a paper LIMIT fills only once the mark reaches its price —
    /// a BUY at or below, a SELL at or above; other types fill at any mark.
    #[test]
    fn test_paper_limit_reached_buy_and_sell() {
        let mut buy = make_paper_order("PAPER-1", TransactionType::Buy);
        buy.order_type = OrderType::Limit;
        buy.price = 100.0;
        assert!(paper_limit_reached(&buy, 100.0), "at the limit");
        assert!(paper_limit_reached(&buy, 99.95), "below the limit");
        assert!(
            !paper_limit_reached(&buy, 100.05),
            "above a BUY limit rests"
        );
        let mut sell = make_paper_order("PAPER-2", TransactionType::Sell);
        sell.order_type = OrderType::Limit;
        sell.price = 100.0;
        assert!(paper_limit_reached(&sell, 100.0));
        assert!(paper_limit_reached(&sell, 100.05));
        assert!(
            !paper_limit_reached(&sell, 99.95),
            "below a SELL limit rests"
        );
        let mut stop = make_paper_order("PAPER-3", TransactionType::Buy);
        stop.order_type = OrderType::StopLoss;
        stop.price = 100.0;
        assert!(
            paper_limit_reached(&stop, 150.0),
            "non-LIMIT types keep the old rule"
        );
    }

    /// Cluster H3: a paper BUY LIMIT rests while the mark is above its price
    /// and fills (at the mark) once the mark comes down to it.
    #[tokio::test]
    async fn test_paper_limit_buy_rests_until_the_mark_reaches_it() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await; // LIMIT at 100
        book.rebuild_pending_paper(&oms);
        let mark = |price| MarkUpdate {
            security_id: 13,
            segment_code: 0,
            price,
        };
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(101.0),
            true,
            None,
        )
        .await;
        assert_eq!(
            oms.order(&order_id).map(|o| o.traded_qty),
            Some(0),
            "rests above its limit"
        );
        assert!(
            book.has_pending_paper(13, ExchangeSegment::IdxI),
            "still pending"
        );
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(99.5),
            true,
            None,
        )
        .await;
        let order = oms.order(&order_id).expect("order");
        assert_eq!(order.traded_qty, 1, "fills once the mark reaches the limit");
        assert!((order.avg_traded_price - 99.5).abs() < 1e-9, "at the mark");
    }

    /// The self-test still passes when the index falls between the entry fill
    /// and the close (the close is a MARKET order, it fills at any mark).
    #[tokio::test]
    async fn test_selftest_passes_when_the_index_falls_before_the_close() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        let mark = |price| MarkUpdate {
            security_id: 13,
            segment_code: 0,
            price,
        };
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(100.0),
            true,
            None,
        )
        .await;
        assert!(matches!(
            self_test.phase,
            SelfTestPhase::AwaitingCloseFill { .. }
        ));
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(95.0),
            true,
            None,
        )
        .await;
        assert_eq!(
            self_test.phase,
            SelfTestPhase::Idle,
            "the close filled on a 5% fall"
        );
        assert_eq!(risk.net_lots_for(13), 0, "flat");
    }

    #[test]
    fn test_paper_order_type_label_names_every_order_type() {
        assert_eq!(paper_order_type_label(OrderType::Limit), "LMT");
        assert_eq!(paper_order_type_label(OrderType::Market), "MKT");
        assert_eq!(paper_order_type_label(OrderType::StopLoss), "SL");
        assert_eq!(paper_order_type_label(OrderType::StopLossMarket), "SLM");
        let fill =
            synthesize_paper_fill(&make_paper_order("PAPER-1", TransactionType::Buy), 101.0, 0)
                .expect("a positive mark fills");
        assert_eq!(
            fill.order_type, "LMT",
            "the paper fill names the order's own type"
        );
    }

    /// E4: the self-test sid pick ignores NON-index marks (a far-month
    /// future with minutes of legitimate silence would false-FAIL the day).
    #[tokio::test]
    async fn test_selftest_sid_pick_requires_index_spot_mark() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        // An NSE_FNO mark (segment 2) must NOT start the cycle.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 49_081,
                segment_code: 2,
                price: 400.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(
            self_test.phase,
            SelfTestPhase::AwaitingMark,
            "a non-index mark must not pick the self-test sid (E4)"
        );
    }

    /// UTC-SAFETY gate D, mark half: the alarm fired after the cycle armed.
    /// The first index mark places no entry; the day is skipped (Idle,
    /// latched), never failed; the mark is still applied below.
    #[tokio::test]
    async fn test_gate_d_mark_arm_skips_after_arming() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        let today = crate::trade_safety::ist_day_now();
        ctx.safety.engage(today, crate::trade_safety::CAUSE_A);
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: ExchangeSegment::IdxI.binary_code(),
                price: 23_000.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle, "skipped, not placed");
        assert_eq!(self_test.last_run_day, today, "latched for the day");
        assert_eq!(oms.active_order_count(), 0, "no entry placed");
    }

    /// Without the alarm the same mark places the self-test entry (the gate
    /// is the only difference); an alarm that fires once the entry is placed
    /// does not stop the cycle: the next mark fills its close (an exit), the
    /// book is flat, and the day latches as a pass, never a failure.
    #[tokio::test]
    async fn test_gate_d_inflight_self_test_finishes() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        let mark = |price: f64| MarkUpdate {
            security_id: 13,
            segment_code: ExchangeSegment::IdxI.binary_code(),
            price,
        };
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(100.0),
            true,
            None,
        )
        .await;
        assert!(
            matches!(self_test.phase, SelfTestPhase::AwaitingCloseFill { .. }),
            "the entry filled and the close is placed: {:?}",
            self_test.phase
        );
        assert_eq!(risk.net_lots_for(13), 1);
        // The alarm fires now; the close is an exit and still goes out.
        let today = crate::trade_safety::ist_day_now();
        ctx.safety.engage(today, crate::trade_safety::CAUSE_B);
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            mark(101.0),
            true,
            None,
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle, "the cycle completed");
        assert_eq!(self_test.last_run_day, today, "latched as a pass");
        assert_eq!(risk.net_lots_for(13), 0, "flat after the close fill");
    }

    /// A gate-D skip is a skip: the counter label and the day latch, and the
    /// state never fails (no OMS-GAP-06 failure line).
    #[test]
    fn test_gate_d_not_counted_failed() {
        let mut st = SelfTestState::new();
        st.phase = SelfTestPhase::AwaitingMark;
        st.skip_with(42, SKIP_OUTCOME_FEED_TIME, SKIP_TEXT_FEED_TIME);
        assert_eq!(st.phase, SelfTestPhase::Idle);
        assert_eq!(st.last_run_day, 42);
        // The no-mark skip keeps its own text.
        st.skip(43, "no_mark");
        assert_eq!(st.last_run_day, 43);
    }

    #[test]
    fn test_reconcile_window_and_time_helpers() {
        assert!(!reconcile_window_ok(8 * 3600)); // 08:00 — closed
        assert!(reconcile_window_ok(TICK_PERSIST_START_SECS_OF_DAY_IST)); // 09:00
        assert!(reconcile_window_ok(15 * 3600 + 34 * 60)); // 15:34
        assert!(!reconcile_window_ok(RECONCILE_WINDOW_END_SECS_OF_DAY_IST)); // 15:35
        // ist helpers: epoch 0 UTC = 05:30 IST, day 0.
        assert_eq!(ist_secs_of_day(0), 19_800);
        assert_eq!(ist_day_number(0), 0);
        // L2 (fix-round 2026-07-14): EXACT values — t is a UTC-midnight
        // instant (1_784_073_600 = 20_649 × 86_400), so IST secs-of-day is
        // exactly the 05:30 offset and the IST day ordinal is 20_649.
        let t = 1_784_073_600_i64;
        assert_eq!(ist_secs_of_day(t), 19_800);
        assert_eq!(ist_day_number(t), 20_649);
    }

    #[test]
    fn test_close_sweep_due_skips_non_trading_day() {
        let in_window = CLOSE_SWEEP_START_SECS_OF_DAY_IST; // 15:30:00 IST (Wave-19A pinned)
        assert_eq!(in_window, 15 * 3600 + 30 * 60);
        // In-window, un-latched, trading day → the sweep fires.
        assert!(close_sweep_due(in_window, 100, i64::MIN, true));
        // NON-trading day (weekend/holiday) → NEVER fires, even in-window
        // with the once-per-day latch un-armed (the 2026-07-17 audit gap).
        assert!(!close_sweep_due(in_window, 100, i64::MIN, false));
        assert!(!close_sweep_due(in_window + 60, 100, 99, false));
        // Already swept today → latched off.
        assert!(!close_sweep_due(in_window, 100, 100, true));
        // Outside [15:30, 16:00) IST → not due.
        assert!(!close_sweep_due(in_window - 1, 100, i64::MIN, true));
        assert!(!close_sweep_due(
            DAILY_RESET_SECS_OF_DAY_IST,
            100,
            i64::MIN,
            true
        ));
    }

    // -------------------------------------------------------------------
    // Source filter (F18) — the consumer-boundary semantics
    // -------------------------------------------------------------------

    #[test]
    fn test_source_n_filtered_empty_tolerated() {
        // M3 (fix-round 2026-07-14): the PRODUCTION predicate — the exact fn
        // handle_order_update_event calls — never a replica.
        assert!(
            !is_foreign_source(""),
            "empty Source tolerated (serde default)"
        );
        assert!(!is_foreign_source("P"), "API-sourced events consumed");
        assert!(is_foreign_source("N"), "manual Dhan-app events filtered");
        assert!(is_foreign_source("X"), "unknown sources filtered");
    }

    /// M3 discriminating half: a Source=N fill for a TRACKED order must
    /// leave the book untouched THROUGH the real arm-1 body; the identical
    /// P-sourced update fills — deleting the production filter fails this.
    #[tokio::test]
    async fn test_source_n_update_for_tracked_order_never_fills() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        book.rebuild_pending_paper(&oms);
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let mut update = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        update.source = "N".to_string();
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &update,
            true,
        )
        .await;
        assert_eq!(risk.net_lots_for(13), 0, "Source=N must never fill");
        assert_eq!(oms.order(&order_id).map(|o| o.traded_qty), Some(0));
        // The identical event with Source=P DOES fill (discriminating arm).
        update.source = "P".to_string();
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &update,
            true,
        )
        .await;
        assert_eq!(risk.net_lots_for(13), 1, "Source=P must fill");
    }

    /// M5 (F3 loudness path): an orphan fill-carrying update through the
    /// real arm-1 body is tolerated — no panic, no position, book unchanged
    /// (the warn + counter emission sits on this exact branch; asserting
    /// the counter needs a metrics recorder the test process does not
    /// install — state assertions + the S3-sanitized log id cover the rest).
    #[tokio::test]
    async fn test_orphan_fill_update_tolerated_book_unchanged() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        // Multi-KB hostile order_no exercises the S3 log_safe_id path too.
        let hostile_id = format!("GHOST-{}\u{202e}{}", "A".repeat(4096), "\u{0007}");
        let update = wire_update(&hostile_id, 75, "P");
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &update,
            true,
        )
        .await;
        assert_eq!(risk.position_security_ids().count(), 0, "no position");
        assert!(book.mirror.is_empty(), "mirror untouched");
        assert!(oms.all_orders().is_empty(), "orphan never tracked");
    }

    /// LF-6b review round 3, finding 3: order rate-limit refusals page once
    /// per episode. A refusal every second for a minute is one episode (one
    /// page); a refusal after 60 s of quiet, or after the clock stepped back,
    /// starts a new one.
    #[test]
    fn test_regression_rate_limit_refusal_starts_episode_pages_once_per_episode() {
        let last = AtomicI64::new(i64::MIN);
        let t0 = 1_800_000_000;
        assert!(
            rate_limit_refusal_starts_episode(&last, t0),
            "first refusal pages"
        );
        let pages = (1..=300)
            .filter(|s| rate_limit_refusal_starts_episode(&last, t0 + s))
            .count();
        assert_eq!(
            pages, 0,
            "a refusal every second for 5 minutes is one episode"
        );
        assert!(!rate_limit_refusal_starts_episode(&last, t0 + 359));
        assert!(
            rate_limit_refusal_starts_episode(&last, t0 + 359 + RATE_LIMIT_PAGE_EPISODE_GAP_SECS),
            "60 s of quiet ends the episode"
        );
        assert!(
            rate_limit_refusal_starts_episode(&last, t0),
            "a clock step back pages"
        );
    }

    /// M4: exercises every NotifierAlertSink arm (all paged + log-sink-only
    /// OmsAlert variants and RiskHalt) through the production sink AND asserts
    /// the exact `NotificationEvent` payloads produced by its pure mappers.
    #[test]
    fn test_alert_sink_event_mapping() {
        assert!(matches!(
            notifier_event_for_oms_alert(
                OmsAlert::OrderRejected {
                    correlation_id: "corr-1".to_string(),
                    reason: "test".to_string(),
                },
                true,
            ),
            Some(NotificationEvent::OrderRejected {
                ref correlation_id,
                ref reason,
            }) if correlation_id == "corr-1" && reason == "test"
        ));
        assert!(matches!(
            notifier_event_for_oms_alert(
                OmsAlert::CircuitBreakerOpened {
                    consecutive_failures: 3,
                },
                true,
            ),
            Some(NotificationEvent::CircuitBreakerOpened {
                consecutive_failures: 3,
            })
        ));
        assert!(matches!(
            notifier_event_for_oms_alert(OmsAlert::CircuitBreakerClosed, true),
            Some(NotificationEvent::CircuitBreakerClosed)
        ));
        assert!(matches!(
            notifier_event_for_oms_alert(
                OmsAlert::RateLimitExhausted {
                    limit_type: "per_second".to_string(),
                },
                true,
            ),
            Some(NotificationEvent::RateLimitExhausted { ref limit_type })
                if limit_type == "per_second"
        ));
        assert!(
            notifier_event_for_oms_alert(
                OmsAlert::RateLimitExhausted {
                    limit_type: "per_second".to_string(),
                },
                false,
            )
            .is_none(),
            "suppressed rate-limit repeat must not emit a Telegram page"
        );
        // Cluster-F alerts are log-sink-only by contract.
        for cluster_f in [
            OmsAlert::OrderReadinessRefused {
                reason: "no_probe",
                correlation_id: "c9".to_string(),
            },
            OmsAlert::OmsHalted {
                cause: "test",
                detail: "halted".to_string(),
            },
            OmsAlert::Dh904LadderExhausted {
                operation: "place",
                attempts: 3,
            },
            OmsAlert::OrderApiStopAll { cooldown_secs: 60 },
        ] {
            assert!(
                notifier_event_for_oms_alert(cluster_f, true).is_none(),
                "cluster-F OMS alert must stay log-sink-only"
            );
        }
        assert!(matches!(
            notifier_event_for_risk_halt("MaxDailyLossExceeded"),
            NotificationEvent::RiskHalt { ref reason } if reason == "MaxDailyLossExceeded"
        ));

        // Exercise the live sink path as well, verifying rate-limit episode tracking updates.
        let sink = NotifierAlertSink(NotificationService::disabled());
        assert!(!sink.0.is_active());
        sink.fire(OmsAlert::OrderRejected {
            correlation_id: "corr-1".to_string(),
            reason: "test".to_string(),
        });
        sink.fire(OmsAlert::CircuitBreakerOpened {
            consecutive_failures: 3,
        });
        sink.fire(OmsAlert::CircuitBreakerClosed);
        sink.fire(OmsAlert::RateLimitExhausted {
            limit_type: "per_second".to_string(),
        });
        assert!(
            RATE_LIMIT_LAST_REFUSAL_SECS.load(Ordering::Relaxed) > 0,
            "firing RateLimitExhausted must stamp the episode tracker"
        );
        sink.fire(OmsAlert::OrderApiStopAll { cooldown_secs: 60 });
        RiskAlertSink::fire_risk_halt(&sink, "MaxDailyLossExceeded");
    }

    /// S3: bounded + sanitized log ids — control/BiDi stripped, length capped.
    #[test]
    fn test_log_safe_id_truncates_and_strips() {
        let hostile = format!("evil\u{202e}{}\u{0007}", "B".repeat(500));
        let safe = log_safe_id(&hostile);
        assert!(safe.chars().count() <= 64, "must cap at 64 chars");
        assert!(!safe.contains('\u{202e}'), "BiDi override stripped");
        assert!(!safe.contains('\u{0007}'), "control char stripped");
        assert_eq!(log_safe_id("PAPER-1"), "PAPER-1", "normal ids untouched");
    }

    // -------------------------------------------------------------------
    // Segment char round-trip for synthetic updates
    // -------------------------------------------------------------------

    // -------------------------------------------------------------------
    // H3 (fix-round 2026-07-14): the promised end-to-end chain through the
    // ACTUAL production arm bodies — place → paper fill via a mark →
    // net_lots ≠ 0 → adverse mark → daily-loss halt → RiskHalt reaches a
    // test alert sink (the production trigger_halt fires it) → check_order
    // rejects.
    // -------------------------------------------------------------------

    struct CapturingRiskSink {
        fires: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl tickvault_trading::risk::engine::RiskAlertSink for CapturingRiskSink {
        fn fire_risk_halt(&self, reason: &'static str) {
            self.fires
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(reason.to_string());
        }
    }

    #[tokio::test]
    async fn test_e2e_place_fill_mark_halt_fires_risk_halt_sink() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        // 2% of 10L capital → 20,000 daily-loss threshold.
        let mut risk = make_risk();
        let fires = Arc::new(std::sync::Mutex::new(Vec::new()));
        risk.set_alert_sink(Box::new(CapturingRiskSink {
            fires: Arc::clone(&fires),
        }));
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();

        // 1. PLACE: one paper order — 1 lot of 75 units (lot_size 75).
        let order_id = oms
            .place_order(PlaceOrderRequest {
                security_id: 13,
                exchange_segment: tickvault_common::types::ExchangeSegment::IdxI,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 75,
                price: 400.0, // marketable at the 400 mark (Cluster H3)
                trigger_price: 0.0,
                lot_size: 75,
                expiry_date: None,
            })
            .await
            .expect("paper placement never fails"); // APPROVED: test
        book.rebuild_pending_paper(&oms);
        assert!(book.has_pending_paper(13, ExchangeSegment::IdxI));

        // 2. FILL: a mark @400 through the REAL arm-2 body — the paper
        //    filler synthesizes the fill through the canonical arm-1 path.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 400.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(risk.net_lots_for(13), 1, "paper fill must open 1 lot");
        assert_eq!(
            oms.order(&order_id).map(|o| o.traded_qty),
            Some(75),
            "the order filled through the production state machine"
        );

        // 3. ADVERSE MARK: 400 → 100 with lot_size 75 = -22,500 unrealized
        //    (≥ the 20,000 threshold) via the same production arm body.
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 100.0,
            },
            true,
            None,
        )
        .await;

        // 4. HALT: the ≤1/sec evaluation the loop runs after mark batches.
        assert!(
            risk.evaluate_daily_loss_halt(),
            "the mark-to-market drawdown must halt"
        );
        assert!(risk.is_halted());
        // Idempotent second evaluation — the sink must NOT re-fire.
        assert!(risk.evaluate_daily_loss_halt());
        {
            let fired = fires
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                fired.as_slice(),
                ["MaxDailyLossExceeded".to_string()],
                "RiskHalt must reach the alert sink EXACTLY once per episode"
            );
        }

        // 5. REJECT: the pre-trade gate refuses everything while halted.
        assert!(
            !risk.check_order(13, 1).is_approved(),
            "a halted book must reject new orders"
        );
    }

    // -------------------------------------------------------------------
    // S2 + HP-2 + HP-3 fix-round coverage
    // -------------------------------------------------------------------

    /// S2: a fill with an UNMAPPABLE segment is refused — it can no longer
    /// bypass the tripwire partition check.
    #[test]
    fn test_apply_fill_refuses_unknown_segment() {
        let mut risk = make_risk();
        let mut book = BookState::new();
        let fill = FillEvent {
            security_id: 27,
            segment_code: SEGMENT_CODE_UNKNOWN,
            fill_lots: 1,
            avg_price: 100.0,
            lot_size: 1,
            order_id: "PAPER-1".to_string(),
            opens_order: true,
        };
        assert!(
            !apply_fill(&mut risk, &mut book, &fill, None),
            "an unknown-segment fill must be REFUSED (tripwire bypass — S2)"
        );
        assert_eq!(risk.net_lots_for(27), 0);
        assert!(book.mirror.is_empty());
    }

    /// HP-3/E3: the tripwire error! is edge-latched per sid — the reported
    /// set records the sid on the first divergence and the skip semantics
    /// persist per event (the counter keeps counting; the LOG fires once).
    #[test]
    fn test_tripwire_divergence_error_latched_per_sid() {
        let mut book = BookState::new();
        book.observe_segment(27, 0);
        book.observe_segment(27, 2);
        assert!(
            book.tripwire_reported.contains(&27),
            "first divergence must latch the reported set (error! fired)"
        );
        book.observe_segment(27, 2);
        assert_eq!(
            book.tripwire_reported.len(),
            1,
            "one latch entry per sid per episode"
        );
        // The daily reset re-arms the latch.
        book.clear();
        assert!(book.tripwire_reported.is_empty());
    }

    /// HP-2: the per-sid pending-paper index tracks placements and fills.
    #[tokio::test]
    async fn test_pending_paper_index_tracks_placements_and_fills() {
        let mut oms = make_oms();
        let mut book = BookState::new();
        assert!(!book.has_pending_paper(13, ExchangeSegment::IdxI));
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        book.rebuild_pending_paper(&oms);
        assert!(book.has_pending_paper(13, ExchangeSegment::IdxI));
        assert!(
            !book.has_pending_paper(14, ExchangeSegment::IdxI),
            "index is per-sid"
        );
        // Fill → terminal → drops out on rebuild.
        let order = oms.order(&order_id).cloned().expect("tracked"); // APPROVED: test
        let synthetic = synthesize_paper_fill(&order, 100.0, 0).expect("fill"); // APPROVED: test
        let _ = oms.handle_order_update(&synthetic);
        book.rebuild_pending_paper(&oms);
        assert!(
            !book.has_pending_paper(13, ExchangeSegment::IdxI),
            "a terminal order must leave the pending index"
        );
    }

    /// C6: a self-test timeout cancels the outstanding order so the filler
    /// can never fill it afterwards (the ghost-position hole).
    #[tokio::test]
    async fn test_selftest_timeout_cancels_outstanding_order() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        book.rebuild_pending_paper(&oms);
        self_test.phase = SelfTestPhase::AwaitingEntryFill {
            order_id: order_id.clone(),
            sid: 13,
        };
        // A started_at far in the past forces the timeout arm.
        self_test.started_at = std::time::Instant::now()
            .checked_sub(Duration::from_secs(SELF_TEST_TIMEOUT_SECS + 5))
            .expect("monotonic clock has > timeout of history"); // APPROVED: test
        drive_self_test_timers(
            &mut self_test,
            &ctx,
            &mut oms,
            &risk,
            &mut book,
            12 * 3600,
            ist_day_number(chrono::Utc::now().timestamp()),
            SelfTestGates {
                enabled: true,
                marks_available: true,
            },
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle, "timeout latches");
        assert!(
            oms.order(&order_id)
                .is_some_and(tickvault_trading::oms::ManagedOrder::is_terminal),
            "the outstanding self-test order must be CANCELLED on timeout \
             (a later paper fill would open a ghost position — C6)"
        );
        assert!(
            !book.has_pending_paper(13, ExchangeSegment::IdxI),
            "the pending index must drop the cancelled order"
        );
    }

    /// The owner's stop cancels the open self-test entry; at the timeout the
    /// day reads "skipped", never "FAILED", and the order is still ended.
    #[tokio::test]
    async fn test_regression_selftest_stopped_by_the_owner_is_a_skip_at_the_timeout() {
        let ctx = make_ctx();
        let dir = std::env::temp_dir().join(format!("tv-selftest-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        ctx.owner.load(&dir.join("s.json"), now);
        assert!(
            ctx.owner
                .apply(&tickvault_common::owner_control::Action::Stop, "r1", now)
                .is_ok()
        );
        let mut oms = make_oms();
        let risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let order_id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        self_test.phase = SelfTestPhase::AwaitingEntryFill {
            order_id: order_id.clone(),
            sid: 13,
        };
        self_test.started_at = std::time::Instant::now()
            .checked_sub(Duration::from_secs(SELF_TEST_TIMEOUT_SECS + 5))
            .expect("monotonic clock has > timeout of history"); // APPROVED: test
        let today = ist_day_number(chrono::Utc::now().timestamp());
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        drive_self_test_timers(
            &mut self_test,
            &ctx,
            &mut oms,
            &risk,
            &mut book,
            12 * 3600,
            today,
            SelfTestGates {
                enabled: true,
                marks_available: true,
            },
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        assert_eq!(self_test.last_run_day, today);
        assert!(open_orders(&oms).is_empty());
        let seen = handle.render();
        assert!(seen.contains("outcome=\"skipped_owner_stop\""), "{seen}");
        assert!(!seen.contains("outcome=\"failed\""), "{seen}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-09-23: a self-test that timed out while still WAITING FOR A MARK
    /// placed nothing, so nothing failed. It must end as a skip (latched for
    /// the day) and never leave an order behind — this is the shape that paged
    /// `OMS-GAP-06` every morning once the mark producers were removed.
    #[tokio::test]
    async fn test_selftest_awaiting_mark_timeout_is_a_skip_not_a_failure() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now()
            .checked_sub(Duration::from_secs(SELF_TEST_TIMEOUT_SECS + 5))
            .expect("monotonic clock has > timeout of history"); // APPROVED: test
        let today = ist_day_number(chrono::Utc::now().timestamp());
        drive_self_test_timers(
            &mut self_test,
            &ctx,
            &mut oms,
            &risk,
            &mut book,
            12 * 3600,
            today,
            SelfTestGates {
                enabled: true,
                marks_available: true,
            },
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        assert_eq!(self_test.last_run_day, today, "the skip latches the day");
        assert!(
            !book.has_pending_paper(13, ExchangeSegment::IdxI),
            "no order was ever placed"
        );
    }

    /// 2026-09-23: with the mark channel closed the self-test must never
    /// ARM — arming could only wait out the timeout. Whether the calendar and
    /// window gates pass on the day this runs, the phase can never become
    /// `AwaitingMark`.
    #[tokio::test]
    async fn test_selftest_never_arms_without_a_mark_producer() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        drive_self_test_timers(
            &mut self_test,
            &ctx,
            &mut oms,
            &risk,
            &mut book,
            SELF_TEST_WINDOW_START_SECS_OF_DAY_IST,
            ist_day_number(chrono::Utc::now().timestamp()),
            SelfTestGates {
                enabled: true,
                marks_available: false,
            },
        )
        .await;
        assert_ne!(
            self_test.phase,
            SelfTestPhase::AwaitingMark,
            "a closed mark channel must never arm the self-test"
        );
    }

    /// The paging filter scopes `OMS-GAP-06` to `$.source = "runtime_respawn"`.
    /// A renamed or dropped field would leave the alarm matching nothing.
    #[test]
    fn test_respawn_error_carries_the_paged_source_field() {
        let src = include_str!("order_runtime.rs");
        let prod = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        // Count FIELD lines only — the comment beside the emit quotes the
        // filter pattern, and a prose mention must never satisfy (or break)
        // a scan for real code.
        let field_lines = prod
            .lines()
            .filter(|l| l.trim_start() == "source = \"runtime_respawn\",")
            .count();
        assert_eq!(
            field_lines, 1,
            "exactly one production OMS-GAP-06 site carries the paged source"
        );
        let tf = include_str!("../../../deploy/aws/terraform/error-code-alarms.tf");
        assert!(
            tf.contains("$.source = \\\"runtime_respawn\\\""),
            "the oms-gap-06 filter must match the same source value"
        );
    }

    #[test]
    fn test_segment_code_to_chars_round_trips_via_parse() {
        use tickvault_common::types::ExchangeSegment as Seg;
        for seg in [
            Seg::NseFno,
            Seg::BseFno,
            Seg::NseEquity,
            Seg::BseEquity,
            Seg::IdxI,
            Seg::McxComm,
        ] {
            let (ex, sg) = segment_code_to_chars(seg.binary_code());
            let parsed = tickvault_trading::oms::parse_segment_chars(ex, sg)
                .expect("known segment must round-trip"); // APPROVED: test
            assert_eq!(parsed.binary_code(), seg.binary_code());
        }
        // Unknown → empty chars (tolerated by the engine's sentinel arm).
        assert_eq!(segment_code_to_chars(SEGMENT_CODE_UNKNOWN), ("", ""));
    }

    // -------------------------------------------------------------------
    // Option-contract leg P&L emission (order-leg-pnl Item 2)
    // -------------------------------------------------------------------

    fn make_leg_pnl_channel() -> (mpsc::Sender<LegPnlEvent>, mpsc::Receiver<LegPnlEvent>) {
        mpsc::channel(8)
    }

    #[test]
    fn test_leg_pnl_fill_state_walk() {
        let mut risk = make_risk();
        let mut book = BookState::new();
        let (tx, mut rx) = make_leg_pnl_channel();
        let fill_open = FillEvent {
            security_id: 777,
            segment_code: 2,
            fill_lots: 2,
            avg_price: 100.0,
            lot_size: 25,
            order_id: "PAPER-LP1".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk, &mut book, &fill_open, Some(&tx)));
        let e1 = rx.try_recv().expect("open fill must emit a leg P&L event");
        assert_eq!(e1.event_kind, LegPnlKind::Fill);
        assert_eq!(e1.sid, 777);
        assert_eq!(e1.segment_code, 2);
        assert_eq!(e1.net_lots, 2);
        assert_eq!(e1.lot_size, 25);
        assert!((e1.avg_entry_price - 100.0).abs() < 1e-9);
        assert!((e1.mark_price - 100.0).abs() < 1e-9);
        assert!(e1.unrealized_pnl.abs() < 1e-9);
        assert!(e1.ts_utc_ns > 0);
        let fill_close = FillEvent {
            security_id: 777,
            segment_code: 2,
            fill_lots: -1,
            avg_price: 110.0,
            lot_size: 25,
            order_id: "PAPER-LP2".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk, &mut book, &fill_close, Some(&tx)));
        let e2 = rx
            .try_recv()
            .expect("closing fill must emit a leg P&L event");
        assert_eq!(e2.net_lots, 1);
        assert!((e2.realized_pnl - 250.0).abs() < 1e-9);
        assert!((e2.unrealized_pnl - 250.0).abs() < 1e-9);
        assert!((e2.mark_price - 110.0).abs() < 1e-9);
    }

    #[test]
    fn test_leg_pnl_cross_segment_distinct() {
        // Cross-segment fills for ONE sid: the I-P1-11 first-seen-segment
        // tripwire makes a same-book collision LOUD by design, so each leg
        // gets its own risk/book here — the point under test is that the
        // EVENT carries (sid, segment) so persisted rows stay distinct.
        let mut risk_nse = make_risk();
        let mut book_nse = BookState::new();
        let mut risk_bse = make_risk();
        let mut book_bse = BookState::new();
        let (tx, mut rx) = make_leg_pnl_channel();
        let f_nse = FillEvent {
            security_id: 640,
            segment_code: 2,
            fill_lots: 1,
            avg_price: 10.0,
            lot_size: 75,
            order_id: "PAPER-N".to_string(),
            opens_order: true,
        };
        let f_bse = FillEvent {
            security_id: 640,
            segment_code: 8,
            fill_lots: 1,
            avg_price: 12.0,
            lot_size: 75,
            order_id: "PAPER-B".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk_nse, &mut book_nse, &f_nse, Some(&tx)));
        assert!(apply_fill(&mut risk_bse, &mut book_bse, &f_bse, Some(&tx)));
        let e1 = rx.try_recv().expect("NSE_FNO fill emits");
        let e2 = rx.try_recv().expect("BSE_FNO fill emits");
        // Rows stay distinguishable by (security_id, segment) — the persisted
        // DEDUP key carries BOTH per I-P1-11.
        assert_eq!((e1.segment_code, e2.segment_code), (2, 8));
        assert_eq!((e1.sid, e2.sid), (640, 640));
    }

    #[test]
    fn test_leg_pnl_off_emits_nothing() {
        let mut risk = make_risk();
        let mut book = BookState::new();
        let fill = FillEvent {
            security_id: 888,
            segment_code: 2,
            fill_lots: 3,
            avg_price: 55.0,
            lot_size: 15,
            order_id: "PAPER-OFF".to_string(),
            opens_order: true,
        };
        assert!(apply_fill(&mut risk, &mut book, &fill, None));
        // The fill was booked on segment 2, so it must be READ on segment 2.
        // Before 2026-08-29 this asserted `net_lots_for(888)` — the IdxI row —
        // and passed only because the fill had been booked there too.
        assert_eq!(
            risk.net_lots_for_in_segment(888, ExchangeSegment::NseFno),
            3
        );
    }

    #[tokio::test]
    async fn test_leg_pnl_mark_emission_fno_only() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let (tx, mut rx) = make_leg_pnl_channel();
        // Seed on the SAME segment the mark below carries. The legacy overload
        // booked this to IdxI while the mark claimed NSE_FNO — an inconsistent
        // world that only "worked" because emit_leg_pnl read IdxI too.
        risk.record_fill_in_segment(901, ExchangeSegment::NseFno, 2, 100.0, 25);
        risk.record_fill_in_segment(13, ExchangeSegment::IdxI, 1, 22_000.0, 1);
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 901,
                segment_code: 2,
                price: 105.0,
            },
            false,
            Some(&tx),
        )
        .await;
        let e = rx.try_recv().expect("FNO mark must emit a leg P&L event");
        assert_eq!(e.event_kind, LegPnlKind::Mark);
        assert_eq!(e.segment_code, 2);
        assert!((e.mark_price - 105.0).abs() < 1e-6);
        assert!((e.unrealized_pnl - 250.0).abs() < 1e-3);
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 13,
                segment_code: 0,
                price: 22_100.0,
            },
            false,
            Some(&tx),
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "non-FNO mark must not emit a leg P&L row"
        );
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 901,
                segment_code: 2,
                price: RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
            },
            false,
            Some(&tx),
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "implausible mark price rejected by RiskEngine must not emit a leg P&L row"
        );
    }

    #[tokio::test]
    async fn test_leg_pnl_mark_pending_no_position_no_row() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let (tx, mut rx) = make_leg_pnl_channel();
        // A pending paper order for sid 555 WITHOUT any position — the mark
        // passes the has_pending_paper gate, but emit_leg_pnl finds no
        // position entry and must emit nothing.
        book.pending_paper.insert(
            (555, ExchangeSegment::NseFno),
            vec![Arc::from("PAPER-PEND")],
        );
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 555,
                segment_code: 2,
                price: 50.0,
            },
            false,
            Some(&tx),
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "pending-paper-only mark (no position) must NOT emit a row"
        );
    }

    // -- 2026-08-22: the paper book's per-sid maps are bounded ---------------

    #[test]
    fn paper_book_refuses_a_new_sid_at_the_ceiling() {
        let mut book = BookState::new();
        for sid in 0..BookState::MAX_TRACKED_SIDS as u64 {
            book.observe_segment(sid, 2);
        }
        assert_eq!(book.tripwire.len(), BookState::MAX_TRACKED_SIDS);

        let beyond = BookState::MAX_TRACKED_SIDS as u64;
        book.observe_segment(beyond, 2);
        assert!(
            !book.tripwire.contains_key(&beyond),
            "but it must not take a permanent slot either"
        );
        assert_eq!(book.tripwire.len(), BookState::MAX_TRACKED_SIDS);
    }

    #[test]
    fn an_already_tracked_sid_is_never_refused() {
        // The collision tripwire is the whole point of this map — a full book
        // must keep watching every sid it already holds.
        let mut book = BookState::new();
        for sid in 0..BookState::MAX_TRACKED_SIDS as u64 {
            book.observe_segment(sid, 2);
        }
        // sid 0 is tracked at segment 2; a DIVERGENT segment must still fire.
        book.observe_segment(0, 8);
        assert!(
            book.tripwire_reported.contains(&0),
            "a tracked sid's collision must still be detected at the ceiling"
        );
    }

    #[test]
    fn the_paper_book_ceiling_agrees_with_the_others() {
        assert_eq!(BookState::MAX_TRACKED_SIDS, 25_000);
    }
    /// BITE TEST for the 2026-08-25 mirror fix.
    ///
    /// The 2026-08-22 ceiling gated the MIRROR insert while
    /// `risk.record_fill` stayed unconditional. Past the ceiling risk held the
    /// position and the mirror had no key, so `local_reconcile` — which reads a
    /// missing mirror key as `0` — reported a divergence forever, on every
    /// reconcile cycle, for a book that was perfectly consistent.
    ///
    /// Re-adding `if book.can_admit_sid(fill.security_id)` around the mirror
    /// insert makes this test fail on the LAST assertion.
    #[test]
    fn a_full_tripwire_never_manufactures_a_mirror_divergence() {
        let mut risk = make_risk();
        let mut book = BookState::new();

        // Fill the TRIPWIRE to its ceiling with ids that never take a fill —
        // the real growth axis (every cadence-fetched contract id).
        for i in 0..BookState::MAX_TRACKED_SIDS as u64 {
            book.tripwire.insert(1_000_000 + i, 0);
        }
        assert!(
            !book.can_admit_sid(42),
            "a NEW tripwire slot must be refused at the ceiling"
        );

        // A fill for a brand-new sid now arrives.
        let fill = FillEvent {
            security_id: 42,
            segment_code: 0,
            fill_lots: 3,
            avg_price: 100.0,
            lot_size: 25,
            order_id: "PAPER-full".to_string(),
            opens_order: true,
        };
        assert!(
            apply_fill(&mut risk, &mut book, &fill, None),
            "a full tripwire must never drop a fill — that would hide a leg we hold"
        );

        // Risk recorded it, so the mirror MUST have recorded it too.
        assert_eq!(risk.net_lots_for(42), 3, "risk always records the fill");
        assert_eq!(
            book.mirror.get(&(42, ExchangeSegment::IdxI)),
            Some(&3),
            "the mirror must move with risk — a refused mirror key is read as 0 \
             and reported as a permanent divergence"
        );

        let report = local_reconcile(
            &make_oms(),
            &risk,
            &book.mirror,
            &mut ReconcileScratch::default(),
        );
        assert_eq!(
            report.divergences, 0,
            "a consistent book past the tripwire ceiling must report ZERO \
             divergences; a non-zero count here is self-inflicted and would mask \
             a genuinely lost fill"
        );
    }

    // -------------------------------------------------------------------
    // H4b order tracker, end to end on the paper OMS
    // -------------------------------------------------------------------

    /// 10:00 IST, inside the order window.
    const TRK_SECS_OF_DAY: u32 = 10 * 3600;

    /// Builds a `RuntimeCtx` whose calendar guarantees today's (and tomorrow's)
    /// IST date is an ordinary trading day even when tests run on weekends or
    /// NSE holidays, because `OrderManagementSystem::place_order` stamps
    /// `created_at_us` from wall-clock `Utc::now()`.
    fn make_tracker_ctx() -> RuntimeCtx {
        use chrono::{Datelike, Weekday};
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };
        let mut ctx = make_ctx();
        let today_ist = (chrono::Utc::now()
            + chrono::Duration::seconds(i64::from(IST_UTC_OFFSET_SECONDS)))
        .date_naive();
        let mut muhurat = Vec::new();
        let mut special_days = Vec::new();
        for d in [today_ist, today_ist.succ_opt().unwrap_or(today_ist)] {
            if matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                let date_str = d.format("%Y-%m-%d").to_string();
                muhurat.push(MuhuratTradingEntry {
                    date: date_str.clone(),
                    name: "Test Weekend Full Session".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "15:30".to_owned(),
                });
                special_days.push(SpecialDayEntry {
                    date: date_str,
                    kind: SpecialDayKind::FullDay,
                    circular: "NSE/TEST".to_owned(),
                    break_start_ist: String::new(),
                    break_end_ist: String::new(),
                });
            }
        }
        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: muhurat,
            nse_mock_trading_dates: Vec::new(),
        };
        let special = SpecialSessionsConfig {
            days: special_days,
            ..SpecialSessionsConfig::default()
        };
        ctx.calendar = Arc::new(
            TradingCalendar::from_config(&trading)
                .and_then(|c| c.with_special_days(&special))
                .expect("tracker test calendar builds"), // APPROVED: test
        );
        ctx
    }

    async fn drive_tracker_at(
        t: &mut tracker::OrderTracker,
        oms: &mut OrderManagementSystem,
        risk: &mut RiskEngine,
        book: &mut BookState,
        self_test: &mut SelfTestState,
        ctx: &RuntimeCtx,
        now_us: i64,
        secs_of_day: u32,
    ) {
        tracker::drive_order_tracker(t, oms, risk, book, self_test, ctx, now_us, secs_of_day).await;
    }

    fn open_orders(oms: &OrderManagementSystem) -> Vec<ManagedOrder> {
        oms.active_orders_iter().cloned().collect()
    }

    /// An order still open 30 s after placement is cancelled and sent again
    /// as a MARKET order at price 0 for its unfilled quantity; before 30 s
    /// nothing is sent.
    #[tokio::test]
    async fn test_tracker_resends_an_open_order_at_30_s_as_market() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let placed = oms.order(&id).expect("placed").created_at_us;
        for secs in [1, 2, 4, 8, 10, 29] {
            drive_tracker_at(
                &mut t,
                &mut oms,
                &mut risk,
                &mut book,
                &mut self_test,
                &ctx,
                placed + secs * 1_000_000,
                TRK_SECS_OF_DAY,
            )
            .await;
            assert_eq!(oms.all_orders().len(), 1, "nothing sent at {secs} s");
        }
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert!(
            oms.order(&id).expect("old").is_terminal(),
            "old order cancelled"
        );
        let open = open_orders(&oms);
        assert_eq!(open.len(), 1, "one re-sent order open");
        assert_eq!(open[0].order_type, OrderType::Market);
        assert_eq!(open[0].price, 0.0);
        assert_eq!(open[0].quantity, 1);
        assert_eq!(open[0].transaction_type, TransactionType::Buy);
        assert_eq!(t.tracked(), 1);
        // Review fix: the acted-on watch no longer keeps the mark path due.
        assert!(
            !t.due(placed + 30_000_000),
            "nothing due right after the re-send"
        );
        assert!(t.due(placed + 31_000_000), "the re-sent order's 1 s check");
    }

    /// A part-filled order re-sends only what is left.
    #[tokio::test]
    async fn test_tracker_resends_only_the_unfilled_quantity() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = oms
            .place_order(PlaceOrderRequest {
                security_id: 13,
                exchange_segment: ExchangeSegment::IdxI,
                transaction_type: TransactionType::Sell,
                order_type: OrderType::Market,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 5,
                price: 0.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            })
            .await
            .expect("paper placement"); // APPROVED: test
        let order = oms.order(&id).cloned().expect("placed");
        let part = live_fill_arm::synthesize_paper_fill_qty(&order, 100.0, 0, 2).expect("part");
        oms.handle_order_update(&part).expect("part fill applies");
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            order.created_at_us + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        let open = open_orders(&oms);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].quantity, 3, "5 ordered, 2 filled, 3 sent again");
        assert_eq!(open[0].order_type, OrderType::Market);
    }

    /// A remainder a freeze limit cuts goes back as several orders, and EVERY
    /// one of them is on the pending paper book, so each can fill at the next
    /// mark (only the last one was, until the review of 2026-12-24).
    #[tokio::test]
    async fn test_tracker_puts_every_piece_of_a_cut_resend_on_the_pending_book() {
        use tickvault_trading::oms::freeze::{ContractRef, FreezeBook, FreezeRow, FreezeTable};
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let segment = ExchangeSegment::NseFno;
        let id = oms
            .place_order(PlaceOrderRequest {
                security_id: 13,
                exchange_segment: segment,
                transaction_type: TransactionType::Sell,
                order_type: OrderType::Market,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 5,
                price: 0.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            })
            .await
            .expect("paper placement"); // APPROVED: test
        // The limit arrives after the first send.
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 6).expect("test date");
        let table = FreezeTable::from_rows([FreezeRow {
            segment,
            symbol: "X".to_owned(),
            effective_from: day,
            units: 2,
        }]);
        let contract = ContractRef {
            security_id: 13,
            segment,
            symbol: "X",
            lot_size: 1,
        };
        oms.set_freeze_book(Arc::new(FreezeBook::build(&table, day, [contract]).0));
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        let mut open: Vec<i64> = open_orders(&oms).iter().map(|o| o.quantity).collect();
        open.sort_unstable();
        assert_eq!(open, vec![1, 2, 2]);
        assert_eq!(t.tracked(), 3, "each piece is watched");
        assert_eq!(
            book.pending_paper.get(&(13, segment)).map(Vec::len),
            Some(3),
            "each piece waits for a mark"
        );
    }

    /// At most two re-sends; the third 30 s mark leaves the order open.
    #[tokio::test]
    async fn test_tracker_gives_up_after_two_resends() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let mut now = oms.order(&id).expect("placed").created_at_us;
        for _ in 0..4 {
            now += 30_000_000;
            drive_tracker_at(
                &mut t,
                &mut oms,
                &mut risk,
                &mut book,
                &mut self_test,
                &ctx,
                now,
                TRK_SECS_OF_DAY,
            )
            .await;
        }
        assert_eq!(oms.all_orders().len(), 3, "the original and two re-sends");
        assert_eq!(open_orders(&oms).len(), 1, "the last re-send is left open");
    }

    /// The self-test waits on the re-sent order, not the cancelled one.
    #[tokio::test]
    async fn test_tracker_follows_the_self_test_order() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        self_test.phase = SelfTestPhase::AwaitingEntryFill {
            order_id: id.clone(),
            sid: 13,
        };
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        let new_id = open_orders(&oms)[0].order_id.clone();
        assert_ne!(new_id, id);
        assert_eq!(
            self_test.phase,
            SelfTestPhase::AwaitingEntryFill {
                order_id: new_id,
                sid: 13
            }
        );
    }

    /// Nothing is sent at or after 15:30 IST; the close sweep cancels it.
    #[tokio::test]
    async fn test_tracker_sends_nothing_from_1530() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            15 * 3600 + 30 * 60,
        )
        .await;
        assert_eq!(oms.all_orders().len(), 1);
        assert!(
            !oms.order(&id).expect("open").is_terminal(),
            "left for the close sweep"
        );
    }

    /// With the feed-time trade-safety switch on, an entry's remainder is
    /// cancelled and not sent again.
    #[tokio::test]
    async fn test_tracker_cancels_an_entry_without_resend_while_safety_is_on() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        ctx.safety.engage(
            crate::trade_safety::ist_day_now(),
            crate::trade_safety::CAUSE_A,
        );
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert!(
            oms.order(&id).expect("old").is_terminal(),
            "remainder cancelled"
        );
        assert!(open_orders(&oms).is_empty(), "no entry sent again");
    }

    /// A filled order stops being tracked and is never sent again.
    #[tokio::test]
    async fn test_tracker_drops_a_filled_order() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let order = oms.order(&id).cloned().expect("placed");
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            order.created_at_us + 1_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert_eq!(t.tracked(), 1);
        let fill = synthesize_paper_fill(&order, 100.0, 0).expect("fill");
        oms.handle_order_update(&fill).expect("fill applies");
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            order.created_at_us + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert_eq!(t.tracked(), 0);
        assert_eq!(oms.all_orders().len(), 1, "nothing sent again");
    }

    async fn place_paper_qty(
        oms: &mut OrderManagementSystem,
        side: TransactionType,
        quantity: i64,
    ) -> String {
        oms.place_order(PlaceOrderRequest {
            security_id: 13,
            exchange_segment: ExchangeSegment::IdxI,
            transaction_type: side,
            order_type: OrderType::Market,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity,
            price: 0.0,
            trigger_price: 0.0,
            lot_size: 1,
            expiry_date: None,
        })
        .await
        .expect("paper placement never fails") // APPROVED: test
    }

    /// Review fix: an exit is re-sent only up to the position held, so a
    /// re-send never flips the position.
    #[tokio::test]
    async fn test_tracker_caps_an_exit_resend_at_the_position_held() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        risk.record_fill_in_segment(13, ExchangeSegment::IdxI, 2, 100.0, 1);
        let id = place_paper_qty(&mut oms, TransactionType::Sell, 5).await;
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        let open = open_orders(&oms);
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].quantity, 2,
            "long 2: the exit re-send is capped at 2"
        );
        assert_eq!(open[0].transaction_type, TransactionType::Sell);
    }

    /// Review fix: an entry is not re-sent once the risk engine has halted;
    /// an exit still is.
    #[tokio::test]
    async fn test_tracker_resends_no_entry_after_a_halt_but_still_an_exit() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        risk.record_fill_in_segment(13, ExchangeSegment::IdxI, 1, 100.0, 1);
        risk.manual_halt();
        let entry = place_paper_qty(&mut oms, TransactionType::Buy, 1).await;
        let exit = place_paper_qty(&mut oms, TransactionType::Sell, 1).await;
        let placed = oms.order(&exit).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert!(
            oms.order(&entry).expect("entry").is_terminal(),
            "entry cancelled"
        );
        assert!(
            oms.order(&exit).expect("exit").is_terminal(),
            "old exit cancelled"
        );
        let open = open_orders(&oms);
        assert_eq!(open.len(), 1, "only the exit is sent again");
        assert_eq!(open[0].transaction_type, TransactionType::Sell);
    }

    /// Review fix: a self-test entry cancelled because the safety switch came
    /// on is a skip for the day, not a failure at the 180 s timeout.
    #[tokio::test]
    async fn test_tracker_self_test_entry_blocked_is_a_skip() {
        let ctx = make_tracker_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper_qty(&mut oms, TransactionType::Buy, 1).await;
        self_test.phase = SelfTestPhase::AwaitingEntryFill {
            order_id: id.clone(),
            sid: 13,
        };
        let today = crate::trade_safety::ist_day_now();
        ctx.safety.engage(today, crate::trade_safety::CAUSE_A);
        let placed = oms.order(&id).expect("placed").created_at_us;
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        assert_eq!(self_test.last_run_day, today, "latched as a skip");
        assert!(open_orders(&oms).is_empty());
    }

    /// The same skip after the owner's stop names the owner's stop, never the
    /// feed-time alarm.
    #[tokio::test]
    async fn test_regression_tracker_self_test_skip_names_the_owners_stop() {
        let ctx = make_tracker_ctx();
        let dir = std::env::temp_dir().join(format!("tv-tracker-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        ctx.owner.load(&dir.join("s.json"), now);
        assert!(
            ctx.owner
                .apply(&tickvault_common::owner_control::Action::Stop, "r1", now)
                .is_ok()
        );
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut t = tracker::OrderTracker::new();
        let id = place_paper_qty(&mut oms, TransactionType::Buy, 1).await;
        self_test.phase = SelfTestPhase::AwaitingEntryFill {
            order_id: id.clone(),
            sid: 13,
        };
        let placed = oms.order(&id).expect("placed").created_at_us;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        drive_tracker_at(
            &mut t,
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            placed + 30_000_000,
            TRK_SECS_OF_DAY,
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        let seen = handle.render();
        assert!(seen.contains("outcome=\"skipped_owner_stop\""), "{seen}");
        assert!(!seen.contains("skipped_feed_time_alarm"), "{seen}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_safety_state_crash_restore_reconcile_baseline_and_corrupt_fail_closed() {
        use tickvault_trading::risk::types::RiskBreach;
        use tickvault_trading::safety_state::{
            SafetyLoadOutcome, SafetyStateWriter, load_safety_state,
        };

        let dir = std::env::temp_dir().join(format!(
            "tv-order-runtime-safety-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("trading-safety.state.json");

        // 10:00 IST on the current IST day (strictly inside the trading epoch,
        // matching OrderBudget's wall-clock IST day on every calendar date).
        let now_ist_day = ist_day_number(chrono::Utc::now().timestamp());
        let now_utc: i64 = now_ist_day * 86_400 - 19_800 + 10 * 3_600;

        let mut oms = make_oms();
        let mut risk = make_risk();

        // Simulate a pre-crash filled position (terminal order no longer in active set)
        // plus an active resting paper order and a daily-loss halt.
        let order_id = place_paper_qty(&mut oms, TransactionType::Buy, 1).await;
        risk.record_fill_in_segment(50_001, ExchangeSegment::NseFno, 2, 180.0, 75);
        risk.manual_halt();

        let writer = SafetyStateWriter::spawn(path.clone()).expect("spawn writer");
        let mut last_rev = (
            u64::MAX,
            (u64::MAX, u64::MAX, u64::MAX, u32::MAX, usize::MAX, false),
        );
        let cal =
            TradingCalendar::from_config(&load_test_config().trading).expect("default calendar");
        maybe_publish_safety_state(Some(&writer), &mut last_rev, &risk, &oms, &cal, now_utc);
        // Drop flushes the pending checkpoint atomically to disk.
        drop(writer);

        // Simulated process restart in the SAME trading epoch.
        let mut oms2 = make_oms();
        let mut risk2 = make_risk();
        let mut book2 = BookState::new();
        let outcome = load_safety_state(&path);
        assert!(matches!(outcome, SafetyLoadOutcome::Loaded(_)));
        let (allow_writes, boot_epoch) = apply_safety_boot_outcome(
            outcome,
            &mut risk2,
            &mut oms2,
            &mut book2,
            &cal,
            now_utc + 30,
        );
        assert!(allow_writes);
        assert_eq!(
            book2.held.entry_block(),
            Some(RiskBreach::HeldPriceStale),
            "no new risk until the restored position is priced"
        );
        assert_eq!(boot_epoch, reset_epoch_at(&cal, now_utc));
        assert!(risk2.is_halted());
        assert_eq!(risk2.halt_reason(), Some(RiskBreach::ManualHalt));
        assert_eq!(
            risk2.net_lots_for_in_segment(50_001, ExchangeSegment::NseFno),
            2
        );
        assert!(oms2.order(&order_id).is_some());
        assert_eq!(oms2.snapshot_safety_state().order_budget.day.used, 1);

        // Local reconcile MUST report 0 divergences on BOTH Leg 1 and Leg 2
        // even though the filled 50_001 order is no longer in OMS.
        let report = local_reconcile_with_baseline(
            &oms2,
            &risk2,
            &book2.mirror,
            Some(&book2.restored_order_fold_baseline),
            &mut book2.reconcile_scratch,
        );
        assert_eq!(report.divergences, 0);
        assert_eq!(report.order_fold_divergences, 0);

        // Minor backward NTP jump across 16:00 IST (snap.reset_epoch == current_epoch + 1)
        // must preserve restored halt + positions instead of wiping them.
        if let SafetyLoadOutcome::Loaded(mut backward_snap) = load_safety_state(&path) {
            let cur_ep = reset_epoch_at(&cal, now_utc);
            backward_snap.reset_epoch = cur_ep + 1;
            let mut oms_bw = make_oms();
            let mut risk_bw = make_risk();
            let mut book_bw = BookState::new();
            let (bw_ok, bw_ep) = apply_safety_boot_outcome(
                SafetyLoadOutcome::Loaded(backward_snap),
                &mut risk_bw,
                &mut oms_bw,
                &mut book_bw,
                &cal,
                now_utc,
            );
            assert!(bw_ok);
            assert_eq!(bw_ep, cur_ep + 1);
            assert!(risk_bw.is_halted());
        } else {
            panic!("expected loaded state");
        }

        // Far-future epoch (> 1 day ahead) must fail closed.
        if let SafetyLoadOutcome::Loaded(mut future_snap) = load_safety_state(&path) {
            future_snap.reset_epoch += 10;
            let mut oms_f = make_oms();
            let mut risk_f = make_risk();
            let mut book_f = BookState::new();
            let (f_ok, _) = apply_safety_boot_outcome(
                SafetyLoadOutcome::Loaded(future_snap),
                &mut risk_f,
                &mut oms_f,
                &mut book_f,
                &cal,
                now_utc,
            );
            assert!(!f_ok);
            assert_eq!(risk_f.halt_reason(), Some(RiskBreach::CorruptSafetyState));
            assert!(oms_f.is_order_halted());
        }

        // Daily reset clears restored baseline and mirror cleanly.
        let marks_wanted = AtomicBool::new(true);
        let mut self_test = SelfTestState::new();
        perform_daily_reset(
            &mut risk2,
            &mut oms2,
            &mut book2,
            &mut self_test,
            &marks_wanted,
        );
        assert!(book2.restored_order_fold_baseline.is_empty());

        // Corrupted file MUST fail closed: halt Risk + OMS, exhaust day budget,
        // return allow_writes = false, and leave the corrupt file intact.
        std::fs::write(&path, b"TVSAFETY1 deadbeef\n{\"corrupt\":true}\n").expect("corrupt write");
        let mut oms3 = make_oms();
        let mut risk3 = make_risk();
        let mut book3 = BookState::new();
        let corrupt = load_safety_state(&path);
        assert!(matches!(corrupt, SafetyLoadOutcome::Corrupt { .. }));
        let (allow_writes_corrupt, _) = apply_safety_boot_outcome(
            corrupt,
            &mut risk3,
            &mut oms3,
            &mut book3,
            &cal,
            now_utc + 60,
        );
        assert!(!allow_writes_corrupt, "corrupt boot must lock out writer");
        assert!(risk3.is_halted());
        assert_eq!(risk3.halt_reason(), Some(RiskBreach::CorruptSafetyState));
        assert!(oms3.is_order_halted());
        assert_eq!(
            oms3.snapshot_safety_state().order_budget.day.used,
            tickvault_trading::oms::rate_limiter::OrderBudget::MAX_PER_DAY
        );
        assert_eq!(
            std::fs::read(&path).expect("corrupt file preserved"),
            b"TVSAFETY1 deadbeef\n{\"corrupt\":true}\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave27_muhurat_reconcile_and_close_sweep_windows() {
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");
        // 2026-11-08 is a Sunday Muhurat session 18:15-19:15 IST.
        let at_ist = |h: u32, m: u32| -> (i64, u32) {
            let dt = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
                .unwrap()
                .and_hms_opt(h, m, 0)
                .unwrap();
            let utc = dt.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS);
            (utc, h * 3600 + m * 60)
        };
        let (utc_before, sod_before) = at_ist(18, 0);
        let (utc_during, sod_during) = at_ist(18, 30);
        let (utc_sweep, sod_sweep) = at_ist(19, 12);
        let (utc_after, sod_after) = at_ist(19, 25);
        let today = ist_day_number(utc_during);

        assert!(!reconcile_window_ok_for_session(
            &cal, utc_before, sod_before
        ));
        assert!(reconcile_window_ok_for_session(
            &cal, utc_during, sod_during
        ));
        assert!(!reconcile_window_ok_for_session(&cal, utc_after, sod_after));
        assert!(close_sweep_due_for_session(&cal, utc_during, sod_during, today, None).is_none());
        let sweep_key = close_sweep_due_for_session(&cal, utc_sweep, sod_sweep, today, None)
            .expect("muhurat close sweep due");
        assert!(
            close_sweep_due_for_session(&cal, utc_sweep, sod_sweep, today, Some(sweep_key))
                .is_none()
        );
    }

    #[test]
    fn test_session_gates_use_explicit_timestamp_trading_day_not_wall_clock() {
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![tickvault_common::config::NseHolidayEntry {
                date: "2026-12-25".to_owned(),
                name: "Christmas".to_owned(),
            }],
            muhurat_trading_dates: Vec::new(),
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");
        let ist_ts = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> (i64, u32) {
            let dt = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap();
            let utc = dt.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS);
            (utc, h * 3600 + mi * 60)
        };
        // 2026-12-16 is a Wednesday (trading day).
        let (wd_utc, wd_reconcile_sod) = ist_ts(2026, 12, 16, 10, 0);
        let (wd_sweep_utc, wd_sweep_sod) = ist_ts(2026, 12, 16, 15, 35);
        assert!(reconcile_window_ok_for_session(
            &cal,
            wd_utc,
            wd_reconcile_sod
        ));
        assert!(
            close_sweep_due_for_session(
                &cal,
                wd_sweep_utc,
                wd_sweep_sod,
                ist_day_number(wd_sweep_utc),
                None,
            )
            .is_some()
        );

        // 2026-12-25 is a configured NSE holiday -> must be false regardless of wall clock.
        let (hol_utc, hol_reconcile_sod) = ist_ts(2026, 12, 25, 10, 0);
        let (hol_sweep_utc, hol_sweep_sod) = ist_ts(2026, 12, 25, 15, 35);
        assert!(!reconcile_window_ok_for_session(
            &cal,
            hol_utc,
            hol_reconcile_sod
        ));
        assert!(
            close_sweep_due_for_session(
                &cal,
                hol_sweep_utc,
                hol_sweep_sod,
                ist_day_number(hol_sweep_utc),
                None,
            )
            .is_none()
        );

        // 2026-12-19 is a Saturday -> must be false regardless of wall clock.
        let (sat_utc, sat_reconcile_sod) = ist_ts(2026, 12, 19, 10, 0);
        let (sat_sweep_utc, sat_sweep_sod) = ist_ts(2026, 12, 19, 15, 35);
        assert!(!reconcile_window_ok_for_session(
            &cal,
            sat_utc,
            sat_reconcile_sod
        ));
        assert!(
            close_sweep_due_for_session(
                &cal,
                sat_sweep_utc,
                sat_sweep_sod,
                ist_day_number(sat_sweep_utc),
                None,
            )
            .is_none()
        );
    }

    /// Wave-29 [O(1) & Log-Storm]: >25k tripwire saturation MUST throttle
    /// `RISK-GAP-02` `error!` logs to powers of two (`1, 2, 4, 8, 16, ...`)
    /// while counting every refusal and resetting at `BookState::clear`.
    #[test]
    fn test_can_admit_sid_power_of_two_throttles_error_logs() {
        use std::sync::atomic::AtomicUsize;
        use tracing_subscriber::layer::SubscriberExt;

        fn keep_callsite_interest_shared() {
            static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
            ANCHOR.get_or_init(|| {
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
            });
        }

        #[derive(Default)]
        struct CodeVisitor {
            is_risk_gap_02: bool,
        }

        impl tracing::field::Visit for CodeVisitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "code" && value == ErrorCode::RiskGapPositionPnl.code_str() {
                    self.is_risk_gap_02 = true;
                }
            }

            fn record_debug(
                &mut self,
                _field: &tracing::field::Field,
                _value: &dyn std::fmt::Debug,
            ) {
            }
        }

        struct RiskGap02Counter(Arc<AtomicUsize>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RiskGap02Counter {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() != tracing::Level::ERROR {
                    return;
                }
                let mut visitor = CodeVisitor::default();
                event.record(&mut visitor);
                if visitor.is_risk_gap_02 {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        keep_callsite_interest_shared();
        let error_logs = Arc::new(AtomicUsize::new(0));
        let subscriber =
            tracing_subscriber::registry().with(RiskGap02Counter(Arc::clone(&error_logs)));

        let mut book = BookState::new();
        for sid in 0..BookState::MAX_TRACKED_SIDS as u64 {
            book.tripwire.insert(sid, 0);
        }

        tracing::subscriber::with_default(subscriber, || {
            // Already-tracked sid is admitted without incrementing refusals or logging.
            assert!(book.can_admit_sid(0));
            assert_eq!(book.sid_refused_count, 0);
            assert_eq!(error_logs.load(Ordering::Relaxed), 0);

            // 16 refusals -> power-of-two logs at 1, 2, 4, 8, 16 (5 logs).
            for i in 0..16u64 {
                assert!(!book.can_admit_sid(100_000 + i));
            }
            assert_eq!(book.sid_refused_count, 16);
            assert_eq!(
                error_logs.load(Ordering::Relaxed),
                5,
                "16 refusals must emit exactly 5 power-of-two RISK-GAP-02 logs (1,2,4,8,16)"
            );

            // 17th refusal is not a power of two -> no additional log.
            assert!(!book.can_admit_sid(200_000));
            assert_eq!(book.sid_refused_count, 17);
            assert_eq!(error_logs.load(Ordering::Relaxed), 5);

            // Daily reset clears the refusal counter so the first refusal next day logs again.
            book.clear();
            assert_eq!(book.sid_refused_count, 0);
            for sid in 0..BookState::MAX_TRACKED_SIDS as u64 {
                book.tripwire.insert(sid, 0);
            }
            assert!(!book.can_admit_sid(300_000));
            assert_eq!(book.sid_refused_count, 1);
            assert_eq!(error_logs.load(Ordering::Relaxed), 6);
        });
    }

    /// Wave-29 [O(1) & Log-Storm]: incremental `sync_pending_paper_order` and
    /// Vec-reusing `rebuild_pending_paper` maintain exact parity with
    /// `oms.active_order_entries()` across placement, self-test entry+close,
    /// fill, cancel, and close-sweep paths.
    #[tokio::test]
    async fn test_pending_paper_incremental_and_rebuild_parity() {
        use std::collections::BTreeSet;

        fn assert_pending_paper_parity(book: &BookState, oms: &OrderManagementSystem) {
            let mut expected: HashMap<(u64, ExchangeSegment), BTreeSet<String>> = HashMap::new();
            for (key_arc, order) in oms.active_order_entries() {
                if key_arc.starts_with("PAPER-") {
                    expected
                        .entry((order.security_id, order.exchange_segment))
                        .or_default()
                        .insert(key_arc.as_ref().to_string());
                }
            }
            assert_eq!(
                book.pending_paper.len(),
                expected.len(),
                "pending_paper instrument key count drifted from oms.active_order_entries()"
            );
            for (key, ids) in &book.pending_paper {
                assert!(
                    !ids.is_empty(),
                    "pending_paper must never keep empty bucket {key:?}"
                );
                let actual_set: BTreeSet<String> =
                    ids.iter().map(|id| id.as_ref().to_string()).collect();
                assert_eq!(
                    actual_set.len(),
                    ids.len(),
                    "duplicate order id in pending_paper bucket {key:?}"
                );
                assert_eq!(
                    expected.get(key),
                    Some(&actual_set),
                    "pending_paper bucket {key:?} drifted from oms.active_order_entries()"
                );
            }
        }

        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();

        // 1) Incremental inserts across multiple instruments and segments.
        let id_a = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let id_b = place_paper(&mut oms, 13, TransactionType::Sell).await;
        let id_c = oms
            .place_order(PlaceOrderRequest {
                security_id: 13,
                exchange_segment: ExchangeSegment::NseEquity,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 1,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            })
            .await
            .expect("paper equity placement"); // APPROVED: test
        let id_d = place_paper(&mut oms, 99, TransactionType::Buy).await;

        for id in [&id_a, &id_b, &id_c, &id_d] {
            book.sync_pending_paper_order(&oms, id, None);
        }
        // Idempotent re-sync must not duplicate ids.
        book.sync_pending_paper_order(&oms, &id_a, None);
        assert_pending_paper_parity(&book, &oms);

        // 2) rebuild_pending_paper reuses existing Vec heap buffers for retained buckets.
        let key_13 = (13, ExchangeSegment::IdxI);
        let ptr_before = book.pending_paper[&key_13].as_ptr();
        let cap_before = book.pending_paper[&key_13].capacity();
        book.rebuild_pending_paper(&oms);
        assert_eq!(
            book.pending_paper[&key_13].as_ptr(),
            ptr_before,
            "rebuild_pending_paper must reuse existing bucket Vec allocation"
        );
        assert_eq!(book.pending_paper[&key_13].capacity(), cap_before);
        assert_pending_paper_parity(&book, &oms);

        // 3) Fill via handle_order_update_event removes terminal order & prunes empty bucket.
        let order_d = oms.order(&id_d).cloned().expect("tracked id_d"); // APPROVED: test
        let fill_d = synthesize_paper_fill(&order_d, 100.0, 0).expect("fill_d"); // APPROVED: test
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &fill_d,
            true,
        )
        .await;
        assert!(!book.has_pending_paper(99, ExchangeSegment::IdxI));
        assert_pending_paper_parity(&book, &oms);

        // 4) Self-test entry -> fill -> close placement -> close fill via process_mark.
        self_test.phase = SelfTestPhase::AwaitingMark;
        self_test.started_at = std::time::Instant::now();
        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 77,
                segment_code: ExchangeSegment::IdxI.binary_code(),
                price: 100.0,
            },
            true,
            None,
        )
        .await;
        assert!(
            book.has_pending_paper(77, ExchangeSegment::IdxI),
            "self-test close order must enter pending_paper incrementally"
        );
        assert_pending_paper_parity(&book, &oms);

        process_mark(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            MarkUpdate {
                security_id: 77,
                segment_code: ExchangeSegment::IdxI.binary_code(),
                price: 101.0,
            },
            true,
            None,
        )
        .await;
        assert_eq!(self_test.phase, SelfTestPhase::Idle);
        assert!(!book.has_pending_paper(77, ExchangeSegment::IdxI));
        assert_pending_paper_parity(&book, &oms);

        // 5) Single-order cancel + incremental sync.
        oms.cancel_order(&id_c)
            .await
            .expect("cancel paper equity order"); // APPROVED: test
        book.sync_pending_paper_order(&oms, &id_c, None);
        assert!(!book.has_pending_paper(13, ExchangeSegment::NseEquity));
        assert_pending_paper_parity(&book, &oms);

        // 5b) Hostile-review R3-HIGH-1 regression: non-fill terminal update
        // arriving under a broker alias + correlation_id must remove the
        // canonical `PAPER-*` id from `pending_paper` (never strand it).
        let order_b = oms.order(&id_b).cloned().expect("tracked id_b"); // APPROVED: test
        let mut alias_cancel = synthesize_paper_fill(&order_b, 100.0, 0).expect("base update"); // APPROVED: test
        alias_cancel.order_no = "BROKER-ALIAS-999".to_owned();
        alias_cancel.status = "CANCELLED".to_owned();
        alias_cancel.traded_qty = 0;
        alias_cancel.traded_price = 0.0;
        alias_cancel.avg_traded_price = 0.0;
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &alias_cancel,
            true,
        )
        .await;
        assert_pending_paper_parity(&book, &oms);
        assert_eq!(
            book.pending_paper.get(&key_13).map(Vec::len),
            Some(1),
            "only id_a should remain pending on key_13 after alias-resolved cancel of id_b"
        );

        // 6) Bulk market_close_sweep clears all remaining pending orders.
        market_close_sweep(&mut oms, &mut book).await;
        assert!(book.pending_paper.is_empty());
        assert_pending_paper_parity(&book, &oms);
    }

    /// Regression (2026-12-24): the once-a-day close sweep passed every
    /// cancel through the 10-a-second order limit, so with 25 paper orders
    /// open about 15 were refused, never tried again, and stayed fillable
    /// until the 16:00 reset.
    #[tokio::test]
    async fn test_regression_market_close_sweep_closes_more_orders_than_the_rate_limit() {
        // 25 places and one cancel spend the second's 26 orders; every later
        // cancel of the sweep is refused.
        let mut oms = make_oms_with_rate(26);
        let mut book = BookState::new();
        for sid in 0..25u64 {
            let id = place_paper(&mut oms, 1_000 + sid, TransactionType::Buy).await;
            book.sync_pending_paper_order(&oms, &id, None);
        }
        assert_eq!(oms.active_order_count(), 25);
        market_close_sweep(&mut oms, &mut book).await;
        assert_eq!(oms.active_order_count(), 0, "every paper order is closed");
        assert!(book.pending_paper.is_empty());
        assert!(
            oms.all_orders()
                .values()
                .all(|o| o.traded_qty == 0 && o.is_terminal()),
            "closed, never filled"
        );
    }

    #[tokio::test]
    async fn test_unknown_order_no_update_skips_rebuild_pending_paper() {
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();

        let id_a = place_paper(&mut oms, 13, TransactionType::Buy).await;
        let id_b = place_paper(&mut oms, 14, TransactionType::Buy).await;
        book.sync_pending_paper_order(&oms, &id_a, None);
        book.sync_pending_paper_order(&oms, &id_b, None);
        assert_eq!(book.rebuild_pending_paper_calls, 0);
        assert!(book.has_pending_paper(13, ExchangeSegment::IdxI));
        assert!(book.has_pending_paper(14, ExchangeSegment::IdxI));

        // 1) Unknown broker order_no (non-fill CANCELLED) must NOT trigger rebuild_pending_paper.
        let order_a = oms.order(&id_a).cloned().expect("tracked id_a"); // APPROVED: test
        let mut unknown_cancel = synthesize_paper_fill(&order_a, 100.0, 0).expect("base update"); // APPROVED: test
        unknown_cancel.order_no = "UNTRACKED-BROKER-777".to_owned();
        unknown_cancel.correlation_id = "UNTRACKED-CORR-777".to_owned();
        unknown_cancel.status = "CANCELLED".to_owned();
        unknown_cancel.traded_qty = 0;
        unknown_cancel.traded_price = 0.0;
        unknown_cancel.avg_traded_price = 0.0;
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &unknown_cancel,
            true,
        )
        .await;
        assert_eq!(
            book.rebuild_pending_paper_calls, 0,
            "unknown order_no CANCELLED update must skip rebuild_pending_paper in O(1)"
        );
        assert!(book.has_pending_paper(13, ExchangeSegment::IdxI));
        assert!(book.has_pending_paper(14, ExchangeSegment::IdxI));

        // 2) Unknown broker order_no carrying a fill (orphan fill) must ALSO skip rebuild.
        let mut unknown_fill = synthesize_paper_fill(&order_a, 100.0, 0).expect("base update"); // APPROVED: test
        unknown_fill.order_no = "UNTRACKED-BROKER-888".to_owned();
        unknown_fill.correlation_id = "UNTRACKED-CORR-888".to_owned();
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &unknown_fill,
            true,
        )
        .await;
        assert_eq!(
            book.rebuild_pending_paper_calls, 0,
            "unknown order_no fill update must skip rebuild_pending_paper in O(1)"
        );

        // 3) Known order TRADED fill syncs incrementally via canonical id (0 rebuilds).
        let fill_a = synthesize_paper_fill(&order_a, 100.0, 0).expect("fill_a"); // APPROVED: test
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &fill_a,
            true,
        )
        .await;
        assert_eq!(book.rebuild_pending_paper_calls, 0);
        assert!(!book.has_pending_paper(13, ExchangeSegment::IdxI));
        assert!(book.has_pending_paper(14, ExchangeSegment::IdxI));

        // 4) Err(InvalidTransition) on terminal id_a while id_b is still pending must skip rebuild.
        let mut invalid_after_traded = fill_a;
        invalid_after_traded.status = "PENDING".to_owned();
        handle_order_update_event(
            &mut oms,
            &mut risk,
            &mut book,
            &mut self_test,
            &ctx,
            &invalid_after_traded,
            true,
        )
        .await;
        assert_eq!(
            book.rebuild_pending_paper_calls, 0,
            "Err(InvalidTransition) must skip rebuild_pending_paper in O(1)"
        );
        assert!(book.has_pending_paper(14, ExchangeSegment::IdxI));
    }

    #[tokio::test]
    async fn test_wave44_owner_stop_survives_1600_ist_daily_reset() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tickvault_common::owner_control::{Action, RuntimeHalt};
        use tickvault_trading::risk::engine::RiskAlertSink;

        #[derive(Clone, Default)]
        struct CountSink(Arc<AtomicUsize>);
        impl RiskAlertSink for CountSink {
            fn fire_risk_halt(&self, _reason: &'static str) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let ctx = make_ctx();
        let dir = std::env::temp_dir().join(format!(
            "tv-wave44-owner-reset-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let now_utc = chrono::Utc::now().timestamp();
        let now_ist_ns = (now_utc + i64::from(IST_UTC_OFFSET_SECONDS)) * 1_000_000_000;
        ctx.owner.load(&dir.join("owner.json"), now_ist_ns);

        let sink = CountSink::default();
        let mut oms = make_oms();
        let mut risk = make_risk();
        risk.set_alert_sink(Box::new(sink.clone()));
        let mut book = BookState::new();
        let mut self_test = SelfTestState::new();
        let mut owner_sync = owner_arm::OwnerSync::default();

        // Day 1: owner presses Stop; risk halts and emits 1 alert.
        assert!(
            ctx.owner
                .apply(&Action::Stop, "w44-stop-1", now_ist_ns)
                .is_ok()
        );
        for _ in 0..200 {
            owner_arm::drive_owner(
                &mut owner_sync,
                &mut oms,
                &mut risk,
                &mut book,
                &ctx,
                now_utc,
            )
            .await;
            if ctx.owner.stop_told() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(risk.is_halted());
        assert!(risk.owner_stop_in_force());
        assert_eq!(sink.0.load(Ordering::SeqCst), 1);

        // 16:00 IST daily reset wipes RiskEngine halt, then owner_sync.on_daily_reset()
        // + drive_owner immediately re-applies ManualHalt WITHOUT a duplicate alert!
        book_watch::reset_day(&mut risk, &mut oms, &mut book, &mut self_test, &ctx);
        assert!(
            !risk.is_halted(),
            "reset_day clears risk halt before re-application"
        );
        owner_sync.on_daily_reset();
        owner_arm::drive_owner(
            &mut owner_sync,
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            now_utc,
        )
        .await;
        assert!(
            risk.is_halted() && risk.owner_stop_in_force(),
            "owner Stop must immediately re-apply after 16:00 IST daily reset"
        );
        assert_eq!(
            sink.0.load(Ordering::SeqCst),
            1,
            "re-applying an already-told stop on Day 2 must NOT send a second Critical page"
        );
        let report = ctx.owner.runtime(now_ist_ns).expect("runtime reported"); // APPROVED: test
        assert_eq!(report.halt, RuntimeHalt::Owner);

        // Defense-in-depth: even if risk.reset_daily() runs WITHOUT on_daily_reset(),
        // drive_owner's `!risk.is_halted()` check still re-applies ManualHalt immediately.
        risk.reset_daily();
        assert!(!risk.is_halted());
        owner_arm::drive_owner(
            &mut owner_sync,
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            now_utc,
        )
        .await;
        assert!(risk.is_halted() && risk.owner_stop_in_force());
        assert_eq!(sink.0.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave44_owner_sync_on_daily_reset_clears_latch() {
        let mut sync = owner_arm::OwnerSync::default();
        sync.on_daily_reset();
        // Calling on_daily_reset() repeatedly on a fresh or active OwnerSync is idempotent.
        let ctx = make_ctx();
        let mut oms = make_oms();
        let mut risk = make_risk();
        let mut book = BookState::new();
        let now_utc = chrono::Utc::now().timestamp();
        owner_arm::drive_owner(&mut sync, &mut oms, &mut risk, &mut book, &ctx, now_utc).await;
        sync.on_daily_reset();
        assert!(!risk.is_halted());
    }

    #[tokio::test]
    async fn test_wave44_dual_session_muhurat_book_watch_reconcile_and_tracker() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-12-25".to_owned(),
                name: "Christmas".to_owned(),
            }],
            muhurat_trading_dates: vec![
                // Dual-session regular Thursday 2026-11-19 + evening Muhurat 18:15-19:15.
                MuhuratTradingEntry {
                    date: "2026-11-19".to_owned(),
                    name: "Dual Evening Muhurat".to_owned(),
                    session_start_ist: "18:15".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
                // Dual-session regular Wednesday 2026-11-18 + pre-09:15 session 07:30-08:30.
                MuhuratTradingEntry {
                    date: "2026-11-18".to_owned(),
                    name: "Dual Morning Special".to_owned(),
                    session_start_ist: "07:30".to_owned(),
                    session_end_ist: "08:30".to_owned(),
                },
                // Cut-short Friday 2026-11-20 09:15-12:30 (replaces ordinary hours).
                MuhuratTradingEntry {
                    date: "2026-11-20".to_owned(),
                    name: "Shortened Friday".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "12:30".to_owned(),
                },
                // Sunday Muhurat 2026-11-08 18:15-19:15 (replaces ordinary hours).
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Diwali Muhurat".to_owned(),
                    session_start_ist: "18:15".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
                // Saturday Drill 2026-05-16 09:15-12:30 with break 10:00-11:30.
                MuhuratTradingEntry {
                    date: "2026-05-16".to_owned(),
                    name: "Saturday Drill".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "12:30".to_owned(),
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: "2026-05-16".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/DRILL".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let cal = TradingCalendar::from_config(&trading)
            .and_then(|c| c.with_special_days(&special))
            .expect("calendar builds"); // APPROVED: test

        let at = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> (i64, u32) {
            let utc = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap()
                .and_utc()
                .timestamp()
                - i64::from(IST_UTC_OFFSET_SECONDS);
            (utc, h * 3600 + mi * 60)
        };

        // 1. Dual-session Thursday (regular + evening Muhurat): BOTH sessions active!
        for (h, mi, expect_price, expect_rec) in [
            (10, 0, true, true),   // regular session morning
            (15, 29, true, true),  // regular session just before close
            (15, 32, false, true), // regular 5-min reconcile tail + live MCX
            (16, 30, false, true), // between NSE & Muhurat, still inside live MCX
            (18, 30, true, true),  // inside evening Muhurat + live MCX
            (19, 17, false, true), // evening Muhurat 5-min tail + live MCX
            (19, 25, false, true), // after evening Muhurat tail, still inside live MCX
        ] {
            let (utc, sod) = at(2026, 11, 19, h, mi);
            assert_eq!(
                book_watch::prices_expected(&cal, utc, sod),
                expect_price,
                "dual Thu {h:02}:{mi:02} prices_expected"
            );
            assert_eq!(
                reconcile_window_ok_for_session(&cal, utc, sod),
                expect_rec,
                "dual Thu {h:02}:{mi:02} reconcile_window"
            );
        }

        // 2. Dual-session Wednesday (pre-09:15 special + regular): BOTH sessions active!
        let (utc_early, sod_early) = at(2026, 11, 18, 8, 0);
        let (utc_gap, sod_gap) = at(2026, 11, 18, 8, 45);
        let (utc_reg, sod_reg) = at(2026, 11, 18, 11, 0);
        assert!(book_watch::prices_expected(&cal, utc_early, sod_early));
        assert!(reconcile_window_ok_for_session(&cal, utc_early, sod_early));
        assert!(!book_watch::prices_expected(&cal, utc_gap, sod_gap));
        assert!(!reconcile_window_ok_for_session(&cal, utc_gap, sod_gap));
        assert!(book_watch::prices_expected(&cal, utc_reg, sod_reg));
        assert!(reconcile_window_ok_for_session(&cal, utc_reg, sod_reg));

        // 3. Cut-short Friday (09:15-12:30): afternoon 14:00 is CLOSED!
        let (utc_am, sod_am) = at(2026, 11, 20, 10, 0);
        let (utc_pm, sod_pm) = at(2026, 11, 20, 14, 0);
        assert!(book_watch::prices_expected(&cal, utc_am, sod_am));
        assert!(reconcile_window_ok_for_session(&cal, utc_am, sod_am));
        assert!(!book_watch::prices_expected(&cal, utc_pm, sod_pm));
        assert!(!reconcile_window_ok_for_session(&cal, utc_pm, sod_pm));

        // 4. Saturday Drill break 10:00-11:30: Part 1 keeps its 5-min reconcile tail
        // [10:00, 10:05), quiet in mid-break, active before & after.
        let (utc_p1, sod_p1) = at(2026, 5, 16, 9, 30);
        let (utc_p1_tail, sod_p1_tail) = at(2026, 5, 16, 10, 2);
        let (utc_p1_after_tail, sod_p1_after_tail) = at(2026, 5, 16, 10, 5);
        let (utc_brk, sod_brk) = at(2026, 5, 16, 10, 30);
        let (utc_p2, sod_p2) = at(2026, 5, 16, 11, 45);
        let (utc_p2_tail, sod_p2_tail) = at(2026, 5, 16, 12, 32);
        let (utc_p2_after, sod_p2_after) = at(2026, 5, 16, 12, 35);
        assert!(book_watch::prices_expected(&cal, utc_p1, sod_p1));
        assert!(reconcile_window_ok_for_session(&cal, utc_p1, sod_p1));
        assert!(!book_watch::prices_expected(&cal, utc_p1_tail, sod_p1_tail));
        assert!(reconcile_window_ok_for_session(
            &cal,
            utc_p1_tail,
            sod_p1_tail
        ));
        assert!(!reconcile_window_ok_for_session(
            &cal,
            utc_p1_after_tail,
            sod_p1_after_tail
        ));
        assert!(!book_watch::prices_expected(&cal, utc_brk, sod_brk));
        assert!(!reconcile_window_ok_for_session(&cal, utc_brk, sod_brk));
        assert!(book_watch::prices_expected(&cal, utc_p2, sod_p2));
        assert!(reconcile_window_ok_for_session(&cal, utc_p2, sod_p2));
        assert!(reconcile_window_ok_for_session(
            &cal,
            utc_p2_tail,
            sod_p2_tail
        ));
        assert!(!reconcile_window_ok_for_session(
            &cal,
            utc_p2_after,
            sod_p2_after
        ));

        // 4b. Finding #9: close_sweep_due_for_session mirrors own_session_secs and
        // latches per session close window so dual-session weekdays & 2-part drills
        // sweep once at EACH session close without leaking across regular hours.
        // Dual-session Thu (regular 09:15-15:30 + evening Muhurat 18:15-19:15):
        let (thu_reg_u, thu_reg_s) = at(2026, 11, 19, 15, 35);
        let (thu_gap_u, thu_gap_s) = at(2026, 11, 19, 16, 30);
        let (thu_eve_u, thu_eve_s) = at(2026, 11, 19, 19, 10);
        let thu_day = ist_day_number(thu_reg_u);
        let k_thu_reg = close_sweep_due_for_session(&cal, thu_reg_u, thu_reg_s, thu_day, None)
            .expect("dual Thu regular close sweep due");
        assert!(
            close_sweep_due_for_session(&cal, thu_reg_u, thu_reg_s, thu_day, Some(k_thu_reg))
                .is_none()
        );
        assert!(
            close_sweep_due_for_session(&cal, thu_gap_u, thu_gap_s, thu_day, Some(k_thu_reg))
                .is_none()
        );
        let k_thu_eve =
            close_sweep_due_for_session(&cal, thu_eve_u, thu_eve_s, thu_day, Some(k_thu_reg))
                .expect("dual Thu evening Muhurat close sweep due after regular sweep");
        assert_ne!(k_thu_reg, k_thu_eve);
        assert!(
            close_sweep_due_for_session(&cal, thu_eve_u, thu_eve_s, thu_day, Some(k_thu_eve))
                .is_none()
        );

        // Dual-session Wed (pre-09:15 special 07:45-08:30 + regular 09:15-15:30):
        let (wed_early_u, wed_early_s) = at(2026, 11, 18, 8, 25);
        let (wed_mid_u, wed_mid_s) = at(2026, 11, 18, 10, 0);
        let (wed_reg_u, wed_reg_s) = at(2026, 11, 18, 15, 35);
        let wed_day = ist_day_number(wed_early_u);
        let k_wed_early =
            close_sweep_due_for_session(&cal, wed_early_u, wed_early_s, wed_day, None)
                .expect("dual Wed pre-09:15 special close sweep due");
        // Must NOT leak into regular trading hours at 10:00 even if unlatched!
        assert!(close_sweep_due_for_session(&cal, wed_mid_u, wed_mid_s, wed_day, None).is_none());
        let k_wed_reg =
            close_sweep_due_for_session(&cal, wed_reg_u, wed_reg_s, wed_day, Some(k_wed_early))
                .expect("dual Wed regular 15:30 close sweep due after pre-09:15 sweep");
        assert_ne!(k_wed_early, k_wed_reg);

        // Cut-short Fri (09:15-12:30): sweeps at 12:25, same window key at 15:35 does not re-sweep.
        let (fri_close_u, fri_close_s) = at(2026, 11, 20, 12, 25);
        let (fri_late_u, fri_late_s) = at(2026, 11, 20, 15, 35);
        let fri_day = ist_day_number(fri_close_u);
        let k_fri = close_sweep_due_for_session(&cal, fri_close_u, fri_close_s, fri_day, None)
            .expect("cut-short Fri close sweep due at 12:25");
        assert!(
            close_sweep_due_for_session(&cal, fri_late_u, fri_late_s, fri_day, Some(k_fri))
                .is_none()
        );

        // Two-part Saturday Drill (09:15-10:00, break 10:00-11:30, 11:30-12:30):
        let (dr_p1_u, dr_p1_s) = at(2026, 5, 16, 10, 1);
        let (dr_p2_u, dr_p2_s) = at(2026, 5, 16, 12, 25);
        let dr_day = ist_day_number(dr_p1_u);
        let k_dr_p1 = close_sweep_due_for_session(&cal, dr_p1_u, dr_p1_s, dr_day, None)
            .expect("drill Part 1 close sweep due during break");
        let k_dr_p2 = close_sweep_due_for_session(&cal, dr_p2_u, dr_p2_s, dr_day, Some(k_dr_p1))
            .expect("drill Part 2 close sweep due after Part 1 sweep");
        assert_ne!(k_dr_p1, k_dr_p2);

        // 5. End-to-end tracker behavior on dual-session Thursday (2026-11-19):
        // orders aged 35s resend at 10:00 IST (regular), are blocked at 16:30 IST (gap),
        // and resend at 18:30 IST (evening Muhurat).
        let mut ctx = make_ctx();
        ctx.calendar = Arc::new(cal);
        for (h, mi, expect_resent) in [(10, 0, true), (16, 30, false), (18, 30, true)] {
            let (ts_utc, ts_sod) = at(2026, 11, 19, h, mi);
            let now_us = ts_utc * 1_000_000;
            let mut oms = make_oms();
            let mut snap = oms.snapshot_safety_state();
            snap.active_orders.push(ManagedOrder {
                order_id: format!("DUAL-{h:02}{mi:02}"),
                correlation_id: format!("corr-dual-{h:02}{mi:02}"),
                security_id: 13,
                exchange_segment: ExchangeSegment::IdxI,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 1,
                price: 100.0,
                trigger_price: 0.0,
                status: tickvault_common::order_types::OrderStatus::Pending,
                traded_qty: 0,
                avg_traded_price: 0.0,
                lot_size: 1,
                created_at_us: now_us - 35_000_000,
                updated_at_us: now_us - 35_000_000,
                needs_reconciliation: false,
                modification_count: 0,
            });
            oms.restore_safety_state(&snap, u64::try_from(ts_utc).unwrap_or(0), true)
                .expect("restore active order"); // APPROVED: test
            let mut risk = make_risk();
            let mut book = BookState::new();
            let mut self_test = SelfTestState::new();
            let mut t = tracker::OrderTracker::new();
            drive_tracker_at(
                &mut t,
                &mut oms,
                &mut risk,
                &mut book,
                &mut self_test,
                &ctx,
                now_us,
                ts_sod,
            )
            .await;
            let expected_orders = if expect_resent { 2 } else { 1 };
            assert_eq!(
                oms.all_orders().len(),
                expected_orders,
                "dual Thu {h:02}:{mi:02} expected_resent={expect_resent}"
            );
        }
    }

    #[tokio::test]
    async fn test_wave44_ws_terminal_sublot_flags_needs_reconciliation_and_o_n_plus_m_boot() {
        use tickvault_common::order_types::OrderStatus;
        use tickvault_trading::safety_state::{
            OmsSafetySnapshot, PositionSnapshotEntry, RiskSafetySnapshot,
            SAFETY_STATE_SCHEMA_VERSION, SafetyLoadOutcome, TradingSafetyState,
        };

        // Part 1: WS terminal sub-lot remainder flags needs_reconciliation.
        let mut oms = make_oms();
        let id = oms
            .place_order(PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 120.0,
                trigger_price: 0.0,
                lot_size: 25,
                expiry_date: None,
            })
            .await
            .expect("place order"); // APPROVED: test
        let mut u: OrderUpdate = serde_json::from_str("{}").expect("default update"); // APPROVED: test
        u.order_no = id.clone();
        u.status = "CANCELLED".to_owned();
        u.traded_qty = 35;
        u.avg_traded_price = 120.0;
        u.exchange = "NSE".to_owned();
        u.segment = "D".to_owned();
        let fill = oms.handle_order_update(&u).expect("valid").expect("1 lot");
        assert_eq!(fill.fill_lots, 1);
        assert!(
            oms.order(&id).expect("tracked").needs_reconciliation,
            "WS terminal sub-lot remainder must flag needs_reconciliation"
        );

        // Part 2: O(N + M) boot restore union over 500 disjoint risk positions
        // and 500 disjoint active partially-filled orders (1,000 total keys).
        let mut positions = Vec::with_capacity(500);
        for sid in 1..=500u64 {
            positions.push(PositionSnapshotEntry {
                security_id: sid,
                exchange_segment: ExchangeSegment::NseFno,
                info: tickvault_trading::risk::PositionInfo {
                    net_lots: 2,
                    avg_entry_price: 100.0,
                    realized_pnl: 0.0,
                    lot_size: 25,
                },
                mark_price: Some(105.0),
            });
        }
        let mut active_orders = Vec::with_capacity(500);
        for sid in 501..=1_000u64 {
            active_orders.push(ManagedOrder {
                order_id: format!("BOOT-ORD-{sid}"),
                correlation_id: format!("corr-{sid}"),
                security_id: sid,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 100.0,
                trigger_price: 0.0,
                status: OrderStatus::PartTraded,
                traded_qty: 25,
                avg_traded_price: 100.0,
                lot_size: 25,
                created_at_us: 1_000,
                updated_at_us: 1_000,
                needs_reconciliation: false,
                modification_count: 0,
            });
        }
        let now_utc = chrono::Utc::now().timestamp();
        let cal = make_ctx().calendar;
        let epoch = reset_epoch_at(&cal, now_utc);
        let state = TradingSafetyState {
            schema_version: SAFETY_STATE_SCHEMA_VERSION,
            ist_day_ordinal: ist_day_number(now_utc),
            reset_epoch: epoch,
            saved_at_epoch_secs: u64::try_from(now_utc).unwrap_or(0),
            risk: RiskSafetySnapshot {
                total_realized_pnl: 0.0,
                halted: false,
                halt_reason: None,
                positions,
                charges: Default::default(),
            },
            oms: OmsSafetySnapshot {
                order_budget: make_oms().snapshot_safety_state().order_budget,
                paper_order_counter: 1_001,
                halt: None,
                active_orders,
                order_no_aliases: vec![],
                multi_slice_correlations: vec![],
                booked_baselines: vec![],
            },
        };

        let mut boot_risk = make_risk();
        let mut boot_oms = make_oms();
        let mut boot_book = BookState::new();
        let (ok, _) = apply_safety_boot_outcome(
            SafetyLoadOutcome::Loaded(Box::new(state)),
            &mut boot_risk,
            &mut boot_oms,
            &mut boot_book,
            &cal,
            now_utc,
        );
        assert!(ok, "boot restore must succeed");
        assert_eq!(boot_book.mirror.len(), 500);
        // 500 risk-only keys get baseline = +2; 500 active-order-only keys get baseline = -1.
        assert_eq!(boot_book.restored_order_fold_baseline.len(), 1_000);
        assert_eq!(
            boot_book
                .restored_order_fold_baseline
                .get(&(1, ExchangeSegment::NseFno)),
            Some(&2)
        );
        assert_eq!(
            boot_book
                .restored_order_fold_baseline
                .get(&(501, ExchangeSegment::NseFno)),
            Some(&-1)
        );
        let recon = local_reconcile_with_baseline(
            &boot_oms,
            &boot_risk,
            &boot_book.mirror,
            Some(&boot_book.restored_order_fold_baseline),
            &mut ReconcileScratch::default(),
        );
        assert_eq!(
            recon.divergences, 0,
            "O(N+M) restored union baseline must reconcile cleanly with zero false divergences"
        );
    }

    #[test]
    fn test_wave51_budget_saturday_reconcile_window_and_daily_reset() {
        use tickvault_common::config::MuhuratTradingEntry;
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:45:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-01-31".to_owned(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .and_then(|c| {
            c.with_special_days(&SpecialSessionsConfig {
                order_rules_enabled: false,
                days: vec![SpecialDayEntry {
                    date: "2026-01-31".to_owned(),
                    kind: SpecialDayKind::FullDay,
                    circular: "NSE/BUDGET/2026".to_owned(),
                    break_start_ist: String::new(),
                    break_end_ist: String::new(),
                }],
                strategy_rules: Vec::new(),
            })
        })
        .expect("calendar");
        let ist_ts = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| -> (i64, u32) {
            let dt = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, s)
                .unwrap();
            let utc = dt.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS);
            (utc, h * 3600 + mi * 60 + s)
        };
        let budget_sat = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let closed_sun = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let winter_fri = chrono::NaiveDate::from_ymd_opt(2026, 1, 30).unwrap();
        let summer_tue = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();

        // Budget Saturday reconcile window opens [09:00, 15:50) (RECONCILE_WINDOW_END_SECS_OF_DAY_IST)
        // and closes at 15:50 (no evening MCX).
        let (u_0859, s_0859) = ist_ts(2026, 1, 31, 8, 59, 59);
        let (u_0900, s_0900) = ist_ts(2026, 1, 31, 9, 0, 0);
        let (u_1549, s_1549) = ist_ts(2026, 1, 31, 15, 49, 59);
        let (u_1550, s_1550) = ist_ts(2026, 1, 31, 15, 50, 0);
        let (u_1800, s_1800) = ist_ts(2026, 1, 31, 18, 0, 0);
        assert!(!reconcile_window_ok_for_session(&cal, u_0859, s_0859));
        assert!(reconcile_window_ok_for_session(&cal, u_0900, s_0900));
        assert!(reconcile_window_ok_for_session(&cal, u_1549, s_1549));
        assert!(!reconcile_window_ok_for_session(&cal, u_1550, s_1550));
        assert!(!reconcile_window_ok_for_session(&cal, u_1800, s_1800));

        // Closed Sunday: never reconciles.
        let (su_1000, ss_1000) = ist_ts(2026, 2, 1, 10, 0, 0);
        assert!(!reconcile_window_ok_for_session(&cal, su_1000, ss_1000));

        // Winter Friday & summer Tuesday keep evening MCX reconcile tails.
        let (fu_2359, fs_2359) = ist_ts(2026, 1, 30, 23, 59, 59);
        assert!(reconcile_window_ok_for_session(&cal, fu_2359, fs_2359));
        let (tu_2334, ts_2334) = ist_ts(2026, 7, 14, 23, 34, 59);
        let (tu_2335, ts_2335) = ist_ts(2026, 7, 14, 23, 35, 0);
        assert!(reconcile_window_ok_for_session(&cal, tu_2334, ts_2334));
        assert!(!reconcile_window_ok_for_session(&cal, tu_2335, ts_2335));

        // daily_reset_secs_for_date: Budget Sat resets at 16:00, closed Sun at 16:00,
        // winter Fri at 24:00, summer Tue at 23:35.
        assert_eq!(
            daily_reset_secs_for_date(&cal, budget_sat),
            DAILY_RESET_SECS_OF_DAY_IST
        );
        assert_eq!(
            daily_reset_secs_for_date(&cal, closed_sun),
            DAILY_RESET_SECS_OF_DAY_IST
        );
        assert_eq!(daily_reset_secs_for_date(&cal, winter_fri), SECONDS_PER_DAY);
        assert_eq!(
            daily_reset_secs_for_date(&cal, summer_tue),
            23 * 3600 + 35 * 60
        );
    }

    #[test]
    fn test_wave58_book_state_pre_resolved_metrics_emit_under_local_recorder() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let book = BookState::new();
            book.metrics.order_update_foreign_source.increment(2);
            book.metrics.order_update_consumed.increment(3);
            book.metrics.orphan_fill_updates.increment(1);
            book.metrics.unmappable_segment_marks.increment(1);
            book.metrics.paper_fills_resting.increment(4);
            book.metrics.paper_fills_deferred.increment(1);
            book.metrics.paper_fills_synthesized.increment(2);
        });
        let rendered = handle.render();
        for expected in [
            "tv_order_update_events_total{outcome=\"foreign_source\"} 2",
            "tv_order_update_events_total{outcome=\"consumed\"} 3",
            "tv_oms_orphan_fill_updates_total 1",
            "tv_order_runtime_unmappable_segment_marks_total 1",
            "tv_paper_fills_resting_total 4",
            "tv_paper_fills_deferred_total 1",
            "tv_paper_fills_synthesized_total 2",
        ] {
            assert!(
                rendered.lines().any(|l| l == expected),
                "missing pre-resolved series `{expected}` in:\n{rendered}"
            );
        }
    }
}
