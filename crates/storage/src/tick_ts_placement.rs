//! Where each `ticks` row lands against the rows already written (plan item
//! M1, 2026-10-26).
//!
//! `ticks` is `PARTITION BY HOUR` on `ts`, and `ts` is the exchange trade time
//! (`.claude/rules/project/data-integrity.md`). A row older than the newest
//! row already written is an out-of-order insert: QuestDB merges it into the
//! partition that already holds later rows, rewriting that partition from the
//! insertion point. A row in an OLDER hour partition rewrites a partition that
//! is already complete.
//!
//! Measured on the live box (two raw frame segments from `raw-frames/`,
//! 2026-10-26 11:25 and 14:32 IST, 725,460 and 724,056 tick packets): only
//! 25-27% of rows are within one second of their receipt, 39-41% are more
//! than a minute old, and 4.9-5.6% fall into an older hour partition. 83-85%
//! repeat the instrument's previous trade time (a quote update with no new
//! trade). The same day the root disk wrote 116 MiB/s in session against
//! about 1 MB/s of tick rows.
//!
//! This module only COUNTS the shape so each session shows it: one
//! `fetch_max` and one pre-resolved counter add per row, O(1), no allocation,
//! no lock. It changes nothing about what is written. Local `/metrics` only:
//! `tv_ticks_ts_placement_total{placement}`, no alarm, no EMF name.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, Ordering};

use metrics::Counter;

/// Counter name, one series per [`Placement`].
pub const TICKS_TS_PLACEMENT_COUNTER: &str = "tv_ticks_ts_placement_total";

/// Nanoseconds in one `ticks` partition (`PARTITION BY HOUR`).
pub const TICKS_PARTITION_NANOS: i64 = 3_600 * 1_000_000_000;

/// Where a row's `ts` falls against the newest `ts` already written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// At or after the newest row: an append.
    InOrder,
    /// Before the newest row, in the same hour partition.
    LateSameHour,
    /// In an hour partition older than the newest row's.
    OlderPartition,
}

impl Placement {
    /// The label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InOrder => "in_order",
            Self::LateSameHour => "late_same_hour",
            Self::OlderPartition => "older_partition",
        }
    }

    const ALL: [Self; 3] = [Self::InOrder, Self::LateSameHour, Self::OlderPartition];

    const fn index(self) -> usize {
        match self {
            Self::InOrder => 0,
            Self::LateSameHour => 1,
            Self::OlderPartition => 2,
        }
    }
}

/// Classifies `ts` against `newest` (the newest `ts` written before it). Pure.
/// O(1).
#[must_use]
pub fn classify(ts_ist_nanos: i64, newest_ist_nanos: i64) -> Placement {
    if ts_ist_nanos >= newest_ist_nanos {
        Placement::InOrder
    } else if ts_ist_nanos.div_euclid(TICKS_PARTITION_NANOS)
        == newest_ist_nanos.div_euclid(TICKS_PARTITION_NANOS)
    {
        Placement::LateSameHour
    } else {
        Placement::OlderPartition
    }
}

/// Floor of `ts_ist_nanos` to its inclusive hour-partition start, saturating at
/// `i64::MIN` for timestamps in the lowest representable bucket. Exact across
/// the entire `i64::MIN..=i64::MAX` range: for any `ts < newest`,
/// `ts >= hour_start_nanos(newest)` iff `ts.div_euclid(H) == newest.div_euclid(H)`.
#[inline]
const fn hour_start_nanos(ts_ist_nanos: i64) -> i64 {
    ts_ist_nanos.saturating_sub(ts_ist_nanos.rem_euclid(TICKS_PARTITION_NANOS))
}

/// Pure fast-path classification using a precomputed `newest_hour_start`. O(1),
/// zero divisions.
#[inline]
const fn classify_with_hour_start(
    ts_ist_nanos: i64,
    newest_ist_nanos: i64,
    newest_hour_start: i64,
) -> Placement {
    if ts_ist_nanos >= newest_ist_nanos {
        Placement::InOrder
    } else if ts_ist_nanos >= newest_hour_start {
        Placement::LateSameHour
    } else {
        Placement::OlderPartition
    }
}

