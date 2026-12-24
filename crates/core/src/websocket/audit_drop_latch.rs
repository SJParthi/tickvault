//! Edge latch for a forensic-row drop EPISODE (2026-09-02, audit finding 9).
//!
//! # The gap this closes
//!
//! The socket lifecycle audit path (`WalRingSink::on_lifecycle` →
//! `spawn_live_feed_lifecycle_audit` → `run_ws_event_audit_consumer`) is two
//! bounded `try_send`s deep. Both drop arms COUNTED a lost row
//! (`tv_ws_event_audit_dropped_total{reason}`) and neither LOGGED one, so a
//! wedged consumer cost every socket-lifecycle row of a session with a
//! counter as the only trace — a counter that is not EMF-selected and sits on
//! no dashboard. The order-update socket's own drop arm has logged at
//! `error!` since 2026-07-05 (`ws_audit_loud_drops_guard`); the live-feed
//! forwarder never inherited that, because it was written after the guard.
//!
//! # Why a latch and not an `error!` per drop
//!
//! A full channel is a STATE, not an event. Sixteen sockets reconnecting
//! against a stalled consumer would emit hundreds of drops in a second, and a
//! log line per drop is a flood carrying no new information after the first.
//! The house rule for a structural condition is one page per EPISODE
//! (`stall_scan_is_starved`, the RISK-GAP-03 edge latch): say it ONCE on the
//! rising edge, count every occurrence, and re-arm when a success proves the
//! path is open again.
//!
//! O(1), one atomic per call, no allocation — this sits beside a `try_send`
//! on the socket-event path and must cost nothing that path would notice.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tickvault_common::error_code::ErrorCode;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{error, info};

/// One drop episode's edge state. `false` = the path is healthy (or has
/// never dropped), `true` = a drop episode is open.
#[derive(Debug, Default)]
pub struct DropLatch(AtomicBool);

impl DropLatch {
    /// A latch in the healthy state.
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Record a drop. Returns `true` ONLY on the first drop of an episode —
    /// the rising edge the caller should log. Every later drop in the same
    /// episode returns `false` (count it, do not log it).
    #[must_use]
    // TEST-EXEMPT: pinned by the five audit_drop_latch::tests cases (first drop loud, repeat drops quiet, re-arm on ok)
    pub fn on_drop(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    /// Record a success. Returns `true` when this success CLOSES an open
    /// episode — the falling edge the caller may log as a recovery. A
    /// success on an already-healthy latch returns `false`.
    #[must_use]
    // TEST-EXEMPT: pinned by the five audit_drop_latch::tests cases (re-arm on ok closes the episode)
    pub fn on_ok(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }

    /// Whether a drop episode is currently open.
    #[must_use]
    // TEST-EXEMPT: read-only accessor over the same AtomicBool the on_drop/on_ok tests drive
    pub fn is_dropping(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Process-wide O(1) edge latch for `WalRingSink::on_lifecycle_detail` drops
/// (`tv_ws_event_audit_dropped_total{reason="live_feed_lifecycle"}`, Wave-32 RT1-06).
pub static LIFECYCLE_AUDIT_DROP_LATCH: DropLatch = DropLatch::new();

/// Socket lifecycle events this process lost before its forwarder saw them.
/// Read by `feed_address_proof` (app crate, 2026-12-24): after a lost event it
/// no longer knows which sockets are up. Counted beside the metric, which code
/// cannot read back.
static LIFECYCLE_AUDIT_DROPS: AtomicU64 = AtomicU64::new(0);

/// How many socket lifecycle events were lost in this process. One atomic load.
#[must_use]
pub fn lifecycle_audit_drops() -> u64 {
    LIFECYCLE_AUDIT_DROPS.load(Ordering::Acquire)
}

/// Process-wide O(1) edge latch for `try_emit_subscription_audit` drops
/// (`tv_ws_event_audit_dropped_total{reason="subscription_change"}`, Wave-32 RT1-06).
pub static SUBSCRIPTION_AUDIT_DROP_LATCH: DropLatch = DropLatch::new();

/// Increments `tv_ws_event_audit_dropped_total{reason}` with static literal
/// label arms so `metrics::counter!` constructs its `Key` in static read-only
/// memory with **0 heap allocations** (eliminating the per-call `Vec<Label>`
/// allocation caused by passing a runtime variable to `"reason" => var`).
#[inline]
pub fn increment_audit_dropped_counter(metric_reason: &'static str) {
    match metric_reason {
        "live_feed_lifecycle" => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "live_feed_lifecycle"
            )
            .increment(1);
        }
        "subscription_change" => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "subscription_change"
            )
            .increment(1);
        }
        "live_feed_forward" => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "live_feed_forward"
            )
            .increment(1);
        }
        "full" => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "full"
            )
            .increment(1);
        }
        "closed" => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "closed"
            )
            .increment(1);
        }
        _ => {
            metrics::counter!(
                "tv_ws_event_audit_dropped_total",
                "reason" => "other"
            )
            .increment(1);
        }
    }
}

