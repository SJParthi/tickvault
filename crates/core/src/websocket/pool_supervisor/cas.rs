//! Dynamic Socket-0 Closing Auction Session (CAS) overlay state machine.
//!
//! Runs inside MainFeed Socket 0's supervised connection driver (`pool_supervisor`)
//! without opening any additional WebSocket (stays 5/5 MainFeed) and without
//! ever touching `SubscribeGuard`'s continuous instrument list or reading the
//! wall clock (monotonic `tokio::time::Instant` only).
//!
//! # Safety Guarantees (Wave-19B)
//! 1. **Conservative joint cap:** enforces `guard.len() + cas.len() <= 5_000`
//!    on BOTH CAS subscribe and continuous `Extend`.
//! 2. **Triple-locked 804 safety circuit-breaker:**
//!    - Refuses CAS if `supervisor.respawn_used()` is already `true` (never
//!      spends Socket 0's sole safety net).
//!    - Arms the 804 breaker BEFORE batch #1 hits the wire (`30 s` grace).
//!    - On disconnect `804`, latches `aborted_session_day` + process-wide
//!      `CAS_ABORTED_SESSION_DAY` and clears `active` BEFORE one-shot respawn,
//!      so Socket 0 comes back with its continuous set clean and never replays CAS.
//! 3. **Dual-model-safe `15:41:00` unsubscribe:** clears `active` FIRST, sends
//!    `RequestCode 24` for all CAS instruments, then for every overlapping
//!    `IDX_I` instrument still held by `guard`, sends `RequestCode 18` followed
//!    by `RequestCode 17` — zero duplicate-17 (`804`), zero dark `INDIA VIX`
//!    during `15:41–15:45`.

#[path = "cas_refusal.rs"]
mod refusal;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use tickvault_common::constants::{
    BSE_ONLY_INDEX_IDS, DATA_API_EXCEEDED_ACTIVE_CONNECTIONS, DATA_API_INSTRUMENTS_EXCEED_LIMIT,
    DATA_API_INVALID_DATE_FORMAT, DATA_API_INVALID_EXPIRY_DATE, DATA_API_INVALID_REQUEST,
    DATA_API_INVALID_SECURITY_ID, DATA_API_NOT_SUBSCRIBED, GIFTNIFTY_INDEX_SECURITY_ID,
    SUBSCRIPTION_BATCH_SIZE,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::{error, info, warn};

use super::{
    ConnEvent, ConnectionSupervisor, DhanFeedSocket, DrainThrottle, FrameSink, SubscribeGuard,
    SubscribeInstrument, SupervisorAction, TOPUP_WIRE_BUDGET, await_write,
    main_feed_overflow_widen_permitted, read_until,
};
use crate::websocket::pool_budget::DhanEndpointType;

pub(super) use refusal::AuctionOnSocket;
pub use refusal::cas_plan_refusal_signalled;

/// Inter-batch pacing between 100-instrument CAS subscribe/unsubscribe frames
/// (matches the 25 ms pacing of initial & in-place subscribe writes).
const CAS_BATCH_PACE_MS: u64 = 25;
const CAS_BATCH_PACE: Duration = Duration::from_millis(CAS_BATCH_PACE_MS);

/// Grace window after a CAS wire write during which an inbound 804 disconnect
/// is attributed to the CAS overlay and trips the per-day circuit breaker.
const CAS_804_GRACE_SECS: u64 = 30;
const CAS_804_GRACE: Duration = Duration::from_secs(CAS_804_GRACE_SECS);

/// Packed tear-free CAS abort latch: `(session_day_ist << 16) | disconnect_code`.
///
/// Storing both fields in a single `AtomicU64` eliminates cross-thread tearing
/// between `session_day_ist` (`u32`) and `disconnect_code` (`804`/`805`/`806`),
/// so `/api/debug/cas`, `/dashboard`, and the scheduler always read a coherent pair.
static CAS_ABORT_STATE: AtomicU64 = AtomicU64::new(0);

/// Live count of CAS overlay instruments currently held on Socket 0 (`0` when inactive).
static CAS_OVERLAY_LIVE_LEN: AtomicU64 = AtomicU64::new(0);

/// Latest continuous instrument count held by MainFeed Socket 0 so the CAS
/// scheduler can cap/trim gracefully on `full_master` fallback boots without
/// tripping all-or-nothing `REASON_ABOVE_CAP`.
static SOCKET0_CONTINUOUS_LEN: AtomicU64 = AtomicU64::new(0);

/// IST day whose reconnect replay was dropped while the main feed was still
/// recovering from an 805 (`0` = none). The scheduler takes it and subscribes
/// again once the feed has recovered. Per reconnect, never per frame.
static CAS_REPLAY_HALTED_DAY: AtomicU32 = AtomicU32::new(0);

/// Whether a replay of `session_day_ist` was dropped for an 805 since the last
/// call; taking it clears it. O(1), one compare-and-swap.
#[must_use]
pub fn take_cas_replay_halted(session_day_ist: u32) -> bool {
    session_day_ist != 0
        && CAS_REPLAY_HALTED_DAY
            .compare_exchange(session_day_ist, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

/// Whether an 805 keeps the closing-auction subscribe off Socket 0 right now.
///
/// This read `rotation_halted()` until 2026-12-24, the DEPTH breaker, which
/// nothing clears for the rest of the process: one 805 in the morning, healed
/// within minutes, cancelled the whole auction. The question here is only
/// whether the main feed itself has recovered. Tested in
/// `tests/cas_after_805_recovery.rs`, which has a process of its own: an 805
/// halts every depth change of the process it is seen in. O(1), one load.
fn halted_by_805() -> bool {
    !main_feed_overflow_widen_permitted()
}

#[inline]
const fn pack_abort_state(day: u32, code: u16) -> u64 {
    ((day as u64) << 16) | (code as u64)
}

#[inline]
const fn unpack_abort_state(packed: u64) -> (u32, u16) {
    ((packed >> 16) as u32, (packed & 0xFFFF) as u16)
}

/// Returns `(aborted_session_day_ist, abort_disconnect_code)` atomically in O(1),
/// completely free of cross-thread tearing.
#[must_use]
#[inline]
pub fn cas_abort_state() -> (u32, u16) {
    unpack_abort_state(CAS_ABORT_STATE.load(Ordering::Acquire))
}

/// Returns the IST `YYYYMMDD` day on which the CAS safety breaker tripped (`0` if clear).
#[must_use]
#[inline]
pub fn cas_aborted_session_day() -> u32 {
    cas_abort_state().0
}

/// Returns the last Dhan disconnect code (`804`, `805`, or `806`) that aborted
/// an armed Socket-0 CAS overlay (`0` if none). O(1).
#[must_use]
#[inline]
pub fn cas_abort_disconnect_code() -> u16 {
    cas_abort_state().1
}

/// Returns the live count of Socket-0 CAS overlay instruments (`0` when cleared/inactive). O(1).
#[must_use]
#[inline]
pub fn cas_overlay_live_len() -> u64 {
    CAS_OVERLAY_LIVE_LEN.load(Ordering::Acquire)
}

/// Returns the latest continuous instrument count reported for MainFeed Socket 0. O(1).
#[must_use]
#[inline]
pub fn socket0_continuous_len() -> u64 {
    SOCKET0_CONTINUOUS_LEN.load(Ordering::Acquire)
}

/// Publishes MainFeed Socket 0's continuous instrument count. O(1).
#[inline]
pub(super) fn publish_socket0_continuous_len(len: usize) {
    SOCKET0_CONTINUOUS_LEN.store(len as u64, Ordering::Release);
}

#[inline]
fn publish_overlay_live_len(len: usize) {
    CAS_OVERLAY_LIVE_LEN.store(len as u64, Ordering::Release);
}

/// Resets the process-wide CAS abort & live-length latches (unit tests only).
#[cfg(test)]
pub fn reset_cas_aborted_session_day_for_test() {
    CAS_ABORT_STATE.store(0, Ordering::Release);
    CAS_OVERLAY_LIVE_LEN.store(0, Ordering::Release);
    SOCKET0_CONTINUOUS_LEN.store(0, Ordering::Release);
    CAS_REPLAY_HALTED_DAY.store(0, Ordering::Release);
}

/// Result of a [`super::LiveSubscriptionCommand::CasSubscribe`] or `CasUnsubscribe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    /// All CAS subscribe batches reached the wire.
    Applied { subscribed: usize },
    /// CAS unsubscribe completed (`idx_restored` overlapping `IDX_I` instruments
    /// cycled `18 -> 17` to guarantee live index quotes through 15:45).
    Unsubscribed { removed: usize, idx_restored: usize },
    /// Refused fail-closed before putting any CAS message on the wire.
    Refused { reason: &'static str },
    /// Wire send failed or timed out mid-batch (overlay cleared or reconciled locally).
    WireFailed {
        sent: usize,
        total: usize,
        timed_out: bool,
    },
    /// Transient disconnect interrupted `apply_cas_subscribe`, leaving `cas_overlay.active`
    /// armed so `replay_cas_overlay` will replay all `total` instruments on reconnect.
    /// The scheduler MUST keep `sent_subscribe = true` so `15:41` sends `CasUnsubscribe`.
    DeferredToReconnect { sent: usize, total: usize },
}

impl CasOutcome {
    pub const REASON_NOT_MAIN_FEED: &'static str = "not_main_feed";
    pub const REASON_ABOVE_CAP: &'static str = "above_cap";
    pub const REASON_ABORTED_804: &'static str = "aborted_804";
    pub const REASON_RESPAWN_USED: &'static str = "respawn_used";
    /// The main feed has not recovered from an 805 yet; ask again later.
    pub const REASON_HALTED_805: &'static str = "halted_805";
    pub const REASON_EXPIRED: &'static str = "expired";
    pub const REASON_INVALID_SEGMENT: &'static str = "invalid_segment";
    pub const REASON_ALREADY_ACTIVE: &'static str = "already_active";
}

/// Per-connection CAS overlay state owned by Socket 0's driver loop.
#[derive(Debug, Default)]
pub(super) struct CasOverlayState {
    active: Vec<SubscribeInstrument>,
    expires_at: Option<tokio::time::Instant>,
    armed_for_804_until: Option<tokio::time::Instant>,
    aborted_session_day: Option<u32>,
    session_day_ist: u32,
}

impl Drop for CasOverlayState {
    fn drop(&mut self) {
        if !self.active.is_empty() {
            self.active.clear();
            publish_overlay_live_len(0);
        }
    }
}

impl CasOverlayState {
    #[must_use]
    pub(super) fn active_len(&self) -> usize {
        self.active.len()
    }

    /// Clears overlay state permanently when Socket 0 parks/exits (`808`/`810`/`FlapLimit`/`Shutdown`).
    pub(super) fn on_park(&mut self) {
        if !self.active.is_empty() {
            self.active.clear();
            publish_overlay_live_len(0);
        }
        self.expires_at = None;
        self.armed_for_804_until = None;
    }

    /// Conservative joint-cap check before `guard.try_extend(more)`.
    ///
    /// Guarantees `guard.len() + more.len() + cas.active_len() <= endpoint_cap`
    /// so a mid-CAS continuous top-up can never push Socket 0 above 5,000.
    ///
    /// Always counts `self.active.len()` while non-empty because Dhan keeps
    /// `RequestCode 23` subscriptions live on the wire until `RequestCode 24`
    /// is actually sent (or the socket disconnects), even after local `expires_at`.
    #[must_use]
    pub(super) fn extend_fits(&self, guard: &SubscribeGuard, more: &[SubscribeInstrument]) -> bool {
        if self.active.is_empty() {
            return true;
        }
        let max = usize::try_from(guard.endpoint().max_instruments_per_connection())
            .unwrap_or(usize::MAX);
        guard
            .len()
            .saturating_add(more.len())
            .saturating_add(self.active.len())
            <= max
    }

    /// Conservative joint-cap check before `guard.try_resubscribe(unsubscribe, subscribe)`.
    ///
    /// Fast-paths in O(1) when no CAS overlay is active on the wire. While CAS is active,
    /// indexes `guard.instruments` once into a `HashSet` so every membership
    /// lookup is O(1) (no quadratic `guard.holds` scan on Socket 0's drain task),
    /// ensuring `post_resubscribe_continuous + cas.active_len() <= endpoint_cap`.
    #[must_use]
    pub(super) fn resubscribe_fits(
        &self,
        guard: &SubscribeGuard,
        unsubscribe: &[SubscribeInstrument],
        subscribe: &[SubscribeInstrument],
    ) -> bool {
        if self.active.is_empty() {
            return true;
        }
        let max = usize::try_from(guard.endpoint().max_instruments_per_connection())
            .unwrap_or(usize::MAX);
        let mut held_set: HashSet<(ExchangeSegment, u64)> =
            HashSet::with_capacity(guard.instruments.len());
        for inst in &guard.instruments {
            held_set.insert((inst.segment, inst.security_id));
        }
        let mut removed_set: HashSet<(ExchangeSegment, u64)> =
            HashSet::with_capacity(unsubscribe.len());
        for &inst in unsubscribe {
            let key = (inst.segment, inst.security_id);
            // O(1) EXEMPT: HashSet::contains is O(1) on cold Resubscribe control path
            if held_set.contains(&key) {
                removed_set.insert(key);
            }
        }
        let mut added_set: HashSet<(ExchangeSegment, u64)> =
            HashSet::with_capacity(subscribe.len());
        for &inst in subscribe {
            let key = (inst.segment, inst.security_id);
            // O(1) EXEMPT: HashSet::contains is O(1) on cold Resubscribe control path
            if !held_set.contains(&key) || removed_set.contains(&key) {
                added_set.insert(key);
            }
        }
        let resulting_continuous = guard
            .len()
            .saturating_sub(removed_set.len())
            .saturating_add(added_set.len());
        resulting_continuous.saturating_add(self.active.len()) <= max
    }

    /// Handles a socket disconnect / park AFTER `late_close_decision` has run.
    ///
    /// Zeroes `CAS_OVERLAY_LIVE_LEN` only when THIS connection actually held an
    /// active CAS overlay (so non-Socket-0 disconnects can never clobber Socket 0).
    /// If Socket 0 received `804`, `805`, or `806` while CAS was active or within
    /// its 30s grace window, atomically latches `(session_day_ist, code)` and
    /// clears `active`, so whatever brings the socket back carries the
    /// continuous set only. After `804` that is the one-shot respawn, after
    /// `805` the overflow probe, after `806` the one redial of
    /// `cas_refusal` (scope lock 2026-12-25); the latch here covers that session
    /// day, the app's file the days after it.
    pub(super) fn on_disconnect(
        &mut self,
        disconnect_code: Option<u16>,
        now: tokio::time::Instant,
    ) {
        let armed =
            !self.active.is_empty() || self.armed_for_804_until.is_some_and(|until| now <= until);
        // Nothing is live on the wire during disconnect/backoff/dial/park.
        if !self.active.is_empty() {
            publish_overlay_live_len(0);
        }
        if disconnect_code == Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT) && armed {
            let day = self.session_day_ist;
            self.aborted_session_day = Some(day);
            CAS_ABORT_STATE.store(
                pack_abort_state(day, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
                Ordering::Release,
            );
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            publish_overlay_live_len(0);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "breaker_804",
                session_day_ist = day,
                cleared_cas_instruments = cleared,
                "CAS-CAPTURE-01: tripped Socket-0 CAS 804 safety breaker; cleared CAS overlay \
                 for remainder of session day so continuous respawn stays clean"
            );
        } else if disconnect_code == Some(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS) {
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            if armed {
                let day = self.session_day_ist;
                self.aborted_session_day = Some(day);
                CAS_ABORT_STATE.store(
                    pack_abort_state(day, DATA_API_EXCEEDED_ACTIVE_CONNECTIONS),
                    Ordering::Release,
                );
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "disconnect_805",
                    session_day_ist = day,
                    cleared_cas_instruments = cleared,
                    "CAS-CAPTURE-01: Socket 0 received disconnect 805 while CAS overlay was armed; \
                     cleared CAS overlay"
                );
            }
        } else if disconnect_code == Some(DATA_API_NOT_SUBSCRIBED) && armed {
            let day = self.session_day_ist;
            self.aborted_session_day = Some(day);
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            publish_overlay_live_len(0);
            CAS_ABORT_STATE.store(
                pack_abort_state(day, DATA_API_NOT_SUBSCRIBED),
                Ordering::Release,
            );
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "disconnect_806",
                session_day_ist = day,
                cleared_cas_instruments = cleared,
                "CAS-CAPTURE-01: Socket 0 received disconnect 806 (Data API not subscribed) \
                 while CAS overlay was armed; cleared CAS overlay"
            );
        } else if let Some(
            code @ (DATA_API_INVALID_EXPIRY_DATE
            | DATA_API_INVALID_DATE_FORMAT
            | DATA_API_INVALID_SECURITY_ID
            | DATA_API_INVALID_REQUEST),
        ) = disconnect_code
            && armed
        {
            // Wave-28 (WS-C1 + Reviewer 1): any malformed/stale CAS subscription
            // rejected by Dhan with 811-814 while CAS is armed must clear the
            // overlay and latch the session CAS breaker so continuous respawn
            // never re-sends the poisoned CAS subscription.
            let day = self.session_day_ist;
            self.aborted_session_day = Some(day);
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            publish_overlay_live_len(0);
            CAS_ABORT_STATE.store(pack_abort_state(day, code), Ordering::Release);
            let stage = match code {
                DATA_API_INVALID_EXPIRY_DATE => "disconnect_811",
                DATA_API_INVALID_DATE_FORMAT => "disconnect_812",
                DATA_API_INVALID_SECURITY_ID => "disconnect_813",
                _ => "disconnect_814",
            };
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage,
                disconnect_code = code,
                session_day_ist = day,
                cleared_cas_instruments = cleared,
                "CAS-CAPTURE-01: Socket 0 received disconnect {code} while CAS overlay was \
                 armed; cleared CAS overlay and latched session CAS breaker"
            );
        }
    }

    fn is_aborted_for_day(&self, session_day_ist: u32) -> bool {
        if self.aborted_session_day == Some(session_day_ist) && session_day_ist != 0 {
            return true;
        }
        session_day_ist != 0 && cas_aborted_session_day() == session_day_ist
    }
}

