//! Dhan REST-only auth bootstrap — Phase A of the Dhan-live-feed removal.
//!
//! **Operator directive (2026-07-13, verbatim):** "now remove this entire
//! Dhan live websocket feed instruments subscription even entire live
//! websocket feed itself... As of now only Groww and Dhan historical api
//! pull as we discussed last night along with option chain."
//!
//! With `feeds.dhan_enabled = false` the Dhan lane (`start_dhan_lane`) never
//! runs — and before Phase A that killed EVERY Dhan-REST subsystem as a side
//! effect, because the TokenManager and the `spawn_post_market_tasks` seam
//! live exclusively inside the lane / fast-boot arm. This module brings up
//! the RETAINED Dhan REST surface WITHOUT any WebSocket:
//!
//! 1. dual-instance SSM lock BEFORE any mint (lock-before-mint,
//!    `dual-instance-lock-2026-07-04.md` §2 — reuses
//!    `tickvault_core::instance_lock` exactly as the lane does). The two
//!    failure classes are handled DIFFERENTLY (2026-07-13 hostile-review
//!    HIGH — the lurk-and-steal fix; recorded in
//!    `dual-instance-lock-2026-07-04.md` §3.5):
//!    - **AlreadyHeld** (`stage = "already_held"`): bounded patience of
//!      [`DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS`] cumulative backoff
//!      (≫ the 90s lock TTL, so our OWN previous process's stale entry
//!      from a deploy/daily-restart clears inside the window and we
//!      acquire) — then the stack pages ONCE (`DualInstanceDetected`) and
//!      **PARKS permanently**: no further SSM polling, so a genuine live
//!      peer's lock can structurally NEVER be seized via the 90s
//!      stale-takeover the moment that peer restarts. Restart is the only
//!      retry. The holder's machine label is for the operator to read (the
//!      EC2 instance id on AWS since 2026-12-24, `local` anywhere else), not
//!      for this code to compare: two laptops both read `local`, and an
//!      unanswered metadata read does too. So the bounded window applies to
//!      ALL AlreadyHeld holders, same- and different-machine alike.
//!    - **SSM transport errors** (`stage = "ssm_transport"`): bounded
//!      exponential backoff (cap [`DHAN_REST_STACK_SSM_RETRY_CAP_SECS`]),
//!      retried forever in the background — an SSM outage proves nothing
//!      about peers, and fail-closed means no mint until the lock is held.
//!    Either way the process is NEVER halted and the Groww feed / shared
//!    infra are NEVER blocked by this task;
//! 2. `TokenManager::initialize` (SSM creds → TOTP → JWT) with the SAME
//!    `instance_lock_held` wiring (RESILIENCE-03 mint tripwire), then
//!    `set_global_token_manager` + `feed_runtime.set_live_token_manager` so
//!    the token gauges read this manager;
//! 3. the token renewal loop + the mid-session profile watchdog (SILENT
//!    since 2026-07-14 — coded errors/counters only; terminal re-mint
//!    failure pages the family-(c) `AuthenticationFailed` Critical), the
//!    GAP-02 900s stale-token sweep, the GAP-06 re-homed token-health
//!    gauge poller (`dhan-rest-only-noise-lock-2026-07-14.md`), and — since
//!    PR-C2 (2026-07-14) — the 10s /health token-block writer re-homed from
//!    the deleted lane's `spawn_token_health_writer` (without it GET
//!    /health would report the token invalid forever);
//! 4. the per-minute `spot_1m_rest` scheduler and the per-minute
//!    `option_chain_1m` scheduler / entitlement probe — mirroring
//!    `main.rs::spawn_post_market_tasks` (incl. the spot→chain sequencing
//!    watch channel and the existing `[spot_1m_rest]` /
//!    `[option_chain_1m]` config gates);
//! **Deliberately NOT spawned (PR-C2 truth-sync, 2026-07-14):** the
//! prev-day OHLCV fetch (module DELETED in PR-C3, 2026-07-14), the EOD
//! digest (its `EndOfDayDigest` event variant survives emitterless in core;
//! the emit died with the lane), and the WS pool / universe build / SLO
//! publisher / the 15:31 cross-verify SPAWN — all DELETED in PR-C2 with the
//! lane (the cross_verify_1m_boot.rs FILE was deleted in PR-C3, 2026-07-14). The
//! orphan-position watchdog moved OFF this list in PR-C2 (RE-HOMED into
//! this stack — see its spawn below). ALSO not spawned, since 2026-07-14
//! (operator Dhan noise lock, `dhan-rest-only-noise-lock-2026-07-14.md` +
//! `websocket-connection-scope-lock.md` §A.1), the ORDER-UPDATE WS (the
//! PR-C1/Q4-i functional-dormant spawn is RETIRED: it opened a daily
//! socket to a demonstrably RST-flaky Dhan endpoint that protected
//! nothing while dry_run=true — events were counted-then-DISCARDED — and
//! was the stack's only HIGH-page noise source, WS-GAP-10; the core
//! module `order_update_connection.rs` stays DORMANT for the live-trading
//! re-wire, which needs a fresh dated quote in the scope-lock file first)
//! and the REST canary (retired the same day — the spot/chain legs
//! self-detect REST death via their own escalation edges).
//!
//! **Single Dhan surface by construction (PR-C2, 2026-07-14):** with the
//! lane DELETED, this stack is spawned UNCONDITIONALLY from main.rs' single
//! boot path — there is no Dhan-ON branch left to exclude against. A raw
//! boot TOML still carrying `dhan_enabled = true` is an illegal
//! post-retirement config: main.rs logs it loudly and IGNORES it (no lane
//! exists to start), and the /api/feeds handler 409-refuses a Dhan enable
//! unconditionally. The pre-C2 mutual-exclusion machinery (spawn gated on
//! the raw-TOML `is_dhan_config_enabled() == false`, the runtime
//! cold-start supervisor refusal) died with the lane; a process-global
//! once-guard still rejects a double spawn.
//!
//! **Panic honesty (the TICK-FLUSH-01 precedent):** the release profile sets
//! `panic = "abort"`, so a panicked bring-up task aborts the PROCESS in
//! prod — the monitor wrapper's died-log is an unwind-build (dev/test)
//! visibility path only; no in-process respawn is claimed. Robustness
//! against TRANSIENT failures comes from the internal retry-forever loops
//! (every failure arm is a typed-error `match`, no unwrap/expect).
//!
//! **⚠ CHANGED 2026-10-11 (audit CONC-4) — a clean stop now releases the
//! lock.** The heartbeat's shutdown `Notify` and `JoinHandle` are kept in a
//! static, and main calls [`release_instance_lock_at_shutdown`] after the
//! WAL floor has drained and before the notifier flush, bounded at
//! `INSTANCE_LOCK_RELEASE_BUDGET_SECS`. The heartbeat flips the held flag
//! off (so the RESILIENCE-03 tripwire refuses any late mint) and deletes the
//! parameter only if this process still owns it. A crash, a SIGKILL or a
//! release past the budget still relies on the 90s TTL, and the text below
//! describes that case. Kept as written:
//!
//! **Graceful-shutdown honest envelope:** the SSM lock heartbeat here has no
//! shutdown-notify chain (the lane's Item 19f bridge is lane-scoped), so a
//! process stop leaves the lock parameter in SSM until the 90s TTL clears
//! it. The next boot's stack absorbs that window: its acquire loop retries
//! with backoff inside the bounded AlreadyHeld patience window and wins
//! once the TTL expires; the DualInstanceDetected Telegram is deferred
//! past the TTL window ([`DHAN_REST_STACK_PEER_PAGE_AFTER_SECS`]) so a
//! quick restart never pages against its own stale entry. A holder that
//! SURVIVES the patience window is a genuine live peer (its heartbeat kept
//! renewing past the TTL) → one page + permanent park (see module item 1).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use secrecy::ExposeSecret;
use tracing::{debug, error, info, warn};

use tickvault_api::feed_state::FeedRuntimeState;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::TOKEN_INIT_TIMEOUT_SECS;
use tickvault_common::error::ApplicationError;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::auth::secret_manager;
use tickvault_core::auth::token_manager::{TokenManager, is_mint_rate_limited};
use tickvault_core::instance_lock;
use tickvault_core::notification::{NotificationEvent, NotificationService};

/// First-retry backoff of every retry-forever loop in this stack (seconds).
const DHAN_REST_STACK_BACKOFF_BASE_SECS: u64 = 10;
/// Backoff ceiling — retries never space out further than this (seconds).
const DHAN_REST_STACK_BACKOFF_CAP_SECS: u64 = 300;
/// Retry ceiling while Parameter Store gives no answer to the lock acquire
/// (2026-12-24, seconds). A process restarted during an outage opens no
/// socket until it holds the lock, so the wait after the service comes back
/// is lost capture: 300 s of it with the general ceiling, 30 s with this one.
const DHAN_REST_STACK_SSM_RETRY_CAP_SECS: u64 = 30;
/// Coalesced-logging cadence: `error!` on the FIRST failed attempt and every
/// Nth thereafter; the attempts in between log at `debug!` (audit Rule 4 —
/// no per-attempt error spam from a retry-forever loop).
const DHAN_REST_STACK_LOG_EVERY_N_ATTEMPTS: u32 = 10;
/// The DualInstanceDetected Telegram fires only after this many seconds of
/// waiting on a held lock. Rationale: a quick restart (<90s after a stop) sees
/// its OWN previous process's lock entry as AlreadyHeld until the
/// [`instance_lock::INSTANCE_LOCK_TTL_SECS`] (90s) TTL clears it. A holder that
/// STILL exists after 150s is a genuine live peer (its heartbeat kept
/// renewing past the TTL) — page-worthy; the self-stale window is not.
const DHAN_REST_STACK_PEER_PAGE_AFTER_SECS: u64 = 150;
/// Wait between looks while the held lock may still be our own crashed
/// process's entry ageing out (2026-12-25). No socket dials without the lock,
/// so every second between the expiry and the next look is lost capture: the
/// 10/20/40/80s ladder used here before could sleep up to 80s past it.
const HELD_LOCK_LOOK_SECS: u64 = 5;
/// How long the short looks go on: the lock lifetime plus a margin for clock
/// skew and a slow last heartbeat write.
const HELD_LOCK_LOOK_WINDOW_SECS: u64 = instance_lock::INSTANCE_LOCK_TTL_SECS + 15;
/// Bounded AlreadyHeld patience (2026-07-13 lurk-and-steal fix): total
/// cumulative backoff the stack is willing to wait on a held lock before
/// PARKING permanently. 5 minutes ≫ the 90s TTL, so a same-machine
/// previous process (deploy / daily restart / crash) always goes stale and
/// is taken over INSIDE the window; a holder that survives it has a live
/// heartbeat — a genuine peer we must never lurk against (a lurking loop
/// would seize the peer's lock via the 90s stale-takeover the instant the
/// peer restarts, then mint and kill the peer's token).
const DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS: u64 = 300;
/// Floor on the token-init retry ladder (2026-07-13 mint-cooldown fix):
/// every gap between `TokenManager::initialize` attempts must clear Dhan's
/// ~125s generateAccessToken cooldown — see
/// [`dhan_rest_token_backoff_secs`].
const DHAN_REST_STACK_TOKEN_RETRY_FLOOR_SECS: u64 = 130;

/// Longest wait for the EC2 instance id at boot. Off EC2 nothing answers.
const INSTANCE_ID_TIMEOUT_SECS: u64 = 2;

/// The answer of the metadata service, only when it is an instance id
/// (`i-` and hex digits): it is written into the lock and into the
/// dual-instance page. Pure.
fn parse_instance_id(answer: &str) -> Option<String> {
    let id = answer.trim();
    let hex = id.strip_prefix("i-")?;
    let valid = (8..=32).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| id.to_string())
}

/// This machine's EC2 instance id, so a dual-instance page names the box that
/// holds the lock. `None` off EC2 or when the read fails: the label is then
/// `local`, as it was everywhere before 2026-12-24. One bounded read at boot.
async fn ec2_instance_id() -> Option<String> {
    let client = aws_config::imds::Client::builder().build();
    let answer = tokio::time::timeout(
        Duration::from_secs(INSTANCE_ID_TIMEOUT_SECS),
        client.get("/latest/meta-data/instance-id"),
    )
    .await
    .ok()?
    .ok()?;
    parse_instance_id(answer.as_ref())
}
/// Process-global once-guard: the REST-only stack must never be brought up
/// twice (N stacks = N heartbeats + N renewal loops + N spot/chain
/// families). First caller wins; later calls log INFO and return `None`.
static DHAN_REST_STACK_SPAWNED: AtomicBool = AtomicBool::new(false);

/// The lock heartbeat's shutdown signal and task, kept so a clean stop can
/// release the dual-instance lock instead of leaving it for the 90s TTL
/// (audit CONC-4, 2026-10-11). Set once, when the stack acquires the lock;
/// taken once, at shutdown.
type HeartbeatSlot = std::sync::Mutex<
    Option<(
        Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<instance_lock::HeartbeatExit>,
    )>,
>;

/// See [`HeartbeatSlot`].
static INSTANCE_LOCK_HEARTBEAT: HeartbeatSlot = std::sync::Mutex::new(None);

/// Whether the shutdown has stopped everything that needs the lock (CONC-4
/// review, 2026-10-11). The lock keeps a peer from dialling Dhan while this
/// process still can, so it is released only once no socket is left open and
/// the live lane stopped inside its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShutdownLockGate {
    /// Sockets the socket-stop step reported still open.
    pub sockets_left_open: usize,
    /// The live lane returned cleanly inside its budget (or never ran).
    pub lane_stopped_cleanly: bool,
}

impl ShutdownLockGate {
    /// True when nothing that needs the lock can still run. O(1).
    #[must_use]
    pub const fn is_safe(self) -> bool {
        self.sockets_left_open == 0 && self.lane_stopped_cleanly
    }
}

/// What [`release_instance_lock_at_shutdown`] found (audit CONC-4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockReleaseAtShutdown {
    /// No heartbeat is running, or it had nothing of ours to delete: the
    /// lock was never acquired in this process, the heartbeat had already
    /// exited (lost ownership), or the parameter was already gone or held by
    /// another process.
    NotHeld,
    /// The heartbeat deleted our SSM parameter inside the budget.
    Released,
    /// The heartbeat's release failed (an SSM error, a value that is not a
    /// lock, or a panicked heartbeat); the 90s TTL clears the lock instead
    /// (CONC-4 review, 2026-10-11 — these were counted as `released`).
    ReleaseFailed,
    /// The heartbeat did not finish inside the budget; the 90s TTL clears
    /// the lock instead.
    TimedOut,
    /// Not released: a socket was still open or the lane overran its budget,
    /// so this process could still dial. The heartbeat keeps renewing until
    /// exit and the 90s TTL clears the lock after the process is gone
    /// (CONC-4 review, 2026-10-11).
    SkippedUnsafe,
}

impl LockReleaseAtShutdown {
    /// Label for `tv_instance_lock_release_at_shutdown_total{outcome}`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotHeld => "not_held",
            Self::Released => "released",
            Self::ReleaseFailed => "release_failed",
            Self::TimedOut => "timed_out",
            Self::SkippedUnsafe => "skipped_unsafe",
        }
    }
}