/// Records a bounded-channel `try_send` outcome against `latch` in O(1) time
/// and zero heap allocation (Wave-32 RT1-06, Wave-33 0-alloc counter arms):
///
/// - `Ok(())`: on falling edge (`latch.on_ok()`), logs ONE `info!` recovery.
/// - `Err(TrySendError::Full | Closed)`: increments
///   `tv_ws_event_audit_dropped_total{reason = metric_reason}` on every drop,
///   and on rising edge (`latch.on_drop()`), logs ONE coded `error!` carrying
///   `code = ErrorCode::AuditWs01EventWriteFailed.code_str()`.
///
/// Returns `true` when delivered, `false` when dropped.
pub(crate) fn record_audit_try_send<T>(
    latch: &DropLatch,
    res: Result<(), TrySendError<T>>,
    metric_reason: &'static str,
    endpoint: &'static str,
    connection_index: u8,
    event_kind: &'static str,
    event_reason: &'static str,
) -> bool {
    match res {
        Ok(()) => {
            if latch.on_ok() {
                info!(
                    reason = metric_reason,
                    endpoint,
                    connection_index,
                    event_kind,
                    "ws_event_audit: producer audit channel recovered — rows are \
                     reaching the forwarder again (dropped rows counted in \
                     tv_ws_event_audit_dropped_total)"
                );
            }
            true
        }
        Err(err) => {
            let drop_kind = match err {
                TrySendError::Full(_) => "full",
                TrySendError::Closed(_) => "closed",
            };
            increment_audit_dropped_counter(metric_reason);
            if latch.on_drop() {
                error!(
                    code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                    reason = metric_reason,
                    drop_kind,
                    endpoint,
                    connection_index,
                    event_kind,
                    event_reason,
                    "ws_event_audit: producer audit row dropped ({drop_kind}) — \
                     forensic history is missing rows until the audit consumer drains \
                     (counted on every drop, logged once per episode; recovery line \
                     follows when a row lands)"
                );
            }
            false
        }
    }
}

/// Compact edge-latched helper wired into `WalRingSink::on_lifecycle_detail`.
pub(crate) fn record_lifecycle_audit_try_send<T>(
    res: Result<(), TrySendError<T>>,
    endpoint: &'static str,
    connection_index: u8,
    event_kind: &'static str,
    event_reason: &'static str,
) -> bool {
    if res.is_err() {
        LIFECYCLE_AUDIT_DROPS.fetch_add(1, Ordering::AcqRel);
    }
    record_audit_try_send(
        &LIFECYCLE_AUDIT_DROP_LATCH,
        res,
        "live_feed_lifecycle",
        endpoint,
        connection_index,
        event_kind,
        event_reason,
    )
}

/// Compact edge-latched helper wired into `try_emit_subscription_audit`.
pub(crate) fn record_subscription_audit_try_send<T>(
    res: Result<(), TrySendError<T>>,
    metric_reason: &'static str,
    endpoint: &'static str,
    connection_index: u8,
    event_kind: &'static str,
    event_reason: &'static str,
) -> bool {
    record_audit_try_send(
        &SUBSCRIPTION_AUDIT_DROP_LATCH,
        res,
        metric_reason,
        endpoint,
        connection_index,
        event_kind,
        event_reason,
    )
}

/// One-line producer wrapper for `WalRingSink::on_lifecycle_detail`.
pub(crate) fn try_send_lifecycle_audit(
    tx: &tokio::sync::mpsc::Sender<super::pool_supervisor::WsLifecycleEvent>,
    event: super::pool_supervisor::WsLifecycleEvent,
) -> bool {
    let (ep, idx, kind, reason) = (
        event.endpoint.as_str(),
        event.connection_index,
        event.kind.as_str(),
        event.reason,
    );
    record_lifecycle_audit_try_send(tx.try_send(event), ep, idx, kind, reason)
}

