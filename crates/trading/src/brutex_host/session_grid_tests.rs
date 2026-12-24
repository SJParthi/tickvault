//! The recipe's session: its checks, the candle grid, the candle-end schedule
//! and the live candle book on that grid.

// O(1) EXEMPT: begin — test module (compiled only under #[cfg(test)]).
use proptest::prelude::*;

use super::*;
use crate::brutex_host::InstrumentKey;
use crate::brutex_host::engine::Coverage;
use crate::brutex_host::live_candles::{ClosedBar, ClosedBars, LiveCandleBook, TradeVolume};
use crate::candles::tf_index::TfIndex;

const DAY: i64 = 20_594;
const MIDNIGHT: i64 = DAY * SECS_PER_DAY;
const OPEN: i64 = MIDNIGHT + 33_300;
const NS: i64 = 1_000_000_000;
/// brutex's tested sizes (`screen::TFS`), minutes, without 0 (day so far).
const TESTED: [u32; 9] = [1, 2, 3, 4, 5, 10, 15, 30, 60];

fn rules() -> SessionRules {
    serde_json::from_str(
        r#"{"open":"09:15:00","close":"15:30:00","last_own_order":"15:08:00",
            "square_off":"15:10:00","last_candle":"keep_short","min_coverage_bps":9000}"#,
    )
    .unwrap()
}

fn plan(last_candle: LastCandle) -> SessionPlan {
    SessionPlan {
        last_candle,
        ..rules().plan().unwrap()
    }
}

#[test]
fn test_plan_reads_the_block_and_refuses_what_it_cannot_honour() {
    let p = rules().plan().unwrap();
    assert_eq!((p.span.open_sod(), p.span.close_sod()), (33_300, 55_800));
    assert_eq!(p.span.len_secs(), 22_500);
    assert_eq!((p.last_own_order_sod, p.square_off_sod), (54_480, 54_600));
    let refused = |f: &dyn Fn(&mut SessionRules)| {
        let mut r = rules();
        f(&mut r);
        r.plan().is_err()
    };
    assert!(refused(&|r| r.open = "09:00:00".to_owned()), "other open");
    assert!(refused(&|r| r.close = "15:45:00".to_owned()), "other close");
    assert!(refused(&|r| r.square_off = "15:07:59".to_owned()), "order");
    assert!(
        refused(&|r| r.square_off = "15:30:00".to_owned()),
        "at close"
    );
    assert!(refused(&|r| r.last_own_order = "09:15:00".to_owned()));
    assert!(refused(&|r| r.last_own_order = "3:08 PM".to_owned()));
    assert!(refused(&|r| r.min_coverage_bps = 0));
    assert!(refused(&|r| r.min_coverage_bps = 10_001));
    // A field tickvault does not know is refused, never ignored.
    assert!(
        serde_json::from_str::<SessionRules>(
            r#"{"open":"09:15:00","close":"15:30:00","last_own_order":"15:08:00",
                "square_off":"15:10:00","last_candle":"keep_short","min_coverage_bps":9000,
                "lunch":"12:00:00"}"#
        )
        .is_err()
    );
}

#[test]
fn test_timeframe_secs_reads_whole_sizes_only() {
    assert_eq!(timeframe_secs("1m"), Some(60));
    assert_eq!(timeframe_secs("60m"), Some(3_600));
    assert_eq!(timeframe_secs("5s"), Some(5));
    assert_eq!(timeframe_secs("1h"), Some(3_600));
    for bad in [
        "",
        "m",
        "0m",
        "1",
        "1d",
        "-1m",
        "+1m",
        "1.5m",
        "99999999999m",
        "1M",
        "5é",
    ] {
        assert_eq!(timeframe_secs(bad), None, "{bad:?}");
    }
}

#[test]
fn test_grids_agree_only_where_the_midnight_grid_was_right() {
    let ok: Vec<u32> = TESTED.into_iter().filter(|m| grids_agree(m * 60)).collect();
    assert_eq!(ok, vec![1, 3, 5, 15]);
    assert!(grids_agree(1));
    assert!(!grids_agree(0));
}