/// Release the dual-instance lock on a clean stop (audit CONC-4, 2026-10-11).
///
/// Signals the lock heartbeat, which flips the held flag off and deletes the
/// SSM parameter if this process still owns it, then waits for it at most
/// `budget`. Until this date nothing signalled the heartbeat, so every clean
/// stop (deploy, restart, the 17:30 stop) left the lock in SSM for the 90s
/// TTL plus the takeover settle, and a restart inside market hours opened no
/// Dhan socket for that window.
///
/// Releases only when `gate` says nothing that needs the lock can still run
/// (CONC-4 review, 2026-10-11): a socket left open, or a lane that overran
/// its budget, keeps the lock until the process exits, and the TTL clears it
/// after. Releasing then would let a waiting peer dial while this process can
/// still dial too. Cold path; a local counter only, no page and no alarm.
pub async fn release_instance_lock_at_shutdown(
    gate: ShutdownLockGate,
    budget: Duration,
) -> LockReleaseAtShutdown {
    let outcome = release_registered_gated(&INSTANCE_LOCK_HEARTBEAT, gate, budget).await;
    metrics::counter!(
        "tv_instance_lock_release_at_shutdown_total",
        "outcome" => outcome.as_str()
    )
    .increment(1);
    match outcome {
        LockReleaseAtShutdown::Released => {
            info!("Dhan REST-only stack: dual-instance lock released on shutdown");
        }
        LockReleaseAtShutdown::NotHeld => {
            debug!("Dhan REST-only stack: no dual-instance lock to release on shutdown");
        }
        LockReleaseAtShutdown::ReleaseFailed | LockReleaseAtShutdown::TimedOut => {
            // Same level as the heartbeat's own failed release: the TTL
            // still clears the lock, so this is degraded, not lost.
            warn!(
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                stage = "release_at_shutdown_incomplete",
                outcome = outcome.as_str(),
                budget_secs = budget.as_secs(),
                "Dhan REST-only stack: the dual-instance lock was not released on shutdown                  — the next boot waits for the 90s TTL instead"
            );
        }
        LockReleaseAtShutdown::SkippedUnsafe => {
            warn!(
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                stage = "release_at_shutdown_skipped",
                sockets_left_open = gate.sockets_left_open,
                lane_stopped_cleanly = gate.lane_stopped_cleanly,
                "Dhan REST-only stack: dual-instance lock kept on shutdown because a socket                  or the live lane may still be running — the next boot waits for the 90s TTL"
            );
        }
    }
    outcome
}

/// [`release_registered`] behind the [`ShutdownLockGate`]. An unsafe gate
/// leaves the slot untouched, so the heartbeat keeps renewing until exit.
///
/// # Complexity
/// O(1) plus one bounded wait.
async fn release_registered_gated(
    slot: &HeartbeatSlot,
    gate: ShutdownLockGate,
    budget: Duration,
) -> LockReleaseAtShutdown {
    if !gate.is_safe() {
        return LockReleaseAtShutdown::SkippedUnsafe;
    }
    release_registered(slot, budget).await
}

/// The body of [`release_instance_lock_at_shutdown`], over an explicit slot so
/// tests can drive it. The slot's lock is held only for the take, never across
/// an `.await`.
///
/// # Complexity
/// O(1) plus one bounded wait.
async fn release_registered(slot: &HeartbeatSlot, budget: Duration) -> LockReleaseAtShutdown {
    let taken = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some((shutdown, handle)) = taken else {
        return LockReleaseAtShutdown::NotHeld;
    };
    if handle.is_finished() {
        // Exited on lost ownership: there is nothing of ours to release.
        return LockReleaseAtShutdown::NotHeld;
    }
    shutdown.notify_one();
    match tokio::time::timeout(budget, handle).await {
        Ok(Ok(exit)) => lock_release_from_heartbeat_exit(exit),
        // A panicked or cancelled heartbeat released nothing we can vouch
        // for (CONC-4 review: this was counted as `released`).
        Ok(Err(_join_error)) => LockReleaseAtShutdown::ReleaseFailed,
        Err(_) => LockReleaseAtShutdown::TimedOut,
    }
}

/// Maps how the heartbeat ended to the shutdown outcome. O(1).
const fn lock_release_from_heartbeat_exit(
    exit: instance_lock::HeartbeatExit,
) -> LockReleaseAtShutdown {
    match exit {
        instance_lock::HeartbeatExit::Released => LockReleaseAtShutdown::Released,
        instance_lock::HeartbeatExit::ReleaseFailed => LockReleaseAtShutdown::ReleaseFailed,
        instance_lock::HeartbeatExit::NothingToRelease
        | instance_lock::HeartbeatExit::LostOwnership => LockReleaseAtShutdown::NotHeld,
    }
}

/// Process-global once-guard for the Dhan-REST SCHEDULED TASK FAMILY
/// (spot_1m_rest + option_chain_1m; the REST canary left the family
/// 2026-07-14 with the Dhan noise lock). PR-C2 (2026-07-14): the lane's
/// `main.rs::spawn_post_market_tasks` — the guard's original second claimant
/// — was DELETED with the lane, so this stack's Phase 5 is the SOLE claimant
/// today.
///
/// INVARIANT (2026-07-13 hostile-review MEDIUM, still binding): the family
/// is spawned AT MOST ONCE per process, WHICHEVER path claims first — kept
/// post-C2 as the mechanical tripwire so any FUTURE second spawn path
/// (e.g. a live-trading re-wire) can never double-spawn the spot/chain
/// schedulers (double Data-API pulls per minute close, double Telegram).
/// Sole-claimant by construction today; this guard makes it mechanical
/// instead of situational.
static POST_MARKET_TASK_FAMILY_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Claim the shared Dhan-REST task-family once-guard: `true` exactly once
/// per process (first caller wins). Sole caller post-C2: this stack's
/// Phase 5 (the lane's `spawn_post_market_tasks` claimant is deleted).
#[must_use]
pub fn claim_post_market_task_family_once() -> bool {
    !POST_MARKET_TASK_FAMILY_CLAIMED.swap(true, Ordering::SeqCst)
}

/// Everything the bring-up task needs — Arc clones of the process-shared
/// infra main.rs already built (nothing here is lane-owned).
pub struct DhanRestStackParams {
    /// Immutable boot config snapshot (deep copy — no env re-parse).
    pub config: Arc<ApplicationConfig>,
    /// Telegram dispatcher (shared strict-init NotificationService).
    pub notifier: Arc<NotificationService>,
    /// Trading calendar for the spot/chain trading-day gates + the re-homed
    /// 15:25 IST orphan-position watchdog.
    pub calendar: Arc<TradingCalendar>,
    /// Runtime feed-state — receives `set_live_token_manager` so the token
    /// gauges read this stack's manager.
    pub feed_runtime: Arc<FeedRuntimeState>,
    /// The runtime's mark receiver, stashed by main.rs and taken ONCE at
    /// spawn (a `Receiver` is not `Clone`; the slot keeps the params struct
    /// constructible on every boot arm). `None` inside = already taken or
    /// runtime disabled.
    pub mark_rx_slot: Arc<
        std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<crate::order_runtime::MarkUpdate>>>,
    >,
    /// Shared mark-gate flag (the `Relaxed` load the Groww per-minute REST
    /// legs take at each mark forward; 2026-07-17 truth-sync — the
    /// live-bridge per-tick load died with #1581).
    pub marks_wanted: Arc<AtomicBool>,
    /// Shared mark-DROP counter (2026-08-12). The forwarder's drop arm is
    /// DHAT-budgeted (≤1 KiB / ≤8 blocks over 10,000 calls) and cannot
    /// afford a log line of its own, so it only increments this; the
    /// runtime's reconcile heartbeat reads it and reports the delta. Before
    /// this the drop was counted into a Prometheus counter nothing on this
    /// box scrapes and printed nowhere — a silent tick-of-P&L loss.
    pub marks_dropped: Arc<std::sync::atomic::AtomicU64>,
    /// Shared /health state (PR-C2, 2026-07-13): the stack owns the token
    /// block writer (`token_remaining_secs` + `token_valid`) — the lane's
    /// `spawn_token_health_writer` died with the lane, and without a writer
    /// GET /health would report the token invalid forever.
    pub health: tickvault_api::state::SharedHealthStatus,
    /// Full-fidelity `order_update_events` capture sender (ORDER-EVT-01,
    /// 2026-07-18) — handed to the Phase 5a paper consumer so every Dhan
    /// order push lands one forensic capture record alongside the paper
    /// audit row. `None` = the capture subsystem is disabled (config).
    pub order_update_events_tx: Option<
        tokio::sync::mpsc::Sender<tickvault_common::broker_order_events::OrderUpdateEventRecord>,
    >,
    /// Order-leg P&L sink threaded from main.rs boot (None = feature OFF).
    pub leg_pnl_tx: Option<tokio::sync::mpsc::Sender<crate::order_runtime::LegPnlEvent>>,
    /// The dual-instance lock verdict, SHARED with the live tick lane.
    ///
    /// Created by the boot and handed to BOTH stacks. This stack stores
    /// `true` on `AcquireOutcome::Acquired` and the heartbeat clears it if the
    /// lock is ever lost; the tick lane REFUSES to dial while it reads `false`
    /// (`dhan_feed_stack::run_dhan_feed_stack`). Until 2026-09-08 the flag was
    /// created INSIDE this task and reached the lane only implicitly — the
    /// lane waited for the token manager, which this stack registers after
    /// acquiring the lock — so a lost lock left the lane dialing on a second
    /// box's token with nothing checking. Sharing the flag makes the ordering
    /// a check rather than a coincidence.
    pub instance_lock_held: Arc<AtomicBool>,
}

/// Capacity of the order-update ws-audit tee channel (2026-08-10). Sized to
/// match the downstream persistence channel; overflow drops a forensic row
/// (counted) and never stalls the socket.
const WS_AUDIT_TEE_CAPACITY: usize = 1024;

/// Cadence (seconds) of the /health token-block writer (PR-C2 re-home of
/// the deleted lane's `spawn_token_health_writer` — B3 round-2 lineage).
/// Matches the former 10s cadence so the /health / READY / EOD token block
/// stays within the same ≤10s staleness envelope the B3 plan documented.
const TOKEN_HEALTH_WRITER_INTERVAL_SECS: u64 = 10;

/// Bounded exponential backoff for the stack's retry-forever loops:
/// 10s → 20s → 40s → 80s → 160s → 300s cap (attempt is 1-based; 0 is
/// treated as 1). Pure — unit-tested below.
#[must_use]
pub fn dhan_rest_stack_backoff_secs(attempt: u32) -> u64 {
    // Shift is clamped so `10 << shift` can never overflow; ≥ shift 5 the
    // cap wins anyway.
    let shift = attempt.saturating_sub(1).min(6);
    (DHAN_REST_STACK_BACKOFF_BASE_SECS << shift).min(DHAN_REST_STACK_BACKOFF_CAP_SECS)
}

/// Coalesced-logging decision: `true` on the first attempt and every
/// [`DHAN_REST_STACK_LOG_EVERY_N_ATTEMPTS`]th thereafter. Pure — unit-tested.
#[must_use]
pub fn dhan_rest_retry_should_log(attempt: u32) -> bool {
    // `attempt > 0` guard: 0 is a multiple of N, but attempt 0 means "no
    // failure yet" — total-fn correctness (the callers always increment
    // before asking; this keeps the pure fn honest on its whole domain).
    attempt == 1 || (attempt > 0 && attempt.is_multiple_of(DHAN_REST_STACK_LOG_EVERY_N_ATTEMPTS))
}

/// Wait before the next lock acquire after an SSM transport error: 10s, 20s,
/// then every 30s for as long as the outage lasts. Pure, O(1).
fn ssm_lock_retry_secs(attempt: u32) -> u64 {
    dhan_rest_stack_backoff_secs(attempt).min(DHAN_REST_STACK_SSM_RETRY_CAP_SECS)
}

/// Coalesced logging for that retry: attempts 1, 2, 4, 8, … so the shorter
/// wait does not add lines to a long outage. Pure, O(1).
const fn ssm_lock_retry_should_log(attempt: u32) -> bool {
    attempt.is_power_of_two()
}

/// Edge-latched Telegram decision for a persisting AlreadyHeld peer: fires
/// once per process, and only after
/// [`DHAN_REST_STACK_PEER_PAGE_AFTER_SECS`] of waiting (past the 90s TTL
/// self-stale window of a quick restart). Pure — unit-tested.
#[must_use]
pub fn dhan_rest_peer_page_due(already_held_wait_secs: u64, already_paged: bool) -> bool {
    !already_paged && already_held_wait_secs >= DHAN_REST_STACK_PEER_PAGE_AFTER_SECS
}

/// True while an AlreadyHeld streak is still inside the window where the
/// holder is most plausibly THIS machine's previous process whose 90s TTL
/// has not yet lapsed — the same boundary the Telegram page waits for
/// ([`DHAN_REST_STACK_PEER_PAGE_AFTER_SECS`]). Pure — unit-tested.
fn held_is_expected_self_stale(already_held_wait_secs: u64) -> bool {
    already_held_wait_secs < DHAN_REST_STACK_PEER_PAGE_AFTER_SECS
}

/// Wait before the next look at a held lock: short looks until a crashed
/// process's entry must have expired, one wait to the page, one to the park.
/// Never 0. Pure, O(1).
fn held_lock_wait_secs(already_held_wait_secs: u64) -> u64 {
    if already_held_wait_secs < HELD_LOCK_LOOK_WINDOW_SECS {
        return HELD_LOCK_LOOK_SECS;
    }
    let until = if held_is_expected_self_stale(already_held_wait_secs) {
        DHAN_REST_STACK_PEER_PAGE_AFTER_SECS
    } else {
        DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS
    };
    until.saturating_sub(already_held_wait_secs).max(1)
}

/// PARK decision for the lock-acquire loop (2026-07-13 lurk-and-steal fix):
/// once the CUMULATIVE AlreadyHeld backoff reaches
/// [`DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS`], the holder has out-lived
/// the 90s TTL by a wide margin (its heartbeat is alive — a genuine peer)
/// and the stack must stop polling SSM entirely so it can never seize that
/// peer's lock via the stale-takeover. SSM transport errors do NOT feed
/// this counter (they prove nothing about peers). Pure — unit-tested.
#[must_use]
pub fn dhan_rest_lock_park_due(already_held_wait_secs: u64) -> bool {
    already_held_wait_secs >= DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS
}

/// The wait after Dhan refused a login for its "once every 2 minutes" limit:
/// the floor alone, however many attempts came before. The limit passes on
/// its own, so growing the gap would only keep the feed down longer.
#[must_use]
const fn dhan_rest_rate_limited_wait_secs() -> u64 {
    DHAN_REST_STACK_TOKEN_RETRY_FLOOR_SECS
}

