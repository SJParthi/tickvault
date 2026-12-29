//! Pre-resolved `OnceLock` metric handles and Choice B session-day helpers
//! for the `SCHED_FIFO` `tv-feed-drain` thread (Wave 49).
//!
//! Every gauge and counter touched by `publish_fold_depth` (every 1,024 frames)
//! and `run_frame_drain`'s 30 s `silence_timer` arm resolves its handle ONCE
//! via `OnceLock` in production (`#[cfg(not(test))]`), eliminating ~40 global
//! metrics-registry lookups on the real-time drain thread. Unit tests resolve
//! dynamically per call so `metrics::with_local_recorder` scopes never observe
//! stale `Noop` handles cached by earlier tests in the same binary.

#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use chrono::NaiveDate;
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{FRAME_SILENCE_WOULD_REDIAL_METRIC, SilenceBasis};

#[cfg(not(test))]
use super::SEGMENT_CLASS_COUNT;
use super::{
    CONN_FRAMES_GAUGE, CONN_TICK_AGE_GAUGE, DEAD_CLASS_METRIC, DEAD_CLASSES_GAUGE,
    MAIN_RECONNECT_RECOVERY_MAX_MS_GAUGE, PENDING_ROWS_GAUGE, PER_CONN_FRAMES,
    PER_CONN_LAST_TICK_MILLIS, SEALS_DROPPED_GAUGE, SEQ_REFUSED_GAUGE, WS_LAG_MAX_MS_GAUGE,
    connection_deliveries, connection_slot_label,
};

/// Active Choice B trading-session day number for Unix epoch `unix_secs`.
///
/// Shifts IST wall seconds back by
/// [`crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST`] (`07:30:00 IST` =
/// `27_000` s) before floor-dividing by `86_400`, matching every Choice B
/// daily scheduler:
/// - `00:00:00..07:29:59 D+1 IST` remains on session day `D` so late winter MCX
///   trades arriving during `00:00:00..00:02:59 D+1` (`mcx_midnight_grace`) fold
///   into Day `D`'s live aggregator state instead of firing `roll_trading_day()`
///   and UPSERT-overwriting Day `D`'s complete candles with partial bars.
/// - `07:30:00 D+1 IST` rolls cleanly to `D + 1` before the `08:30`/`09:00` open.
///
/// Pure, O(1), zero allocation.
#[must_use]
pub const fn trading_session_day_number_at(unix_secs: i64) -> i64 {
    let ist_secs = unix_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    ist_secs
        .saturating_sub(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST as i64)
        .div_euclid(SECONDS_PER_DAY as i64)
}

/// Active Choice B trading-session day number from the current wall clock.
#[must_use]
pub(super) fn trading_session_day_number_now() -> i64 {
    trading_session_day_number_at(chrono::Utc::now().timestamp())
}

/// Today's calendar date in IST from the wall clock, falling back to Unix epoch
/// only on an out-of-range system clock. O(1), zero allocation.
#[must_use]
pub(super) fn today_ist_date() -> NaiveDate {
    let ist_secs = chrono::Utc::now()
        .timestamp()
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    chrono::DateTime::from_timestamp(ist_secs, 0)
        .map_or_else(NaiveDate::default, |dt| dt.date_naive())
}

/// Today's Choice B MCX persist window end in IST seconds of day (exclusive).
#[cfg(test)]
#[must_use]
pub(super) fn today_mcx_persist_end_secs() -> u64 {
    u64::from(tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(today_ist_date()))
}