/// The session grid is the stored candles' own grid for every stored size.
#[test]
fn test_candle_at_starts_where_the_stored_candles_start() {
    let span = plan(LastCandle::KeepShort).span;
    for tf in TfIndex::ALL {
        let size = tf.seconds_per_bucket();
        for sod in (33_300..55_800).step_by(7) {
            let secs = MIDNIGHT + sod;
            let (start, end) = span.candle_at(secs, size).unwrap();
            assert_eq!(
                start,
                i64::from(tf.bucket_start(u32::try_from(secs).unwrap())),
                "{size} s at {sod}"
            );
            assert!(start <= secs && secs < end && end <= MIDNIGHT + 55_800);
        }
    }
    assert_eq!(span.candle_at(OPEN - 1, 60), None);
    assert_eq!(span.candle_at(MIDNIGHT + 55_800, 60), None);
    assert_eq!(span.candle_at(OPEN, 0), None);
    assert_eq!(SessionSpan::new(10, 10), None);
    assert_eq!(SessionSpan::new(-1, 10), None);
    assert_eq!(SessionSpan::new(0, 86_401), None);
}

fn all_ends(mut s: CandleEndSchedule) -> Vec<DueEnd> {
    let mut v = Vec::new();
    while let Some(d) = s.pop() {
        v.push(d);
    }
    assert_eq!(s.next_end(), i64::MAX);
    assert_eq!(s.peek(), None);
    v
}

#[test]
fn test_schedule_new_pop_peek_next_end_ring_the_hour_at_1015_and_the_short_last_candle() {
    let hour = |last| {
        let s = CandleEndSchedule::new(plan(last), &[3_600], DAY, MIDNIGHT).unwrap();
        assert_eq!(s.next_end(), OPEN + 3_600, "10:15, not 10:00");
        assert_eq!(s.peek().unwrap().start_ist_secs, OPEN);
        all_ends(s)
            .iter()
            .map(|d| d.end_ist_secs - OPEN)
            .collect::<Vec<_>>()
    };
    let six: Vec<i64> = (1..=6).map(|k| k * 3_600).collect();
    assert_eq!(hour(LastCandle::Drop), six);
    let mut seven = six;
    seven.push(22_500);
    assert_eq!(hour(LastCandle::KeepShort), seven);
    // A mid-session start: only what is not over yet.
    let s = CandleEndSchedule::new(plan(LastCandle::Drop), &[60, 300], DAY, OPEN + 300).unwrap();
    assert_eq!(s.next_end(), OPEN + 360);
    // After the close, or on another day, nothing.
    for after in [MIDNIGHT + 55_800, MIDNIGHT + SECS_PER_DAY + 40_000] {
        let s = CandleEndSchedule::new(plan(LastCandle::KeepShort), &[60], DAY, after).unwrap();
        assert_eq!(s.next_end(), i64::MAX);
    }
    let bad = |sizes: &[u32]| {
        CandleEndSchedule::new(plan(LastCandle::Drop), sizes, DAY, MIDNIGHT).is_err()
    };
    assert!(bad(&[]) && bad(&[0]) && bad(&[22_501]) && bad(&[60; 256]));
}

/// brutex's `common_feat` fold rule, written straight from its documentation:
/// candle `k` covers `[open + k·size, open + (k+1)·size)`, cut at the session
/// end; a print outside the session is refused.
fn reference(prints: &[(i64, f64, u64)], size: i64) -> Vec<(i64, i64, f64, f64, f64, f64, u64)> {
    let mut out: Vec<(i64, i64, f64, f64, f64, f64, u64)> = Vec::new();
    for &(t, px, vol) in prints {
        if !(OPEN..MIDNIGHT + 55_800).contains(&t) {
            continue;
        }
        let start = OPEN + (t - OPEN) / size * size;
        match out.last_mut() {
            Some(c) if c.0 == start => {
                c.3 = c.3.max(px);
                c.4 = c.4.min(px);
                c.5 = px;
                c.6 += vol;
            }
            _ => out.push((
                start,
                (start + size).min(MIDNIGHT + 55_800),
                px,
                px,
                px,
                px,
                vol,
            )),
        }
    }
    out
}