/// Backoff for the `TokenManager::initialize` retry loop — floored at
/// [`DHAN_REST_STACK_TOKEN_RETRY_FLOOR_SECS`] so EVERY inter-attempt gap
/// clears Dhan's ~125s generateAccessToken mint cooldown from attempt 1
/// (130s → 260s → 300s cap; the generic 10/20/40/80s early rungs sat
/// INSIDE the cooldown). Pure — unit-tested.
#[must_use]
pub fn dhan_rest_token_backoff_secs(attempt: u32) -> u64 {
    // Shift clamped to 2: 130 << 2 = 520 already exceeds the 300s cap.
    let shift = attempt.saturating_sub(1).min(2);
    (DHAN_REST_STACK_TOKEN_RETRY_FLOOR_SECS << shift).min(DHAN_REST_STACK_BACKOFF_CAP_SECS)
}

/// True iff the login details could not be read from Parameter Store. Nothing
/// was sent to Dhan then, so its login limit does not apply.
const fn login_details_unread(err: &ApplicationError) -> bool {
    matches!(err, ApplicationError::SecretRetrieval { .. })
}

/// Wait after `TokenManager::initialize` failed `tries` times with this kind of
/// error: the lock's short Parameter Store ladder (30s at most) when the login
/// details could not be read (2026-12-25; it was 130 to 300s with no socket
/// open), else [`dhan_rest_token_backoff_secs`]. Pure, O(1).
fn token_init_retry_secs(err: &ApplicationError, tries: u32) -> u64 {
    if login_details_unread(err) {
        ssm_lock_retry_secs(tries)
    } else {
        dhan_rest_token_backoff_secs(tries)
    }
}

/// Spawn the Dhan REST-only stack bring-up as ONE background task (plus a
/// tiny exit monitor so an unwind-build death is never silent). Returns
/// `None` when the once-guard rejects a duplicate spawn.
///
/// Called ONLY from main.rs's Dhan-OFF branch, and only when the RAW boot
/// TOML retires the lane — see the module docs for the mutual-exclusion
/// contract with the Dhan lane.
// The pure decisions (dhan_rest_stack_backoff_secs, dhan_rest_retry_should_log,
// dhan_rest_peer_page_due) are unit-tested below and the wiring is pinned by
// crates/app/tests/dhan_live_off_phase_a_guard.rs. The guard heuristic reads
// only the line directly above the fn, so the exemption token sits last:
// TEST-EXEMPT: orchestration spawn around live I/O (SSM lock + TOTP mint + task spawns)
pub fn spawn_dhan_rest_stack(params: DhanRestStackParams) -> Option<tokio::task::JoinHandle<()>> {
    if DHAN_REST_STACK_SPAWNED.swap(true, Ordering::SeqCst) {
        info!(
            "Dhan REST-only stack already spawned this process — skipping duplicate \
             (once-guard; mutual exclusion with the lane is by construction)"
        );
        return None;
    }
    for (set, needs) in params.config.switches_without_effect() {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "config_switch_without_effect",
            set,
            needs,
            "config: a switch is set that does nothing, because the switch it works under is off"
        );
    }
    // NSE's F&O ban list job, first: its switch is armed before the chain can
    // decide an order. Off path, its own task.
    let _ban_job = crate::fno_ban::job::spawn(&params.config.fno_ban, Arc::clone(&params.calendar));
    // The morning compare with the last session, first: its switch is armed
    // before the chain can decide an order. Off path, its own task.
    let _overnight = crate::overnight_changes::job::spawn(
        &params.config.overnight_check,
        &params.config.questdb,
        Arc::clone(&params.calendar),
    );
    // LF-6b: the live PAPER fill chain boots here, once, synchronously and
    // BEFORE main spawns the feed stack, because both stacks take their half
    // of the chain from slots this fills (the order runtime's link below,
    // the drain's tap at the lane setup). Off by default; idle until an
    // approved brutex strategy engine exists.
    // The market-halt watcher first: the chain reads its switch.
    let _market_halt = crate::market_halt::watcher::boot(&params.config);
    // The exchange's price rules first: their switches are set before the chain
    // can decide an order. The file loader is its own task, off the price path.
    let _price_bands = crate::price_bands::job::spawn(&params.config.price_bands, &params.calendar);
    let _live_fill = crate::live_fill::boot(&params.config);
    // Each instrument's daily data mark, and the paper-entry gate over it.
    crate::contract_quality::spawn_contract_quality(&params.config, &params.calendar);
    // The live option chain and the morning check. They only show; the chain's
    // tap must be on before the live lane starts.
    crate::option_chain::save::spawn(&params.config);
    crate::option_chain::spawn(&params.config, &params.calendar);
    crate::premarket::spawn(&params.config, &params.calendar);
    let inner = tokio::spawn(run_dhan_rest_stack(params));
    Some(tokio::spawn(async move {
        // Exit monitor: the bring-up task normally COMPLETES after spawning
        // its children (they keep running on their own) — only an abnormal
        // exit is logged. Release builds abort the process on panic
        // (`panic = "abort"`), so this arm is unwind-build visibility only.
        if let Err(join_err) = inner.await
            && !join_err.is_cancelled()
        {
            error!(
                code = ErrorCode::FeedSupervisor01Respawned.code_str(),
                source = "bring_up_died",
                ?join_err,
                "Dhan REST-only stack bring-up task died before completing — the retained \
                 Dhan REST surface (spot_1m_rest / option_chain_1m) may be absent \
                 this session; restart to re-run the bring-up"
            );
        }
    }))
}

/// Syncs the latest `TokenState` snapshot from `src` into `dst` if the inner
/// `Arc` pointer changed. O(1), lock-free.
fn sync_token_handle(
    src: &tickvault_core::auth::TokenHandle,
    dst: &tickvault_core::auth::TokenHandle,
) {
    let latest = src.load_full();
    let current = dst.load_full();
    if !Arc::ptr_eq(&current, &latest) {
        dst.store(latest);
    }
}