/// Publishes the 6 `publish_fold_depth` gauges through `OnceLock`-cached
/// handles (zero registry lookups after first publish in production).
#[inline]
pub(super) fn set_fold_depth(init_ring_dwell: impl FnOnce() -> metrics::Gauge, values: [f64; 6]) {
    let resolve = || {
        [
            metrics::gauge!(PENDING_ROWS_GAUGE),
            metrics::gauge!(SEALS_DROPPED_GAUGE),
            metrics::gauge!(SEQ_REFUSED_GAUGE),
            init_ring_dwell(),
            metrics::gauge!(WS_LAG_MAX_MS_GAUGE),
            metrics::gauge!(MAIN_RECONNECT_RECOVERY_MAX_MS_GAUGE),
        ]
    };
    #[cfg(not(test))]
    let handles = {
        static HANDLES: OnceLock<[metrics::Gauge; 6]> = OnceLock::new();
        HANDLES.get_or_init(resolve)
    };
    #[cfg(test)]
    let handles = resolve();
    for (gauge, value) in handles.iter().zip(values) {
        gauge.set(value);
    }
}

/// Publishes [`super::SILENCE_DETECTOR_REFUSED_GAUGE`] through a
/// `OnceLock`-cached handle.
#[inline]
pub(super) fn set_silence_detector_refused(init: impl FnOnce() -> metrics::Gauge, value: f64) {
    #[cfg(not(test))]
    let gauge = {
        static HANDLE: OnceLock<metrics::Gauge> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let gauge = init();
    gauge.set(value);
}

/// Publishes [`super::LAST_TICK_AGE_GAUGE`] through a `OnceLock`-cached handle.
#[inline]
pub(super) fn set_last_tick_age(init: impl FnOnce() -> metrics::Gauge, value: f64) {
    #[cfg(not(test))]
    let gauge = {
        static HANDLE: OnceLock<metrics::Gauge> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let gauge = init();
    gauge.set(value);
}

/// Publishes [`super::WORST_CONN_TICK_AGE_GAUGE`] through a `OnceLock`-cached
/// handle.
#[inline]
pub(super) fn set_worst_conn_tick_age(init: impl FnOnce() -> metrics::Gauge, value: f64) {
    #[cfg(not(test))]
    let gauge = {
        static HANDLE: OnceLock<metrics::Gauge> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let gauge = init();
    gauge.set(value);
}

/// Publishes [`super::RING_RESIDENT_PCT_GAUGE`] and the 3 per-pool
/// `tv_dhan_feed_ring_resident_pct_by_pool` gauges through `OnceLock`-cached
/// handles.
#[inline]
pub(super) fn set_ring_resident_pct(
    init_worst: impl FnOnce() -> metrics::Gauge,
    by_pool_name: &'static str,
    values: [f64; 4],
) {
    let resolve = || {
        [
            init_worst(),
            metrics::gauge!(by_pool_name, "pool" => "main_feed"),
            metrics::gauge!(by_pool_name, "pool" => "depth"),
            metrics::gauge!(by_pool_name, "pool" => "depth200"),
        ]
    };
    #[cfg(not(test))]
    let handles = {
        static HANDLES: OnceLock<[metrics::Gauge; 4]> = OnceLock::new();
        HANDLES.get_or_init(resolve)
    };
    #[cfg(test)]
    let handles = resolve();
    for (gauge, value) in handles.iter().zip(values) {
        gauge.set(value);
    }
}

/// Increments [`DEAD_CLASS_METRIC`] for `segment` using a lazily resolved
/// per-segment `OnceLock` handle so unused segment series are never registered
/// until they fire, and repeated episodes never re-probe the registry.
#[inline]
pub(super) fn inc_dead_class(segment_index: usize, segment: ExchangeSegment) {
    #[cfg(not(test))]
    {
        static HANDLES: [OnceLock<metrics::Counter>; SEGMENT_CLASS_COUNT] =
            [const { OnceLock::new() }; SEGMENT_CLASS_COUNT];
        if let Some(slot) = HANDLES.get(segment_index) {
            slot.get_or_init(
                || metrics::counter!(DEAD_CLASS_METRIC, "segment" => segment.as_str()),
            )
            .increment(1);
            return;
        }
    }
    #[cfg(test)]
    let _ = segment_index;
    metrics::counter!(DEAD_CLASS_METRIC, "segment" => segment.as_str()).increment(1);
}

/// Publishes [`DEAD_CLASSES_GAUGE`] through a `OnceLock`-cached handle.
#[inline]
pub(super) fn set_dead_classes(count: f64) {
    #[cfg(not(test))]
    let gauge = {
        static HANDLE: OnceLock<metrics::Gauge> = OnceLock::new();
        HANDLE.get_or_init(|| metrics::gauge!(DEAD_CLASSES_GAUGE))
    };
    #[cfg(test)]
    let gauge = metrics::gauge!(DEAD_CLASSES_GAUGE);
    gauge.set(count);
}

/// Increments [`FRAME_SILENCE_WOULD_REDIAL_METRIC`] for the depth-200
/// cross-feed shadow path using a `OnceLock`-cached handle in production
/// (`#[cfg(not(test))]`) and a dynamic lookup in unit tests.
#[inline]
pub(super) fn inc_depth200_cross_feed_would_redial() {
    let resolve = || {
        metrics::counter!(
            FRAME_SILENCE_WOULD_REDIAL_METRIC,
            "endpoint" => DhanEndpointType::Depth200.as_str(),
            "basis" => SilenceBasis::CrossFeed.as_str()
        )
    };
    #[cfg(not(test))]
    let counter = {
        static HANDLE: OnceLock<metrics::Counter> = OnceLock::new();
        HANDLE.get_or_init(resolve)
    };
    #[cfg(test)]
    let counter = resolve();
    counter.increment(1);
}

fn resolve_connection_delivery_handles() -> Box<[(usize, metrics::Gauge, metrics::Gauge)]> {
    // Registered for the slots `connection_deliveries` reports and no others:
    // the exporter renders a registered gauge even if it is never set, so a
    // handle for an undialled depth-account slot would put its row back on
    // the console as a "0 frames, never" socket.
    connection_deliveries(0)
        .into_iter()
        .map(|delivery| {
            let slot = delivery.connection_index;
            let endpoint = delivery.endpoint.as_str();
            (
                usize::from(slot),
                metrics::gauge!(
                    CONN_TICK_AGE_GAUGE,
                    "connection" => connection_slot_label(slot),
                    "endpoint" => endpoint
                ),
                metrics::gauge!(
                    CONN_FRAMES_GAUGE,
                    "connection" => connection_slot_label(slot),
                    "endpoint" => endpoint
                ),
            )
        })
        .collect()
}

/// Publishes [`CONN_TICK_AGE_GAUGE`] and [`CONN_FRAMES_GAUGE`] by reading
/// `last_ticks[slot]` and `frame_counts[slot]` in place through pre-resolved
/// `(slot, age_gauge, frames_gauge)` handles (zero `Vec<ConnectionDelivery>`
/// allocation on every 30 s tick).
#[inline]
fn publish_connection_deliveries_from(
    last_ticks: &[AtomicI64],
    frame_counts: &[AtomicU64],
    now_millis: i64,
) {
    #[cfg(not(test))]
    let handles: &[(usize, metrics::Gauge, metrics::Gauge)] = {
        static HANDLES: OnceLock<Box<[(usize, metrics::Gauge, metrics::Gauge)]>> = OnceLock::new();
        HANDLES.get_or_init(resolve_connection_delivery_handles)
    };
    #[cfg(test)]
    let handles = resolve_connection_delivery_handles();

    for (slot, age, frames) in handles.iter() {
        let (Some(last_atom), Some(frames_atom)) = (last_ticks.get(*slot), frame_counts.get(*slot))
        else {
            continue;
        };
        let last = last_atom.load(Ordering::Relaxed);
        let age_val = if last == 0 {
            -1.0
        } else {
            // saturating: a clock stepped backwards reads as 0 age, never
            // wraps into a gigantic one.
            let secs =
                u64::try_from(now_millis.saturating_sub(last).max(0) / 1_000).unwrap_or(u64::MAX);
            f64::from(u32::try_from(secs).unwrap_or(u32::MAX))
        };
        age.set(age_val);
        // APPROVED: a frame count rendered as a gauge; precision loss above
        // 2^53 frames is ~57 million sessions away.
        frames.set(frames_atom.load(Ordering::Relaxed) as f64);
    }
}

/// Publishes [`CONN_TICK_AGE_GAUGE`] and [`CONN_FRAMES_GAUGE`] for every
/// primary-account slot [`connection_deliveries`] reports, reading
/// [`PER_CONN_LAST_TICK_MILLIS`] and [`PER_CONN_FRAMES`] in place with zero
/// per-publish heap allocation.
#[inline]
pub(super) fn publish_connection_deliveries(now_millis: i64) {
    publish_connection_deliveries_from(&PER_CONN_LAST_TICK_MILLIS, &PER_CONN_FRAMES, now_millis);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn ist_unix(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
        let dt = NaiveDate::from_ymd_opt(y, m, d)
            .expect("valid date")
            .and_hms_opt(hh, mm, ss)
            .expect("valid hms");
        dt.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64
    }

    #[test]
    fn test_trading_session_day_number_at_defers_across_year_end_midnight_and_rolls_at_0730() {
        let day_d = trading_session_day_number_at(ist_unix(2026, 12, 31, 9, 0, 0));
        assert_eq!(
            trading_session_day_number_at(ist_unix(2026, 12, 31, 23, 58, 55)),
            day_d
        );
        assert_eq!(
            trading_session_day_number_at(ist_unix(2027, 1, 1, 0, 0, 1)),
            day_d,
            "00:00:01 D+1 must stay on Day D"
        );
        assert_eq!(
            trading_session_day_number_at(ist_unix(2027, 1, 1, 0, 2, 30)),
            day_d,
            "00:02:30 D+1 winter MCX grace must stay on Day D"
        );
        assert_eq!(
            trading_session_day_number_at(ist_unix(2027, 1, 1, 7, 29, 59)),
            day_d,
            "07:29:59 D+1 stays on Day D"
        );
        assert_eq!(
            trading_session_day_number_at(ist_unix(2027, 1, 1, 7, 30, 0)),
            day_d + 1,
            "07:30:00 D+1 rolls cleanly to Day D+1"
        );
    }

    #[test]
    fn test_drain_metrics_helpers_render_to_local_recorder() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let refused_gauge = super::super::SILENCE_DETECTOR_REFUSED_GAUGE;
        metrics::with_local_recorder(&recorder, || {
            set_silence_detector_refused(|| metrics::gauge!(refused_gauge), 3.0);
            set_dead_classes(1.0);
            inc_dead_class(0, ExchangeSegment::McxComm);
        });
        let rendered = handle.render();
        assert!(rendered.contains(&format!("{refused_gauge} 3")));
        assert!(rendered.contains(&format!("{DEAD_CLASSES_GAUGE} 1")));
        assert!(rendered.contains(&format!("{DEAD_CLASS_METRIC}{{segment=\"MCX_COMM\"}} 1")));
    }

    #[test]
    fn test_wave50_publish_connection_deliveries_matches_snapshot_and_cross_feed_shadow_counter() {
        use tickvault_core::websocket::pool_budget::{DhanAccount, MAX_TOTAL_DHAN_CONNECTIONS};

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let now_ms = 1_800_000_000_000_i64;
        let len = usize::from(MAX_TOTAL_DHAN_CONNECTIONS);
        let local_ticks: Vec<AtomicI64> = (0..len).map(|_| AtomicI64::new(0)).collect();
        let local_frames: Vec<AtomicU64> = (0..len).map(|_| AtomicU64::new(0)).collect();

        // Pick distinct primary-account slots to verify never-ticked (-1),
        // positive age (42s), and backwards-clock clamping (0s), plus frame counts.
        let snapshot_layout = connection_deliveries(now_ms);
        assert_eq!(snapshot_layout.len(), 16, "primary account has 16 slots");
        let slot_positive = usize::from(snapshot_layout[0].connection_index);
        let slot_backwards = usize::from(snapshot_layout[1].connection_index);
        let slot_never = usize::from(snapshot_layout[2].connection_index);
        local_ticks[slot_positive].store(now_ms - 42_500, Ordering::Relaxed);
        local_frames[slot_positive].store(1_234, Ordering::Relaxed);
        local_ticks[slot_backwards].store(now_ms + 9_000, Ordering::Relaxed);
        local_frames[slot_backwards].store(77, Ordering::Relaxed);
        // slot_never stays 0 (never ticked -> -1, 0 frames).
        // Depth-account slot (must NOT be rendered by publish_connection_deliveries).
        let depth_account_slot = DhanAccount::Depth.jitter_base(DhanEndpointType::Depth20);
        local_ticks[usize::from(depth_account_slot)].store(now_ms - 5_000, Ordering::Relaxed);
        local_frames[usize::from(depth_account_slot)].store(9_999, Ordering::Relaxed);

        metrics::with_local_recorder(&recorder, || {
            publish_connection_deliveries_from(&local_ticks, &local_frames, now_ms);
            inc_depth200_cross_feed_would_redial();
            inc_depth200_cross_feed_would_redial();
        });
        let rendered = handle.render();

        let find_value = |metric: &str, l1: &str, l2: &str| -> Option<String> {
            rendered.lines().find_map(|line| {
                if line.starts_with(metric) && line.contains(l1) && line.contains(l2) {
                    line.split_whitespace().last().map(str::to_owned)
                } else {
                    None
                }
            })
        };

        for (slot, want_age, want_frames) in [
            (slot_positive, "42", "1234"),
            (slot_backwards, "0", "77"),
            (slot_never, "-1", "0"),
        ] {
            let slot_u8 = u8::try_from(slot).expect("slot fits u8");
            let conn_lbl = format!("connection=\"{}\"", connection_slot_label(slot_u8));
            let ep_lbl = format!(
                "endpoint=\"{}\"",
                snapshot_layout
                    .iter()
                    .find(|d| d.connection_index == slot_u8)
                    .expect("primary slot")
                    .endpoint
                    .as_str()
            );
            assert_eq!(
                find_value(CONN_TICK_AGE_GAUGE, &conn_lbl, &ep_lbl).as_deref(),
                Some(want_age),
                "age mismatch for {conn_lbl} in:\n{rendered}"
            );
            assert_eq!(
                find_value(CONN_FRAMES_GAUGE, &conn_lbl, &ep_lbl).as_deref(),
                Some(want_frames),
                "frames mismatch for {conn_lbl} in:\n{rendered}"
            );
        }

        // Depth-account slot must never be registered or published.
        let depth_conn_lbl = format!(
            "connection=\"{}\"",
            connection_slot_label(depth_account_slot)
        );
        assert!(
            !rendered.contains(&depth_conn_lbl),
            "undialled depth-account slot must not be rendered:\n{rendered}"
        );

        // Cross-feed shadow counter emits exact endpoint + basis labels.
        let ep_d200 = format!("endpoint=\"{}\"", DhanEndpointType::Depth200.as_str());
        let basis_cf = format!("basis=\"{}\"", SilenceBasis::CrossFeed.as_str());
        assert_eq!(
            find_value(FRAME_SILENCE_WOULD_REDIAL_METRIC, &ep_d200, &basis_cf).as_deref(),
            Some("2"),
            "cross-feed shadow counter must increment twice:\n{rendered}"
        );

        // Process-global wrapper publishes all 16 primary slots cleanly.
        let global_recorder =
            metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let global_handle = global_recorder.handle();
        metrics::with_local_recorder(&global_recorder, || {
            publish_connection_deliveries(now_ms);
        });
        let global_rendered = global_handle.render();
        let age_series = global_rendered
            .lines()
            .filter(|l| l.starts_with(&format!("{CONN_TICK_AGE_GAUGE}{{")))
            .count();
        let frame_series = global_rendered
            .lines()
            .filter(|l| l.starts_with(&format!("{CONN_FRAMES_GAUGE}{{")))
            .count();
        assert_eq!(age_series, snapshot_layout.len());
        assert_eq!(frame_series, snapshot_layout.len());
    }
}