fn as_tuple(b: &ClosedBar) -> (i64, i64, f64, f64, f64, f64, u64) {
    (
        b.bucket_open_secs,
        b.bucket_end_secs,
        b.open,
        b.high,
        b.low,
        b.close,
        b.volume,
    )
}

fn key() -> InstrumentKey {
    InstrumentKey {
        security_id: 49_081,
        exchange_segment: 2,
    }
}

/// Folds `prints` through the book, a clock reading after each, then past the
/// close; the closed bars per frame.
fn book_bars(prints: &[(i64, f64, u64)], sizes: &[u32]) -> Vec<Vec<ClosedBar>> {
    let span = plan(LastCandle::KeepShort).span;
    let mut book = LiveCandleBook::configure_in_session(&[key()], sizes, span).unwrap();
    let mut out = ClosedBars::with_capacity(100_000);
    for &(t, px, vol) in prints {
        let volume = TradeVolume {
            delta: vol,
            first_session_delta: vol,
            ..TradeVolume::default()
        };
        book.on_clock((t - 1) * NS, &mut out);
        book.on_trade(
            key(),
            u32::try_from(t).unwrap(),
            t * NS,
            px,
            volume,
            &mut out,
        );
    }
    book.on_clock((MIDNIGHT + SECS_PER_DAY) * NS, &mut out);
    assert_eq!(out.overflowed(), 0);
    assert!(book.counters().late.iter().all(|l| *l == 0));
    (0..sizes.len())
        .map(|fi| {
            out.bars()
                .iter()
                .filter(|b| usize::from(b.frame_index) == fi)
                .copied()
                .collect()
        })
        .collect()
}

/// The hour is 09:15-10:15, a pre-open or after-close print is in no strategy
/// candle, and the 1 s frame still sees the after-close print.
#[test]
fn test_configure_in_session_cuts_from_the_open_and_keeps_the_second_whole_day() {
    let prints = [
        (OPEN - 60, 90.0, 5),
        (OPEN, 100.0, 1),
        (OPEN + 2_700, 101.0, 2),
        (OPEN + 3_599, 99.0, 3),
        (OPEN + 3_600, 102.0, 4),
        (MIDNIGHT + 55_799, 103.0, 6),
        (MIDNIGHT + 55_805, 200.0, 7),
    ];
    let bars = book_bars(&prints, &[1, 3_600]);
    let hours: Vec<_> = bars[1].iter().map(as_tuple).collect();
    assert_eq!(hours[0], (OPEN, OPEN + 3_600, 100.0, 101.0, 99.0, 99.0, 6));
    assert_eq!(hours.len(), 3);
    assert_eq!(
        hours[2],
        (
            OPEN + 21_600,
            MIDNIGHT + 55_800,
            103.0,
            103.0,
            103.0,
            103.0,
            6
        ),
        "15:15-15:30, cut at the close"
    );
    assert_eq!(bars[0].len(), prints.len());
}