/// The bring-up body: dry-run order runtime (local/paper, no SSM lock
/// required) → lock → token → renewal/watchdog/sweep/gauge → order push.
/// Every phase is a retry-forever loop with bounded exponential backoff —
/// this task never halts the process and never blocks boot (it runs
/// entirely in the background off the cold path).
// TEST-EXEMPT: live-I/O orchestration (see spawn_dhan_rest_stack); exercised
// by the live boot-deploy follow, with the pure helpers unit-tested below.
async fn run_dhan_rest_stack(params: DhanRestStackParams) {
    // Rule-11 discipline: the gauge reads 0 for the whole bring-up window so
    // "stack not up yet" is never presented as up.
    metrics::gauge!("tv_dhan_rest_stack_up").set(0.0);
    info!(
        "Dhan REST-only stack bring-up starting (operator directive 2026-07-13 — Dhan live \
         WS lane retired; REST retained surface: spot_1m_rest + option_chain_1m)"
    );

    // Shared once-guard (2026-07-13 hostile-review MEDIUM; sole claimant
    // post-C2): claim the task family BEFORE spawning the order runtime or
    // any Dhan REST subsystem so a broken mutual-exclusion invariant can
    // never produce a second runtime or duplicate scheduled tasks.
    if !claim_post_market_task_family_once() {
        error!(
            code = ErrorCode::FeedSupervisor01Respawned.code_str(),
            source = "double_claim",
            "Dhan REST-only stack: the Dhan-REST scheduled task family is ALREADY \
             claimed this process — refusing to double-spawn \
             order_runtime/dhan_order_push; the sole-claimant invariant is broken, \
             investigate (the stack stays DOWN: gauge remains 0)"
        );
        return;
    }

    let config = &params.config;
    // D5 (local/paper decoupling): dry-run `order_runtime` needs NO AWS SSM
    // instance lock and NO Dhan TOTP mint to run paper fills, risk limits,
    // charges, owner controls, and safety-state checkpoints. It receives this
    // shared `TokenHandle` immediately (`None` initially), which Phase 2
    // populates once `TokenManager::initialize` succeeds and Phase 3 keeps
    // synced across renewals. All Dhan REST/WS/token-minting legs remain
    // strictly behind Phase 1 (SSM lock) < Phase 2 (TOTP mint).
    let order_runtime_token_handle: tickvault_core::auth::TokenHandle =
        Arc::new(arc_swap::ArcSwap::from_pointee(None));

    // Phase 0b (D5 decoupled dry-run order runtime — SOCKET-FREE shape):
    // the config-gated DRY-RUN ORDER RUNTIME. Under the noise lock this
    // stack opens NO Dhan WebSocket and performs NO order-update frame
    // capture or boot drain — the runtime's order-update broadcast channel
    // is created locally with ZERO producers (paper fills are synthesized
    // INSIDE the runtime via `oms.handle_order_update`, never through this
    // channel), and its auth-notify seam never fires (the timer-driven
    // reconcile scheduler covers the boot reconcile). Placed AFTER the
    // family claim above so a broken lane/stack mutual-exclusion invariant
    // can never produce a SECOND runtime (dual-OMS split-brain, design F8;
    // the spawn-site guard pins this as the sole call site). DISABLED
    // (default): nothing spawns.
    if config.order_runtime.enabled {
        // Stack-local broadcast channel, sized by
        // `ORDER_UPDATE_BROADCAST_CAPACITY` (4,096 since 2026-10-11, audit
        // PR14; it was a literal 256, about 25 s of order events).
        // The construction receiver IS the runtime's first receiver — there
        // is no earlier producer to order against (no socket, no drain).
        let (order_update_sender, first_order_update_rx) =
            tokio::sync::broadcast::channel::<tickvault_common::order_types::OrderUpdate>(
                tickvault_common::constants::ORDER_UPDATE_BROADCAST_CAPACITY,
            );
        // The auth seam: never notified today (no socket) — the runtime's
        // one-shot reconcile-on-auth arm idles by construction; kept so the
        // gated live re-arm wires the socket's auth signal into the SAME
        // params field instead of growing a second seam.
        let auth_signal = Arc::new(tokio::sync::Notify::new());
        // Take the mark receiver ONCE from the boot slot (poisoning-safe
        // — the slot is written once by main.rs before this task spawns).
        let mark_rx = params
            .mark_rx_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mark_rx = match mark_rx {
            Some(rx) => rx,
            None => {
                // Structurally unreachable (once-guarded spawn + the slot
                // is filled on every enabled boot): degrade to a mark-less
                // runtime — the leaked sender keeps the dummy channel open
                // so the mark arm just idles.
                error!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "mark_receiver_missing",
                    "order runtime: mark receiver slot was EMPTY at spawn — running \
                     mark-less (paper fills defer until marks return; investigate the \
                     boot wiring)"
                );
                let (dummy_tx, rx) = tokio::sync::mpsc::channel(1);
                std::mem::forget(dummy_tx);
                rx
            }
        };
        let order_runtime_supervisor =
            crate::order_runtime::spawn_order_runtime(crate::order_runtime::OrderRuntimeParams {
                config: Arc::clone(&params.config),
                notifier: params.notifier.clone(),
                calendar: Arc::clone(&params.calendar),
                order_update_sender,
                first_order_update_rx,
                mark_rx,
                marks_wanted: Arc::clone(&params.marks_wanted),
                marks_dropped: Arc::clone(&params.marks_dropped),
                token_handle: Arc::clone(&order_runtime_token_handle),
                client_id: String::new(),
                auth_notify: auth_signal,
                leg_pnl_tx: params.leg_pnl_tx.clone(),
                // LF-6b: the live paper fill chain's link; `None` unless the
                // boot built the chain (an approved strategy engine; never
                // today).
                live_fill: crate::live_fill::take_paper_link(),
                safety_state_path: Some(std::path::PathBuf::from(
                    tickvault_trading::safety_state::DEFAULT_SAFETY_STATE_PATH,
                )),
            });
        crate::order_runtime::register_order_runtime_handle(order_runtime_supervisor);
        info!(
            "Dhan REST-only stack: DRY-RUN order runtime spawned pre-SSM (socket-free — \
             paper fills + daily-loss halt + reconcile heartbeat; shared TokenHandle \
             populates once Phase 2 mints; NO Dhan WebSocket and NO order-event frame \
             capture, per the 2026-07-14 operator Dhan noise lock)"
        );
    }

    // -----------------------------------------------------------------------
    // Phase 1: dual-instance SSM lock — LOCK BEFORE MINT
    // (dual-instance-lock-2026-07-04.md §2). Same machinery as the lane's
    // Step 6a-prime, but retry-forever instead of halt: a REST-only stack
    // that cannot acquire the lock simply stays down (loud, coalesced) while
    // Groww + shared infra keep running.
    // -----------------------------------------------------------------------
    // Shared with the live tick lane (see `DhanRestStackParams::instance_lock_held`).
    let instance_lock_held = Arc::clone(&params.instance_lock_held);
    let ssm_client = Arc::new(secret_manager::create_ssm_client_public().await);

    let env = {
        let mut attempt: u32 = 0;
        loop {
            match secret_manager::resolve_environment() {
                Ok(env) => break env,
                Err(err) => {
                    attempt = attempt.saturating_add(1);
                    if dhan_rest_retry_should_log(attempt) {
                        error!(
                            code = ErrorCode::Resilience03MintRefusedLockNotHeld.code_str(),
                            source = "env_unresolved",
                            attempt,
                            error = %err,
                            "Dhan REST-only stack: cannot resolve environment for the \
                             dual-instance lock path — retrying in background"
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(dhan_rest_stack_backoff_secs(attempt)))
                        .await;
                }
            }
        }
    };
    let instance_id = ec2_instance_id().await;
    let host_id = instance_lock::generate_host_id(
        std::process::id(),
        // Boot-once uniqueness value — same rationale as the lane's
        // Step 6a-prime (cross-host uniqueness within the 90s TTL window).
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
        instance_id.as_deref(),
    );
    let lock_key = instance_lock::compute_instance_lock_path(&env);

    {
        // 2026-07-13 lurk-and-steal fix: AlreadyHeld and SSM-transport
        // failures are SEPARATE arms with SEPARATE counters. AlreadyHeld
        // accumulates a bounded patience budget and then PARKS the stack
        // permanently (never lurks, never steals — see the module docs and
        // dual-instance-lock-2026-07-04.md §3.5); SSM transport errors
        // retry forever with bounded backoff (an outage proves nothing
        // about peers; fail-closed — no mint until the lock is held).
        let mut held_attempt: u32 = 0;
        let mut held_wait_secs: u64 = 0;
        let mut ssm_attempt: u32 = 0;
        let mut peer_paged = false;
        let mut last_holder = String::new();
        loop {
            if dhan_rest_lock_park_due(held_wait_secs) {
                // Patience exhausted: the holder's heartbeat kept renewing
                // far past the 90s TTL — a genuine live peer, not our own
                // stale entry. PARK: no further SSM polling from this
                // process, so the peer's lock can never be seized via the
                // stale-takeover the moment the peer restarts.
                //
                // Invariant (round-2 FIX B — the former defensive re-page
                // here was dead code): the DualInstanceDetected page has
                // ALWAYS fired before park — the look at 150s of waiting
                // strictly precedes the 300s park threshold, pinned by
                // test_dhan_rest_peer_page_due_genuine_peer_pages_once_then_parks.
                error!(
                    code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                    severity = ErrorCode::Resilience01DualInstanceDetected
                        .severity()
                        .as_str(),
                    stage = "already_held_parked",
                    peer = %last_holder,
                    lock_key = %lock_key,
                    waited_secs = held_wait_secs,
                    "Dhan REST-only stack PARKED: a live peer has held the \
                     dual-instance lock past the {}s patience window — refusing to \
                     lurk (a parked stack can never seize the peer's lock via the \
                     90s stale-takeover); the retained Dhan REST surface stays DOWN \
                     this process while Groww + shared infra keep running; RESTART \
                     is the only retry",
                    DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS
                );
                info!(
                    "Dhan REST-only stack parked — no further SSM lock polling this \
                     process (restart to re-attempt once the peer is stopped)"
                );
                if config.order_runtime.enabled {
                    let clean = crate::order_runtime::shutdown_order_runtime(
                        crate::order_runtime::ORDER_RUNTIME_SHUTDOWN_BUDGET,
                    )
                    .await;
                    if !clean {
                        warn!(
                            "Dhan REST-only stack parked: Phase 0b order runtime did not finish \
                             shutdown within budget"
                        );
                    }
                }
                return;
            }
            match instance_lock::try_acquire_instance_lock(&ssm_client, &env, &host_id).await {
                Ok(instance_lock::AcquireOutcome::Acquired) => {
                    instance_lock_held.store(true, Ordering::Release);
                    info!(
                        env = %env,
                        host_id = %host_id,
                        lock_key = %lock_key,
                        "Dhan REST-only stack: dual-instance lock acquired (pre-mint)"
                    );
                    break;
                }
                Ok(instance_lock::AcquireOutcome::AlreadyHeld { holder }) => {
                    held_attempt = held_attempt.saturating_add(1);
                    if dhan_rest_retry_should_log(held_attempt)
                        && held_is_expected_self_stale(held_wait_secs)
                    {
                        // 2026-09-23: a deploy/daily restart finds its OWN
                        // predecessor's lock (the heartbeat never releases
                        // on stop — module docs) until the 90s TTL lapses.
                        // That is expected, not a dual instance, so it is
                        // not an ERROR. Measured 05:08 IST 2026-09-23: an
                        // ERROR fired on a routine redeploy against the
                        // previous pid's own entry.
                        warn!(
                            stage = "already_held_self_stale_window",
                            peer = %holder,
                            lock_key = %lock_key,
                            attempt = held_attempt,
                            waited_secs = held_wait_secs,
                            "Dhan REST-only stack: the dual-instance lock is still \
                             held — expected right after a restart while the previous \
                             process's entry ages out (90s); retrying, no mint before \
                             the lock"
                        );
                    } else if dhan_rest_retry_should_log(held_attempt) {
                        error!(
                            code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                            severity = ErrorCode::Resilience01DualInstanceDetected
                                .severity()
                                .as_str(),
                            stage = "already_held",
                            peer = %holder,
                            lock_key = %lock_key,
                            attempt = held_attempt,
                            waited_secs = held_wait_secs,
                            "Dhan REST-only stack: another process holds the dual-instance \
                             lock — bounded patience in progress (parks at {}s; the peer's \
                             Dhan session is untouched — no mint before the lock)",
                            DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS
                        );
                    } else {
                        debug!(
                            attempt = held_attempt,
                            peer = %holder,
                            "dual-instance lock still held — bounded patience retry"
                        );
                    }
                    if dhan_rest_peer_page_due(held_wait_secs, peer_paged) {
                        // Past the 90s TTL self-stale window (see the const
                        // docs) — a genuine live peer. Page ONCE per process.
                        params
                            .notifier
                            .notify(NotificationEvent::DualInstanceDetected {
                                holder: holder.clone(),
                                lock_key: lock_key.clone(),
                            });
                        peer_paged = true;
                    }
                    last_holder = holder;
                    let wait = held_lock_wait_secs(held_wait_secs);
                    held_wait_secs = held_wait_secs.saturating_add(wait);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                Err(err) => {
                    ssm_attempt = ssm_attempt.saturating_add(1);
                    if ssm_lock_retry_should_log(ssm_attempt) {
                        error!(
                            code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                            severity = ErrorCode::Resilience01DualInstanceDetected
                                .severity()
                                .as_str(),
                            stage = "ssm_transport",
                            error = %err,
                            lock_key = %lock_key,
                            attempt = ssm_attempt,
                            "Dhan REST-only stack: SSM lock acquire failed (transport) — \
                             retrying in background (cannot prove there is no peer, so \
                             no mint yet; transport errors never count toward the \
                             AlreadyHeld park patience)"
                        );
                    } else {
                        debug!(
                            attempt = ssm_attempt,
                            error = %err,
                            "SSM lock acquire failed (transport) — retrying"
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(ssm_lock_retry_secs(ssm_attempt))).await;
                }
            }
        }
    }

    // Lock held — spawn the heartbeat. Its shutdown Notify and handle are
    // kept so a clean stop releases the lock (audit CONC-4, 2026-10-11; this
    // said "deliberately never notified" until then, which left every clean
    // stop's lock in SSM for the 90s TTL).
    let heartbeat_shutdown = Arc::new(tokio::sync::Notify::new());
    let heartbeat_handle = instance_lock::spawn_instance_lock_heartbeat(
        Arc::clone(&ssm_client),
        env.clone(),
        host_id.clone(),
        Arc::clone(&heartbeat_shutdown),
        Arc::clone(&instance_lock_held),
    );
    *INSTANCE_LOCK_HEARTBEAT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((heartbeat_shutdown, heartbeat_handle));

    // -----------------------------------------------------------------------
    // Phase 2: TokenManager (SSM creds → TOTP → JWT), the SAME wiring the
    // lane uses — the `instance_lock_held` flag rides in as the
    // RESILIENCE-03 mint tripwire. Retry-forever with a ≥130s floor between
    // initialize attempts that may have sent a login (`dhan_rest_token_backoff_secs`: 130 → 260 →
    // 300s cap) so EVERY retry clears Dhan's ~125s generateAccessToken
    // cooldown from attempt 1 (2026-07-13 fix — the generic 10/20/40/80s
    // early rungs sat INSIDE the cooldown). A failed/timed-out init logs
    // loudly (TokenManager's own internals page AUTH-GAP-04 /
    // AuthenticationFailed as today).
    //
    // Honest residual (same class as AUTH-GAP-05 AG5-R2-1): the
    // TOKEN_INIT_TIMEOUT_SECS arm abandons an IN-FLIGHT mint that may have
    // SUCCEEDED server-side — the next attempt's fresh mint invalidates
    // that orphaned token. Bounded and self-correcting (Dhan enforces one
    // active token; the retry loop converges on the newest mint), but it
    // is a real extra mint, not zero.
    //
    // Dhan's "once every 2 minutes" refusal comes back at once (2026-12-24)
    // and is waited out here, once, at the 130s floor. The wait used to sit
    // inside the 90s timeout, which always cut it off.
    //
    // A login Dhan refuses for good is sent and paged once (2026-12-25, noise
    // lock §2.26 row 5): the tries after it read the saved details again but
    // send no login until one of them changes or an hour has passed.
    // -----------------------------------------------------------------------
    // Before the first login, so what became of the morning token is a row.
    let _ = tickvault_storage::token_event_audit_persistence::start_token_event_log(
        &params.config.questdb,
    );
    let token_manager = {
        let mut attempt: u32 = 0;
        let mut unread_attempt: u32 = 0;
        loop {
            let wait_secs = match tokio::time::timeout(
                Duration::from_secs(TOKEN_INIT_TIMEOUT_SECS),
                TokenManager::initialize(
                    &params.config.dhan,
                    &params.config.token,
                    &params.config.network,
                    &params.notifier,
                    Some(Arc::clone(&instance_lock_held)),
                ),
            )
            .await
            {
                Ok(Ok(manager)) => break manager,
                Ok(Err(err)) if is_mint_rate_limited(&err) => {
                    attempt = attempt.saturating_add(1);
                    if dhan_rest_retry_should_log(attempt) {
                        error!(
                            code = ErrorCode::AuthGapTokenExpiry.code_str(),
                            source = "mint_rate_limited",
                            error = %err,
                            attempt,
                            "Dhan REST-only stack login refused: Dhan allows one login every \
                             2 minutes and one was made moments ago — retrying in background \
                             once the limit has passed"
                        );
                    } else {
                        debug!(attempt, error = %err, "REST-stack login rate limited — retrying");
                    }
                    dhan_rest_rate_limited_wait_secs()
                }
                Ok(Err(err)) => {
                    let tries = if login_details_unread(&err) {
                        &mut unread_attempt
                    } else {
                        &mut attempt
                    };
                    *tries = tries.saturating_add(1);
                    let attempt = *tries;
                    if dhan_rest_retry_should_log(attempt) {
                        error!(
                            code = ErrorCode::Dh901InvalidAuth.code_str(),
                            severity = ErrorCode::Dh901InvalidAuth.severity().as_str(),
                            error = %err,
                            attempt,
                            "DH-901: Dhan REST-only stack authentication failed — retrying \
                             in background (no WS lane exists; spot/chain stay down \
                             until auth succeeds)"
                        );
                    } else {
                        debug!(attempt, error = %err, "REST-stack auth failed — retrying");
                    }
                    token_init_retry_secs(&err, attempt)
                }
                Err(_elapsed) => {
                    attempt = attempt.saturating_add(1);
                    if dhan_rest_retry_should_log(attempt) {
                        error!(
                            code = ErrorCode::AuthGapTokenExpiry.code_str(),
                            source = "auth_timeout",
                            timeout_secs = TOKEN_INIT_TIMEOUT_SECS,
                            attempt,
                            "Dhan REST-only stack authentication timed out — Dhan API may be \
                             unreachable; retrying in background (an in-flight mint that \
                             succeeded server-side is orphaned and superseded by the next \
                             attempt's fresh mint — bounded, self-correcting)"
                        );
                    } else {
                        debug!(attempt, "REST-stack auth timed out — retrying");
                    }
                    dhan_rest_token_backoff_secs(attempt)
                }
            };
            // ≥130s floor after anything that may have sent a login — every
            // such gap clears the ~125s mint cooldown.
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
        }
    };

    // Install the manager exactly as the lane does (main.rs ~7172/7183): the
    // global OnceLock for the force-renewal paths + the live slot so the
    // token health/headroom gauges read THIS manager. With the lane retired
    // nothing ever clears the live-token slot, so the slot stays ours.
    if !tickvault_core::auth::token_manager::set_global_token_manager(token_manager.clone()) {
        warn!("global TokenManager already installed — skipping (Dhan REST-only stack)");
    }
    params
        .feed_runtime
        .set_live_token_manager(token_manager.clone());
    // D5: populate the dry-run order runtime's shared TokenHandle immediately
    // once Phase 2 mints a token; Phase 3 keeps it synced across renewals.
    sync_token_handle(&token_manager.token_handle(), &order_runtime_token_handle);

    // -----------------------------------------------------------------------
    // Phase 3: renewal loop + mid-session profile watchdog + (2026-07-14,
    // Dhan noise lock backstops) the GAP-02 stale-token sweep and the
    // GAP-06 re-homed token-health gauge poller. All need only the
    // TokenManager (+ notifier for the watchdog's terminal family-(3) arm).
    // -----------------------------------------------------------------------
    let _renewal_handle = token_manager.spawn_renewal_task();
    info!("Dhan REST-only stack: token renewal task started");

    let token_profile_valid = Arc::new(AtomicBool::new(true));
    let _mid_session_watchdog_handle =
        tickvault_core::auth::mid_session_watchdog::spawn_mid_session_profile_watchdog(
            Arc::clone(&token_manager),
            Some(Arc::clone(&params.notifier)),
            Arc::clone(&token_profile_valid),
        );
    info!(
        "Dhan REST-only stack: mid-session profile watchdog spawned \
         (15-min cadence; silent self-heal — only a terminal re-mint failure pages)"
    );

    // GAP-06 (2026-07-14): the token-health gauge poller is RE-HOMED here
    // (its lane/fast-arm spawn sites are deleted) so `tv_token_valid` +
    // the LIVE `tv_token_remaining_seconds` stay published on dhan-off
    // boots even after a renewal-loop circuit-breaker halt kills the
    // renewal loop's own mint-time snapshot writes — keeping the
    // `tv-<env>-token-remaining-low` CloudWatch alarm (family-(4))
    // sighted. Shares the SAME profile-truth flag as the watchdog above,
    // so a Dhan-killed (but locally unexpired) token reads 0 within one
    // watchdog cycle + one 15s poll.
    // L-fix (2026-07-14 fix round): supervised with the house respawn
    // pattern — a silent poller death would blind the family-(4) alarm
    // (the exact audited gap GAP-06 closed). Unwind-build self-heal only;
    // release panics abort the process (panic = "abort").
    let _token_health_gauge_supervisor = {
        let gauge_token_manager = Arc::clone(&token_manager);
        let gauge_profile_valid = Arc::clone(&token_profile_valid);
        spawn_supervised_stack_task(
            "token_health_gauge",
            STACK_TASK_RESPAWN_BACKOFF_SECS,
            move || {
                tickvault_core::auth::token_health_gauge::spawn_token_health_gauge_poller(
                    Arc::clone(&gauge_token_manager),
                    Arc::clone(&gauge_profile_valid),
                )
            },
        )
    };
    info!(
        poll_secs = tickvault_core::auth::token_health_gauge::TOKEN_HEALTH_GAUGE_POLL_SECS,
        "Dhan REST-only stack: live token-health gauge poller spawned (supervised; \
         tv_token_remaining_seconds + tv_token_valid)"
    );

    // GAP-02 (2026-07-14): stale-token sweep — the renewal-loop-halt
    // backstop the lane's 4h sweep used to be, at a 900s cadence matched
    // to how fast the spot/chain legs feel a dead token. SILENT on
    // no-op/success (debug!); `force_renewal_if_stale` renews only on
    // < 4h30 local headroom, honoring the RESILIENCE-03 lock tripwire; a
    // terminal mint failure pages via the token machinery's own
    // family-(3) paths. NOT market-hours gated.
    // L-fix (2026-07-14 fix round): supervised — a silent sweep death
    // would silently recreate the audited renewal-loop-halt gap GAP-02
    // exists to close.
    let _token_sweep_supervisor = {
        let sweep_token_manager = Arc::clone(&token_manager);
        spawn_supervised_stack_task("token_sweep", STACK_TASK_RESPAWN_BACKOFF_SECS, move || {
            let tm = Arc::clone(&sweep_token_manager);
            tokio::spawn(run_token_sweep_loop(tm))
        })
    };
    info!(
        interval_secs = tickvault_common::constants::DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS,
        "Dhan REST-only stack: stale-token sweep spawned (silent renewal-loop backstop)"
    );

    // Noise lock §2.25 (2026-12-24): one phone message a day when the Dhan
    // data plan has 14 days or less left. It reads the date the boot check
    // and the profile watchdog above already fetch; it makes no request.
    let _data_plan_message_supervisor = {
        let notifier = Arc::clone(&params.notifier);
        spawn_supervised_stack_task(
            "data_plan_message",
            STACK_TASK_RESPAWN_BACKOFF_SECS,
            move || crate::data_plan_message::spawn_data_plan_message(Arc::clone(&notifier)),
        )
    };

    // PR-C2 (2026-07-13): the 10s /health token-block writer re-homes HERE
    // from the deleted lane's `spawn_token_health_writer` (B3 round-2
    // lineage) — `token_remaining_secs` + `token_valid`, AND-composed with
    // the profile-truth flag above (the F15 derivation), so GET /health
    // keeps an honest token verdict on every boot. The Prometheus-side
    // twin (tv_token_valid / tv_token_remaining_seconds) is the GAP-06
    // supervised gauge poller above; this writer feeds the /health JSON.
    let _token_health_writer_supervisor = {
        let writer_manager = Arc::clone(&token_manager);
        let writer_profile = Arc::clone(&token_profile_valid);
        let writer_health = params.health.clone();
        let writer_runtime_token = Arc::clone(&order_runtime_token_handle);
        spawn_supervised_stack_task(
            "token_health_writer",
            STACK_TASK_RESPAWN_BACKOFF_SECS,
            move || {
                let writer_manager = Arc::clone(&writer_manager);
                let writer_profile = Arc::clone(&writer_profile);
                let writer_health = writer_health.clone();
                let writer_runtime_token = Arc::clone(&writer_runtime_token);
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(
                        TOKEN_HEALTH_WRITER_INTERVAL_SECS,
                    ));
                    loop {
                        interval.tick().await;
                        sync_token_handle(&writer_manager.token_handle(), &writer_runtime_token);
                        let secs = writer_manager.seconds_until_expiry();
                        let profile_ok = writer_profile.load(Ordering::Acquire);
                        writer_health.set_token_remaining_secs(secs);
                        // F15 derivation: locally-valid (> 0, fail-closed at the
                        // expiry instant) AND the profile-truth flag — a Dhan-killed
                        // but locally-unexpired token can never read valid.
                        writer_health.set_token_valid(secs > 0 && profile_ok);
                    }
                })
            },
        )
    };
    info!("Dhan REST-only stack: /health token-block writer spawned (10s cadence)");

    // -----------------------------------------------------------------------
    // Phase 4: Dhan client-id (the option-chain endpoints need the extra
    // `client-id` header — option-chain.md rule 3). Retry-forever like the
    // phases above.
    // -----------------------------------------------------------------------
    let client_id = {
        let mut attempt: u32 = 0;
        loop {
            match secret_manager::fetch_dhan_credentials().await {
                Ok(credentials) => break credentials.client_id.expose_secret().to_string(),
                Err(err) => {
                    attempt = attempt.saturating_add(1);
                    if dhan_rest_retry_should_log(attempt) {
                        error!(
                            code = ErrorCode::AuthGapTokenExpiry.code_str(),
                            source = "client_id_fetch",
                            attempt,
                            error = %err,
                            "Dhan REST-only stack: client-id fetch failed — retrying in \
                             background (the option-chain leg needs it)"
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(dhan_rest_stack_backoff_secs(attempt)))
                        .await;
                }
            }
        }
    };

    // -----------------------------------------------------------------------
    // Phase 5: the retained authenticated Dhan subsystems (the task-family
    // once-guard was claimed up front before Phase 0b / Phase 1).
    // -----------------------------------------------------------------------
    let token_handle = token_manager.token_handle();

    // -----------------------------------------------------------------------
    // Phase 5a — the PAPER-MODE order-update push channel (operator
    // directive 2026-07-16; governance authorization on PR #1597 —
    // `.claude/plans/active-plan-dhan-order-update-rewire.md`). History:
    // the PR-C1/Q4-i functional-dormant spawn was RETIRED 2026-07-14
    // (operator Dhan noise lock — dhan-rest-only-noise-lock-2026-07-14.md;
    // scope-lock §A.1); the 2026-07-16 directive re-wires the DORMANT core
    // module (`order_update_connection.rs`, unchanged) as a RECEIVE-ONLY,
    // config-gated (`[dhan_order_push] enabled`, default OFF) push channel:
    // the socket's order events land as `order_audit` rows
    // `feed='dhan'`/`mode='paper'` via the supervised consumer in
    // `dhan_order_push_observability.rs`. Noise-lock compliance: NO
    // NotificationService is handed to the connection (Telegram-silent on
    // every path); durable frame capture stays gated behind the live
    // re-arm quote, so the frame-capture argument is `None` (the runtime's
    // WAL-free shape is untouched). No live orders; `dry_run` untouched.
    // DISABLED (default): nothing spawns — byte-identical boot.
    // -----------------------------------------------------------------------
    if config.dhan_order_push.enabled {
        let (order_push_sender, first_push_rx) =
            tokio::sync::broadcast::channel::<tickvault_common::order_types::OrderUpdate>(
                crate::dhan_order_push_observability::DHAN_ORDER_PUSH_CHANNEL_CAPACITY,
            );
        // Consumer FIRST (consumer-before-producer): the first receiver is
        // created at channel construction, so no update can slip past an
        // unsubscribed channel.
        let _order_push_consumer =
            crate::dhan_order_push_observability::spawn_dhan_order_push_consumer(
                config.questdb.clone(),
                order_push_sender.clone(),
                first_push_rx,
                params.order_update_events_tx.clone(),
            );
        // The 2026-07-14 Dhan noise lock stands: this socket pages NOTHING —
        // NO NotificationService is handed to the connection.
        let order_push_notifier: Option<Arc<NotificationService>> = None;

        // ---------------------------------------------------------------
        // ws lifecycle audit + /health order_update wiring (2026-08-10).
        //
        // TWO gaps closed by ONE wire. Until now this spawn passed `None`
        // for `ws_audit_tx` (the comment below called it "honestly absent
        // rather than half-wired"), and nothing ever called
        // `set_order_update_connected`, so GET /health rendered the only
        // live Dhan socket as `unreported` — neither up nor down.
        //
        // Why the audit seam and not the auth latch: `authenticated_latch`
        // is a ONE-SHOT (`fire_authenticated_signal_once` compare-exchanges
        // false->true and never resets). Driving health from it would
        // report `connected` forever after the first successful auth, right
        // through every subsequent disconnect — a false-OK, which is the
        // exact class Rule 11 forbids. The audit stream carries real
        // transitions in both directions, so it is the only seam here that
        // can report a DISCONNECT truthfully.
        //
        // Backpressure: the producer emits with `try_send` (drop on full,
        // never stall the order read loop). This tee preserves that
        // property by forwarding with `try_send` too — a slow QuestDB can
        // cost a forensic row, never a stalled socket and never a stale
        // health verdict, because health is updated BEFORE the forward.
        let order_push_audit_tx = {
            let persist_tx =
                crate::ws_audit_consumer::spawn_ws_event_audit_consumer(config.questdb.clone());
            let (tee_tx, mut tee_rx) = tokio::sync::mpsc::channel::<
                tickvault_common::ws_event_types::WsEventAuditRow,
            >(WS_AUDIT_TEE_CAPACITY);
            let health_for_audit = params.health.clone();
            let mut gaps = crate::ws_audit_consumer::order_update_gaps::OrderUpdateGaps::spawn(
                config.questdb.clone(),
            );
            tokio::spawn(async move {
                use tickvault_common::ws_event_types::WsEventKind;
                // One drop episode = one log line (audit J3, 2026-10-26); the
                // counter below still counts every dropped row.
                let drop_latch = tickvault_core::websocket::audit_drop_latch::DropLatch::new();
                while let Some(row) = tee_rx.recv().await {
                    let connected = match row.event_kind {
                        WsEventKind::Connected
                        | WsEventKind::Reconnected
                        | WsEventKind::SleepResumed
                        // Audit M8: these happen on an OPEN socket and never
                        // on the order-update socket; never a down signal.
                        | WsEventKind::SubscriptionSwapped
                        | WsEventKind::SubscriptionResubscribed
                        | WsEventKind::GhostUnsubscribeResent
                        | WsEventKind::ContractSubscribed
                        | WsEventKind::ContractUnsubscribed => true,
                        WsEventKind::Disconnected
                        | WsEventKind::DisconnectedOffHours
                        | WsEventKind::SleepEntered
                        | WsEventKind::StallRestarted
                        // A dial has BEGUN; nothing has connected yet. `false`
                        // is the only honest answer, and the exhaustive match
                        // is why this had to be decided rather than defaulted:
                        // a `_ => true` arm would have reported the order-update
                        // socket healthy the instant it started dialing.
                        | WsEventKind::DialStarted
                        // A dial FAILED — emphatically not connected.
                        | WsEventKind::DialFailed
                        // An 805 park: the socket is down.
                        | WsEventKind::OverflowParked
                        // Still down inside an outage already recorded.
                        | WsEventKind::OutageContinued => false,
                    };
                    // Health first: it is the operator-facing verdict and
                    // must not depend on the forensic write succeeding.
                    health_for_audit.set_order_update_connected(connected);
                    gaps.on_row(&row);
                    let row_kind = row.event_kind.as_str();
                    // A row the channel refuses goes to disk (2026-12-24);
                    // only one the disk refuses too is lost.
                    let lost = persist_tx.try_send(row).is_err_and(|refused| {
                        !crate::ws_audit_consumer::refused_rows::save_event_row(
                            &refused.into_inner(),
                        )
                    });
                    if lost {
                        metrics::counter!("tv_order_update_ws_audit_dropped_total").increment(1);
                        // Counted AND said out loud. Until 2026-08-12 this arm
                        // incremented a counter that was in no EMF selector and
                        // had no log, so a dropped WebSocket-lifecycle audit row
                        // left no trace anywhere: the health verdict above still
                        // flipped, the socket carried on, and the forensic record
                        // of the transition simply did not exist. AUDIT-WS-01
                        // rows are the reconstruction trail for a disconnect, so
                        // losing one silently is the exact false-OK this repo
                        // bans.
                        //
                        // `warn!`, not `error!`: the health verdict is set BEFORE
                        // this line and does not depend on the write, so the
                        // operator-facing state stays correct — what is lost is
                        // forensic depth, not liveness. Paper-mode order-update
                        // capture today; this becomes materially more serious
                        // when live order events flow through it.
                        //
                        // ⚠ CHANGED 2026-10-26 (audit J3): this logged one
                        // uncoded line per dropped row, so a full channel
                        // wrote a line per transition and coded-error triage
                        // never found it. It now carries AUDIT-WS-01 and logs
                        // once per drop EPISODE (the `DropLatch` shape the
                        // live-feed forwarder uses); the counter above still
                        // counts every row.
                        if drop_latch.on_drop() {
                            warn!(
                                code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                                source = "order_update_ws_audit_row_dropped",
                                event_kind = row_kind,
                                "order-update audit row DROPPED — the persist channel \
                                 was full and the disk refused it too. The \
                                 WebSocket health verdict is unaffected, \
                                 but this lifecycle transition will be missing from \
                                 ws_event_audit and cannot be reconstructed later. \
                                 Logged once per drop episode; every dropped row is \
                                 counted on tv_order_update_ws_audit_dropped_total."
                            );
                        }
                    } else if drop_latch.on_ok() {
                        info!(
                            "order-update audit rows reach the persist channel again — \
                             the drop episode is over (rows dropped during it are gone; \
                             the count is on tv_order_update_ws_audit_dropped_total)"
                        );
                    }
                }
            });
            Some(tee_tx)
        };
        // Positional args of the dormant core module's entrypoint, in
        // order: url, client id, token handle, order sender, calendar,
        // then the five gated/absent seams as `None` — durable frame
        // capture (live re-arm territory), auth signal, auth latch, the
        // Telegram notifier (noise lock), the ws lifecycle audit sender
        // (WIRED 2026-08-10 via the tee above — it also drives the
        // /health order_update row), and the runtime feed flag (this
        // channel is config-gated instead).
        // On the sockets' own runtime (2026-12-24): on the busy main one an
        // order message could sit unread behind another task (its lag peaked
        // at 100.7 ms that day).
        tickvault_core::websocket::reader_runtime::spawn_on_reader_runtime(
            tickvault_core::websocket::run_order_update_connection(
                config.dhan.order_update_websocket_url.clone(),
                client_id.clone(),
                Arc::clone(&token_handle),
                order_push_sender,
                Arc::clone(&params.calendar),
                None,
                None,
                None,
                order_push_notifier,
                order_push_audit_tx,
                None,
            ),
        );
        info!(
            "Dhan REST-only stack: PAPER-MODE order-update push channel spawned \
             (receive-only; order events recorded as paper order_audit rows; \
             Telegram-silent per the 2026-07-14 Dhan noise lock; no live orders)"
        );
    } else {
        info!("dhan order push disabled (config)");
    }
    // Phase 5b note (D5): the dry-run order runtime is now spawned in Phase 0b
    // (before Phase 1 SSM lock) with the shared `order_runtime_token_handle`
    // synced in Phase 2/3 so local/paper runs never block on AWS SSM.

    // ---- the two per-minute market-data REST legs: REMOVED 2026-09-16 ----
    //
    // This block spawned the supervised spot-1m fetcher
    // (`POST /v2/charts/intraday`, interval "1") and the option-chain
    // fetcher (`POST /v2/optionchain` + `/expirylist`), plus the
    // spot→chain sequencing watch channel and the shared Dhan Data-API
    // rate limiter they paced through.
    //
    // All of it is gone under the operator's 2026-09-16 directive, recorded
    // BEFORE the code in `no-rest-except-live-feed-2026-06-27.md` §12.10:
    // "Bro just remove per minute price falls and 3.41 pm accuracy check
    // alone dude okay". The sixteen sockets have carried the same
    // instruments live since the 2026-08-11 flip, so these legs were a
    // duplicate of the live lane rather than its source.
    //
    // KEPT, deliberately, and NOT part of that removal: everything above
    // and below this point in the stack — the instance lock, the TOTP mint
    // and renewal, the silent mid-session profile watchdog, the GAP-02
    // token sweep, the token-health gauge and the /health token writer.
    // §2 of this file's own noise lock records why: a socket cannot dial
    // without the JWT those phases produce (`build_feed_url` embeds it in
    // the URL), so removing them dials nothing.
    //
    // The REST-health canary (DHAN-REST-400) was deleted earlier, on
    // 2026-07-14, on the grounds that "the spot-1m + option-chain legs
    // self-detect a dead REST surface within ~3-4 minutes via their own
    // escalation edges". Those legs are now gone too, so nothing detects a
    // dead Dhan REST surface — which is correct, because there is no longer
    // a Dhan REST market-data surface to be dead. The token family-(3)
    // Critical and the CloudWatch token-remaining-low alarm still cover the
    // AUTH surface that survives.

    // Phase 0 Item 20 note (merge resolution, 2026-07-14): the 15:25 IST
    // orphan-position watchdog is NOT spawned from this stack. The PR-C2
    // branch briefly re-homed it here (Static auth from this stack's token
    // handle), but main's 2026-07-14 re-home (#1559-era `WatchdogAuth`) put
    // the single spawn in main.rs's PROCESS-GLOBAL prefix with
    // `GlobalAtFireTime` fire-time resolution — which covers every boot
    // shape INCLUDING a stack that PARKED on AlreadyHeld before its token
    // phase (a Static-in-stack spawn would silently never run there; the
    // process-global spawn degrades LOUDLY instead). This stack's Phase 2/3
    // `set_global_token_manager` + `set_live_token_manager` registrations
    // are what the fire-time resolver finds. One topology, per the
    // orphan_position_watchdog_wiring_guard contract.

    metrics::gauge!("tv_dhan_rest_stack_up").set(1.0);
    info!(
        "DHAN REST STACK UP — lock + token + renewal + silent mid-session watchdog + \
         token sweep + token-health gauge + /health token writer, WITHOUT any Dhan \
         WebSocket and WITHOUT any market-data REST leg (the per-minute spot-1m and \
         option-chain pulls were removed 2026-09-16 per the operator's sockets-only \
         directive; the 15:25 orphan watchdog is process-global in main.rs)"
    );
}

