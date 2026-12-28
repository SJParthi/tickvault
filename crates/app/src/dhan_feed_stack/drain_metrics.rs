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

use chrono::NaiveDate;
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY};
use tickvault_common::types::ExchangeSegment;

#[cfg(not(test))]
use super::SEGMENT_CLASS_COUNT;
use super::{
    DEAD_CLASS_METRIC, DEAD_CLASSES_GAUGE, MAIN_RECONNECT_RECOVERY_MAX_MS_GAUGE,
    PENDING_ROWS_GAUGE, SEALS_DROPPED_GAUGE, SEQ_REFUSED_GAUGE, WS_LAG_MAX_MS_GAUGE,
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
}