/// Anything lost lowers the figure, a gap zeroes it, and it never overflows.
#[test]
fn test_trusted_bps_never_reads_high() {
    let full = Coverage {
        expected: 200,
        ..Coverage::default()
    };
    // Nobody traded, but everybody was heard: the list can be trusted.
    assert_eq!(full.trusted_bps(), 10_000);
    let lossy = Coverage {
        unheard: 1,
        heard_late: 1,
        volume_unknown: 1,
        late_ticks: 1,
        ..full
    };
    assert_eq!(lossy.trusted_bps(), 9_800);
    assert_eq!(Coverage { gap: true, ..full }.trusted_bps(), 0);
    assert_eq!(Coverage::default().trusted_bps(), 0);
    let swamped = Coverage {
        late_ticks: u32::MAX,
        ..full
    };
    assert_eq!(swamped.trusted_bps(), 0);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Every tested size, over random days with quiet stretches, equals
    /// brutex's fold candle for candle: start, end, prices and volume.
    #[test]
    fn proptest_configure_in_session_equals_the_brutex_fold(
        steps in proptest::collection::vec((0i64..900, 1u32..5_000, 0u64..50), 1..200),
        first in -120i64..600,
    ) {
        let mut t = OPEN + first;
        let mut prints = Vec::new();
        for (gap, px, vol) in steps {
            t += gap;
            if t >= MIDNIGHT + SECS_PER_DAY {
                break;
            }
            prints.push((t, f64::from(px) / 20.0, vol));
        }
        prop_assume!(!prints.is_empty());
        let sizes: Vec<u32> = TESTED.iter().map(|m| m * 60).collect();
        let bars = book_bars(&prints, &sizes);
        for (fi, size) in sizes.iter().enumerate() {
            let got: Vec<_> = bars[fi].iter().map(as_tuple).collect();
            prop_assert_eq!(got, reference(&prints, i64::from(*size)), "{} s", size);
        }
    }

    /// Any size, any second of any day: inside the session exactly one candle
    /// holds it, it starts on the grid, is never longer than its size, and the
    /// next one starts where it ends; outside there is none.
    #[test]
    fn proptest_candle_at_cuts_the_session_with_no_gap_and_no_overlap(
        size in 1u32..30_000,
        sod in 0i64..SECS_PER_DAY,
        day in 0i64..40_000,
    ) {
        let span = plan(LastCandle::KeepShort).span;
        let midnight = day * SECS_PER_DAY;
        let secs = midnight + sod;
        let Some((start, end)) = span.candle_at(secs, size) else {
            prop_assert!(!(33_300..55_800).contains(&sod));
            return Ok(());
        };
        let size = i64::from(size);
        prop_assert!((33_300..55_800).contains(&sod));
        prop_assert!(start <= secs && secs < end && end - start <= size);
        prop_assert_eq!((start - midnight - 33_300) % size, 0);
        let short = end - start < size;
        prop_assert!(!short || end == midnight + 55_800, "only the last is short");
        let next = span.candle_at(end, u32::try_from(size).unwrap());
        prop_assert_eq!(next.map(|n| n.0), (end < midnight + 55_800).then_some(end));
    }

    /// The schedule gives every grid end once, in (end, timeframe) order, each
    /// the end of the candle that holds its start.
    #[test]
    fn proptest_schedule_pop_is_complete_and_ordered(
        minutes in proptest::sample::subsequence(TESTED.to_vec(), 1..=9),
        after in 0i64..86_400,
        keep in any::<bool>(),
    ) {
        let last = if keep { LastCandle::KeepShort } else { LastCandle::Drop };
        let p = plan(last);
        let sizes: Vec<u32> = minutes.iter().map(|m| m * 60).collect();
        let got = all_ends(CandleEndSchedule::new(p, &sizes, DAY, MIDNIGHT + after).unwrap());
        let ordered = got.windows(2).all(|w| {
            (w[0].end_ist_secs, w[0].timeframe) < (w[1].end_ist_secs, w[1].timeframe)
        });
        prop_assert!(ordered, "{:?}", got);
        let mut want = 0usize;
        for (i, &size) in sizes.iter().enumerate() {
            let s = i64::from(size);
            let mut start = OPEN;
            while start < MIDNIGHT + 55_800 {
                let end = (start + s).min(MIDNIGHT + 55_800);
                if end > MIDNIGHT + after && (keep || end - start == s) {
                    want += 1;
                    let due = DueEnd {
                        timeframe: u8::try_from(i).unwrap(),
                        start_ist_secs: start,
                        end_ist_secs: end,
                    };
                    prop_assert!(got.contains(&due));
                }
                start += s;
            }
        }
        prop_assert_eq!(got.len(), want);
    }
}
// O(1) EXEMPT: end