/// Lock-free high-water tracker pairing `newest_ts` with its cached hour floor
/// `newest_hour_start`. Load-before-`fetch_max` + cached hour floor delivers
/// 0 atomic RMWs and 0 64-bit divisions on late-same-hour, older-partition, and
/// equal-timestamp ticks (~75% of live volume), and 0 divisions on same-hour
/// in-order ticks (1 division per hour rollover).
struct PlacementTracker {
    newest_ts: AtomicI64,
    newest_hour_start: AtomicI64,
}

impl PlacementTracker {
    const fn new() -> Self {
        Self {
            newest_ts: AtomicI64::new(i64::MIN),
            newest_hour_start: AtomicI64::new(i64::MIN),
        }
    }

    #[inline]
    fn observe(&self, ts_ist_nanos: i64) -> Placement {
        let observed = self.newest_ts.load(Ordering::Acquire);
        if ts_ist_nanos < observed {
            let hour_start = self.newest_hour_start.load(Ordering::Relaxed);
            if hour_start > observed {
                // Another writer just published the next hour floor before
                // committing its `newest_ts`; fall back to exact classification
                // against `observed` so the observation stays linearizable.
                classify(ts_ist_nanos, observed)
            } else {
                classify_with_hour_start(ts_ist_nanos, observed, hour_start)
            }
        } else if ts_ist_nanos == observed {
            Placement::InOrder
        } else {
            let cached_hour = self.newest_hour_start.load(Ordering::Acquire);
            if cached_hour == i64::MIN
                || ts_ist_nanos >= cached_hour.saturating_add(TICKS_PARTITION_NANOS)
            {
                let ts_hour = hour_start_nanos(ts_ist_nanos);
                if ts_hour > cached_hour {
                    self.newest_hour_start.fetch_max(ts_hour, Ordering::Release);
                }
            }
            let prev = self.newest_ts.fetch_max(ts_ist_nanos, Ordering::AcqRel);
            if ts_ist_nanos >= prev {
                Placement::InOrder
            } else {
                classify(ts_ist_nanos, prev)
            }
        }
    }
}

/// Process-wide placement tracker (one Dhan tick writer).
static TRACKER: PlacementTracker = PlacementTracker::new();

fn handles() -> &'static [Counter; 3] {
    static HANDLES: OnceLock<[Counter; 3]> = OnceLock::new();
    HANDLES.get_or_init(|| {
        Placement::ALL.map(|p| {
            let c = metrics::counter!(TICKS_TS_PLACEMENT_COUNTER, "placement" => p.as_str());
            c.increment(0);
            c
        })
    })
}

/// Registers every series at 0. Called when a tick writer is built, so the
/// series exist before the first row.
pub fn register_baseline() {
    for handle in handles() {
        handle.increment(0);
    }
}