/// One-line producer wrapper for `try_emit_subscription_audit`.
pub(crate) fn try_send_subscription_audit(
    tx: &tokio::sync::mpsc::Sender<super::pool_supervisor::WsSubscriptionAuditEvent>,
    event: super::pool_supervisor::WsSubscriptionAuditEvent,
) -> bool {
    let (ep, idx, kind, reason) = (
        event.endpoint.as_str(),
        event.connection_index,
        event.kind.as_str(),
        event.reason,
    );
    record_subscription_audit_try_send(
        tx.try_send(event),
        super::pool_supervisor::SUBSCRIPTION_AUDIT_DROP_REASON,
        ep,
        idx,
        kind,
        reason,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct LogSink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogSink {
        fn text(&self) -> String {
            String::from_utf8_lossy(
                &self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .into_owned()
        }

        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let writer = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .finish();
            crate::test_support::keep_callsite_interest_shared();
            tracing::subscriber::set_default(subscriber)
        }
    }

    /// Serialises tests that inspect the process-wide static latches.
    static STATIC_LATCH_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_fresh_latch_is_healthy_and_a_success_on_it_is_not_a_recovery() {
        let latch = DropLatch::new();
        assert!(!latch.is_dropping());
        assert!(
            !latch.on_ok(),
            "a success with no open episode is routine, never a recovery line"
        );
        assert!(!latch.is_dropping());
    }

    #[test]
    fn the_first_drop_of_an_episode_is_the_only_loud_one() {
        let latch = DropLatch::new();
        assert!(latch.on_drop(), "rising edge — log this one");
        assert!(latch.is_dropping());
        for _ in 0..1_000 {
            assert!(
                !latch.on_drop(),
                "every later drop in the same episode is counted, not logged"
            );
        }
        assert!(latch.is_dropping());
    }

    #[test]
    fn a_success_closes_the_episode_exactly_once() {
        let latch = DropLatch::new();
        assert!(latch.on_drop());
        assert!(latch.on_ok(), "falling edge — the recovery line");
        assert!(!latch.is_dropping());
        assert!(!latch.on_ok(), "a second success is routine again");
    }

    #[test]
    fn the_latch_re_arms_so_a_second_episode_is_loud_again() {
        let latch = DropLatch::new();
        assert!(latch.on_drop());
        assert!(!latch.on_drop());
        assert!(latch.on_ok());
        assert!(
            latch.on_drop(),
            "after a recovery the NEXT drop is a new episode and must page again"
        );
        assert!(!latch.on_drop());
    }

    #[test]
    fn default_is_the_healthy_state() {
        let latch = DropLatch::default();
        assert!(!latch.is_dropping());
        assert!(latch.on_drop());
    }

    #[test]
    fn record_audit_try_send_logs_coded_error_on_rising_edge_and_info_on_recovery() {
        let sink = LogSink::default();
        let _guard = sink.install();
        let latch = DropLatch::new();

        // 1. Healthy delivery: silent, returns true.
        assert!(record_audit_try_send::<u8>(
            &latch,
            Ok(()),
            "live_feed_lifecycle",
            "main_feed",
            2,
            "connected",
            "initial"
        ));
        assert!(sink.text().is_empty(), "healthy Ok(()) must be silent");

        // 2. First drop (Full): emits ONE coded AUDIT-WS-01 error! line.
        assert!(!record_audit_try_send(
            &latch,
            Err(TrySendError::Full(1u8)),
            "live_feed_lifecycle",
            "main_feed",
            2,
            "disconnected",
            "tcp_reset"
        ));
        // Repeated drops (Full + Closed) inside the same episode: silent.
        for _ in 0..50 {
            assert!(!record_audit_try_send(
                &latch,
                Err(TrySendError::Full(2u8)),
                "live_feed_lifecycle",
                "main_feed",
                2,
                "disconnected",
                "tcp_reset"
            ));
        }
        assert!(!record_audit_try_send(
            &latch,
            Err(TrySendError::Closed(3u8)),
            "live_feed_lifecycle",
            "main_feed",
            2,
            "disconnected",
            "consumer_gone"
        ));

        let mid = sink.text();
        let errors_mid: Vec<&str> = mid
            .lines()
            .filter(|l| {
                l.contains("ERROR") && l.contains(ErrorCode::AuditWs01EventWriteFailed.code_str())
            })
            .collect();
        assert_eq!(
            errors_mid.len(),
            1,
            "exactly ONE rising-edge AUDIT-WS-01 error! per drop episode:\n{mid}"
        );
        assert!(
            errors_mid[0].contains("drop_kind=\"full\""),
            "{}",
            errors_mid[0]
        );
        assert!(
            !mid.contains("producer audit channel recovered"),
            "no recovery line before a success:\n{mid}"
        );

        // 3. Recovery (Ok(())): emits ONE info! recovery line; second Ok is silent.
        assert!(record_audit_try_send::<u8>(
            &latch,
            Ok(()),
            "live_feed_lifecycle",
            "main_feed",
            2,
            "connected",
            "recovered"
        ));
        assert!(record_audit_try_send::<u8>(
            &latch,
            Ok(()),
            "live_feed_lifecycle",
            "main_feed",
            2,
            "connected",
            "steady"
        ));
        let after_ok = sink.text();
        let recoveries: Vec<&str> = after_ok
            .lines()
            .filter(|l| l.contains("INFO") && l.contains("producer audit channel recovered"))
            .collect();
        assert_eq!(
            recoveries.len(),
            1,
            "exactly ONE falling-edge info! recovery line:\n{after_ok}"
        );

        // 4. Second episode after recovery (Closed): fires a fresh AUDIT-WS-01 error!.
        assert!(!record_audit_try_send(
            &latch,
            Err(TrySendError::Closed(4u8)),
            "subscription_change",
            "depth_200",
            12,
            "subscription_swapped",
            "applied"
        ));
        let final_out = sink.text();
        let all_errors: Vec<&str> = final_out
            .lines()
            .filter(|l| {
                l.contains("ERROR") && l.contains(ErrorCode::AuditWs01EventWriteFailed.code_str())
            })
            .collect();
        assert_eq!(
            all_errors.len(),
            2,
            "second episode after recovery must emit a second AUDIT-WS-01 error!:\n{final_out}"
        );
        assert!(
            all_errors[1].contains("drop_kind=\"closed\""),
            "{}",
            all_errors[1]
        );
    }

    struct ResetStaticLatches;

    impl Drop for ResetStaticLatches {
        fn drop(&mut self) {
            let _ = LIFECYCLE_AUDIT_DROP_LATCH.on_ok();
            let _ = SUBSCRIPTION_AUDIT_DROP_LATCH.on_ok();
        }
    }

    fn reset_static_latches() -> ResetStaticLatches {
        let _ = LIFECYCLE_AUDIT_DROP_LATCH.on_ok();
        let _ = SUBSCRIPTION_AUDIT_DROP_LATCH.on_ok();
        ResetStaticLatches
    }

    #[test]
    fn test_record_lifecycle_audit_try_send_edges_and_independence() {
        let _lock = STATIC_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = reset_static_latches();

        let sink = LogSink::default();
        let _guard = sink.install();

        // Trigger lifecycle drop episode — must NOT trip subscription latch.
        assert!(!record_lifecycle_audit_try_send(
            Err(TrySendError::Full(())),
            "main_feed",
            0,
            "disconnected",
            "full_test"
        ));
        assert!(LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());
        assert!(!SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());

        // Second drop in same episode is silent; recovery emits one info! line.
        assert!(!record_lifecycle_audit_try_send(
            Err(TrySendError::Full(())),
            "main_feed",
            0,
            "disconnected",
            "full_test_repeat"
        ));
        assert!(record_lifecycle_audit_try_send::<()>(
            Ok(()),
            "main_feed",
            0,
            "connected",
            "ok"
        ));
        assert!(!LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());

        let out = sink.text();
        let err_count = out
            .lines()
            .filter(|l| {
                l.contains("ERROR") && l.contains(ErrorCode::AuditWs01EventWriteFailed.code_str())
            })
            .count();
        let info_count = out
            .lines()
            .filter(|l| l.contains("INFO") && l.contains("producer audit channel recovered"))
            .count();
        assert_eq!(err_count, 1, "one rising-edge lifecycle error:\n{out}");
        assert_eq!(info_count, 1, "one falling-edge lifecycle recovery:\n{out}");
    }

    /// 2026-12-24: `feed_address_proof` reads this count, so every lost socket
    /// event must move it, repeats inside one episode included. Other tests of
    /// this crate may lose events too, so the check is "at least".
    #[test]
    fn test_lifecycle_audit_drops_counts_every_lost_event() {
        let _lock = STATIC_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = reset_static_latches();
        let before = lifecycle_audit_drops();
        for err in [TrySendError::Full(()), TrySendError::Closed(())] {
            let sent = record_lifecycle_audit_try_send(Err(err), "main_feed", 0, "x", "y");
            assert!(!sent);
        }
        assert!(lifecycle_audit_drops() >= before + 2);
    }

    #[test]
    fn test_record_subscription_audit_try_send_edges_and_independence() {
        let _lock = STATIC_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = reset_static_latches();

        let sink = LogSink::default();
        let _guard = sink.install();

        // Trigger subscription drop episode — must NOT trip lifecycle latch.
        assert!(!record_subscription_audit_try_send(
            Err(TrySendError::Closed(())),
            "subscription_change",
            "depth_20",
            5,
            "subscription_resubscribed",
            "applied"
        ));
        assert!(SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());
        assert!(!LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());

        // Repeated drop is silent; recovery emits one info! line.
        assert!(!record_subscription_audit_try_send(
            Err(TrySendError::Full(())),
            "subscription_change",
            "depth_20",
            5,
            "subscription_resubscribed",
            "applied_repeat"
        ));
        assert!(record_subscription_audit_try_send::<()>(
            Ok(()),
            "subscription_change",
            "depth_20",
            5,
            "subscription_resubscribed",
            "ok"
        ));
        assert!(!SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());

        let out = sink.text();
        let err_count = out
            .lines()
            .filter(|l| {
                l.contains("ERROR") && l.contains(ErrorCode::AuditWs01EventWriteFailed.code_str())
            })
            .count();
        let info_count = out
            .lines()
            .filter(|l| l.contains("INFO") && l.contains("producer audit channel recovered"))
            .count();
        assert_eq!(err_count, 1, "one rising-edge subscription error:\n{out}");
        assert_eq!(
            info_count, 1,
            "one falling-edge subscription recovery:\n{out}"
        );
    }

    #[test]
    fn test_try_send_lifecycle_audit_bounded_channel_and_pool_wiring() {
        let _lock = STATIC_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = reset_static_latches();

        let sink = LogSink::default();
        let _guard = sink.install();

        let (ltx, mut lrx) = tokio::sync::mpsc::channel(1);
        let levent = super::super::pool_supervisor::WsLifecycleEvent {
            endpoint: super::super::pool_budget::DhanEndpointType::MainFeed,
            connection_index: 1,
            kind: tickvault_common::ws_event_types::WsEventKind::Disconnected,
            reason: "tcp_reset",
            dhan_code: None,
            instruments_held: 100,
        };
        assert!(try_send_lifecycle_audit(&ltx, levent));
        assert!(!try_send_lifecycle_audit(&ltx, levent));
        assert!(LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());
        assert!(!SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());
        let _ = lrx.try_recv();
        assert!(try_send_lifecycle_audit(&ltx, levent));
        assert!(!LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());

        let out = sink.text();
        assert!(
            out.contains(ErrorCode::AuditWs01EventWriteFailed.code_str()),
            "rising edge must log AUDIT-WS-01:\n{out}"
        );
        assert!(
            out.contains("producer audit channel recovered"),
            "falling edge must log recovery:\n{out}"
        );

        let sup = include_str!("pool_supervisor.rs");
        let prod = sup.split("#[cfg(test)]").next().unwrap_or(sup);
        assert!(
            prod.contains("try_send_lifecycle_audit("),
            "WalRingSink::on_lifecycle_detail must delegate to try_send_lifecycle_audit"
        );
    }

    #[test]
    fn test_try_send_subscription_audit_bounded_channel_and_pool_wiring() {
        let _lock = STATIC_LATCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = reset_static_latches();

        let sink = LogSink::default();
        let _guard = sink.install();

        let (stx, mut srx) = tokio::sync::mpsc::channel(1);
        let sevent = super::super::pool_supervisor::WsSubscriptionAuditEvent {
            endpoint: super::super::pool_budget::DhanEndpointType::Depth200,
            connection_index: 12,
            kind: tickvault_common::ws_event_types::WsEventKind::OverflowParked,
            reason: "pool_overflow",
            dhan_code: Some(805),
            detail: tickvault_common::ws_event_types::WsSubscriptionDetail::default(),
        };
        assert!(try_send_subscription_audit(&stx, sevent));
        assert!(!try_send_subscription_audit(&stx, sevent));
        assert!(SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());
        assert!(!LIFECYCLE_AUDIT_DROP_LATCH.is_dropping());
        let _ = srx.try_recv();
        assert!(try_send_subscription_audit(&stx, sevent));
        assert!(!SUBSCRIPTION_AUDIT_DROP_LATCH.is_dropping());

        let out = sink.text();
        assert!(
            out.contains(ErrorCode::AuditWs01EventWriteFailed.code_str()),
            "rising edge must log AUDIT-WS-01:\n{out}"
        );
        assert!(
            out.contains("producer audit channel recovered"),
            "falling edge must log recovery:\n{out}"
        );

        let sup = include_str!("pool_supervisor.rs");
        let prod = sup.split("#[cfg(test)]").next().unwrap_or(sup);
        assert!(
            prod.contains("try_send_subscription_audit("),
            "try_emit_subscription_audit must delegate to try_send_subscription_audit"
        );
    }
}