fn dedup_cas_instruments(
    instruments: Vec<SubscribeInstrument>,
) -> Result<Vec<SubscribeInstrument>, &'static str> {
    let mut seen: HashSet<(ExchangeSegment, u64)> = HashSet::with_capacity(instruments.len());
    let mut out = Vec::with_capacity(instruments.len());
    for inst in instruments {
        match inst.segment {
            ExchangeSegment::NseEquity | ExchangeSegment::IdxI => {}
            _ => return Err(CasOutcome::REASON_INVALID_SEGMENT),
        }
        if inst.security_id == 0 {
            warn!(
                segment = inst.segment.as_str(),
                "CAS-CAPTURE-01: stripping zero security_id before CAS RequestCode 23 wire write"
            );
            continue;
        }
        if inst.segment == ExchangeSegment::IdxI
            && (BSE_ONLY_INDEX_IDS.binary_search(&inst.security_id).is_ok()
                || inst.security_id == GIFTNIFTY_INDEX_SECURITY_ID)
        {
            warn!(
                security_id = inst.security_id,
                segment = inst.segment.as_str(),
                "CAS-CAPTURE-01: stripping non-NSE IDX_I security_id (BSE-only or GIFTNIFTY) before NSE CAS RequestCode 23 wire write"
            );
            continue;
        }
        if seen.insert((inst.segment, inst.security_id)) {
            out.push(inst);
        }
    }
    Ok(out)
}

fn answer_cas(ack: Option<tokio::sync::oneshot::Sender<CasOutcome>>, outcome: CasOutcome) {
    if let Some(tx) = ack
        && tx.send(outcome).is_err()
    {
        // Receiver gone: caller stopped waiting; overlay state is authoritative.
    }
}

/// Reconciles `cas_overlay.active` after a partial wire timeout when the socket
/// stayed open (`run.decided.is_none() && run.timed_out`): keeps the `on_wire`
/// instruments handed to the writer (landed, or still in flight) so 15:41
/// unsubscribe cleans them up, and drops the tail never sent.
///
/// Crucially preserves `armed_for_804_until` even when `sent == 0` so a
/// delayed `804`/`806` disconnect frame read milliseconds later on the receive
/// buffer still trips the circuit breaker.
fn reconcile_partial_cas_overlay(cas_overlay: &mut CasOverlayState, on_wire: usize) {
    cas_overlay.active.truncate(on_wire);
    publish_overlay_live_len(cas_overlay.active.len());
}

enum CasWireOp {
    CasSubscribe,
    CasUnsubscribe,
    ContinuousUnsubscribe,
    ContinuousSubscribe,
}

struct CasBatchRun {
    /// Instruments whose write the writer acknowledged.
    sent: usize,
    /// `sent` plus the batches whose write timed out: the writer still owns
    /// those, so they can land later.
    on_wire: usize,
    failed: bool,
    timed_out: bool,
    decided: Option<SupervisorAction>,
}

/// Paced, bounded batch writer for CAS operations, sharing `await_write` +
/// `read_until` so `socket.recv()` keeps polling continuously during every write.
async fn send_cas_batches<S, K>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
    sink: &K,
    throttle: &mut DrainThrottle,
    op: CasWireOp,
    instruments: &[SubscribeInstrument],
    deadline: tokio::time::Instant,
) -> CasBatchRun
where
    S: DhanFeedSocket,
    K: FrameSink + ?Sized,
{
    let mut sent = 0usize;
    let total_chunks = instruments.len().div_ceil(SUBSCRIPTION_BATCH_SIZE);
    for (idx, chunk) in instruments.chunks(SUBSCRIPTION_BATCH_SIZE).enumerate() {
        if tokio::time::Instant::now() >= deadline {
            return CasBatchRun {
                sent,
                on_wire: sent,
                failed: true,
                timed_out: true,
                decided: None,
            };
        }
        let ticket = match op {
            CasWireOp::CasSubscribe => socket.send_cas_subscribe(chunk),
            CasWireOp::CasUnsubscribe => socket.send_cas_unsubscribe(chunk),
            CasWireOp::ContinuousUnsubscribe => socket.send_unsubscribe(chunk),
            CasWireOp::ContinuousSubscribe => socket.send_subscribe(chunk),
        };
        let wait = await_write(socket, supervisor, sink, throttle, ticket, Some(deadline)).await;
        if let Some(decided) = wait.socket_decision {
            return CasBatchRun {
                sent,
                on_wire: sent,
                failed: true,
                timed_out: false,
                decided: Some(decided),
            };
        }
        match wait.outcome {
            Ok(Ok(())) => {
                sent = sent.saturating_add(chunk.len());
            }
            Ok(Err(_)) => {
                return CasBatchRun {
                    sent,
                    on_wire: sent,
                    failed: true,
                    timed_out: false,
                    decided: None,
                };
            }
            Err(_) => {
                return CasBatchRun {
                    sent,
                    on_wire: sent.saturating_add(chunk.len()),
                    failed: true,
                    timed_out: true,
                    decided: None,
                };
            }
        }
        if idx.saturating_add(1) < total_chunks {
            let resume_at = tokio::time::Instant::now() + CAS_BATCH_PACE;
            let cap_resume = resume_at.min(deadline);
            if let Some(decided) = read_until(socket, supervisor, sink, throttle, cap_resume).await
            {
                return CasBatchRun {
                    sent,
                    on_wire: sent,
                    failed: true,
                    timed_out: false,
                    decided: Some(decided),
                };
            }
        }
    }
    CasBatchRun {
        sent,
        on_wire: sent,
        failed: false,
        timed_out: false,
        decided: None,
    }
}

/// Subscribes `instruments`, and when the wire budget runs out on a socket
/// that stayed open, sends the tail that never reached the writer ONCE more
/// under a fresh budget (2026-12-24). Until then one slow write left that tail
/// without closing-auction data for the day: nothing kept it, and the
/// scheduler's own retry covers only a cap refusal.
///
/// At most `2 * TOPUP_WIRE_BUDGET` (10 s), inside the scheduler's 20 s answer
/// wait, and the socket is read throughout. No second pass after `expires_at`,
/// after a write error or on a socket whose fate a frame decided: those keep
/// the full list for the reconnect replay.
///
/// The writer performs its jobs in order, so an acknowledged batch of the
/// second pass proves the timed-out one before it was dealt with.
async fn subscribe_cas_overlay<S, K>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
    sink: &K,
    throttle: &mut DrainThrottle,
    instruments: &[SubscribeInstrument],
    now: tokio::time::Instant,
    expires_at: Option<tokio::time::Instant>,
) -> CasBatchRun
where
    S: DhanFeedSocket,
    K: FrameSink + ?Sized,
{
    let first = send_cas_batches(
        socket,
        supervisor,
        sink,
        throttle,
        CasWireOp::CasSubscribe,
        instruments,
        now + TOPUP_WIRE_BUDGET,
    )
    .await;
    let tail = instruments.get(first.on_wire..).unwrap_or(&[]);
    let retry_from = tokio::time::Instant::now();
    if !first.timed_out
        || first.decided.is_some()
        || tail.is_empty()
        || expires_at.is_none_or(|exp| retry_from >= exp)
    {
        return first;
    }
    warn!(
        code = ErrorCode::CasCapture01Anomaly.code_str(),
        stage = "cas_subscribe_tail_retry",
        sent = first.sent,
        tail = tail.len(),
        "CAS-CAPTURE-01: CAS subscribe ran out of its wire budget on a live socket — sending \
         the rest once more"
    );
    let second = send_cas_batches(
        socket,
        supervisor,
        sink,
        throttle,
        CasWireOp::CasSubscribe,
        tail,
        retry_from + TOPUP_WIRE_BUDGET,
    )
    .await;
    CasBatchRun {
        sent: if second.sent > 0 {
            first.on_wire.saturating_add(second.sent)
        } else {
            first.sent
        },
        on_wire: first.on_wire.saturating_add(second.on_wire),
        failed: second.failed,
        timed_out: second.timed_out,
        decided: second.decided,
    }
}

