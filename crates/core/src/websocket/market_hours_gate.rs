//! Off-hours WebSocket connect gate.
//!
//! **Directive:** Parthiban, 2026-04-24 — "inside market hours it should
//! never ever happen right dude". Pre-market Dhan's WebSocket servers
//! (`api-feed.dhan.co`, `api-order-update.dhan.co`, etc.) TCP-RST every
//! idle connection. Our reconnect loop then re-dials, Dhan RSTs again,
//! the cycle repeats for ~1.5 hours until 09:00 IST. This burns CPU,
//! bandwidth, and Telegram alerts for zero data, AND risks bleeding the
//! reconnect storm into market open where tick loss is unacceptable.
//!
//! The fix is to not connect at all until market open. This module
//! provides the async gate that every WebSocket entry-point must call
//! before opening its first TCP socket.
//!
//! # When this fires
//! - App boots at 06:00 IST → `defer_until_market_open_ist` sleeps ~3h
//!   until 09:00 IST, then returns. Main feed + order update sockets
//!   open at 09:00 with zero flap.
//! - App boots at 10:00 IST (inside market hours) → helper returns
//!   immediately. No behaviour change from the pre-2026-04-24 code.
//! - App boots at 16:00 IST (post-market) → helper sleeps until the
//!   next day's 09:00 IST. Same rationale — Dhan resets idle sockets
//!   post-market too.
//!
//! # Scope — does NOT replace existing reconnect throttling
//! This gate applies ONCE, at task start, before the first connect.
//! Once a connection is up and then drops mid-session, the existing
//! reconnect loops (in `connection.rs`, `order_update_connection.rs`,
//! `depth_connection.rs`) own the reconnect cadence. Their existing
//! 3-consecutive-failure off-hours give-up logic still fires.

use std::time::Duration;

use tracing::info;

use tickvault_common::market_hours::{
    is_trading_session_now, secs_until_next_trading_session_open_ist,
};

/// Metric name emitted when a WebSocket task defers its boot connect.
/// Label `ws_kind` carries one of `main_feed`, `order_update`, `depth_20`,
/// `depth_200` so Prometheus can attribute the defer to a specific
/// subsystem.
pub const WS_BOOT_DEFER_METRIC: &str = "tv_websocket_boot_connect_deferred_total";

/// Metric name emitted when the boot defer completes and the task is
/// released to open its first TCP socket.
pub const WS_BOOT_DEFER_RELEASED_METRIC: &str = "tv_websocket_boot_connect_defer_released_total";

