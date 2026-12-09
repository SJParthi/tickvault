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

use std::collections::HashSet;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::time::Duration;

use tickvault_common::constants::{
    DATA_API_EXCEEDED_ACTIVE_CONNECTIONS, DATA_API_INSTRUMENTS_EXCEED_LIMIT,
    DATA_API_NOT_SUBSCRIBED, SUBSCRIPTION_BATCH_SIZE,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::{error, info};

use super::{
    ConnEvent, ConnectionSupervisor, DhanFeedSocket, DrainThrottle, FrameSink, SubscribeGuard,
    SubscribeInstrument, SupervisorAction, TOPUP_WIRE_BUDGET, await_write, read_until,
    rotation_halted,
};
use crate::websocket::pool_budget::DhanEndpointType;

/// Inter-batch pacing between 100-instrument CAS subscribe/unsubscribe frames
/// (matches the 25 ms pacing of initial & in-place subscribe writes).
const CAS_BATCH_PACE_MS: u64 = 25;
const CAS_BATCH_PACE: Duration = Duration::from_millis(CAS_BATCH_PACE_MS);

/// Grace window after a CAS wire write during which an inbound 804 disconnect
/// is attributed to the CAS overlay and trips the per-day circuit breaker.
const CAS_804_GRACE_SECS: u64 = 30;
const CAS_804_GRACE: Duration = Duration::from_secs(CAS_804_GRACE_SECS);

/// Process-wide IST `YYYYMMDD` session day on which the CAS 804 safety breaker
/// tripped (`0` = not tripped). Readable in O(1) by scheduler/dashboard/debug API.
static CAS_ABORTED_SESSION_DAY: AtomicU32 = AtomicU32::new(0);

/// Last Dhan disconnect code (`804`, `805`, or `806`) that aborted an armed
/// Socket-0 CAS overlay (`0` = none). Readable in O(1) by `/api/debug/cas` & `/dashboard`.
static CAS_ABORT_DISCONNECT_CODE: AtomicU16 = AtomicU16::new(0);

/// Returns the IST `YYYYMMDD` day on which the CAS 804 breaker tripped (`0` if clear).
#[must_use]
#[inline]
pub fn cas_aborted_session_day() -> u32 {
    CAS_ABORTED_SESSION_DAY.load(Ordering::Acquire)
}

/// Returns the last Dhan disconnect code (`804`, `805`, or `806`) that aborted
/// an armed Socket-0 CAS overlay (`0` if none). O(1).
#[must_use]
#[inline]
pub fn cas_abort_disconnect_code() -> u16 {
    CAS_ABORT_DISCONNECT_CODE.load(Ordering::Acquire)
}

/// Resets the process-wide CAS 804/abort latches (unit tests only).
#[cfg(test)]
pub fn reset_cas_aborted_session_day_for_test() {
    CAS_ABORTED_SESSION_DAY.store(0, Ordering::Release);
    CAS_ABORT_DISCONNECT_CODE.store(0, Ordering::Release);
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
    /// Wire send failed or timed out mid-batch.
    WireFailed {
        sent: usize,
        total: usize,
        timed_out: bool,
    },
}

impl CasOutcome {
    pub const REASON_NOT_MAIN_FEED: &'static str = "not_main_feed";
    pub const REASON_ABOVE_CAP: &'static str = "above_cap";
    pub const REASON_ABORTED_804: &'static str = "aborted_804";
    pub const REASON_RESPAWN_USED: &'static str = "respawn_used";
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

impl CasOverlayState {
    #[must_use]
    pub(super) fn active_len(&self) -> usize {
        self.active.len()
    }

    /// Conservative joint-cap check before `guard.try_extend(more)`.
    ///
    /// Guarantees `guard.len() + more.len() + cas.active_len() <= endpoint_cap`
    /// so a mid-CAS continuous top-up can never push Socket 0 above 5,000.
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
    /// Fast-paths in O(1) when no CAS overlay is active. While CAS is active,
    /// ensures the post-resubscribe continuous length plus `cas.active_len()`
    /// stays `<= endpoint_cap` so `subscribe_reconcile` can never push Socket 0
    /// over 5,000 and provoke an `804`.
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
        let mut removed_set: HashSet<(ExchangeSegment, u64)> =
            HashSet::with_capacity(unsubscribe.len());
        for &inst in unsubscribe {
            if guard.holds(inst) {
                removed_set.insert((inst.segment, inst.security_id));
            }
        }
        let mut added_set: HashSet<(ExchangeSegment, u64)> =
            HashSet::with_capacity(subscribe.len());
        for &inst in subscribe {
            let key = (inst.segment, inst.security_id);
            // O(1) EXEMPT: HashSet::contains is O(1) on cold Resubscribe control path
            if !guard.holds(inst) || removed_set.contains(&key) {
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
    /// If Socket 0 received `804` while CAS was active or within its 30s grace
    /// window, trips the per-day CAS breaker and clears `active` BEFORE the
    /// one-shot respawn reconnects Socket 0 with its continuous set only.
    /// Also clears and records `805` / `806` disconnects while CAS is armed.
    pub(super) fn on_disconnect(
        &mut self,
        disconnect_code: Option<u16>,
        now: tokio::time::Instant,
    ) {
        let armed =
            !self.active.is_empty() || self.armed_for_804_until.is_some_and(|until| now <= until);
        if disconnect_code == Some(DATA_API_INSTRUMENTS_EXCEED_LIMIT) && armed {
            let day = self.session_day_ist;
            self.aborted_session_day = Some(day);
            if day != 0 {
                CAS_ABORTED_SESSION_DAY.store(day, Ordering::Release);
            }
            CAS_ABORT_DISCONNECT_CODE.store(DATA_API_INSTRUMENTS_EXCEED_LIMIT, Ordering::Release);
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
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
                if day != 0 {
                    CAS_ABORTED_SESSION_DAY.store(day, Ordering::Release);
                }
                CAS_ABORT_DISCONNECT_CODE
                    .store(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS, Ordering::Release);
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
            if day != 0 {
                CAS_ABORTED_SESSION_DAY.store(day, Ordering::Release);
            }
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            CAS_ABORT_DISCONNECT_CODE.store(DATA_API_NOT_SUBSCRIBED, Ordering::Release);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "disconnect_806",
                session_day_ist = day,
                cleared_cas_instruments = cleared,
                "CAS-CAPTURE-01: Socket 0 received disconnect 806 (Data API not subscribed) \
                 while CAS overlay was armed; cleared CAS overlay"
            );
        }
    }

    fn is_aborted_for_day(&self, session_day_ist: u32) -> bool {
        if self.aborted_session_day == Some(session_day_ist) && session_day_ist != 0 {
            return true;
        }
        session_day_ist != 0 && CAS_ABORTED_SESSION_DAY.load(Ordering::Acquire) == session_day_ist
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

/// Reconciles `cas_overlay.active` after a partial wire failure when the socket
/// stayed open (`run.decided.is_none()`): keeps only batches that landed (plus
/// the single in-flight batch on timeout so 15:41 unsubscribe cleans it up).
fn reconcile_partial_cas_overlay(
    cas_overlay: &mut CasOverlayState,
    sent: usize,
    total: usize,
    timed_out: bool,
) {
    let keep = if timed_out {
        sent.saturating_add(SUBSCRIPTION_BATCH_SIZE).min(total)
    } else {
        sent.min(total)
    };
    cas_overlay.active.truncate(keep);
    if cas_overlay.active.is_empty() && !timed_out {
        cas_overlay.expires_at = None;
        cas_overlay.armed_for_804_until = None;
    }
}

enum CasWireOp {
    CasSubscribe,
    CasUnsubscribe,
    ContinuousUnsubscribe,
    ContinuousSubscribe,
}

struct CasBatchRun {
    sent: usize,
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
                    failed: true,
                    timed_out: false,
                    decided: None,
                };
            }
            Err(_) => {
                return CasBatchRun {
                    sent,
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
                    failed: true,
                    timed_out: false,
                    decided: Some(decided),
                };
            }
        }
    }
    CasBatchRun {
        sent,
        failed: false,
        timed_out: false,
        decided: None,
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
    if !cas_overlay.active.is_empty() {
        answer_cas(
            ack,
            CasOutcome::Refused {
                reason: CasOutcome::REASON_ALREADY_ACTIVE,
            },
        );
        return None;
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
    if rotation_halted() {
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

    // Arm breaker BEFORE batch #1 leaves the wire (and clear any stale prior-day abort code).
    CAS_ABORT_DISCONNECT_CODE.store(0, Ordering::Release);
    cas_overlay.session_day_ist = session_day_ist;
    cas_overlay.expires_at = Some(expires_at);
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);
    cas_overlay.active = deduped;

    let deadline = now + TOPUP_WIRE_BUDGET;
    let run = send_cas_batches(
        socket,
        supervisor,
        sink,
        throttle,
        CasWireOp::CasSubscribe,
        &cas_overlay.active,
        deadline,
    )
    .await;

    if run.failed {
        if run.decided.is_none() {
            reconcile_partial_cas_overlay(cas_overlay, run.sent, total, run.timed_out);
        }
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_subscribe_wire_failed",
            sent = run.sent,
            total,
            timed_out = run.timed_out,
            "CAS-CAPTURE-01: CAS subscribe wire write failed"
        );
        answer_cas(
            ack,
            CasOutcome::WireFailed {
                sent: run.sent,
                total,
                timed_out: run.timed_out,
            },
        );
    } else {
        info!(
            endpoint = supervisor.slot().endpoint.as_str(),
            pool_index = supervisor.slot().pool_index,
            cas_instruments = total,
            continuous_instruments = guard.len(),
            "Socket-0 CAS overlay subscribed (RequestCode 23)"
        );
        answer_cas(ack, CasOutcome::Applied { subscribed: total });
    }
    run.decided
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

    let total = cleared.len();
    if total == 0 {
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
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_unsubscribe_wire_failed",
            leg = "cas_unsub",
            sent = unsub_run.sent,
            total,
            timed_out = unsub_run.timed_out,
            "CAS-CAPTURE-01: RequestCode 24 CAS unsubscribe wire write failed"
        );
        answer_cas(
            ack,
            CasOutcome::WireFailed {
                sent: unsub_run.sent,
                total,
                timed_out: unsub_run.timed_out,
            },
        );
        return unsub_run.decided;
    }

    // Dual-model-safe IDX_I restore: cycle overlapping IDX_I instruments
    // through RequestCode 18 (Quote Unsubscribe) -> RequestCode 17 (Quote Subscribe)
    // so neither Dhan slot-collision (804) nor post-CAS dark indices occur in 15:41-15:45.
    let mut idx_overlap = Vec::with_capacity(cleared.len());
    for &inst in &cleared {
        if inst.segment == ExchangeSegment::IdxI && guard.holds(inst) {
            idx_overlap.push(inst);
        }
    }

    let mut idx_restored = 0usize;
    if !idx_overlap.is_empty() {
        // Inter-leg pace (24 -> 18) while continuing to poll inbound frames.
        let pace_18 = (tokio::time::Instant::now() + CAS_BATCH_PACE).min(deadline);
        if let Some(decided) = read_until(socket, supervisor, sink, throttle, pace_18).await {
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
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_unsubscribe_wire_failed",
                leg = "idx_unsub",
                sent = drop_run.sent,
                total = idx_overlap.len(),
                timed_out = drop_run.timed_out,
                "CAS-CAPTURE-01: RequestCode 18 IDX_I drop leg failed during CAS unsubscribe"
            );
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: drop_run.timed_out,
                },
            );
            return drop_run.decided;
        }
        // Inter-leg pace (18 -> 17) so broker settles 18 before 17 arrives.
        let pace_17 = (tokio::time::Instant::now() + CAS_BATCH_PACE).min(deadline);
        if let Some(decided) = read_until(socket, supervisor, sink, throttle, pace_17).await {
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
            return restore_run.decided.or_else(|| {
                Some(supervisor.on_event(ConnEvent::SubscribeFailed, std::time::Instant::now()))
            });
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
        || supervisor.respawn_used()
        || rotation_halted()
    {
        cas_overlay.active.clear();
        cas_overlay.expires_at = None;
        return None;
    }
    let cap =
        usize::try_from(guard.endpoint().max_instruments_per_connection()).unwrap_or(usize::MAX);
    if guard.len().saturating_add(cas_overlay.active.len()) > cap {
        cas_overlay.active.clear();
        cas_overlay.expires_at = None;
        return None;
    }

    let total = cas_overlay.active.len();
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);
    let deadline = now + TOPUP_WIRE_BUDGET;
    let run = send_cas_batches(
        socket,
        supervisor,
        sink,
        throttle,
        CasWireOp::CasSubscribe,
        &cas_overlay.active,
        deadline,
    )
    .await;
    if run.failed {
        if run.decided.is_none() {
            reconcile_partial_cas_overlay(cas_overlay, run.sent, total, run.timed_out);
        }
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_replay_wire_failed",
            sent = run.sent,
            total,
            timed_out = run.timed_out,
            "CAS-CAPTURE-01: mid-CAS reconnect overlay replay failed on Socket 0"
        );
    } else {
        info!(
            endpoint = supervisor.slot().endpoint.as_str(),
            pool_index = supervisor.slot().pool_index,
            cas_replayed = run.sent,
            "Socket-0 CAS overlay replayed after mid-CAS reconnect"
        );
    }
    run.decided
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
        ConnEvent, DisconnectCode, FrameSinkOutcome, LiveSubscriptionCommand, SocketEvent,
        SocketFailure, TokenRefreshOutcome, TokenRefreshReport, WriteTicket,
        run_connection_with_commands,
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

        // (a) Immediate wire failure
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
        assert!(dec.is_none());
        assert_eq!(
            rx.await.expect("ack"),
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                timed_out: false
            }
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
            CasOutcome::WireFailed {
                sent: 0,
                total: 1,
                timed_out: false
            }
        );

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
            CasOutcome::WireFailed {
                sent: 100,
                total: 105,
                timed_out: false
            }
        );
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

        // 4. Error on CasUnsub, error on ContUnsub (18), error on ContSub (17)
        for fail_step in 0..3 {
            let (mut s_err, st_err) = MockCasSocket::new();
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
            let _ = apply_cas_unsubscribe(
                &mut s_err,
                &mut sup,
                &sink,
                &mut throttle,
                &guard,
                &mut overlay,
                2026_1208,
                Some(tx),
            )
            .await;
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

    #[test]
    fn test_cas_abort_disconnect_code_and_resubscribe_fits_and_805_806_armed_disconnects() {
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
        let cohort: Vec<SubscribeInstrument> = (1..=150)
            .map(|id| SubscribeInstrument {
                security_id: id,
                segment: ExchangeSegment::NseEquity,
            })
            .collect();
        {
            let mut s = state.lock().expect("lock");
            s.cas_sub_results.push_back(Some(Ok(())));
            s.cas_sub_results.push_back(Some(Err(SocketFailure)));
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
                total: 150,
                timed_out: false,
            }
        );
        assert_eq!(
            overlay.active_len(),
            100,
            "partial wire failure must truncate active to landed batches"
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

        // 4. replay_cas_overlay wire failure truncates active to 0 when chunk 0 fails.
        overlay.active = vec![idx13, eq];
        state
            .lock()
            .expect("lock")
            .cas_sub_results
            .push_back(Some(Err(SocketFailure)));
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
        assert_eq!(overlay.active_len(), 0);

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
}