/// Finalizes `cas_overlay` when a CAS wire operation produces a supervisor decision.
///
/// When `decided` is `Park` and `supervisor.last_disconnect_code()` is `None`,
/// clears `active`/`expires_at` and zeroes the live gauge while keeping
/// `armed_for_804_until` intact so `SupervisorAction::Park`'s post-`close_capturing`
/// `on_disconnect` can still latch a late buffered `804`/`805`/`806` frame before
/// calling `on_park()`.
fn finalize_cas_decided(
    cas_overlay: &mut CasOverlayState,
    supervisor: &ConnectionSupervisor,
    decided: &SupervisorAction,
) {
    let code = supervisor.last_disconnect_code();
    cas_overlay.on_disconnect(code, tokio::time::Instant::now());
    if matches!(decided, SupervisorAction::Park { .. }) {
        if code.is_some() {
            cas_overlay.on_park();
        } else {
            cas_overlay.active.clear();
            cas_overlay.expires_at = None;
            publish_overlay_live_len(0);
        }
    }
}

/// Applies `LiveSubscriptionCommand::CasSubscribe` on Socket 0.
// APPROVED: supervised socket driver context args (matches pool_supervisor sibling fns)
#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_cas_subscribe<S, K>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
    sink: &K,
    throttle: &mut DrainThrottle,
    guard: &SubscribeGuard,
    cas_overlay: &mut CasOverlayState,
    instruments: Vec<SubscribeInstrument>,
    expires_at: tokio::time::Instant,
    session_day_ist: u32,
    ack: Option<tokio::sync::oneshot::Sender<CasOutcome>>,
) -> Option<SupervisorAction>
where
    S: DhanFeedSocket,
    K: FrameSink + ?Sized,
{
    let mut now = tokio::time::Instant::now();
    if supervisor.slot().endpoint != DhanEndpointType::MainFeed {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_NOT_MAIN_FEED,
            },
        );
        return None;
    }
    if !cas_overlay.active.is_empty() {
        if cas_overlay.expires_at.is_some_and(|exp| now >= exp) {
            // Wave-24: Dhan keeps `RequestCode 23` subscriptions live on the wire
            // until `RequestCode 24` is actually sent (or the socket disconnects).
            // Unsubscribe on the wire first so we never orphan prior slots into `804`.
            // Wave-26: pass today's `session_day_ist` (not prior day) so a `804`/`805`/`806`
            // triggered during Day-2 pre-unsubscribe latches into today's breaker state.
            if let Some(decided) = apply_cas_unsubscribe(
                socket,
                supervisor,
                sink,
                throttle,
                guard,
                cas_overlay,
                session_day_ist,
                None,
            )
            .await
            {
                finalize_cas_decided(cas_overlay, supervisor, &decided);
                answer_cas(
                    ack,
                    CasOutcome::WireFailed {
                        sent: 0,
                        total: instruments.len(),
                        timed_out: false,
                    },
                );
                return Some(decided);
            }
            if !cas_overlay.active.is_empty() {
                answer_cas(
                    ack,
                    CasOutcome::WireFailed {
                        sent: 0,
                        total: instruments.len(),
                        timed_out: true,
                    },
                );
                return None;
            }
            // Wave-25: refresh monotonic `now` after awaiting pre-unsubscribe so
            // `expires_at`, `armed_for_804_until`, and `TOPUP_WIRE_BUDGET` stay exact.
            now = tokio::time::Instant::now();
        } else {
            answer_cas(
                ack,
                CasOutcome::Refused {
                    reason: CasOutcome::REASON_ALREADY_ACTIVE,
                },
            );
            return None;
        }
    }
    if cas_overlay.is_aborted_for_day(session_day_ist) {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ABORTED_804,
            },
        );
        return None;
    }
    if supervisor.respawn_used() {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "refused_respawn_used",
            session_day_ist,
            "CAS-CAPTURE-01: refusing Socket-0 CAS subscribe because one-shot respawn was already spent"
        );
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_RESPAWN_USED,
            },
        );
        return None;
    }
    if halted_by_805() {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_HALTED_805,
            },
        );
        return None;
    }
    if now >= expires_at {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_EXPIRED,
            },
        );
        return None;
    }
    let deduped = match dedup_cas_instruments(instruments) {
        Ok(d) => d,
        Err(reason) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "invalid_segment",
                reason,
                "CAS-CAPTURE-01: refusing CAS subscribe with non-NSE_EQ/IDX_I instrument"
            );
            answer_cas(ack, CasOutcome::Refused { reason });
            return None;
        }
    };
    let cap =
        usize::try_from(guard.endpoint().max_instruments_per_connection()).unwrap_or(usize::MAX);
    if guard.len().saturating_add(deduped.len()) > cap {
        // Wave-23: publish Socket 0's authoritative `guard.len()` so the CAS
        // scheduler can immediately re-trim its prioritized cohort to real
        // headroom and retry once without forfeiting the session day.
        publish_socket0_continuous_len(guard.len());
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "above_cap",
            continuous = guard.len(),
            cas = deduped.len(),
            cap,
            "CAS-CAPTURE-01: refusing Socket-0 CAS subscribe — joint continuous+CAS exceeds 5,000 cap"
        );
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ABOVE_CAP,
            },
        );
        return None;
    }

    let total = deduped.len();
    if total == 0 {
        answer_cas(ack, CasOutcome::Applied { subscribed: 0 });
        return None;
    }

    // Arm breaker BEFORE batch #1 leaves the wire (clearing any stale prior-day abort state).
    // Do NOT publish `CAS_OVERLAY_LIVE_LEN = total` until batches actually reach the wire so
    // a batch-0 failure or write timeout never prematurely reports live subscriptions.
    if cas_aborted_session_day() != session_day_ist {
        CAS_ABORT_STATE.store(0, Ordering::Release);
    }
    cas_overlay.session_day_ist = session_day_ist;
    cas_overlay.expires_at = Some(expires_at);
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);
    cas_overlay.active = deduped;
    supervisor.auction.note_requested(session_day_ist);

    let run = subscribe_cas_overlay(
        socket,
        supervisor,
        sink,
        throttle,
        &cas_overlay.active,
        now,
        cas_overlay.expires_at,
    )
    .await;

    if run.failed {
        // Wave-26: only truncate `cas_overlay.active` when the wire budget timed
        // out on a live socket. On a transient TCP reset (RST/EPIPE) where biased
        // `await_write` saw the writer error before `recv()` yielded `Closed`,
        // escalate `SubscribeFailed` and preserve `cas_overlay.active` so Socket-0
        // reconnect replays the full cohort via `replay_cas_overlay`.
        let mut out_decided = run.decided;
        if out_decided.is_none() && run.timed_out {
            reconcile_partial_cas_overlay(cas_overlay, run.on_wire);
        } else {
            let decided = out_decided.unwrap_or_else(|| {
                supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now())
            });
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            out_decided = Some(decided);
        }
        let is_reconnect = matches!(
            out_decided,
            Some(
                SupervisorAction::SleepThenDial { .. }
                    | SupervisorAction::RefreshTokenThenDial { .. }
            )
        );
        let outcome = if is_reconnect && !cas_overlay.active.is_empty() {
            CasOutcome::DeferredToReconnect {
                sent: run.sent,
                total,
            }
        } else {
            CasOutcome::WireFailed {
                sent: run.sent,
                total,
                timed_out: run.timed_out,
            }
        };
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_subscribe_wire_failed",
            sent = run.sent,
            total,
            timed_out = run.timed_out,
            replay_armed = !cas_overlay.active.is_empty(),
            "CAS-CAPTURE-01: CAS subscribe wire write failed"
        );
        answer_cas(ack, outcome);
        return out_decided;
    } else {
        publish_overlay_live_len(total);
        info!(
            endpoint = supervisor.slot().endpoint.as_str(),
            pool_index = supervisor.slot().pool_index,
            cas_instruments = total,
            continuous_instruments = guard.len(),
            "Socket-0 CAS overlay subscribed (RequestCode 23)"
        );
        answer_cas(ack, CasOutcome::Applied { subscribed: total });
    }
    None
}

/// Applies `LiveSubscriptionCommand::CasUnsubscribe` on Socket 0, followed by
/// dual-model-safe `18 -> 17` restore for every overlapping `IDX_I` instrument
/// still held in `guard`.
pub(super) async fn apply_cas_unsubscribe<S, K>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
    sink: &K,
    throttle: &mut DrainThrottle,
    guard: &SubscribeGuard,
    cas_overlay: &mut CasOverlayState,
    session_day_ist: u32,
    ack: Option<tokio::sync::oneshot::Sender<CasOutcome>>,
) -> Option<SupervisorAction>
where
    S: DhanFeedSocket,
    K: FrameSink + ?Sized,
{
    let now = tokio::time::Instant::now();
    if supervisor.slot().endpoint != DhanEndpointType::MainFeed {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_NOT_MAIN_FEED,
            },
        );
        return None;
    }

    // Clear active state FIRST so a mid-unsubscribe disconnect never replays CAS.
    let cleared = std::mem::take(&mut cas_overlay.active);
    cas_overlay.expires_at = None;
    cas_overlay.session_day_ist = session_day_ist;
    publish_overlay_live_len(0);

    let total = cleared.len();
    if total == 0 {
        supervisor.auction.note_gone();
        answer_cas(
            ack,
            CasOutcome::Unsubscribed {
                removed: 0,
                idx_restored: 0,
            },
        );
        return None;
    }
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);

    let deadline = now + TOPUP_WIRE_BUDGET;
    let unsub_run = send_cas_batches(
        socket,
        supervisor,
        sink,
        throttle,
        CasWireOp::CasUnsubscribe,
        &cleared,
        deadline,
    )
    .await;
    if unsub_run.failed {
        let decided = unsub_run.decided.unwrap_or_else(|| {
            supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now())
        });
        finalize_cas_decided(cas_overlay, supervisor, &decided);
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_unsubscribe_wire_failed",
            leg = "cas_unsub",
            sent = unsub_run.sent,
            total,
            timed_out = unsub_run.timed_out,
            "CAS-CAPTURE-01: RequestCode 24 CAS unsubscribe wire write failed; \
             forcing Socket-0 redial so continuous subscriptions stay clean"
        );
        answer_cas(
            ack,
            CasOutcome::WireFailed {
                sent: unsub_run.sent,
                total,
                timed_out: unsub_run.timed_out,
            },
        );
        return Some(decided);
    }
    supervisor.auction.note_gone();

    // Dual-model-safe IDX_I restore: cycle overlapping IDX_I instruments
    // through RequestCode 18 (Quote Unsubscribe) -> RequestCode 17 (Quote Subscribe)
    // so neither Dhan slot-collision (804) nor post-CAS dark indices occur in 15:41-15:45.
    // Index held IDX_I composite keys once into a HashSet so overlap checks are O(1).
    let mut held_idx: HashSet<(ExchangeSegment, u64)> =
        HashSet::with_capacity(guard.instruments.len().min(cleared.len()));
    for inst in &guard.instruments {
        if inst.segment == ExchangeSegment::IdxI {
            held_idx.insert((inst.segment, inst.security_id));
        }
    }
    let mut idx_overlap = Vec::with_capacity(held_idx.len().min(cleared.len()));
    for &inst in &cleared {
        let key = (inst.segment, inst.security_id);
        // O(1) EXEMPT: HashSet::contains is O(1) on cold 15:41 CAS unsubscribe path
        if inst.segment == ExchangeSegment::IdxI && held_idx.contains(&key) {
            idx_overlap.push(inst);
        }
    }

    let mut idx_restored = 0usize;
    if !idx_overlap.is_empty() {
        // Inter-leg pace (24 -> 18) while continuing to poll inbound frames.
        let pace_18 = (tokio::time::Instant::now() + CAS_BATCH_PACE).min(deadline);
        if let Some(decided) = read_until(socket, supervisor, sink, throttle, pace_18).await {
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: false,
                },
            );
            return Some(decided);
        }
        let drop_run = send_cas_batches(
            socket,
            supervisor,
            sink,
            throttle,
            CasWireOp::ContinuousUnsubscribe,
            &idx_overlap,
            deadline,
        )
        .await;
        if drop_run.failed {
            let decided = drop_run.decided.unwrap_or_else(|| {
                supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now())
            });
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_unsubscribe_wire_failed",
                leg = "idx_unsub",
                sent = drop_run.sent,
                total = idx_overlap.len(),
                timed_out = drop_run.timed_out,
                "CAS-CAPTURE-01: RequestCode 18 IDX_I drop leg failed during CAS unsubscribe; \
                 forcing Socket-0 redial so indices never stay dark through 15:45"
            );
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: drop_run.timed_out,
                },
            );
            return Some(decided);
        }
        // Inter-leg pace (18 -> 17) so broker settles 18 before 17 arrives.
        let pace_17 = (tokio::time::Instant::now() + CAS_BATCH_PACE).min(deadline);
        if let Some(decided) = read_until(socket, supervisor, sink, throttle, pace_17).await {
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: false,
                },
            );
            return Some(decided);
        }
        let restore_run = send_cas_batches(
            socket,
            supervisor,
            sink,
            throttle,
            CasWireOp::ContinuousSubscribe,
            &idx_overlap,
            deadline,
        )
        .await;
        if restore_run.failed {
            let decided = restore_run.decided.unwrap_or_else(|| {
                supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now())
            });
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_unsubscribe_wire_failed",
                leg = "idx_restore",
                sent = restore_run.sent,
                total = idx_overlap.len(),
                timed_out = restore_run.timed_out,
                "CAS-CAPTURE-01: RequestCode 17 IDX_I restore failed after 18 drop; \
                 forcing Socket-0 redial so continuous indices stay live through 15:45"
            );
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: restore_run.timed_out,
                },
            );
            return Some(decided);
        }
        idx_restored = restore_run.sent;
    }

    info!(
        endpoint = supervisor.slot().endpoint.as_str(),
        pool_index = supervisor.slot().pool_index,
        cas_removed = total,
        idx_restored,
        "Socket-0 CAS overlay unsubscribed (RequestCode 24) and overlapping IDX_I restored (18 -> 17)"
    );
    answer_cas(
        ack,
        CasOutcome::Unsubscribed {
            removed: total,
            idx_restored,
        },
    );
    None
}