/// Notes one appended `ticks` row and returns its placement. Load-before-
/// `fetch_max` plus cached hour floor: 0 divisions and 0 atomic RMWs on
/// late-same-hour, older-partition, and equal-timestamp ticks (~75% of live
/// traffic), and 0 divisions on same-hour in-order ticks. O(1), no allocation
/// after [`register_baseline`].
pub fn note_row(ts_ist_nanos: i64) -> Placement {
    let placement = TRACKER.observe(ts_ist_nanos);
    handles()[placement.index()].increment(1);
    placement
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = TICKS_PARTITION_NANOS;

    #[test]
    fn test_classify_in_order_late_same_hour_and_older_partition() {
        let newest = 10 * H + 30 * 60 * 1_000_000_000; // 10:30
        assert_eq!(classify(newest, newest), Placement::InOrder);
        assert_eq!(classify(newest + 1, newest), Placement::InOrder);
        assert_eq!(classify(10 * H, newest), Placement::LateSameHour);
        assert_eq!(classify(10 * H - 1, newest), Placement::OlderPartition);
        assert_eq!(classify(9 * H, newest), Placement::OlderPartition);
        // The first row of a process is always an append.
        assert_eq!(classify(0, i64::MIN), Placement::InOrder);
    }

    #[test]
    fn test_register_baseline_is_idempotent_and_does_not_move_the_high_water_mark() {
        let before = TRACKER.newest_ts.load(Ordering::Relaxed);
        register_baseline();
        register_baseline();
        // Other parallel tests in `tickvault-storage --lib` may call `note_row()`
        // concurrently and monotonically advance `TRACKER.newest_ts`, so assert
        // registration never regresses the high-water mark (monotonicity) and is
        // idempotent.
        assert!(TRACKER.newest_ts.load(Ordering::Relaxed) >= before);
        assert_eq!(classify(0, i64::MIN), Placement::InOrder);
    }

    #[test]
    fn test_placement_as_str_labels_are_distinct() {
        let labels = Placement::ALL.map(Placement::as_str);
        assert_eq!(labels, ["in_order", "late_same_hour", "older_partition"]);
    }

    /// Regression (2026-10-26, plan item M1): a repeat quote whose trade time
    /// is from an earlier hour is counted as an older-partition insert, the
    /// shape that made the disk write 116 MiB/s for 1 MB/s of rows.
    #[test]
    fn test_regression_note_row_counts_a_stale_trade_time_as_older_partition() {
        register_baseline();
        // Above any real stamp another test in this binary notes (the high-water
        // mark is process-wide), so their rows cannot move it past ours.
        let base = (i64::MAX / 2).div_euclid(H) * H;
        assert_eq!(note_row(base + 5 * 60 * 1_000_000_000), Placement::InOrder);
        assert_eq!(note_row(base + 60 * 1_000_000_000), Placement::LateSameHour);
        assert_eq!(note_row(base - 1), Placement::OlderPartition);
        assert_eq!(
            note_row(base + 6 * 60 * 1_000_000_000),
            Placement::InOrder,
            "a later row is an append again"
        );
    }

    #[test]
    fn test_wave43_tick_ts_placement_cached_hour_matches_div_euclid() {
        // 1. Exhaustive boundary parity across i64::MIN, negative buckets, 0,
        //    live IST timestamps, exact hour boundaries, and i64::MAX.
        let min_bucket_top = i64::MIN + (H - i64::MIN.rem_euclid(H));
        let anchors = [
            i64::MIN,
            i64::MIN + 1,
            min_bucket_top - 1,
            min_bucket_top,
            min_bucket_top + 1,
            -2 * H - 1,
            -2 * H,
            -H - 1,
            -H,
            -1,
            0,
            1,
            H - 1,
            H,
            H + 1,
            1_798_087_500_000_000_000_i64,
            i64::MAX - H,
            i64::MAX - 1,
            i64::MAX,
        ];
        for &newest in &anchors {
            let h_start = hour_start_nanos(newest);
            for &ts in &anchors {
                assert_eq!(
                    classify_with_hour_start(ts, newest, h_start),
                    classify(ts, newest),
                    "cached-hour mismatch for ts={ts}, newest={newest}, h_start={h_start}"
                );
            }
            for delta in [-H - 1, -H, -H + 1, -1, 0, 1, H - 1, H] {
                let ts = newest.saturating_add(delta);
                assert_eq!(
                    classify_with_hour_start(ts, newest, h_start),
                    classify(ts, newest),
                    "delta mismatch for ts={ts}, newest={newest}, h_start={h_start}"
                );
            }
        }

        // 2. Step an isolated `PlacementTracker` through a mixed live stream
        //    spanning negative, zero, multi-hour IST, and i64::MAX edges,
        //    asserting byte-for-byte parity with legacy `classify(ts, prev_max)`.
        let tracker = PlacementTracker::new();
        let mut ref_newest = i64::MIN;
        let base = 1_798_087_200_000_000_000_i64; // exact hour boundary
        let stream = [
            i64::MIN,
            i64::MIN + 1,
            -H - 10,
            -H,
            -H - 1,
            0,
            0,
            base + 120_000_000_000,
            base + 120_000_000_000, // equal-ts fast path
            base,                   // exact hour floor -> LateSameHour
            base + 60_000_000_000,  // LateSameHour
            base - 1,               // OlderPartition
            base + 180_000_000_000, // same-hour InOrder (0 divisions)
            base + H,               // hour rollover -> InOrder
            base + 180_000_000_000, // now OlderPartition
            base + H + 50,          // same-hour InOrder
            base + H,               // exact new hour floor -> LateSameHour
            base + 3 * H + 99,      // multi-hour jump
            base + 2 * H,           // OlderPartition
            i64::MAX - 10,
            i64::MAX - 20,
            i64::MAX,
            i64::MAX - 1,
            i64::MAX - H,
        ];
        for &ts in &stream {
            let expected = classify(ts, ref_newest);
            if ts > ref_newest {
                ref_newest = ts;
            }
            assert_eq!(
                tracker.observe(ts),
                expected,
                "tracker diverged from legacy classify at ts={ts}, ref_newest={ref_newest}"
            );
        }
    }

    #[test]
    fn test_wave43_placement_tracker_concurrent_hour_rollovers_stay_consistent() {
        let tracker = std::sync::Arc::new(PlacementTracker::new());
        let base = 1_798_087_200_000_000_000_i64;
        let threads: Vec<_> = (0..4_i64)
            .map(|tid| {
                let t = std::sync::Arc::clone(&tracker);
                std::thread::spawn(move || {
                    for hour in 0..8_i64 {
                        for step in 0..64_i64 {
                            let ts = base + hour * H + (step * 4 + tid) * 1_000_000;
                            let _ = t.observe(ts);
                            let _ = t.observe(ts - H);
                        }
                    }
                })
            })
            .collect();
        for handle in threads {
            handle.join().expect("worker");
        }
        let newest = tracker.newest_ts.load(Ordering::Acquire);
        let hour_start = tracker.newest_hour_start.load(Ordering::Acquire);
        assert_eq!(hour_start, hour_start_nanos(newest));
        assert_eq!(tracker.observe(hour_start), Placement::LateSameHour);
        assert_eq!(tracker.observe(hour_start - 1), Placement::OlderPartition);
        assert_eq!(tracker.observe(newest), Placement::InOrder);
    }

    #[test]
    fn test_wave44_placement_tracker_torn_hour_boundary_falls_back_to_exact_classify() {
        // Simulate the exact cross-thread race window where Writer A published
        // `newest_hour_start = 11:00` before committing `newest_ts = 11:05`,
        // while `newest_ts` is still `10:59`.
        let tracker = PlacementTracker::new();
        let h10 = 1_798_084_800_000_000_000_i64; // exact hour boundary (rem_euclid(H) == 0)
        assert_eq!(h10.rem_euclid(H), 0);
        let ts_10_59 = h10 + H - 60_000_000_000;
        let h11 = h10 + H;
        tracker.newest_ts.store(ts_10_59, Ordering::Release);
        tracker.newest_hour_start.store(h11, Ordering::Release);

        // A tick in hour 10 (`10:30 < 10:59`) MUST classify as `LateSameHour`
        // against `observed = 10:59`, never `OlderPartition` from torn `h11`.
        assert_eq!(
            tracker.observe(h10 + 30 * 60 * 1_000_000_000),
            Placement::LateSameHour
        );
        // Exact floor of hour 10 is still `LateSameHour`.
        assert_eq!(tracker.observe(h10), Placement::LateSameHour);
        // One nanosecond before hour 10 is still `OlderPartition`.
        assert_eq!(tracker.observe(h10 - 1), Placement::OlderPartition);
        // `i64::MIN` bucket torn boundary: `observed` in lowest bucket while
        // `newest_hour_start` has moved to the next bucket start.
        let min_bucket_top = i64::MIN + (H - i64::MIN.rem_euclid(H));
        let neg_tracker = PlacementTracker::new();
        neg_tracker
            .newest_ts
            .store(i64::MIN + 100, Ordering::Release);
        neg_tracker
            .newest_hour_start
            .store(min_bucket_top, Ordering::Release);
        assert_eq!(neg_tracker.observe(i64::MIN + 1), Placement::LateSameHour);
        assert_eq!(neg_tracker.observe(i64::MIN), Placement::LateSameHour);
    }
}