/// GAP-02 sweep body (extracted for the supervisor): every
/// `DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS`, renew the token iff its
/// local headroom is < `TOKEN_SWEEP_STALENESS_THRESHOLD_SECS`. SILENT on
/// no-op/success (debug!); the renewal machinery's own paths own paging.
async fn run_token_sweep_loop(token_manager: Arc<TokenManager>) {
    use tickvault_common::constants::{
        DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS, TOKEN_SWEEP_STALENESS_THRESHOLD_SECS,
    };
    let interval = Duration::from_secs(DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS);
    loop {
        tokio::time::sleep(interval).await;
        match token_manager
            .force_renewal_if_stale(TOKEN_SWEEP_STALENESS_THRESHOLD_SECS)
            .await
        {
            Ok(true) => {
                info!("Dhan REST-only stack token sweep: renewed stale token (< 4h30 headroom)");
                metrics::counter!("tv_token_sweep_renewals_total", "result" => "renewed")
                    .increment(1);
            }
            Ok(false) => {
                debug!("Dhan REST-only stack token sweep: token still fresh, no action");
                metrics::counter!("tv_token_sweep_renewals_total", "result" => "fresh")
                    .increment(1);
            }
            Err(err) => {
                // The AUTH-GAP-05 watchdog's GAP-04 re-arm + this sweep's own
                // next tick are the retry paths. L truth-fix (2026-07-14 fix
                // round): the ~23h renewal loop is NOT an independent retry —
                // it HALTS PERMANENTLY after its circuit-breaker cycles are
                // exhausted (that halt is exactly why this sweep exists).
                warn!(
                    error = %err,
                    "Dhan REST-only stack token sweep: force_renewal_if_stale failed — \
                     next sweep tick + the AUTH-GAP-05 watchdog retry (the ~23h renewal \
                     loop halts permanently after its circuit-breaker; it is NOT a backstop)"
                );
                metrics::counter!("tv_token_sweep_renewals_total", "result" => "failed")
                    .increment(1);
            }
        }
    }
}