/// Sleeps until the next NSE trading session open (skipping weekends & NSE
/// holidays when the trading calendar is installed, and waking for configured
/// Muhurat sessions) if the current wall clock is outside an active trading
/// session. Returns immediately when inside a trading session or when the test
/// override is set.
///
/// # Arguments
/// * `ws_kind` — short tag for logs + metric label (e.g. `"main_feed"`,
///   `"order_update"`). Must be `'static` so the tracing call site can
///   use it without allocation on the hot path.
/// * `task_label` — additional context for the log (e.g. connection
///   index, contract name). Can be empty.
///
/// # Behaviour
/// - In an active trading session → returns immediately, emits no log, no metric.
/// - Off hours / weekends / NSE holidays → logs `info!`, increments the defer
///   counter, sleeps the computed duration, increments the release counter, returns.
///
/// # Cancellation safety
/// The wait is a single `tokio::time::sleep`, which is cancel-safe.
/// Callers that want to cancel the defer (e.g. on graceful shutdown)
/// should race this future against their shutdown signal via
/// `tokio::select!`.
// TEST-EXEMPT: covered by defer_returns_immediately_during_market_hours, defer_sleeps_when_outside_market_hours, defer_is_cancel_safe_and_sleeps_expected_duration, and source-scanning regression guards below
pub async fn defer_until_market_open_ist(ws_kind: &'static str, task_label: &str) {
    if is_trading_session_now() {
        return;
    }

    let secs = secs_until_next_trading_session_open_ist();
    // secs == 0 would mean "in market hours", which the early return above
    // already handled. Defensive saturating addition so a bad clock never
    // produces a zero-length sleep that silently disables the gate.
    let sleep_secs = secs.max(1);

    info!(
        ws_kind,
        task_label,
        sleep_secs,
        "WebSocket boot connect deferred — outside active NSE trading session. \
         Pre/post-market, weekend, and holiday Dhan TCP-RSTs every idle socket, \
         so we wait until the next trading session open before opening any TCP connection."
    );
    metrics::counter!(WS_BOOT_DEFER_METRIC, "ws_kind" => ws_kind).increment(1);

    tokio::time::sleep(Duration::from_secs(sleep_secs)).await;

    info!(
        ws_kind,
        task_label,
        slept_secs = sleep_secs,
        "WebSocket boot connect gate released — trading session entered, proceeding to connect"
    );
    metrics::counter!(WS_BOOT_DEFER_RELEASED_METRIC, "ws_kind" => ws_kind).increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST;
    use tickvault_common::market_hours::{
        set_test_force_in_market_hours, set_test_force_outside_market_hours,
    };

    /// Serialises tests in this module that mutate the process-global
    /// `TEST_FORCE_IN_MARKET_HOURS` flag so parallel test threads cannot race.
    static FORCE_HOURS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct ForceInGuard;
    impl Drop for ForceInGuard {
        fn drop(&mut self) {
            set_test_force_in_market_hours(false);
        }
    }

    struct ForceOutsideGuard;
    impl Drop for ForceOutsideGuard {
        fn drop(&mut self) {
            set_test_force_outside_market_hours(false);
        }
    }

    /// When forced in-market, the helper must return immediately — verified
    /// by bounding the elapsed wall-clock time to well under one second.
    #[tokio::test]
    async fn defer_returns_immediately_during_market_hours() {
        let _lock = FORCE_HOURS_LOCK.lock().await;
        set_test_force_in_market_hours(true);
        let _guard = ForceInGuard;
        let start = std::time::Instant::now();
        defer_until_market_open_ist("test_kind", "test_label").await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "defer_until_market_open_ist must return immediately in market hours, \
             took {:?}",
            elapsed
        );
    }

    /// When forced outside market hours, the helper must sleep for the exact
    /// deterministic `secs_until_next_trading_session_open_ist()` duration
    /// (virtual time under `start_paused = true`), even if the global
    /// in-hours override is set concurrently.
    #[tokio::test(start_paused = true)]
    async fn defer_sleeps_when_outside_market_hours() {
        set_test_force_outside_market_hours(true);
        let _guard = ForceOutsideGuard;

        let start = tokio::time::Instant::now();
        defer_until_market_open_ist("test_kind", "off_hours").await;
        let elapsed = start.elapsed();
        assert_eq!(
            elapsed,
            Duration::from_secs(u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)),
            "defer_until_market_open_ist must sleep exact off-hours duration, took {:?}",
            elapsed
        );
    }

    /// Cancellation safety: racing `defer_until_market_open_ist` against a
    /// shutdown notification cancels cleanly without hanging or panicking.
    #[tokio::test(start_paused = true)]
    async fn defer_is_cancel_safe_against_shutdown() {
        set_test_force_outside_market_hours(true);
        let _guard = ForceOutsideGuard;

        let shutdown = tokio::sync::Notify::new();
        let start = tokio::time::Instant::now();
        let cancelled = tokio::select! {
            () = defer_until_market_open_ist("order_update", "cancel_test") => false,
            () = async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                shutdown.notify_one();
                shutdown.notified().await;
            } => true,
        };
        assert!(cancelled, "shutdown arm must preempt long off-hours defer");
        assert_eq!(start.elapsed(), Duration::from_secs(5));
    }

    /// Wave-32 RT1-02 regression guard: `defer_until_market_open_ist` MUST
    /// delegate to the trading-calendar-aware `is_trading_session_now` and
    /// `secs_until_next_trading_session_open_ist` helpers so weekends and NSE
    /// holidays never dial Dhan at 09:00 IST.
    #[test]
    fn regression_defer_gate_uses_trading_calendar_aware_helpers() {
        let src = include_str!("market_hours_gate.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            prod.contains("if is_trading_session_now()"),
            "defer_until_market_open_ist must gate on is_trading_session_now()"
        );
        assert!(
            prod.contains("secs_until_next_trading_session_open_ist()"),
            "defer_until_market_open_ist must sleep via secs_until_next_trading_session_open_ist()"
        );
        assert!(
            !prod.contains("is_within_market_hours_ist("),
            "defer_until_market_open_ist must NOT regress to calendar-blind is_within_market_hours_ist()"
        );
        assert!(
            !prod.contains("secs_until_next_market_open_ist("),
            "defer_until_market_open_ist must NOT regress to calendar-blind secs_until_next_market_open_ist()"
        );
    }

    /// The metric name constants must stay stable — Prometheus dashboards
    /// and alert rules reference them by literal string.
    #[test]
    fn metric_names_are_stable() {
        assert_eq!(
            WS_BOOT_DEFER_METRIC, "tv_websocket_boot_connect_deferred_total",
            "metric name MUST NOT change — Grafana dashboards reference it by literal"
        );
        assert_eq!(
            WS_BOOT_DEFER_RELEASED_METRIC, "tv_websocket_boot_connect_defer_released_total",
            "metric name MUST NOT change — Grafana dashboards reference it by literal"
        );
    }

    // PR-C2 (2026-07-13): `regression_main_feed_pool_wires_the_defer_gate`
    // retired — connection_pool.rs is DELETED with the Dhan live-WS lane
    // (operator retirement directive). The order-update guard below is the
    // surviving defer-gate ratchet.

    /// Regression guard: `order_update_connection::run_order_update_connection`
    /// MUST call the defer gate at task entry.
    #[test]
    fn regression_order_update_wires_the_defer_gate() {
        let src = include_str!("../../src/websocket/order_update_connection.rs");
        assert!(
            src.contains("market_hours_gate::defer_until_market_open_ist"),
            "order_update_connection.rs MUST call \
             crate::websocket::market_hours_gate::defer_until_market_open_ist \
             at the top of run_order_update_connection. Off-hours connect flap \
             regression guard."
        );
        assert!(
            src.contains("\"order_update\""),
            "order_update_connection.rs MUST tag the defer call with \
             ws_kind=\"order_update\"."
        );
    }
}