/// Replays active CAS overlay on Socket 0 immediately after `SubscribeAcked`
/// on a mid-CAS reconnect (`now < expires_at`).
pub(super) async fn replay_cas_overlay<S, K>(
    socket: &mut S,
    supervisor: &mut ConnectionSupervisor,
    sink: &K,
    throttle: &mut DrainThrottle,
    guard: &SubscribeGuard,
    cas_overlay: &mut CasOverlayState,
) -> Option<SupervisorAction>
where
    S: DhanFeedSocket,
    K: FrameSink + ?Sized,
{
    if cas_overlay.active.is_empty() || supervisor.slot().endpoint != DhanEndpointType::MainFeed {
        return None;
    }
    let now = tokio::time::Instant::now();
    if cas_overlay.expires_at.is_none_or(|exp| now >= exp)
        || cas_overlay.is_aborted_for_day(cas_overlay.session_day_ist)
    {
        cas_overlay.active.clear();
        cas_overlay.expires_at = None;
        cas_overlay.armed_for_804_until = None;
        publish_overlay_live_len(0);
        return None;
    }
    if supervisor.respawn_used() || halted_by_805() {
        let cleared = cas_overlay.active.len();
        let reason = if supervisor.respawn_used() {
            CasOutcome::REASON_RESPAWN_USED
        } else {
            CAS_REPLAY_HALTED_DAY.store(cas_overlay.session_day_ist, Ordering::Release);
            CasOutcome::REASON_HALTED_805
        };
        cas_overlay.active.clear();
        cas_overlay.expires_at = None;
        cas_overlay.armed_for_804_until = None;
        publish_overlay_live_len(0);
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_replay_skipped",
            reason,
            cleared_cas_instruments = cleared,
            session_day_ist = cas_overlay.session_day_ist,
            "CAS-CAPTURE-01: skipped mid-CAS reconnect overlay replay on Socket 0"
        );
        return None;
    }
    let cap =
        usize::try_from(guard.endpoint().max_instruments_per_connection()).unwrap_or(usize::MAX);
    if guard.len().saturating_add(cas_overlay.active.len()) > cap {
        let headroom = cap.saturating_sub(guard.len());
        if headroom == 0 {
            let cleared = cas_overlay.active.len();
            cas_overlay.active.clear();
            cas_overlay.expires_at = None;
            cas_overlay.armed_for_804_until = None;
            publish_overlay_live_len(0);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_replay_skipped",
                reason = CasOutcome::REASON_ABOVE_CAP,
                continuous = guard.len(),
                cleared_cas_instruments = cleared,
                cap,
                session_day_ist = cas_overlay.session_day_ist,
                "CAS-CAPTURE-01: skipped mid-CAS reconnect overlay replay — zero headroom under 5,000 cap"
            );
            return None;
        }
        // Wave-25: `cas_overlay.active` is already priority-ordered (Core NSE
        // Indices -> F&O underlyings -> remaining IDX_I -> remaining NSE_EQ),
        // so truncating to remaining headroom preserves Tier-1/Tier-2 symbols.
        let before = cas_overlay.active.len();
        cas_overlay.active.truncate(headroom);
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_trimmed_to_socket_cap",
            reason = CasOutcome::REASON_ABOVE_CAP,
            continuous = guard.len(),
            before_cas_instruments = before,
            trimmed_cas_instruments = headroom,
            cap,
            session_day_ist = cas_overlay.session_day_ist,
            "CAS-CAPTURE-01: trimmed mid-CAS reconnect overlay to Socket-0 remaining headroom"
        );
    }

    let total = cas_overlay.active.len();
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);
    supervisor
        .auction
        .note_requested(cas_overlay.session_day_ist);
    let run = subscribe_cas_overlay(
        socket,
        supervisor,
        sink,
        throttle,
        &cas_overlay.active,
        now,
        cas_overlay.expires_at,
    )
    .await;
    if run.failed {
        let mut out_decided = run.decided;
        if out_decided.is_none() && run.timed_out {
            reconcile_partial_cas_overlay(cas_overlay, run.on_wire);
        } else {
            let decided = out_decided.unwrap_or_else(|| {
                supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now())
            });
            finalize_cas_decided(cas_overlay, supervisor, &decided);
            out_decided = Some(decided);
        }
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_replay_wire_failed",
            sent = run.sent,
            total,
            timed_out = run.timed_out,
            replay_armed = !cas_overlay.active.is_empty(),
            "CAS-CAPTURE-01: mid-CAS reconnect overlay replay failed on Socket 0"
        );
        return out_decided;
    } else {
        publish_overlay_live_len(total);
        info!(
            endpoint = supervisor.slot().endpoint.as_str(),
            pool_index = supervisor.slot().pool_index,
            cas_replayed = run.sent,
            "Socket-0 CAS overlay replayed after mid-CAS reconnect"
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::pool_budget::{DhanAccount, DhanEndpointType};
    use crate::websocket::pool_supervisor::{ConnectionSlot, SubscribeGuard};

    fn main_guard(count: usize) -> SubscribeGuard {
        let items: Vec<SubscribeInstrument> = (1..=count)
            .map(|i| SubscribeInstrument {
                security_id: i as u64,
                segment: ExchangeSegment::NseFno,
            })
            .collect();
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, items).expect("valid guard")
    }

    #[test]
    fn dedup_cas_rejects_fno_and_dedups_composite_keys() {
        let eq = SubscribeInstrument {
            security_id: 27,
            segment: ExchangeSegment::NseEquity,
        };
        let idx = SubscribeInstrument {
            security_id: 27,
            segment: ExchangeSegment::IdxI,
        };
        let out = dedup_cas_instruments(vec![eq, idx, eq]).expect("valid");
        assert_eq!(out, vec![eq, idx], "same id in NSE_EQ vs IDX_I both kept");

        let fno = SubscribeInstrument {
            security_id: 50000,
            segment: ExchangeSegment::NseFno,
        };
        assert_eq!(
            dedup_cas_instruments(vec![eq, fno]),
            Err(CasOutcome::REASON_INVALID_SEGMENT)
        );
    }

    #[test]
    fn test_wave46_dedup_cas_strips_bse_sensex_and_zero_id_while_passing_nifty() {
        let sensex_idx = SubscribeInstrument {
            security_id: 51,
            segment: ExchangeSegment::IdxI,
        };
        let zero_idx = SubscribeInstrument {
            security_id: 0,
            segment: ExchangeSegment::IdxI,
        };
        let zero_eq = SubscribeInstrument {
            security_id: 0,
            segment: ExchangeSegment::NseEquity,
        };
        let nifty_idx = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let eq_51 = SubscribeInstrument {
            security_id: 51,
            segment: ExchangeSegment::NseEquity,
        };

        let out = dedup_cas_instruments(vec![
            sensex_idx, zero_idx, zero_eq, nifty_idx, eq_51, nifty_idx,
        ])
        .expect("wire gate strips zero and BSE-only IDX_I without failing NSE batch");
        assert_eq!(out, vec![nifty_idx, eq_51]);

        let only_blocked =
            dedup_cas_instruments(vec![sensex_idx, zero_idx, zero_eq]).expect("empty clean batch");
        assert!(only_blocked.is_empty());
    }

    #[test]
    fn test_wave53_dedup_cas_strips_giftnifty_idx_i_while_passing_nifty_and_nse_eq() {
        let giftnifty_idx = SubscribeInstrument {
            security_id: GIFTNIFTY_INDEX_SECURITY_ID,
            segment: ExchangeSegment::IdxI,
        };
        let eq_same_id = SubscribeInstrument {
            security_id: GIFTNIFTY_INDEX_SECURITY_ID,
            segment: ExchangeSegment::NseEquity,
        };
        let nifty_idx = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let sensex_idx = SubscribeInstrument {
            security_id: 51,
            segment: ExchangeSegment::IdxI,
        };

        let out = dedup_cas_instruments(vec![giftnifty_idx, sensex_idx, nifty_idx, eq_same_id])
            .expect("wire gate strips GIFTNIFTY and BSE-only IDX_I without failing NSE batch");
        assert_eq!(out, vec![nifty_idx, eq_same_id]);

        let only_giftnifty = dedup_cas_instruments(vec![giftnifty_idx]).expect("empty clean batch");
        assert!(only_giftnifty.is_empty());
    }

    #[test]
    fn extend_fits_enforces_conservative_joint_cap() {
        let guard = main_guard(4_600);
        let mut overlay = CasOverlayState::default();
        overlay.active = (1..=350)
            .map(|i| SubscribeInstrument {
                security_id: i,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let fits_50: Vec<SubscribeInstrument> = (5_001..=5_050)
            .map(|i| SubscribeInstrument {
                security_id: i,
                segment: ExchangeSegment::NseFno,
            })
            .collect();
        let over_51: Vec<SubscribeInstrument> = (5_001..=5_051)
            .map(|i| SubscribeInstrument {
                security_id: i,
                segment: ExchangeSegment::NseFno,
            })
            .collect();
        assert!(overlay.extend_fits(&guard, &fits_50));
        assert!(!overlay.extend_fits(&guard, &over_51));
    }

    #[tokio::test(start_paused = true)]
    async fn test_cas_aborted_session_day_and_reset_cas_aborted_session_day_for_test_breaker_804() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let now = tokio::time::Instant::now();
        let mut overlay = CasOverlayState {
            active: vec![SubscribeInstrument {
                security_id: 1333,
                segment: ExchangeSegment::NseEquity,
            }],
            expires_at: Some(now + Duration::from_secs(600)),
            armed_for_804_until: Some(now + CAS_804_GRACE),
            aborted_session_day: None,
            session_day_ist: 2026_1208,
        };
        overlay.on_disconnect(Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT), now);
        assert_eq!(overlay.active_len(), 0);
        assert!(overlay.is_aborted_for_day(2026_1208));
        assert_eq!(cas_aborted_session_day(), 2026_1208);
        assert!(!overlay.is_aborted_for_day(2026_1209));
        reset_cas_aborted_session_day_for_test();
    }

    #[test]
    fn slot_endpoint_helper_compiles() {
        let slot = ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint: DhanEndpointType::MainFeed,
            pool_index: 0,
            global_index: 0,
        };
        assert_eq!(slot.endpoint, DhanEndpointType::MainFeed);
    }

    // -----------------------------------------------------------------------
    // Comprehensive async coverage for send_cas_batches, apply_cas_subscribe,
    // apply_cas_unsubscribe (18 -> 17 restore), replay_cas_overlay, and
    // run_connection_with_commands CAS lifecycle + 804 breaker.
    // -----------------------------------------------------------------------

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex};

    use bytes::Bytes;

    use crate::websocket::pool_supervisor::{
        ConnEvent, ConnectionExit, DisconnectCode, FrameSinkOutcome, LiveSubscriptionCommand,
        ParkReason, SocketEvent, SocketFailure, TokenRefreshOutcome, TokenRefreshReport,
        WriteTicket, run_connection_with_commands,
    };

    /// Serializes async tests that touch the process-wide `CAS_ABORTED_SESSION_DAY` atomic.
    static CAS_ASYNC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum WireCall {
        CasSub(usize),
        CasUnsub(usize),
        ContSub(usize),
        ContUnsub(usize),
    }

    #[derive(Default)]
    struct MockCasState {
        generation: u64,
        calls: Vec<WireCall>,
        cas_sub_results: VecDeque<Option<Result<(), SocketFailure>>>,
        cas_unsub_results: VecDeque<Option<Result<(), SocketFailure>>>,
        cont_sub_results: VecDeque<Option<Result<(), SocketFailure>>>,
        cont_unsub_results: VecDeque<Option<Result<(), SocketFailure>>>,
        recv_events: VecDeque<(Duration, SocketEvent)>,
        connects: usize,
        closes: usize,
    }

    struct MockCasSocket {
        state: Arc<StdMutex<MockCasState>>,
    }

    impl MockCasSocket {
        fn new() -> (Self, Arc<StdMutex<MockCasState>>) {
            let state = Arc::new(StdMutex::new(MockCasState {
                generation: 1,
                ..MockCasState::default()
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }

        fn ticket_from(
            generation: u64,
            q: &mut VecDeque<Option<Result<(), SocketFailure>>>,
        ) -> WriteTicket {
            match q.pop_front() {
                None => WriteTicket::resolved(generation, Ok(())),
                Some(Some(res)) => WriteTicket::resolved(generation, res),
                Some(None) => {
                    // Pending forever until timeout or socket close.
                    let (ticket, reply) = WriteTicket::pending(generation);
                    tokio::spawn(async move {
                        std::future::pending::<()>().await;
                        drop(reply);
                    });
                    ticket
                }
            }
        }
    }

    impl DhanFeedSocket for MockCasSocket {
        fn connect(
            &mut self,
        ) -> impl std::future::Future<Output = Result<(), SocketFailure>> + Send {
            let state = Arc::clone(&self.state);
            async move {
                let mut s = state.lock().expect("lock");
                s.connects += 1;
                s.generation += 1;
                Ok(())
            }
        }

        fn write_generation(&self) -> u64 {
            self.state.lock().expect("lock").generation
        }

        fn send_subscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
            let mut s = self.state.lock().expect("lock");
            let generation = s.generation;
            s.calls.push(WireCall::ContSub(batch.len()));
            Self::ticket_from(generation, &mut s.cont_sub_results)
        }

        fn send_unsubscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
            let mut s = self.state.lock().expect("lock");
            let generation = s.generation;
            s.calls.push(WireCall::ContUnsub(batch.len()));
            Self::ticket_from(generation, &mut s.cont_unsub_results)
        }

        fn send_cas_subscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
            let mut s = self.state.lock().expect("lock");
            let generation = s.generation;
            s.calls.push(WireCall::CasSub(batch.len()));
            Self::ticket_from(generation, &mut s.cas_sub_results)
        }

        fn send_cas_unsubscribe(&mut self, batch: &[SubscribeInstrument]) -> WriteTicket {
            let mut s = self.state.lock().expect("lock");
            let generation = s.generation;
            s.calls.push(WireCall::CasUnsub(batch.len()));
            Self::ticket_from(generation, &mut s.cas_unsub_results)
        }

        fn send_ping(&mut self) -> WriteTicket {
            WriteTicket::resolved(self.write_generation(), Ok(()))
        }

        fn recv(&mut self) -> impl std::future::Future<Output = SocketEvent> + Send {
            let state = Arc::clone(&self.state);
            async move {
                let next = state.lock().expect("lock").recv_events.pop_front();
                match next {
                    Some((delay, ev)) => {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        ev
                    }
                    None => std::future::pending::<SocketEvent>().await,
                }
            }
        }

        fn close<F>(
            &mut self,
            _on_frame: F,
        ) -> impl std::future::Future<Output = Option<DisconnectCode>> + Send
        where
            F: FnMut(Bytes) + Send,
        {
            let state = Arc::clone(&self.state);
            async move {
                state.lock().expect("lock").closes += 1;
                None
            }
        }

        fn take_owed_close(&mut self) -> Option<DisconnectCode> {
            None
        }
    }

    struct DummySink;
    impl FrameSink for DummySink {
        fn accept(&self, _frame: Bytes) -> FrameSinkOutcome {
            FrameSinkOutcome::Captured
        }
    }

    fn live_supervisor(endpoint: DhanEndpointType) -> ConnectionSupervisor {
        let now = std::time::Instant::now();
        let slot = ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint,
            pool_index: 0,
            global_index: 0,
        };
        let mut sup = ConnectionSupervisor::new(slot, now);
        let _ = sup.on_event(ConnEvent::BeginDial, now);
        let _ = sup.on_event(ConnEvent::DialSucceeded, now);
        let _ = sup.on_event(ConnEvent::SubscribeAcked, now);
        sup
    }

    #[tokio::test]
    async fn test_take_cas_replay_halted_is_taken_once_and_only_for_its_own_day() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        assert!(!take_cas_replay_halted(0), "no day is never a note");
        CAS_REPLAY_HALTED_DAY.store(2026_1224, Ordering::Release);
        assert!(!take_cas_replay_halted(2026_1225));
        assert!(take_cas_replay_halted(2026_1224));
        assert!(!take_cas_replay_halted(2026_1224));
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_cas_subscribe_multibatch_and_empty_cohort() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (mut sock, state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let guard = main_guard(50);
        let mut overlay = CasOverlayState::default();
        let exp = tokio::time::Instant::now() + Duration::from_secs(600);

        // Empty cohort succeeds with 0 wire writes.
        let (tx0, rx0) = tokio::sync::oneshot::channel();
        let dec = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![],
            exp,
            2026_1208,
            Some(tx0),
        )
        .await;
        assert!(dec.is_none());
        assert_eq!(
            rx0.await.expect("ack"),
            CasOutcome::Applied { subscribed: 0 }
        );
        assert!(state.lock().expect("lock").calls.is_empty());

        // 105 instruments -> 2 paced batches (100 + 5).
        let cohort: Vec<SubscribeInstrument> = (1..=105)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dec = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            cohort,
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert!(dec.is_none());
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Applied { subscribed: 105 }
        );
        assert_eq!(overlay.active_len(), 105);
        assert_eq!(
            state.lock().expect("lock").calls,
            vec![WireCall::CasSub(100), WireCall::CasSub(5)]
        );
        // Dropping receiver exercises answer_cas dropped-receiver arm cleanly.
        let (tx_drop, rx_drop) = tokio::sync::oneshot::channel();
        drop(rx_drop);
        answer_cas(Some(tx_drop), CasOutcome::Applied { subscribed: 0 });
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_cas_subscribe_refuses_all_fail_closed_arms() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (mut sock, _) = MockCasSocket::new();
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let guard = main_guard(4_900);
        let mut overlay = CasOverlayState::default();
        let now = tokio::time::Instant::now();
        let exp = now + Duration::from_secs(600);
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };

        // 1. Non-MainFeed endpoint
        let mut depth_sup = live_supervisor(DhanEndpointType::Depth20);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut depth_sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_NOT_MAIN_FEED
            }
        );

        // 2. Expired window
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            now,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_EXPIRED
            }
        );

        // 3. Invalid segment (NSE_FNO)
        let fno = SubscribeInstrument {
            security_id: 50_000,
            segment: ExchangeSegment::NseFno,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![fno],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_INVALID_SEGMENT
            }
        );

        // 3b. Wave 47: MCX_COMM (segment 5) MUST NEVER reach Socket-0 NSE CAS RequestCode 23.
        let mcx = SubscribeInstrument {
            security_id: 450_001,
            segment: ExchangeSegment::McxComm,
        };
        assert_eq!(
            dedup_cas_instruments(vec![mcx]),
            Err(CasOutcome::REASON_INVALID_SEGMENT)
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![mcx],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_INVALID_SEGMENT
            }
        );
        assert!(
            sock.state.lock().expect("lock").calls.is_empty(),
            "MCX_COMM must never be written to Socket-0 CAS RequestCode 23"
        );

        // 4. Joint continuous + CAS > 5,000 cap
        let too_many: Vec<SubscribeInstrument> = (1..=101)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            too_many,
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ABOVE_CAP
            }
        );

        // 5. Respawn already used (spend one-shot 804 respawn on supervisor)
        let _ = sup.on_event(
            ConnEvent::Disconnected {
                code: Some(DisconnectCode::InstrumentsExceedLimit),
            },
            now.into(),
        );
        assert!(sup.respawn_used());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_RESPAWN_USED
            }
        );

        // 6. Aborted 804 for session day + 805 disconnect clears active overlay
        let mut sup2 = live_supervisor(DhanEndpointType::MainFeed);
        overlay.active = vec![eq];
        overlay.on_disconnect(Some(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS), now);
        assert_eq!(overlay.active_len(), 0);
        overlay.session_day_ist = 2026_1208;
        overlay.active = vec![eq];
        overlay.on_disconnect(Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT), now);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup2,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ABORTED_804
            }
        );
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_cas_subscribe_wire_errors_timeout_and_mid_batch_close() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let sink = DummySink;
        let guard = main_guard(10);
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };

        // (a) Immediate non-timeout wire failure (Wave-26 Finding 3: biased await_write
        // seeing RST/EPIPE before recv() yields Closed must escalate SubscribeFailed and
        // preserve cas_overlay.active for reconnect replay instead of silently clearing it).
        let (mut sock, state) = MockCasSocket::new();
        state
            .lock()
            .expect("lock")
            .cas_sub_results
            .push_back(Some(Err(SocketFailure)));
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let mut throttle = DrainThrottle::default();
        let mut overlay = CasOverlayState::default();
        let exp = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dec = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1208,
            Some(tx),
        )
        .await;
        assert!(dec.is_some());
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::DeferredToReconnect { sent: 0, total: 1 }
        );
        assert_eq!(
            overlay.active_len(),
            1,
            "non-timeout write failure must preserve cas_overlay.active for reconnect replay"
        );

        // (b) Write timeout (pending ticket never resolves before TOPUP_WIRE_BUDGET)
        let (mut sock2, state2) = MockCasSocket::new();
        state2.lock().expect("lock").cas_sub_results.push_back(None);
        let mut sup2 = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay2 = CasOverlayState::default();
        let exp2 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let dec2 = apply_cas_subscribe(
            &mut sock2,
            &mut sup2,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay2,
            vec![eq],
            exp2,
            2026_1208,
            Some(tx2),
        )
        .await;
        assert!(dec2.is_none());
        assert_eq!(
            rx2.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                timed_out: true
            }
        );

        // (c) Socket closes during pending write
        let (mut sock3, state3) = MockCasSocket::new();
        {
            let mut s = state3.lock().expect("lock");
            s.cas_sub_results.push_back(None);
            s.recv_events
                .push_back((Duration::from_millis(5), SocketEvent::Closed { code: None }));
        }
        let mut sup3 = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay3 = CasOverlayState::default();
        let exp3 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx3, rx3) = tokio::sync::oneshot::channel();
        let dec3 = apply_cas_subscribe(
            &mut sock3,
            &mut sup3,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay3,
            vec![eq],
            exp3,
            2026_1208,
            Some(tx3),
        )
        .await;
        assert!(dec3.is_some());
        assert_eq!(
            rx3.await.expect("ack"),
            CasOutcome::DeferredToReconnect { sent: 0, total: 1 }
        );
        assert_eq!(
            overlay3.active_len(),
            1,
            "transient batch-0 disconnect keeps overlay armed for reconnect replay"
        );
        assert_eq!(cas_overlay_live_len(), 0);

        // (d) Socket closes during inter-batch pacing read_until (105 instruments -> 2 batches)
        let (mut sock4, state4) = MockCasSocket::new();
        {
            let mut s = state4.lock().expect("lock");
            s.cas_sub_results.push_back(Some(Ok(())));
            s.recv_events
                .push_back((Duration::from_millis(5), SocketEvent::Closed { code: None }));
        }
        let mut sup4 = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay4 = CasOverlayState::default();
        let exp4 = tokio::time::Instant::now() + Duration::from_secs(600);
        let batch_105: Vec<SubscribeInstrument> = (1..=105)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let (tx4, rx4) = tokio::sync::oneshot::channel();
        let dec4 = apply_cas_subscribe(
            &mut sock4,
            &mut sup4,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay4,
            batch_105,
            exp4,
            2026_1208,
            Some(tx4),
        )
        .await;
        assert!(dec4.is_some());
        assert_eq!(
            rx4.await.expect("ack"),
            CasOutcome::DeferredToReconnect {
                sent: 100,
                total: 105,
            }
        );
        assert_eq!(overlay4.active_len(), 105);

        // (e) Wave-23: non-Socket-0 (empty overlay) 805 disconnect MUST NOT zero Socket 0's live len,
        // and an expired overlay MUST NOT lock out continuous extend/resubscribe slots.
        publish_overlay_live_len(400);
        let mut other_socket_overlay = CasOverlayState::default();
        other_socket_overlay.on_disconnect(
            Some(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS),
            tokio::time::Instant::now(),
        );
        assert_eq!(
            cas_overlay_live_len(),
            400,
            "non-Socket-0 805 disconnect must not clobber Socket 0's CAS_OVERLAY_LIVE_LEN"
        );
        overlay4.expires_at = Some(tokio::time::Instant::now());
        let big_more: Vec<SubscribeInstrument> = (10_000..15_000)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        // Wave-24: local `expires_at` passing NEVER bypasses the 5,000 wire cap while
        // `overlay4.active` is still live on Dhan's wire (prevents `804`).
        assert!(
            !overlay4.extend_fits(&guard, &big_more[..4_950]),
            "active CAS overlay must still enforce 5,000 wire cap until RequestCode 24 clears it"
        );
        assert!(
            !overlay4.resubscribe_fits(&guard, &[], &big_more[..4_950]),
            "active CAS overlay must still enforce 5,000 resubscribe cap until RequestCode 24 clears it"
        );
        overlay4.active.clear();
        assert!(overlay4.extend_fits(&guard, &big_more[..4_950]));
        assert!(overlay4.resubscribe_fits(&guard, &[], &big_more[..4_950]));
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_cas_unsubscribe_restores_overlapping_idx_18_then_17_and_handles_errors() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        let idx13 = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let idx25 = SubscribeInstrument {
            security_id: 25,
            segment: ExchangeSegment::IdxI,
        };
        let idx_only_cas = SubscribeInstrument {
            security_id: 99,
            segment: ExchangeSegment::IdxI,
        };
        let eq1 = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![idx13, idx25, eq1])
            .expect("guard");

        // 1. Non-MainFeed refused
        let (mut sock, _) = MockCasSocket::new();
        let mut depth_sup = live_supervisor(DhanEndpointType::Depth20);
        let mut overlay = CasOverlayState::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_unsubscribe(
            &mut sock,
            &mut depth_sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_NOT_MAIN_FEED
            }
        );

        // 2. Empty active overlay -> 0 removed, 0 restored
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = apply_cas_unsubscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            2026_1208,
            Some(tx),
        )
        .await;
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Unsubscribed {
                removed: 0,
                idx_restored: 0
            }
        );

        // 3. Happy path: 4 CAS instruments (2 overlapping IDX_I, 1 non-overlapping IDX_I, 1 NSE_EQ)
        //    Expects exact wire order: CasUnsub(4) -> ContUnsub(2) -> ContSub(2).
        let (mut sock_ok, state_ok) = MockCasSocket::new();
        overlay.active = vec![idx13, idx25, idx_only_cas, eq1];
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dec = apply_cas_unsubscribe(
            &mut sock_ok,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            2026_1208,
            Some(tx),
        )
        .await;
        assert!(dec.is_none());
        assert_eq!(overlay.active_len(), 0);
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Unsubscribed {
                removed: 4,
                idx_restored: 2
            }
        );
        assert_eq!(
            state_ok.lock().expect("lock").calls,
            vec![
                WireCall::CasUnsub(4),
                WireCall::ContUnsub(2),
                WireCall::ContSub(2),
            ]
        );

        // 4. Error on CasUnsub, error on ContUnsub (18), error on ContSub (17) — all force redial!
        for fail_step in 0..3 {
            let (mut s_err, st_err) = MockCasSocket::new();
            let mut sup_err = live_supervisor(DhanEndpointType::MainFeed);
            {
                let mut st = st_err.lock().expect("lock");
                match fail_step {
                    0 => st.cas_unsub_results.push_back(Some(Err(SocketFailure))),
                    1 => st.cont_unsub_results.push_back(Some(Err(SocketFailure))),
                    _ => st.cont_sub_results.push_back(Some(Err(SocketFailure))),
                }
            }
            overlay.active = vec![idx13, eq1];
            let (tx, rx) = tokio::sync::oneshot::channel();
            let dec_err = apply_cas_unsubscribe(
                &mut s_err,
                &mut sup_err,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay,
                2026_1208,
                Some(tx),
            )
            .await;
            assert!(
                dec_err.is_some(),
                "fail_step={fail_step} must trigger SubscribeFailed redial"
            );
            assert!(matches!(
                rx.await.expect("ack"),
                CasOutcome::WireFailed { total: 2, .. }
            ));
        }
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_replay_cas_overlay_happy_path_and_all_clear_guards() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(50);

        // 1. Empty -> no-op
        let (mut sock, state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay = CasOverlayState::default();
        assert!(
            replay_cas_overlay(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay
            )
            .await
            .is_none()
        );
        assert!(state.lock().expect("lock").calls.is_empty());

        // 2. Happy path replay before expiry
        overlay.active = vec![eq];
        overlay.session_day_ist = 2026_1208;
        overlay.expires_at = Some(tokio::time::Instant::now() + Duration::from_secs(300));
        assert!(
            replay_cas_overlay(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay
            )
            .await
            .is_none()
        );
        assert_eq!(state.lock().expect("lock").calls, vec![WireCall::CasSub(1)]);

        // 3. Expired -> clears active without wire writes
        state.lock().expect("lock").calls.clear();
        overlay.expires_at = Some(tokio::time::Instant::now());
        assert!(
            replay_cas_overlay(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay
            )
            .await
            .is_none()
        );
        assert_eq!(overlay.active_len(), 0);
        assert!(state.lock().expect("lock").calls.is_empty());

        // 4. Over cap -> clears active without wire writes
        let full_guard = main_guard(5_000);
        overlay.active = vec![eq];
        overlay.expires_at = Some(tokio::time::Instant::now() + Duration::from_secs(300));
        assert!(
            replay_cas_overlay(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &full_guard,
                &mut overlay
            )
            .await
            .is_none()
        );
        assert_eq!(overlay.active_len(), 0);
        assert!(state.lock().expect("lock").calls.is_empty());
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_run_connection_with_commands_cas_subscribe_extend_replay_and_unsubscribe() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (sock, state) = MockCasSocket::new();
        let now = tokio::time::Instant::now();
        let slot = ConnectionSlot {
            account: DhanAccount::Primary,
            endpoint: DhanEndpointType::MainFeed,
            pool_index: 0,
            global_index: 0,
        };
        let sup = ConnectionSupervisor::new(slot, now.into());
        let idx13 = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let eq1 = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard =
            SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![idx13, eq1]).expect("guard");
        let sink = Arc::new(DummySink);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);

        let driver = tokio::spawn(run_connection_with_commands(
            sock,
            sup,
            guard,
            sink,
            |_req| async {
                TokenRefreshReport {
                    presented: 0,
                    outcome: TokenRefreshOutcome::NotAttempted,
                }
            },
            Some(cmd_rx),
        ));

        // Yield so driver connects and sends initial continuous subscribe.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 1. CasSubscribe succeeds
        let (sub_ack_tx, sub_ack_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(LiveSubscriptionCommand::CasSubscribe {
                instruments: vec![idx13, eq1],
                session_day_ist: 2026_1208,
                expires_at: tokio::time::Instant::now() + Duration::from_secs(600),
                ack: Some(sub_ack_tx),
            })
            .await
            .expect("send cas sub");
        assert_eq!(
            sub_ack_rx.await.expect("sub ack"),
            CasOutcome::Applied { subscribed: 2 }
        );

        // 2. CasUnsubscribe restores overlapping IDX_I (18 -> 17)
        let (unsub_ack_tx, unsub_ack_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(LiveSubscriptionCommand::CasUnsubscribe {
                session_day_ist: 2026_1208,
                ack: Some(unsub_ack_tx),
            })
            .await
            .expect("send cas unsub");
        assert_eq!(
            unsub_ack_rx.await.expect("unsub ack"),
            CasOutcome::Unsubscribed {
                removed: 2,
                idx_restored: 1
            }
        );

        // Verify wire sequence: initial ContSub(2) -> CasSub(2) -> CasUnsub(2) -> ContUnsub(1) -> ContSub(1)
        let calls = state.lock().expect("lock").calls.clone();
        assert_eq!(
            calls,
            vec![
                WireCall::ContSub(2),
                WireCall::CasSub(2),
                WireCall::CasUnsub(2),
                WireCall::ContUnsub(1),
                WireCall::ContSub(1),
            ]
        );
        driver.abort();
        let _ = driver.await;
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test]
    async fn test_cas_abort_disconnect_code_and_resubscribe_fits_and_805_806_armed_disconnects() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        assert_eq!(cas_abort_disconnect_code(), 0);

        let guard = main_guard(4_900);
        let mut overlay = CasOverlayState::default();
        let now = tokio::time::Instant::now();
        let eq = SubscribeInstrument {
            security_id: 99_001,
            segment: ExchangeSegment::NseEquity,
        };
        // Empty overlay fast-paths true.
        assert!(overlay.resubscribe_fits(&guard, &[], &[eq]));

        // With 100 active CAS rows, guard (4,900) + CAS (100) == 5,000 cap.
        overlay.active = (1..=100)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        overlay.session_day_ist = 2026_1209;
        // Adding 1 new instrument with 0 removed exceeds 5,000 -> false!
        assert!(!overlay.resubscribe_fits(&guard, &[], &[eq]));
        // Removing 1 held F&O instrument and adding 1 new instrument stays 5,000 -> true!
        let held_fno = SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        };
        assert!(overlay.resubscribe_fits(&guard, &[held_fno], &[eq]));
        // Re-subscribing an already-held instrument is net 0 -> true!
        assert!(overlay.resubscribe_fits(&guard, &[], &[held_fno]));

        // Armed 806 disconnect clears overlay and records 806.
        overlay.on_disconnect(Some(DATA_API_NOT_SUBSCRIBED), now);
        assert_eq!(overlay.active_len(), 0);
        assert_eq!(cas_abort_disconnect_code(), DATA_API_NOT_SUBSCRIBED);

        // Armed 805 disconnect clears overlay and records 805.
        overlay.active = vec![eq];
        overlay.on_disconnect(Some(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS), now);
        assert_eq!(overlay.active_len(), 0);
        assert_eq!(
            cas_abort_disconnect_code(),
            DATA_API_EXCEEDED_ACTIVE_CONNECTIONS
        );

        // Armed 804 disconnect records 804 and day.
        overlay.active = vec![eq];
        overlay.on_disconnect(Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT), now);
        assert_eq!(overlay.active_len(), 0);
        assert_eq!(
            cas_abort_disconnect_code(),
            DATA_API_INSTRUMENTS_EXCEED_LIMIT
        );
        assert_eq!(cas_aborted_session_day(), 2026_1209);
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave20_duplicate_refusal_partial_truncation_restore_redial_and_replay_failure() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (mut sock, state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let idx13 = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard =
            SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![idx13]).expect("guard");
        let mut overlay = CasOverlayState::default();
        let exp = tokio::time::Instant::now() + Duration::from_secs(600);

        // 1. Empty subscribe does NOT arm 804 grace.
        let (tx0, rx0) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![],
            exp,
            2026_1209,
            Some(tx0),
        )
        .await;
        assert_eq!(
            rx0.await.expect("ack"),
            CasOutcome::Applied { subscribed: 0 }
        );
        assert!(overlay.armed_for_804_until.is_none());

        // 2. Partial batch failure (1st chunk ok, 2nd chunk Err) truncates active to 100.
        // 2. Partial wire timeout (batch 1 lands, batch 2 times out) truncates active to 200
        // (100 landed + 100 in-flight batch kept for 15:41 cleanup), and the second pass over
        // the tail times out too: its in-flight batch is kept, the last 50 never sent dropped.
        let cohort: Vec<SubscribeInstrument> = (1..=350)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        {
            let mut s = state.lock().expect("lock");
            s.cas_sub_results.push_back(Some(Ok(())));
            s.cas_sub_results.push_back(None);
            s.cas_sub_results.push_back(None);
        }
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let dec = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            cohort,
            exp,
            2026_1209,
            Some(tx1),
        )
        .await;
        assert!(dec.is_none());
        assert_eq!(
            rx1.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 100,
                total: 350,
                timed_out: true,
            }
        );
        assert_eq!(
            overlay.active_len(),
            300,
            "partial wire timeout must keep landed + in-flight batches and drop unsent tail"
        );

        // 3. Duplicate CasSubscribe while active is refused fail-closed.
        let (tx_dup, rx_dup) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1209,
            Some(tx_dup),
        )
        .await;
        assert_eq!(
            rx_dup.await.expect("ack"),
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ALREADY_ACTIVE,
            }
        );

        // 4. replay_cas_overlay wire timeout on chunk 0 and again on the second pass keeps
        // both in-flight chunks (200) and drops the unsent tail.
        overlay.active = (1..=250)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        {
            let mut s = state.lock().expect("lock");
            s.cas_sub_results.push_back(None);
            s.cas_sub_results.push_back(None);
        }
        let dec_replay = replay_cas_overlay(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
        )
        .await;
        assert!(dec_replay.is_none());
        assert_eq!(overlay.active_len(), 200);

        // 5. IDX_I restore (RequestCode 17) failure after 18 drop triggers SubscribeFailed redial!
        overlay.active = vec![idx13, eq];
        {
            let mut s = state.lock().expect("lock");
            s.cas_unsub_results.push_back(Some(Ok(())));
            s.cont_unsub_results.push_back(Some(Ok(())));
            s.cont_sub_results.push_back(Some(Err(SocketFailure)));
        }
        let (tx_u, rx_u) = tokio::sync::oneshot::channel();
        let dec_u = apply_cas_unsubscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            2026_1209,
            Some(tx_u),
        )
        .await;
        assert!(
            dec_u.is_some(),
            "failed RequestCode 17 IDX_I restore must force Socket-0 redial so indices never go dark"
        );
        assert!(matches!(
            rx_u.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 2,
                total: 2,
                timed_out: false
            }
        ));

        // 6. Expired deadline in send_cas_batches returns timed_out without sending.
        let before_calls = state.lock().expect("lock").calls.len();
        let past = tokio::time::Instant::now();
        let run = send_cas_batches(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            CasWireOp::CasSubscribe,
            &[eq],
            past,
        )
        .await;
        assert!(run.failed && run.timed_out && run.sent == 0);
        assert_eq!(state.lock().expect("lock").calls.len(), before_calls);
        reset_cas_aborted_session_day_for_test();
    }

    /// Until 2026-12-24 one stalled write cost every later instrument its
    /// closing-auction data for the day.
    #[tokio::test(start_paused = true)]
    async fn test_regression_subscribe_cas_overlay_sends_the_unsent_tail_once_more() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (mut sock, state) = MockCasSocket::new();
        {
            let mut s = state.lock().expect("lock");
            s.cas_sub_results.push_back(Some(Ok(())));
            s.cas_sub_results.push_back(None);
        }
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let guard = main_guard(5);
        let mut overlay = CasOverlayState::default();
        let cohort: Vec<SubscribeInstrument> = (1..=400)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let decided = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            cohort.clone(),
            tokio::time::Instant::now() + Duration::from_secs(600),
            2026_1209,
            Some(tx),
        )
        .await;
        assert!(decided.is_none());
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::Applied { subscribed: 400 }
        );
        assert_eq!(overlay.active_len(), 400);
        assert_eq!(
            state.lock().expect("lock").calls,
            vec![WireCall::CasSub(100); 4],
            "each instrument is sent exactly once"
        );

        // No second pass once the window is over.
        let (mut late, late_state) = MockCasSocket::new();
        late_state
            .lock()
            .expect("lock")
            .cas_sub_results
            .push_back(None);
        let now = tokio::time::Instant::now();
        let run = subscribe_cas_overlay(
            &mut late,
            &mut sup,
            &sink,
            &mut throttle,
            &cohort,
            now,
            Some(now + Duration::from_secs(1)),
        )
        .await;
        assert!(run.timed_out);
        assert_eq!((run.sent, run.on_wire), (0, 100));
        assert_eq!(late_state.lock().expect("lock").calls.len(), 1);
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_cas_abort_state_and_cas_overlay_live_len_and_expired_overlay_autoclear() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        assert_eq!(cas_abort_state(), (0, 0));
        assert_eq!(cas_overlay_live_len(), 0);

        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(10);
        let (mut sock, _state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let mut overlay = CasOverlayState::default();

        // Day 1 subscribe succeeds and publishes live len == 1.
        let exp1 = tokio::time::Instant::now() + Duration::from_secs(10);
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp1,
            2026_1209,
            Some(tx1),
        )
        .await;
        assert_eq!(
            rx1.await.expect("ack"),
            CasOutcome::Applied { subscribed: 1 }
        );
        assert_eq!(cas_overlay_live_len(), 1);

        // Advance past Day 1 expiry without unsubscribe: Day 2 subscribe auto-clears expired state!
        tokio::time::advance(Duration::from_secs(15)).await;
        let exp2 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp2,
            2026_1210,
            Some(tx2),
        )
        .await;
        assert_eq!(
            rx2.await.expect("ack"),
            CasOutcome::Applied { subscribed: 1 },
            "expired overlay must auto-clear instead of permanently returning already_active"
        );
        assert_eq!(cas_overlay_live_len(), 1);

        // Armed 806 disconnect atomically latches (day, 806) and clears live len to 0.
        overlay.on_disconnect(Some(DATA_API_NOT_SUBSCRIBED), tokio::time::Instant::now());
        assert_eq!(cas_abort_state(), (2026_1210, DATA_API_NOT_SUBSCRIBED));
        assert_eq!(cas_overlay_live_len(), 0);
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_socket0_continuous_len_on_park_drop_transient_disconnect_and_batch0_804_grace() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();

        // 1. Socket-0 continuous length atomic publish/read.
        publish_socket0_continuous_len(4_612);
        assert_eq!(socket0_continuous_len(), 4_612);
        publish_socket0_continuous_len(0);
        assert_eq!(socket0_continuous_len(), 0);

        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(10);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        // 2. Transient disconnect (code=None) must immediately zero CAS_OVERLAY_LIVE_LEN while
        // keeping `active` intact for reconnect replay; on_park() and Drop also zero it.
        let (mut sock, _) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let exp = tokio::time::Instant::now() + Duration::from_secs(600);
        {
            let mut overlay = CasOverlayState::default();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = apply_cas_subscribe(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay,
                vec![eq],
                exp,
                2026_1210,
                Some(tx),
            )
            .await;
            assert_eq!(
                rx.await.expect("ack"),
                CasOutcome::Applied { subscribed: 1 }
            );
            assert_eq!(cas_overlay_live_len(), 1);

            overlay.on_disconnect(None, tokio::time::Instant::now());
            assert_eq!(
                cas_overlay_live_len(),
                0,
                "transient disconnect must immediately clear CAS_OVERLAY_LIVE_LEN"
            );
            assert_eq!(
                overlay.active_len(),
                1,
                "active list preserved for reconnect replay"
            );

            // Re-publish and verify on_park() clears both active list and live-len atomic.
            publish_overlay_live_len(1);
            overlay.on_park();
            assert_eq!(overlay.active_len(), 0);
            assert_eq!(cas_overlay_live_len(), 0);

            // Empty overlay Drop (Sockets 1..4) must NOT clobber Socket 0's live-len.
            publish_overlay_live_len(42);
        }
        assert_eq!(
            cas_overlay_live_len(),
            42,
            "dropping an empty non-CAS socket's CasOverlayState must not clear Socket 0's live-len"
        );
        // Active overlay Drop (Socket 0 exiting unexpectedly) MUST clear live-len to 0.
        {
            let mut active_overlay = CasOverlayState::default();
            active_overlay.active = vec![eq];
        }
        assert_eq!(
            cas_overlay_live_len(),
            0,
            "dropping an active CasOverlayState must clear stale CAS_OVERLAY_LIVE_LEN"
        );

        // 3. Batch-0 timeout in apply_cas_subscribe must keep `armed_for_804_until` armed so a
        // delayed broker 804 disconnect still trips the session breaker.
        let (mut fail_sock, fail_state) = MockCasSocket::new();
        fail_state
            .lock()
            .expect("lock")
            .cas_sub_results
            .push_back(None);
        let mut sup2 = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay2 = CasOverlayState::default();
        let exp2 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let _ = apply_cas_subscribe(
            &mut fail_sock,
            &mut sup2,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay2,
            vec![eq],
            exp2,
            2026_1210,
            Some(tx2),
        )
        .await;
        assert_eq!(
            rx2.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                timed_out: true
            }
        );
        assert!(
            overlay2.armed_for_804_until.is_some(),
            "batch-0 wire failure must preserve 804 grace window"
        );
        overlay2.on_disconnect(
            Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            tokio::time::Instant::now(),
        );
        assert_eq!(
            cas_abort_state(),
            (2026_1210, DATA_API_INSTRUMENTS_EXCEED_LIMIT)
        );
        reset_cas_aborted_session_day_for_test();
    }

    /// Scope lock 2026-12-25, row 9. Until then an 806 answering the 15:30
    /// request parked Socket 0, so index and stock prices ended for the day.
    #[tokio::test(start_paused = true)]
    async fn test_regression_cas_plan_refusal_signalled_and_one_redial_with_normal_prices_only() {
        const DAY: u32 = 2027_0108;
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let (sock, state) = MockCasSocket::new();
        let sup = ConnectionSupervisor::new(
            ConnectionSlot {
                account: DhanAccount::Primary,
                endpoint: DhanEndpointType::MainFeed,
                pool_index: 0,
                global_index: 0,
            },
            std::time::Instant::now(),
        );
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(4);
        let driver = tokio::spawn(run_connection_with_commands(
            sock,
            sup,
            main_guard(2),
            Arc::new(DummySink),
            |_req| async {
                TokenRefreshReport {
                    presented: 0,
                    outcome: TokenRefreshOutcome::NotAttempted,
                }
            },
            Some(cmd_rx),
        ));
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let subscribe = |ack| LiveSubscriptionCommand::CasSubscribe {
            instruments: vec![eq],
            session_day_ist: DAY,
            expires_at: tokio::time::Instant::now() + Duration::from_secs(600),
            ack: Some(ack),
        };
        let refuse = || {
            state.lock().expect("lock").recv_events.push_back((
                Duration::ZERO,
                SocketEvent::Closed {
                    code: Some(DisconnectCode::DataApiSubscriptionRequired),
                },
            ));
        };
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        cmd_tx.send(subscribe(ack_tx)).await.expect("asked");
        assert_eq!(
            ack_rx.await.expect("ack"),
            CasOutcome::Applied { subscribed: 1 }
        );

        // Another test's refusal may still be waiting to be read.
        let _stale = tokio::time::timeout(Duration::ZERO, cas_plan_refusal_signalled()).await;
        refuse();
        assert_eq!(cas_plan_refusal_signalled().await, DAY);
        // The redial's normal subscribe, after at most its backoff.
        for _ in 0..600 {
            if state.lock().expect("lock").calls.len() > 2 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let normal_only = vec![
            WireCall::ContSub(2),
            WireCall::CasSub(1),
            WireCall::ContSub(2),
        ];
        assert_eq!(state.lock().expect("lock").calls, normal_only);
        assert_eq!(state.lock().expect("lock").connects, 2);
        assert_eq!(cas_abort_state(), (DAY, DATA_API_NOT_SUBSCRIBED));

        // Asked again the same day: refused before anything reaches the wire.
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        cmd_tx.send(subscribe(ack_tx)).await.expect("asked");
        assert!(matches!(
            ack_rx.await.expect("ack"),
            CasOutcome::Refused { .. }
        ));

        // A second 806 parks, as every other 806 does.
        refuse();
        assert_eq!(
            driver.await.expect("driver"),
            ConnectionExit::Parked(ParkReason::FatalDisconnect)
        );
        assert_eq!(state.lock().expect("lock").calls, normal_only);
        assert_eq!(state.lock().expect("lock").connects, 2);
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave25_apply_cas_subscribe_disconnect_806_redials_and_latches_abort_state() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(5);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let (mut sock, state) = MockCasSocket::new();
        {
            let mut s = state.lock().expect("lock");
            s.cas_sub_results.push_back(None);
            s.recv_events.push_back((
                Duration::from_millis(5),
                SocketEvent::Closed {
                    code: Some(DisconnectCode::DataApiSubscriptionRequired),
                },
            ));
        }
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay = CasOverlayState::default();
        let exp = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dec = apply_cas_subscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            vec![eq],
            exp,
            2026_1213,
            Some(tx),
        )
        .await;
        assert!(
            matches!(dec, Some(SupervisorAction::SleepThenDial { .. })),
            "a refused auction request redials the socket once (scope lock 2026-12-25): {dec:?}"
        );
        assert_eq!(
            cas_abort_state(),
            (2026_1213, DATA_API_NOT_SUBSCRIBED),
            "806 during apply_cas_subscribe must latch CAS_ABORT_STATE so the redial replays no auction set"
        );
        assert_eq!(overlay.active_len(), 0);
        assert_eq!(cas_overlay_live_len(), 0);
        assert!(matches!(
            rx.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                ..
            }
        ));
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave25_apply_cas_unsubscribe_disconnect_804_latches_before_ack() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(5);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();
        let (mut sock, state) = MockCasSocket::new();
        {
            let mut s = state.lock().expect("lock");
            s.cas_unsub_results.push_back(None);
            s.recv_events.push_back((
                Duration::from_millis(5),
                SocketEvent::Closed {
                    code: Some(DisconnectCode::InstrumentsExceedLimit),
                },
            ));
        }
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay = CasOverlayState::default();
        overlay.active = vec![eq];
        overlay.session_day_ist = 2026_1213;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dec = apply_cas_unsubscribe(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            &guard,
            &mut overlay,
            2026_1213,
            Some(tx),
        )
        .await;
        assert!(dec.is_some());
        assert!(matches!(
            rx.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                ..
            }
        ));
        assert_eq!(
            cas_abort_state(),
            (2026_1213, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            "apply_cas_unsubscribe must latch 804 BEFORE answering ack so the scheduler never misses unsubscribe aborts"
        );
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave25_replay_cas_overlay_trims_to_headroom_and_clears_on_park() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let idx_nifty = SubscribeInstrument {
            security_id: 13,
            segment: ExchangeSegment::IdxI,
        };
        let eq_fno = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let eq_extra = SubscribeInstrument {
            security_id: 9999,
            segment: ExchangeSegment::NseEquity,
        };
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        // 1. Partial headroom (4,998 continuous + 3 CAS -> trims to top 2 priority instruments)
        let guard_4998 = main_guard(4_998);
        let (mut sock, state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let mut overlay = CasOverlayState::default();
        overlay.active = vec![idx_nifty, eq_fno, eq_extra];
        overlay.session_day_ist = 2026_1213;
        overlay.expires_at = Some(tokio::time::Instant::now() + Duration::from_secs(300));
        assert!(
            replay_cas_overlay(
                &mut sock,
                &mut sup,
                &sink,
                &mut throttle,
                &guard_4998,
                &mut overlay,
            )
            .await
            .is_none()
        );
        assert_eq!(overlay.active, vec![idx_nifty, eq_fno]);
        assert_eq!(cas_overlay_live_len(), 2);
        assert_eq!(state.lock().expect("lock").calls.len(), 1);

        // 2. Permanent Park (810 invalid client ID) during replay must clear active overlay via on_park()
        let (mut park_sock, park_state) = MockCasSocket::new();
        {
            let mut s = park_state.lock().expect("lock");
            s.cas_sub_results.push_back(None);
            s.recv_events.push_back((
                Duration::from_millis(5),
                SocketEvent::Closed {
                    code: Some(DisconnectCode::ClientIdInvalid),
                },
            ));
        }
        let mut sup_park = live_supervisor(DhanEndpointType::MainFeed);
        let dec = replay_cas_overlay(
            &mut park_sock,
            &mut sup_park,
            &sink,
            &mut throttle,
            &guard_4998,
            &mut overlay,
        )
        .await;
        assert!(matches!(dec, Some(SupervisorAction::Park { .. })));
        assert_eq!(
            overlay.active_len(),
            0,
            "permanent Park during replay_cas_overlay must clear active overlay via on_park"
        );
        assert_eq!(cas_overlay_live_len(), 0);
        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave26_cas_finding3_finding4_finding5_regressions() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let eq = SubscribeInstrument {
            security_id: 1333,
            segment: ExchangeSegment::NseEquity,
        };
        let guard = main_guard(10);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        // Finding 3: non-timeout wire error during replay_cas_overlay escalates
        // SubscribeFailed and preserves overlay.active for reconnect replay.
        let (mut sock_r, state_r) = MockCasSocket::new();
        state_r
            .lock()
            .expect("lock")
            .cas_sub_results
            .push_back(Some(Err(SocketFailure)));
        let mut sup_r = live_supervisor(DhanEndpointType::MainFeed);
        let mut ov_r = CasOverlayState::default();
        ov_r.active = vec![eq];
        ov_r.session_day_ist = 2026_1213;
        ov_r.expires_at = Some(tokio::time::Instant::now() + Duration::from_secs(300));
        let dec_r = replay_cas_overlay(
            &mut sock_r,
            &mut sup_r,
            &sink,
            &mut throttle,
            &guard,
            &mut ov_r,
        )
        .await;
        assert!(dec_r.is_some());
        assert_eq!(
            ov_r.active_len(),
            1,
            "replay non-timeout write failure must preserve cas_overlay.active"
        );

        // Finding 4: expired Day-1 overlay pre-unsubscribe during Day-2 apply_cas_subscribe
        // latches Day-2 session_day_ist (not Day-1!) when Dhan sends 804.
        let (mut sock_u, state_u) = MockCasSocket::new();
        {
            let mut s = state_u.lock().expect("lock");
            s.cas_unsub_results.push_back(None);
            s.recv_events.push_back((
                Duration::from_millis(5),
                SocketEvent::Closed {
                    code: Some(DisconnectCode::InstrumentsExceedLimit),
                },
            ));
        }
        let mut sup_u = live_supervisor(DhanEndpointType::MainFeed);
        let mut ov_u = CasOverlayState::default();
        ov_u.active = vec![eq];
        ov_u.session_day_ist = 2026_1212; // Day 1
        ov_u.expires_at = Some(tokio::time::Instant::now()); // already expired
        let (tx_u, rx_u) = tokio::sync::oneshot::channel();
        let dec_u = apply_cas_subscribe(
            &mut sock_u,
            &mut sup_u,
            &sink,
            &mut throttle,
            &guard,
            &mut ov_u,
            vec![eq],
            tokio::time::Instant::now() + Duration::from_secs(300),
            2026_1213, // Day 2
            Some(tx_u),
        )
        .await;
        assert!(dec_u.is_some());
        assert!(matches!(
            rx_u.await.expect("ack"),
            CasOutcome::WireFailed { .. }
        ));
        assert_eq!(
            cas_abort_state(),
            (2026_1213, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            "Day-2 pre-unsubscribe 804 must latch Day 2, never stale Day 1"
        );
        reset_cas_aborted_session_day_for_test();

        // Finding 5: finalize_cas_decided on Park with code=None clears active
        // while preserving armed_for_804_until so post-close_capturing 804 still latches!
        let mut ov_p = CasOverlayState::default();
        let now = tokio::time::Instant::now();
        ov_p.active = vec![eq];
        ov_p.session_day_ist = 2026_1213;
        ov_p.expires_at = Some(now + Duration::from_secs(300));
        ov_p.armed_for_804_until = Some(now + CAS_804_GRACE);
        let sup_no_code = live_supervisor(DhanEndpointType::MainFeed);
        assert_eq!(sup_no_code.last_disconnect_code(), None);
        let park = SupervisorAction::Park {
            reason: crate::websocket::pool_supervisor::ParkReason::Shutdown,
        };
        finalize_cas_decided(&mut ov_p, &sup_no_code, &park);
        assert_eq!(ov_p.active_len(), 0);
        assert!(
            ov_p.armed_for_804_until.is_some(),
            "armed_for_804_until must stay armed until post-close_capturing on_disconnect"
        );
        // Simulate late buffered 804 captured by close_capturing before on_park():
        ov_p.on_disconnect(Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT), now);
        ov_p.on_park();
        assert_eq!(
            cas_abort_state(),
            (2026_1213, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            "late close_capturing 804 must latch breaker before on_park()"
        );
        reset_cas_aborted_session_day_for_test();

        // Wave-28 (WS-C1 + Reviewer 1): armed CAS disconnect with 811-814 clears
        // overlay and latches the session CAS breaker so respawn never re-sends
        // poisoned CAS subscriptions.
        {
            use tracing_subscriber::layer::SubscriberExt as _;

            #[derive(Default)]
            struct StageVisitor(Option<String>);
            impl tracing::field::Visit for StageVisitor {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "stage" {
                        self.0 = Some(value.to_owned());
                    }
                }
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "stage" && self.0.is_none() {
                        self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
                    }
                }
            }
            struct StageLayer(Arc<StdMutex<Vec<String>>>);
            impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for StageLayer {
                fn on_event(
                    &self,
                    event: &tracing::Event<'_>,
                    _ctx: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    let mut visitor = StageVisitor::default();
                    event.record(&mut visitor);
                    if let Some(stage) = visitor.0 {
                        self.0.lock().expect("lock").push(stage);
                    }
                }
            }

            crate::test_support::keep_callsite_interest_shared();
            for (code, expected_stage) in [
                (DATA_API_INVALID_EXPIRY_DATE, "disconnect_811"),
                (DATA_API_INVALID_DATE_FORMAT, "disconnect_812"),
                (DATA_API_INVALID_SECURITY_ID, "disconnect_813"),
                (DATA_API_INVALID_REQUEST, "disconnect_814"),
            ] {
                let mut ov_bad = CasOverlayState::default();
                let t = tokio::time::Instant::now();
                ov_bad.active = vec![eq];
                ov_bad.session_day_ist = 2026_1214;
                ov_bad.expires_at = Some(t + Duration::from_secs(300));
                ov_bad.armed_for_804_until = Some(t + CAS_804_GRACE);
                let stages = Arc::new(StdMutex::new(Vec::new()));
                let subscriber =
                    tracing_subscriber::registry().with(StageLayer(Arc::clone(&stages)));
                tracing::subscriber::with_default(subscriber, || {
                    ov_bad.on_disconnect(Some(code), t);
                });
                assert_eq!(
                    stages.lock().expect("lock").as_slice(),
                    &[expected_stage],
                    "armed disconnect {code} must emit exact stage {expected_stage}"
                );
                assert_eq!(ov_bad.active_len(), 0);
                assert!(ov_bad.is_aborted_for_day(2026_1214));
                assert_eq!(
                    cas_abort_state(),
                    (2026_1214, code),
                    "armed disconnect {code} must latch session CAS breaker"
                );
                reset_cas_aborted_session_day_for_test();
            }
        }
    }

    #[tokio::test]
    async fn test_is_aborted_for_day_zero_and_local_vs_global_latch() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();

        let mut overlay = CasOverlayState::default();
        assert!(
            !overlay.is_aborted_for_day(0),
            "day 0 must never be treated as aborted when global latch is 0"
        );
        overlay.aborted_session_day = Some(0);
        assert!(
            !overlay.is_aborted_for_day(0),
            "Some(0) must never treat sentinel day 0 as aborted"
        );

        overlay.aborted_session_day = Some(2026_1208);
        assert_eq!(cas_abort_state(), (0, 0));
        assert!(
            overlay.is_aborted_for_day(2026_1208),
            "local aborted_session_day matches even when global CAS_ABORT_STATE is 0"
        );
        assert!(!overlay.is_aborted_for_day(2026_1209));

        overlay.aborted_session_day = None;
        CAS_ABORT_STATE.store(
            pack_abort_state(2026_1208, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            Ordering::Release,
        );
        assert!(
            overlay.is_aborted_for_day(2026_1208),
            "global CAS_ABORT_STATE latch matches even when local aborted_session_day is None"
        );
        assert!(!overlay.is_aborted_for_day(2026_1209));
        assert!(!overlay.is_aborted_for_day(0));

        reset_cas_aborted_session_day_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn test_send_cas_batches_paces_only_between_multiple_chunks() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        let (mut sock, _state) = MockCasSocket::new();
        let mut sup = live_supervisor(DhanEndpointType::MainFeed);
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        let one_chunk: Vec<SubscribeInstrument> = (1..=SUBSCRIPTION_BATCH_SIZE as u64)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let t0 = tokio::time::Instant::now();
        let run1 = send_cas_batches(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            CasWireOp::CasSubscribe,
            &one_chunk,
            t0 + Duration::from_secs(10),
        )
        .await;
        assert!(!run1.failed);
        assert_eq!(run1.sent, SUBSCRIPTION_BATCH_SIZE);
        assert_eq!(
            t0.elapsed(),
            Duration::ZERO,
            "single-chunk batch must not sleep CAS_BATCH_PACE after the final chunk"
        );

        let two_chunks: Vec<SubscribeInstrument> = (1..=(SUBSCRIPTION_BATCH_SIZE as u64 + 1))
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let t1 = tokio::time::Instant::now();
        let run2 = send_cas_batches(
            &mut sock,
            &mut sup,
            &sink,
            &mut throttle,
            CasWireOp::CasSubscribe,
            &two_chunks,
            t1 + Duration::from_secs(10),
        )
        .await;
        assert!(!run2.failed);
        assert_eq!(run2.sent, SUBSCRIPTION_BATCH_SIZE + 1);
        assert_eq!(
            t1.elapsed(),
            CAS_BATCH_PACE,
            "two-chunk batch must sleep exactly one CAS_BATCH_PACE between chunks"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_apply_cas_subscribe_exact_5000_cap_and_prior_day_abort_clear() {
        let _lock = CAS_ASYNC_LOCK.lock().await;
        reset_cas_aborted_session_day_for_test();
        let sink = DummySink;
        let mut throttle = DrainThrottle::default();

        // Exact cap: 4,900 continuous + 100 CAS == 5,000 must succeed.
        let (mut sock1, _state1) = MockCasSocket::new();
        let mut sup1 = live_supervisor(DhanEndpointType::MainFeed);
        let guard_4900 = main_guard(4_900);
        let mut overlay1 = CasOverlayState::default();
        let cohort_100: Vec<SubscribeInstrument> = (1..=100)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        let exp1 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let dec1 = apply_cas_subscribe(
            &mut sock1,
            &mut sup1,
            &sink,
            &mut throttle,
            &guard_4900,
            &mut overlay1,
            cohort_100,
            exp1,
            2026_1208,
            Some(tx1),
        )
        .await;
        assert!(dec1.is_none());
        assert_eq!(
            rx1.await.expect("ack"),
            CasOutcome::Applied { subscribed: 100 },
            "exact 5,000 cap (4,900 + 100) must be applied, not refused"
        );

        // Stale prior-day (Day 1) abort latch must be cleared to (0, 0) on Day 2 subscribe.
        CAS_ABORT_STATE.store(
            pack_abort_state(2026_1209, DATA_API_INSTRUMENTS_EXCEED_LIMIT),
            Ordering::Release,
        );
        assert_eq!(
            cas_abort_state(),
            (2026_1209, DATA_API_INSTRUMENTS_EXCEED_LIMIT)
        );
        let (mut sock2, _state2) = MockCasSocket::new();
        let mut sup2 = live_supervisor(DhanEndpointType::MainFeed);
        let guard_10 = main_guard(10);
        let mut overlay2 = CasOverlayState::default();
        let exp2 = tokio::time::Instant::now() + Duration::from_secs(600);
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let dec2 = apply_cas_subscribe(
            &mut sock2,
            &mut sup2,
            &sink,
            &mut throttle,
            &guard_10,
            &mut overlay2,
            vec![SubscribeInstrument {
                security_id: 1333,
                segment: ExchangeSegment::NseEquity,
            }],
            exp2,
            2026_1210,
            Some(tx2),
        )
        .await;
        assert!(dec2.is_none());
        assert_eq!(
            rx2.await.expect("ack"),
            CasOutcome::Applied { subscribed: 1 }
        );
        assert_eq!(
            cas_abort_state(),
            (0, 0),
            "Day-2 apply_cas_subscribe must clear stale Day-1 CAS_ABORT_STATE"
        );
        reset_cas_aborted_session_day_for_test();
    }

    #[test]
    fn test_wave28_classify_disconnect_811_to_814_are_subscription_rejected() {
        for code in [
            crate::websocket::DisconnectCode::InvalidExpiryDate,
            crate::websocket::DisconnectCode::InvalidDateFormat,
            crate::websocket::DisconnectCode::InvalidSecurityId,
            crate::websocket::DisconnectCode::InvalidRequest,
        ] {
            assert_eq!(
                crate::websocket::pool_supervisor::classify_disconnect(Some(code)),
                crate::websocket::pool_supervisor::DisconnectClass::SubscriptionRejected,
                "{code:?} must be bounded to SubscriptionRejected (never infinite Transient ladder)"
            );
        }
    }
}
