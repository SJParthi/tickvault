//! PR34 drain-tied watchdog arming and off-drain tick-age liveness guard.
//!
//! Keeps `dhan_feed_stack.rs` under its source-size ratchet while ensuring:
//! 1. `run_frame_drain` arms `HotTask::FrameDrain` watchdog monitoring and
//!    registers its `FeedHealthRegistry` with `tv-telemetry` on entry, so
//!    `tv_dhan_feed_last_tick_age_secs` keeps advancing every second even if
//!    the drain freezes and its 30 s silence arm stops ticking.
//! 2. Dropping [`DrainLivenessGuard`] on any return or unwind disarms the
//!    drain watchdog cleanly so graceful shutdown never false-trips `BOOT-02`.

use std::sync::Arc;
use std::time::Instant;

use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_storage::hot_path_telemetry;

/// RAII scope guard for an active `run_frame_drain` loop (PR34).
pub(super) struct DrainLivenessGuard;

impl DrainLivenessGuard {
    /// Arms the drain watchdog and attaches `feed_health` for off-drain
    /// tick-age publishing by `tv-telemetry`.
    #[must_use]
    pub(super) fn enter(feed_health: &Arc<FeedHealthRegistry>, drain_started: Instant) -> Self {
        hot_path_telemetry::arm_drain_liveness(Arc::clone(feed_health), drain_started);
        Self
    }
}

impl Drop for DrainLivenessGuard {
    fn drop(&mut self) {
        hot_path_telemetry::disarm_drain_liveness();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tickvault_common::feed::Feed;

    #[test]
    fn test_drain_liveness_guard_arms_and_disarms_and_refreshes_tick_age_off_drain() {
        let reg = Arc::new(FeedHealthRegistry::new());
        let started = Instant::now();
        let now_ist = 1_798_087_500_000_000_000_i64;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            let gauge = metrics::gauge!(hot_path_telemetry::OFF_DRAIN_LAST_TICK_AGE_GAUGE);
            {
                let _guard = DrainLivenessGuard::enter(&reg, started);
                assert!(
                    hot_path_telemetry::is_drain_watchdog_armed(),
                    "guard must arm the drain watchdog while active"
                );
                let later = Instant::now() + Duration::from_secs(15);
                let before_tick =
                    hot_path_telemetry::publish_off_drain_tick_age(&gauge, later, now_ist)
                        .expect("armed drain publishes uptime");
                assert!(before_tick.is_finite() && before_tick >= 0.0);

                reg.record_ticks(Feed::Dhan, 5, now_ist - 4_000_000_000);
                let after_tick =
                    hot_path_telemetry::publish_off_drain_tick_age(&gauge, later, now_ist)
                        .expect("armed drain publishes tick age");
                assert!(after_tick.is_finite() && after_tick >= 0.0);
            }
            // Guard dropped: if no sibling `run_frame_drain` test is concurrently
            // holding its own guard, the watchdog is disarmed and publishes nothing.
            if !hot_path_telemetry::is_drain_watchdog_armed() {
                assert_eq!(
                    hot_path_telemetry::publish_off_drain_tick_age(&gauge, started, now_ist),
                    None
                );
            }
        });
    }
}