/// L-fix (2026-07-14 fix round): respawn backoff for the supervised
/// stack background tasks (the disk_health_watcher / WS-GAP-05 house
/// cadence).
const STACK_TASK_RESPAWN_BACKOFF_SECS: u64 = 5;

/// L-fix (2026-07-14 fix round): minimal house respawn supervisor for the
/// stack's forever-tasks (GAP-02 sweep + GAP-06 gauge poller). The inner
/// task is an infinite loop, so ANY resolution of its `JoinHandle` is
/// abnormal: log + count + backoff + respawn. A CANCELLED inner task means
/// external teardown — the supervisor exits without respawn. Honest panic
/// envelope (the TICK-FLUSH-01 precedent): release builds run with
/// `panic = "abort"`, so the panic-respawn arm is an unwind-build/test
/// self-heal only; in production a panicking task aborts the process and
/// recovery is a restart.
fn spawn_supervised_stack_task<F>(
    task: &'static str,
    backoff_secs: u64,
    factory: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> tokio::task::JoinHandle<()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let inner = factory();
            let reason = match inner.await {
                Ok(()) => "clean_exit",
                Err(join_err) if join_err.is_cancelled() => return,
                Err(_) => "panic",
            };
            error!(
                code = ErrorCode::FeedSupervisor01Respawned.code_str(),
                source = "task_died",
                task,
                reason,
                backoff_secs,
                "Dhan REST-only stack background task died — respawning (silent death \
                 here would re-open the audited GAP-02/GAP-06 coverage gap)"
            );
            metrics::counter!(
                "tv_dhan_rest_stack_task_respawn_total",
                "task" => task,
                "reason" => reason
            )
            .increment(1);
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use tickvault_core::instance_lock::HeartbeatExit;

    /// Audit CONC-4: the shutdown release signals the heartbeat and waits for
    /// it to finish.
    #[tokio::test]
    async fn release_registered_notifies_the_heartbeat_and_waits_for_it() {
        let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = {
            let notify = std::sync::Arc::clone(&notify);
            let released = std::sync::Arc::clone(&released);
            tokio::spawn(async move {
                notify.notified().await;
                released.store(true, std::sync::atomic::Ordering::Release);
                HeartbeatExit::Released
            })
        };
        *slot.lock().expect("slot") = Some((notify, task));
        let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
        assert_eq!(outcome, super::LockReleaseAtShutdown::Released);
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        assert!(slot.lock().expect("slot").is_none(), "taken exactly once");
    }

    /// CONC-4 review (2026-10-11): a heartbeat that ends without deleting our
    /// parameter, or panics, is never counted as `released`.
    #[tokio::test]
    async fn release_registered_counts_only_a_real_delete_as_released() {
        for (exit, expected) in [
            (
                HeartbeatExit::ReleaseFailed,
                super::LockReleaseAtShutdown::ReleaseFailed,
            ),
            (
                HeartbeatExit::NothingToRelease,
                super::LockReleaseAtShutdown::NotHeld,
            ),
        ] {
            let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
            let notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let task = {
                let notify = std::sync::Arc::clone(&notify);
                tokio::spawn(async move {
                    notify.notified().await;
                    exit
                })
            };
            *slot.lock().expect("slot") = Some((notify, task));
            let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
            assert_eq!(outcome, expected, "{exit:?}");
        }
        // A panicked heartbeat.
        let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let task = {
            let notify = std::sync::Arc::clone(&notify);
            tokio::spawn(async move {
                notify.notified().await;
                panic!("heartbeat panicked during its release");
            })
        };
        *slot.lock().expect("slot") = Some((notify, task));
        let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
        assert_eq!(outcome, super::LockReleaseAtShutdown::ReleaseFailed);
    }

    /// CONC-4 review (2026-10-11): a socket left open or a lane that overran
    /// keeps the lock; the heartbeat is not signalled and keeps running.
    #[tokio::test]
    async fn release_registered_gated_keeps_the_lock_while_anything_could_still_dial() {
        for gate in [
            super::ShutdownLockGate {
                sockets_left_open: 1,
                lane_stopped_cleanly: true,
            },
            super::ShutdownLockGate {
                sockets_left_open: 0,
                lane_stopped_cleanly: false,
            },
        ] {
            let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
            let notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let task = tokio::spawn(async {
                std::future::pending::<()>().await;
                HeartbeatExit::Released
            });
            *slot.lock().expect("slot") = Some((notify, task));
            let outcome =
                super::release_registered_gated(&slot, gate, std::time::Duration::from_secs(3))
                    .await;
            assert_eq!(outcome, super::LockReleaseAtShutdown::SkippedUnsafe);
            let kept = slot.lock().expect("slot").take();
            let (_notify, task) = kept.expect("the heartbeat is left in place");
            assert!(!task.is_finished(), "the heartbeat keeps renewing");
            task.abort();
        }
        assert!(
            super::ShutdownLockGate {
                sockets_left_open: 0,
                lane_stopped_cleanly: true,
            }
            .is_safe()
        );
    }

    /// CONC-4 review (2026-10-11): the public entry point. With no heartbeat
    /// registered it returns at once, and an unsafe gate skips the release.
    #[tokio::test(start_paused = true)]
    async fn release_instance_lock_at_shutdown_on_an_empty_slot_is_not_held() {
        let started = tokio::time::Instant::now();
        let safe = super::ShutdownLockGate {
            sockets_left_open: 0,
            lane_stopped_cleanly: true,
        };
        assert_eq!(
            super::release_instance_lock_at_shutdown(safe, std::time::Duration::from_secs(3)).await,
            super::LockReleaseAtShutdown::NotHeld
        );
        let unsafe_gate = super::ShutdownLockGate {
            sockets_left_open: 2,
            lane_stopped_cleanly: true,
        };
        assert_eq!(
            super::release_instance_lock_at_shutdown(
                unsafe_gate,
                std::time::Duration::from_secs(3)
            )
            .await,
            super::LockReleaseAtShutdown::SkippedUnsafe
        );
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    }

    /// Audit CONC-4: a heartbeat that ignores the signal costs the budget,
    /// never more.
    #[tokio::test(start_paused = true)]
    async fn release_registered_gives_up_at_the_budget() {
        let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn(async {
            std::future::pending::<()>().await;
            HeartbeatExit::Released
        });
        *slot.lock().expect("slot") = Some((notify, task));
        let started = tokio::time::Instant::now();
        let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
        assert_eq!(outcome, super::LockReleaseAtShutdown::TimedOut);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
    }

    /// Audit CONC-4: nothing registered (lock never acquired) does not wait.
    #[tokio::test(start_paused = true)]
    async fn release_registered_on_an_empty_slot_is_not_held() {
        let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
        let started = tokio::time::Instant::now();
        let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
        assert_eq!(outcome, super::LockReleaseAtShutdown::NotHeld);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    }

    /// Audit CONC-4: a heartbeat that already exited (lost ownership) has
    /// nothing of ours to release.
    #[tokio::test]
    async fn release_registered_after_the_heartbeat_exited_is_not_held() {
        let slot: super::HeartbeatSlot = std::sync::Mutex::new(None);
        let task = tokio::spawn(async { HeartbeatExit::LostOwnership });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        *slot.lock().expect("slot") = Some((std::sync::Arc::new(tokio::sync::Notify::new()), task));
        let outcome = super::release_registered(&slot, std::time::Duration::from_secs(3)).await;
        assert_eq!(outcome, super::LockReleaseAtShutdown::NotHeld);
    }

    #[test]
    fn test_shutdown_lock_gate_is_safe_only_when_nothing_can_dial() {
        use super::ShutdownLockGate as G;
        let gate = |sockets_left_open, lane_stopped_cleanly| G {
            sockets_left_open,
            lane_stopped_cleanly,
        };
        assert!(gate(0, true).is_safe());
        assert!(!gate(1, true).is_safe());
        assert!(!gate(0, false).is_safe());
        assert!(!gate(usize::MAX, false).is_safe());
    }

    #[test]
    fn test_lock_release_at_shutdown_labels() {
        use super::LockReleaseAtShutdown as L;
        assert_eq!(L::NotHeld.as_str(), "not_held");
        assert_eq!(L::Released.as_str(), "released");
        assert_eq!(L::ReleaseFailed.as_str(), "release_failed");
        assert_eq!(L::TimedOut.as_str(), "timed_out");
        assert_eq!(L::SkippedUnsafe.as_str(), "skipped_unsafe");
    }

    /// This file up to its first test module (one read, shared by the scans:
    /// `source_scan_budget_guard.rs` caps them).
    fn own_production_source() -> &'static str {
        let src = include_str!("dhan_rest_stack.rs");
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    /// Audit CONC-4: the stack keeps the heartbeat's handle instead of
    /// discarding it, so the shutdown can release the lock.
    #[test]
    fn the_heartbeat_handle_is_kept_for_the_shutdown_release() {
        let prod = own_production_source();
        assert!(!prod.contains("let _heartbeat_handle"));
        assert!(prod.contains("Some((heartbeat_shutdown, heartbeat_handle))"));
    }

    use super::*;

    /// `dhan_rest_stack_backoff_secs` — the documented 10→20→40→80→160→300
    /// ladder with a hard 300s cap and no overflow at extreme attempts.
    #[test]
    fn test_dhan_rest_stack_backoff_secs_ladder_and_cap() {
        assert_eq!(
            dhan_rest_stack_backoff_secs(0),
            10,
            "attempt 0 treated as 1"
        );
        assert_eq!(dhan_rest_stack_backoff_secs(1), 10);
        assert_eq!(dhan_rest_stack_backoff_secs(2), 20);
        assert_eq!(dhan_rest_stack_backoff_secs(3), 40);
        assert_eq!(dhan_rest_stack_backoff_secs(4), 80);
        assert_eq!(dhan_rest_stack_backoff_secs(5), 160);
        assert_eq!(dhan_rest_stack_backoff_secs(6), 300, "cap engages");
        assert_eq!(dhan_rest_stack_backoff_secs(7), 300);
        assert_eq!(dhan_rest_stack_backoff_secs(u32::MAX), 300, "no overflow");
    }

    /// `dhan_rest_retry_should_log` — first attempt + every 10th, nothing
    /// in between (coalesced error discipline, audit Rule 4).
    #[test]
    fn test_dhan_rest_retry_should_log_first_and_every_tenth() {
        assert!(dhan_rest_retry_should_log(1));
        assert!(!dhan_rest_retry_should_log(2));
        assert!(!dhan_rest_retry_should_log(9));
        assert!(dhan_rest_retry_should_log(10));
        assert!(!dhan_rest_retry_should_log(11));
        assert!(dhan_rest_retry_should_log(20));
        assert!(dhan_rest_retry_should_log(100));
        assert!(!dhan_rest_retry_should_log(0), "attempt 0 never logs");
    }

    #[test]
    fn test_parse_instance_id_accepts_only_an_instance_id() {
        assert_eq!(
            parse_instance_id("i-0123456789abcdef0\n").as_deref(),
            Some("i-0123456789abcdef0")
        );
        for bad in ["", "i-", "local", "<html>404</html>", "i-0123456789abcdeg0"] {
            assert_eq!(parse_instance_id(bad), None, "{bad}");
        }
        let id = parse_instance_id("i-0123456789abcdef0");
        assert!(
            instance_lock::generate_host_id(42, 7, id.as_deref())
                .starts_with("i-0123456789abcdef0:42:"),
            "the lock names the box"
        );
    }

    /// Same-machine bounded patience (2026-07-13 lurk-and-steal fix,
    /// bounded-window FALLBACK — the holder's machine label is not reliably
    /// comparable: it is `local` off EC2 and whenever the metadata read did
    /// not answer): the patience window must comfortably cover the 90s
    /// lock TTL so our OWN previous process's stale entry (deploy / daily
    /// restart / crash) is always taken over INSIDE the window, and the
    /// park predicate must be false everywhere below the threshold.
    #[test]
    fn test_dhan_rest_lock_park_due_same_machine_patience_covers_ttl() {
        // ≥3x TTL margin: a same-machine restart can never be mislabeled a
        // genuine peer just because the TTL takeover was a beat late.
        assert!(
            DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS >= 3 * instance_lock::INSTANCE_LOCK_TTL_SECS,
            "patience {}s must be >= 3x the {}s lock TTL",
            DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS,
            instance_lock::INSTANCE_LOCK_TTL_SECS
        );
        assert!(!dhan_rest_lock_park_due(0));
        assert!(!dhan_rest_lock_park_due(
            instance_lock::INSTANCE_LOCK_TTL_SECS
        ));
        assert!(!dhan_rest_lock_park_due(
            DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS - 1
        ));
        assert!(dhan_rest_lock_park_due(
            DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS
        ));
        assert!(dhan_rest_lock_park_due(u64::MAX), "no overflow / saturates");
    }

    #[test]
    fn test_held_self_stale_window_is_exactly_the_pre_page_window() {
        // The warn-not-error window and the Telegram-page gate are the SAME
        // boundary: every attempt either reads as a restart's own stale entry
        // (warn) or is eligible to page (error) — never both, never neither.
        for waited in 0..=DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS {
            assert_ne!(
                held_is_expected_self_stale(waited),
                dhan_rest_peer_page_due(waited, false),
                "waited {waited}s"
            );
        }
        assert!(held_is_expected_self_stale(0));
        assert!(!held_is_expected_self_stale(
            DHAN_REST_STACK_PEER_PAGE_AFTER_SECS
        ));
    }

    /// The waited seconds at which the loop looks at a lock held throughout,
    /// and the total when it parks.
    fn held_lock_looks() -> (Vec<u64>, u64) {
        let mut looks = Vec::new();
        let mut waited = 0;
        while !dhan_rest_lock_park_due(waited) {
            looks.push(waited);
            waited += held_lock_wait_secs(waited);
        }
        (looks, waited)
    }

    /// Regression (24 Dec 2026 audit): after a crash the 10/20/40/80s ladder
    /// looked at +70s and then at +150s, so a lock free at +71s left every
    /// socket closed for another 79s. Whatever the age of the dead process's
    /// last heartbeat at the first look, the lock is now looked at again
    /// within 10s of its expiry.
    #[test]
    fn test_regression_held_lock_wait_secs_looks_soon_after_the_expiry() {
        let (looks, _) = held_lock_looks();
        for age in 0..=instance_lock::INSTANCE_LOCK_TTL_SECS {
            // Stale means OLDER than the lifetime.
            let free_at = instance_lock::INSTANCE_LOCK_TTL_SECS + 1 - age;
            let taken_at = looks.iter().find(|look| **look >= free_at);
            assert!(
                taken_at.is_some_and(|look| look - free_at < 10),
                "heartbeat {age}s old: free at {free_at}s, taken at {taken_at:?}"
            );
        }
        assert!(looks.len() < 30, "{} looks at a live peer", looks.len());
        for waited in [0, 104, 105, 149, 150, 299, 300, u64::MAX] {
            assert!(held_lock_wait_secs(waited) > 0, "waited {waited}s spins");
        }
    }

    /// Regression (24 Dec 2026 audit): login details that could not be read
    /// waited 130 to 300s, the limit for logins, though none had been sent.
    #[test]
    fn test_regression_token_init_retry_secs_is_short_when_no_login_was_sent() {
        let unread = ApplicationError::SecretRetrieval {
            path: "/tickvault/unit-test/dhan/client-id".to_string(),
            source: anyhow::anyhow!("no answer"),
        };
        let refused = ApplicationError::AuthenticationFailed {
            reason: "Dhan auth error: Invalid Pin".to_string(),
        };
        assert!(login_details_unread(&unread) && !login_details_unread(&refused));
        for tries in 0..64 {
            assert!(token_init_retry_secs(&unread, tries) <= 30, "try {tries}");
            assert!(token_init_retry_secs(&unread, tries) >= 10, "try {tries}");
            assert_eq!(
                token_init_retry_secs(&refused, tries),
                dhan_rest_token_backoff_secs(tries)
            );
        }
    }

    /// Foreign-machine (genuine live peer) arm: the page fires ONCE, only
    /// past the TTL self-stale window (a holder still fresh past the TTL
    /// has a live heartbeat = a real peer), and the loop then PARKS — the
    /// waited seconds reach the park threshold within one more wait, so a
    /// lurking retry-forever loop is structurally impossible.
    #[test]
    fn test_dhan_rest_peer_page_due_genuine_peer_pages_once_then_parks() {
        // Page timing: the look that pages sits past the TTL.
        let (looks, parked_at) = held_lock_looks();
        let paged_at = *looks
            .iter()
            .find(|look| dhan_rest_peer_page_due(**look, false))
            .expect("a live peer is paged before the park");
        assert_eq!(paged_at, 150, "the page did not move");
        assert!(
            paged_at > instance_lock::INSTANCE_LOCK_TTL_SECS,
            "the page must sit past the {}s lock TTL (self-stale \
             quick-restart window); it fires after {paged_at}s",
            instance_lock::INSTANCE_LOCK_TTL_SECS
        );
        assert!(!dhan_rest_peer_page_due(0, false));
        assert!(!dhan_rest_peer_page_due(149, false));
        assert!(dhan_rest_peer_page_due(150, false));
        // Latched: once paged, never again.
        assert!(!dhan_rest_peer_page_due(150, true));
        assert!(!dhan_rest_peer_page_due(500, true));
        // Page-before-park: the page precedes the park instant...
        assert!(
            paged_at < DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS,
            "the peer page must fire BEFORE the park threshold"
        );
        // ...and the park is reached within ONE more wait after the page
        // (bounded lurk window; never retry-forever).
        assert_eq!(looks.last(), Some(&paged_at), "no look after the page");
        assert_eq!(parked_at, paged_at + held_lock_wait_secs(paged_at));
        assert!(
            dhan_rest_lock_park_due(parked_at),
            "the wait after the page ({parked_at}s in all) must reach the \
             {DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS}s park threshold — \
             AlreadyHeld can never lurk forever"
        );
    }

    /// Owner decision 2026-12-24: a process restarted during a Parameter
    /// Store outage tries again within 30 s of the service coming back, and
    /// a long outage does not flood the log.
    #[test]
    fn test_ssm_lock_retry_secs_and_should_log_over_a_long_outage() {
        assert_eq!(
            (0..=5).map(ssm_lock_retry_secs).collect::<Vec<_>>(),
            [10, 10, 20, 30, 30, 30]
        );
        let mut waited_secs = 0;
        let mut attempt = 0;
        let mut logged = 0;
        while waited_secs < 7 * 3_600 {
            attempt += 1;
            logged += u32::from(ssm_lock_retry_should_log(attempt));
            let wait = ssm_lock_retry_secs(attempt);
            assert!(wait <= DHAN_REST_STACK_SSM_RETRY_CAP_SECS);
            waited_secs += wait;
        }
        assert!(ssm_lock_retry_should_log(1), "the first failure is logged");
        assert!(!ssm_lock_retry_should_log(0), "attempt 0 never logs");
        assert!(logged <= 10, "{logged} lines over {attempt} attempts");
    }

    /// A first start without the lock opens nothing: the shared held flag is
    /// raised in one place, on an acquired lock, before the token phase. A
    /// transport error never raises it.
    #[test]
    fn test_the_held_flag_is_raised_only_by_an_acquired_lock() {
        let prod = own_production_source();
        assert_eq!(prod.matches("instance_lock_held.store(").count(), 1);
        let acquired = prod
            .find("Ok(instance_lock::AcquireOutcome::Acquired) =>")
            .expect("acquired arm");
        let raised = prod
            .find("instance_lock_held.store(true")
            .expect("flag raised");
        let held = prod
            .find("Ok(instance_lock::AcquireOutcome::AlreadyHeld { holder }) =>")
            .expect("already-held arm");
        assert!(acquired < raised && raised < held);
    }

    /// SSM transport errors keep the bounded-backoff retry-FOREVER arm:
    /// the ladder stays capped (no overflow at extreme attempts), the
    /// coalesced-log discipline holds at any attempt count, and the park
    /// predicate consumes ONLY the AlreadyHeld cumulative wait (its sole
    /// parameter) — transport attempts can never park the stack.
    #[test]
    fn test_dhan_rest_lock_ssm_transport_retry_is_unbounded_and_never_parks() {
        // Ladder is safe at any transport-attempt count.
        assert_eq!(ssm_lock_retry_secs(6), 30);
        assert_eq!(ssm_lock_retry_secs(1_000_000), 30);
        assert_eq!(ssm_lock_retry_secs(u32::MAX), 30);
        // Coalescing holds forever (powers of two).
        assert!(ssm_lock_retry_should_log(1 << 20));
        assert!(!ssm_lock_retry_should_log((1 << 20) + 1));
        // Park is a function of the AlreadyHeld wait ONLY: with zero
        // AlreadyHeld wait accumulated, no number of transport retries can
        // trip it (the loop never feeds transport sleeps into it).
        assert!(!dhan_rest_lock_park_due(0));
    }

    /// `claim_post_market_task_family_once` — first caller wins, every
    /// later claim is refused (the shared lane/stack task-family guard;
    /// FIX 4 invariant: spot/chain can never spawn twice per
    /// process). NOTE: mutates the process-global static — no other test
    /// in this binary touches it.
    #[test]
    fn test_claim_post_market_task_family_once_first_caller_wins() {
        assert!(claim_post_market_task_family_once(), "first claim wins");
        assert!(!claim_post_market_task_family_once(), "second refused");
        assert!(!claim_post_market_task_family_once(), "latched forever");
    }

    /// `dhan_rest_token_backoff_secs` — every inter-attempt gap of the
    /// token-init loop clears Dhan's ~125s mint cooldown (130 → 260 →
    /// 300s cap), with no overflow at extreme attempts (2026-07-13
    /// mint-cooldown fix).
    #[test]
    fn test_dhan_rest_token_backoff_secs_floors_above_mint_cooldown() {
        assert_eq!(dhan_rest_token_backoff_secs(0), 130, "attempt 0 as 1");
        assert_eq!(dhan_rest_token_backoff_secs(1), 130);
        assert_eq!(dhan_rest_token_backoff_secs(2), 260);
        assert_eq!(dhan_rest_token_backoff_secs(3), 300, "cap engages");
        assert_eq!(dhan_rest_token_backoff_secs(4), 300);
        assert_eq!(dhan_rest_token_backoff_secs(u32::MAX), 300, "no overflow");
        // The floor itself clears the documented ~125s cooldown.
        for attempt in 0..64 {
            assert!(
                dhan_rest_token_backoff_secs(attempt) > 125,
                "attempt {attempt} gap must exceed the ~125s mint cooldown"
            );
        }
    }

    /// Regression (24 Dec 2026 audit): the rate-limit wait was 125 s inside a
    /// 90 s timeout, so it could never finish and a restart took about 220 s.
    /// The wait is now outside the timeout, clears Dhan's limit in one go, and
    /// does not grow.
    #[test]
    fn test_regression_dhan_rest_rate_limited_wait_secs_clears_the_limit_once() {
        let wait = dhan_rest_rate_limited_wait_secs();
        let limit = tickvault_common::constants::DHAN_TOKEN_GENERATION_COOLDOWN_SECS;
        assert!(wait > limit, "{wait}s must clear Dhan's {limit}s limit");
        assert!(wait < limit + 30, "{wait}s is one wait, not two");
        assert!(
            limit > TOKEN_INIT_TIMEOUT_SECS,
            "if the limit ever fits inside one attempt, the login itself may wait it out"
        );
    }

    /// Exhaustive property sweep over the stack's whole pure decision
    /// surface (2026-07-13, post-#1499 merge hardening): every retry /
    /// page / park decision the bring-up loop can take is pinned across
    /// the full realistic attempt domain, not just the ladder's named
    /// rungs — a refactor that bends any monotonicity, cap, floor, or
    /// boundary fails here before it can reach the live SSM/mint loops.
    #[test]
    fn test_dhan_rest_stack_decision_surface_exhaustive_sweep() {
        // (a) Generic backoff: monotone non-decreasing, base-floored,
        //     hard-capped, and the cap is REACHED (never an unreachable
        //     asymptote) within the documented 6 rungs.
        let mut prev = 0u64;
        for attempt in 0..=64u32 {
            let gap = dhan_rest_stack_backoff_secs(attempt);
            assert!(gap >= DHAN_REST_STACK_BACKOFF_BASE_SECS, "base floor");
            assert!(gap <= DHAN_REST_STACK_BACKOFF_CAP_SECS, "hard cap");
            assert!(gap >= prev, "attempt {attempt}: backoff must never shrink");
            prev = gap;
        }
        assert_eq!(
            dhan_rest_stack_backoff_secs(6),
            DHAN_REST_STACK_BACKOFF_CAP_SECS,
            "cap reached at rung 6"
        );

        // (b) Token backoff: same shape AND strictly above the generic
        //     early rungs (the whole point of the 130s floor).
        let mut prev = 0u64;
        for attempt in 0..=64u32 {
            let gap = dhan_rest_token_backoff_secs(attempt);
            assert!(gap >= DHAN_REST_STACK_TOKEN_RETRY_FLOOR_SECS, "130s floor");
            assert!(gap <= DHAN_REST_STACK_BACKOFF_CAP_SECS, "hard cap");
            assert!(
                gap >= prev,
                "attempt {attempt}: token backoff must never shrink"
            );
            prev = gap;
        }

        // (c) Retry-log cadence: EXACT set membership over 0..=40 — first
        //     attempt, then every Nth; nothing else (log-storm bound).
        for attempt in 0..=40u32 {
            let expected = attempt == 1
                || (attempt > 0 && attempt % DHAN_REST_STACK_LOG_EVERY_N_ATTEMPTS == 0);
            assert_eq!(
                dhan_rest_retry_should_log(attempt),
                expected,
                "cadence mismatch at attempt {attempt}"
            );
        }
        assert!(!dhan_rest_retry_should_log(0), "attempt 0 never logs");

        // (d) Peer-page decision matrix: fires exactly once, only from the
        //     150s boundary onward, and never re-fires once paged.
        let min = DHAN_REST_STACK_PEER_PAGE_AFTER_SECS;
        assert!(!dhan_rest_peer_page_due(min - 1, false), "below boundary");
        assert!(dhan_rest_peer_page_due(min, false), "at boundary");
        assert!(dhan_rest_peer_page_due(min + 1, false), "above boundary");
        for waited in 0..=2 * min {
            assert!(
                !dhan_rest_peer_page_due(waited, true),
                "waited {waited}s: already-paged must never re-page"
            );
        }

        // (e) Park boundary: exact >= threshold semantics (299/300/301)
        //     plus the domain extremes.
        let patience = DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS;
        assert!(!dhan_rest_lock_park_due(0), "fresh loop never parks");
        assert!(!dhan_rest_lock_park_due(patience - 1), "one second short");
        assert!(dhan_rest_lock_park_due(patience), "exactly at patience");
        assert!(dhan_rest_lock_park_due(patience + 1), "past patience");
        assert!(dhan_rest_lock_park_due(u64::MAX), "saturated domain end");
    }

    /// 2026-07-14 operator Dhan noise lock ratchet, AMENDED 2026-07-16 (the
    /// order-update rewire — governance on PR #1597): the production region
    /// must NOT regain the retired dormant-events counter, the retired
    /// `OrderUpdateAuthenticated` Telegram wiring, or the retired REST
    /// canary spawn. The order-update WS SPAWN itself is re-authorized
    /// 2026-07-16 as the PAPER-MODE push channel and is now pinned
    /// POSITIVELY: gated on `[dhan_order_push] enabled` (default OFF),
    /// exactly ONE spawn call, and Telegram-silent (the `None` notifier
    /// binding stub-guard — the noise lock still owns the page surface).
    /// Production-region split at the test-module marker so these needle
    /// literals can never trip themselves.
    #[test]
    fn test_rest_stack_order_update_push_gated_and_no_canary() {
        let own_src = include_str!("dhan_rest_stack.rs");
        // H1 fix-round 2026-07-14: the canonical production-region helper
        // (blanks the test MODULE only — robust to future mid-file
        // #[cfg(test)] attrs, unlike a naive split_once).
        let prod = tickvault_common::source_scan::production_region(own_src)
            .expect("dhan_rest_stack.rs must keep its test module"); // APPROVED: test
        let prod = prod.as_str();
        for needle in [
            // The retired Q4-i dormant-events counter + Telegram wiring
            // stay retired (only the paper-mode spawn is re-authorized).
            "tv_order_update_dormant_events_total",
            "NotificationEvent::OrderUpdateAuthenticated",
            // The retired REST canary spawn.
            "rest_canary_boot::run_rest_canary(",
        ] {
            assert!(
                !prod.contains(needle),
                "dhan_rest_stack.rs production region REGAINED `{needle}` — the \
                 2026-07-14 operator Dhan noise lock retired this surface; a \
                 re-introduction needs a fresh dated rule-file quote FIRST \
                 (dhan-rest-only-noise-lock-2026-07-14.md §3)"
            );
        }
        // Positive pins (2026-07-16 rewire): the paper-mode push spawn.
        for needle in [
            // The config gate the spawn must live behind (default OFF).
            "if config.dhan_order_push.enabled {",
            // Consumer-before-producer: the supervised paper consumer.
            "crate::dhan_order_push_observability::spawn_dhan_order_push_consumer(",
            // Telegram-silent stub-guard: the notifier arg is a NAMED None
            // binding, never a NotificationService.
            "let order_push_notifier: Option<Arc<NotificationService>> = None;",
        ] {
            assert!(
                prod.contains(needle),
                "dhan_rest_stack.rs production region lost `{needle}` — the \
                 2026-07-16 paper-mode order-update push wiring regressed"
            );
        }
        // The WS spawn exists EXACTLY once in the production region.
        let spawns = prod.matches("run_order_update_connection(").count();
        assert_eq!(
            spawns, 1,
            "dhan_rest_stack.rs production region must contain EXACTLY ONE \
             run_order_update_connection spawn (Phase 5a, config-gated); found {spawns}"
        );
        // 2026-12-24: the order line reads on the sockets' own runtime.
        let squeezed: String = prod.split_whitespace().collect();
        assert!(
            squeezed.contains(
                "reader_runtime::spawn_on_reader_runtime(\
                 tickvault_core::websocket::run_order_update_connection("
            ),
            "the order-update line must be spawned with spawn_on_reader_runtime: on the \
             main runtime a busy task leaves an order message unread"
        );
    }

    /// Order-runtime dry-run PR (2026-07-14, SOCKET-FREE shape after the
    /// same-day operator Dhan noise lock): the stack wires the config-gated
    /// DRY-RUN ORDER RUNTIME in Phase 5b — WITHOUT any Dhan WebSocket and
    /// WITHOUT order-update frame capture/drain (both gated behind a fresh
    /// dated operator quote per dhan-rest-only-noise-lock-2026-07-14 §3 /
    /// scope-lock §A.1; the negative ratchet above owns the socket ban).
    /// Positive pins (production-region split so the needle literals can
    /// never satisfy themselves):
    ///   - the runtime spawn exists, EXACTLY once, inside the
    ///     `[order_runtime].enabled` gate (disabled boots stay byte-identical
    ///     to the post-#1532 noise-lock shape);
    ///   - ordering: family-claim (lane/stack exclusion tripwire) < the
    ///     enabled gate < the runtime spawn;
    ///   - the mark receiver is taken from the boot slot (the Groww-bridge
    ///     tap feeds the runtime through main.rs's take-once slot);
    ///   - WAL-free shape: no `wal_spill:` argument, no confirm/drain
    ///     helpers — the stack must stay out of the frame-capture business
    ///     until the live re-arm quote lands.
    #[test]
    fn test_rest_stack_wires_order_runtime() {
        let own_src = include_str!("dhan_rest_stack.rs");
        let prod = tickvault_common::source_scan::production_region(own_src)
            .expect("dhan_rest_stack.rs must keep its test module"); // APPROVED: test
        let prod = prod.as_str();
        // Positive pins.
        for needle in [
            // The config gate the spawn must live behind.
            "if config.order_runtime.enabled {",
            // Stack-local broadcast channel (the runtime's only order-update
            // seam; zero producers until the gated live re-arm).
            "broadcast::channel::<tickvault_common::order_types::OrderUpdate>",
            // The runtime spawn itself.
            "crate::order_runtime::spawn_order_runtime(",
            // The mark bridge: taken ONCE from main.rs's boot slot.
            ".mark_rx_slot",
        ] {
            assert!(
                prod.contains(needle),
                "dhan_rest_stack.rs production region lost `{needle}` — the \
                 socket-free order-runtime Phase 5b wiring regressed"
            );
        }
        // WAL-free shape pins: the stack must NOT touch the frame-capture /
        // drain / confirm surface (gated live re-arm territory).
        for banned in [
            "wal_spill:",
            "ws_frame_spill",
            "confirm_replayed(",
            "drain_replayed_order_updates_to_broadcast(",
        ] {
            assert!(
                !prod.contains(banned),
                "dhan_rest_stack.rs production region REGAINED `{banned}` — \
                 order-update frame capture/drain is gated behind a fresh dated \
                 operator quote (dhan-rest-only-noise-lock-2026-07-14 §3); the \
                 socket-free stack must stay WAL-free"
            );
        }
        // Runtime spawn is EXACTLY once (the spawn-site guard pins the rest
        // of the workspace; this pins the stack itself).
        let spawns = prod
            .matches("crate::order_runtime::spawn_order_runtime(")
            .count();
        assert_eq!(
            spawns, 1,
            "dhan_rest_stack.rs production region must contain EXACTLY ONE \
             spawn_order_runtime call (Phase 5b); found {spawns}"
        );
        // Ordering law: family-claim (lane/stack exclusion tripwire) < the
        // enabled gate < the runtime spawn — a runtime spawned before the
        // claim could double-run against the lane's OMS.
        let claim_call = prod
            .find("if !claim_post_market_task_family_once()")
            .expect("family-claim call present"); // APPROVED: test
        let gate = prod
            .find("if config.order_runtime.enabled {")
            .expect("enabled gate present (asserted above)"); // APPROVED: test
        let runtime_spawn = prod
            .find("crate::order_runtime::spawn_order_runtime(")
            .expect("order-runtime spawn present (asserted above)"); // APPROVED: test
        assert!(
            claim_call < gate && gate < runtime_spawn,
            "Phase 5b ordering law broken (claim@{claim_call} < gate@{gate} < \
             runtime@{runtime_spawn} required) — the runtime must spawn AFTER \
             the lane/stack family claim, inside the enabled gate"
        );
    }

    // ---- the spot→chain mirror tests: REMOVED 2026-09-16 with the legs ----
    //
    // Two tests lived here and both pinned the per-minute REST legs this
    // stack no longer spawns:
    //
    //   * `test_dhan_rest_stack_mirrors_spot_chain_contract_post_1499` —
    //     a source-scan pin that this module kept mirroring
    //     `spawn_post_market_tasks`' spot→chain spawn surface. Both sides
    //     of that mirror are gone: the shared `spot_1m_rest_boot` module
    //     it read with `include_str!` no longer exists, so the test could
    //     not compile, let alone pass.
    //   * `test_rest_stack_zero_pager_legs_truth_table_and_warn_wired` —
    //     pinned a boot warn that fired when BOTH legs were disabled. With
    //     the legs removed outright that condition is permanent, so the
    //     warn would have fired on every boot forever: the "one error per
    //     boot" shape that trains an operator to discount a counter.
    //     `rest_stack_has_zero_pager_legs` is deleted with it.
    //
    // Authority: `no-rest-except-live-feed-2026-06-27.md` §12.10 (operator
    // 2026-09-16, "Bro just remove per minute price falls and 3.41 pm
    // accuracy check alone dude okay"). The coverage question the second
    // test raised is not answered by a test — it is recorded honestly in
    // §12.10.4 of that file as a LOSS.

    /// L-fix (2026-07-14 fix round): the supervisor respawns a dying inner
    /// task (clean-exit class) with the configured backoff. 0s backoff so
    /// the test is instant; the panic arm is unwind-build-only per the
    /// honest envelope on `spawn_supervised_stack_task`.
    #[tokio::test]
    async fn test_supervised_stack_task_respawns_on_clean_exit() {
        use std::sync::atomic::AtomicU32;
        let spawns = Arc::new(AtomicU32::new(0));
        let spawns_in_factory = Arc::clone(&spawns);
        let supervisor = spawn_supervised_stack_task("test_task", 0, move || {
            spawns_in_factory.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async {}) // resolves Ok(()) immediately = clean_exit
        });
        // Give the supervisor a few scheduler turns to cycle.
        for _ in 0..50 {
            tokio::task::yield_now().await;
            if spawns.load(Ordering::SeqCst) >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        supervisor.abort();
        assert!(
            spawns.load(Ordering::SeqCst) >= 2,
            "the supervisor must respawn a dying inner task — got {} spawn(s)",
            spawns.load(Ordering::SeqCst)
        );
    }

    /// GAP-02 + GAP-06 supervision wiring: BOTH stack background tasks go
    /// through the supervisor in the production region.
    #[test]
    fn test_sweep_and_gauge_poller_are_supervised() {
        let own_src = include_str!("dhan_rest_stack.rs");
        let (prod, _) = own_src
            .split_once("#[cfg(test)]")
            .expect("dhan_rest_stack.rs must keep its test module marker");
        // Whitespace-insensitive: rustfmt may fold/split the call, so the
        // needles are matched on a whitespace-stripped view of the source.
        let flattened: String = prod.split_whitespace().collect();
        for needle in [
            "spawn_supervised_stack_task(\"token_sweep\"",
            "spawn_supervised_stack_task(\"token_health_gauge\"",
            "spawn_supervised_stack_task(\"token_health_writer\"",
            "run_token_sweep_loop(tm)",
            "crate::data_plan_message::spawn_data_plan_message(Arc::clone(&notifier))",
        ] {
            let flat_needle: String = needle.split_whitespace().collect();
            assert!(
                flattened.contains(&flat_needle),
                "dhan_rest_stack.rs production region lost `{needle}` — the \
                 GAP-02 sweep / GAP-06 gauge poller must stay SUPERVISED (a \
                 silent death re-opens the audited coverage gap)"
            );
        }
        // Keep the original loop shape below vacuous-proof: assert the
        // supervisor helper itself exists in the production region.
        {
            let needle = "fn spawn_supervised_stack_task";
            assert!(
                prod.contains(needle),
                "dhan_rest_stack.rs production region lost `{needle}` — the \
                 GAP-02 sweep / GAP-06 gauge poller must stay SUPERVISED (a \
                 silent death re-opens the audited coverage gap)"
            );
        }
    }

    /// D5 (local/paper decoupling): dry-run `order_runtime` boots BEFORE
    /// Phase 1 SSM lock and Phase 2 TOTP mint with a shared `TokenHandle`
    /// that syncs once Phase 2 mints and across renewals, while all Dhan
    /// REST/WS/token legs stay gated behind `try_acquire_instance_lock < TokenManager::initialize`.
    #[test]
    fn test_d5_order_runtime_spawns_before_ssm_lock_and_syncs_token_handle() {
        let prod = own_production_source();
        let claim = prod
            .find("if !claim_post_market_task_family_once()")
            .expect("family claim");
        let gate = prod
            .find("if config.order_runtime.enabled {")
            .expect("order_runtime gate");
        let runtime_spawn = prod
            .find("crate::order_runtime::spawn_order_runtime(")
            .expect("order_runtime spawn");
        let park_check = prod
            .find("if dhan_rest_lock_park_due(held_wait_secs)")
            .expect("park check");
        let park_shutdown = prod
            .find("crate::order_runtime::shutdown_order_runtime(")
            .expect("park-time order_runtime shutdown");
        let lock_acquire = prod
            .find("try_acquire_instance_lock(")
            .expect("ssm lock acquire");
        let token_init = prod.find("TokenManager::initialize(").expect("token init");
        let push_gate = prod
            .find("if config.dhan_order_push.enabled {")
            .expect("dhan order push gate");
        assert!(
            claim < gate
                && gate < runtime_spawn
                && runtime_spawn < park_check
                && park_check < park_shutdown
                && park_shutdown < lock_acquire
                && lock_acquire < token_init
                && token_init < push_gate,
            "D5 ordering broken: claim@{claim} < gate@{gate} < runtime@{runtime_spawn} < \
             park@{park_check} < park_shutdown@{park_shutdown} < lock@{lock_acquire} < \
             mint@{token_init} < push@{push_gate}"
        );

        // `sync_token_handle` starts None, populates on mint, ignores same Arc,
        // and advances on renewal.
        use secrecy::ExposeSecret as _;
        use tickvault_core::auth::TokenState;
        use tickvault_core::auth::types::DhanAuthResponseData;
        let src: tickvault_core::auth::TokenHandle =
            Arc::new(arc_swap::ArcSwap::from_pointee(None));
        let dst: tickvault_core::auth::TokenHandle =
            Arc::new(arc_swap::ArcSwap::from_pointee(None));
        sync_token_handle(&src, &dst);
        assert!(dst.load().is_none());

        let t1 = TokenState::from_response(&DhanAuthResponseData {
            access_token: "jwt-v1".to_owned(),
            token_type: "Bearer".to_owned(),
            expires_in: 86_400,
        });
        src.store(Arc::new(Some(t1)));
        sync_token_handle(&src, &dst);
        assert_eq!(
            dst.load()
                .as_ref()
                .as_ref()
                .map(|s| s.access_token().expose_secret()),
            Some("jwt-v1")
        );
        // Same Arc is an idempotent no-op.
        let before_ptr = dst.load_full();
        sync_token_handle(&src, &dst);
        assert!(Arc::ptr_eq(&before_ptr, &dst.load_full()));

        // Renewal propagates to dst.
        let t2 = TokenState::from_response(&DhanAuthResponseData {
            access_token: "jwt-v2".to_owned(),
            token_type: "Bearer".to_owned(),
            expires_in: 86_400,
        });
        src.store(Arc::new(Some(t2)));
        sync_token_handle(&src, &dst);
        assert_eq!(
            dst.load()
                .as_ref()
                .as_ref()
                .map(|s| s.access_token().expose_secret()),
            Some("jwt-v2")
        );
    }
}
