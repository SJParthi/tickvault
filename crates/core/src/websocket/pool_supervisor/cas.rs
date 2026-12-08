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
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tickvault_common::constants::{
    DATA_API_EXCEEDED_ACTIVE_CONNECTIONS, DATA_API_INSTRUMENTS_EXCEED_LIMIT,
    SUBSCRIPTION_BATCH_SIZE,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::{error, info, warn};

use super::{
    ConnectionSupervisor, DhanFeedSocket, DrainThrottle, FrameSink, SubscribeGuard,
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

/// Returns the IST `YYYYMMDD` day on which the CAS 804 breaker tripped (`0` if clear).
#[must_use]
#[inline]
pub fn cas_aborted_session_day() -> u32 {
    CAS_ABORTED_SESSION_DAY.load(Ordering::Acquire)
}

/// Resets the process-wide CAS 804 latch (unit tests only).
#[cfg(test)]
pub fn reset_cas_aborted_session_day_for_test() {
    CAS_ABORTED_SESSION_DAY.store(0, Ordering::Release);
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

    /// Handles a socket disconnect / park AFTER `late_close_decision` has run.
    ///
    /// If Socket 0 received `804` while CAS was active or within its 30s grace
    /// window, trips the per-day CAS breaker and clears `active` BEFORE the
    /// one-shot respawn reconnects Socket 0 with its continuous set only.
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
            let cleared = self.active.len();
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
            warn!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "breaker_804",
                session_day_ist = day,
                cleared_cas_instruments = cleared,
                "CAS-CAPTURE-01: tripped Socket-0 CAS 804 safety breaker; cleared CAS overlay \
                 for remainder of session day so continuous respawn stays clean"
            );
        } else if disconnect_code == Some(DATA_API_EXCEEDED_ACTIVE_CONNECTIONS) {
            self.active.clear();
            self.expires_at = None;
            self.armed_for_804_until = None;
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
        warn!(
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
            warn!(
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
        warn!(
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

    // Arm breaker BEFORE batch #1 leaves the wire.
    cas_overlay.session_day_ist = session_day_ist;
    cas_overlay.expires_at = Some(expires_at);
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);
    cas_overlay.active = deduped;

    let total = cas_overlay.active.len();
    if total == 0 {
        answer_cas(ack, CasOutcome::Applied { subscribed: 0 });
        return None;
    }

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
    cas_overlay.armed_for_804_until = Some(now + CAS_804_GRACE);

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
            answer_cas(
                ack,
                CasOutcome::WireFailed {
                    sent: unsub_run.sent,
                    total,
                    timed_out: restore_run.timed_out,
                },
            );
            return restore_run.decided;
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
    if !run.failed {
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
}
