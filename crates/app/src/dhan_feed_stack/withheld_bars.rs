//! What a mid-day restart costs in candles, said in the log (audit
//! 2026-12-24).
//!
//! After a mid-session start the candle fold holds back every bar that began
//! before its instrument was being received, rather than store it short. Each
//! one was counted (`tv_candle_refold_partial_suppressed_total`), and nothing
//! logged the live part: the hand-over line covers only what the replay held
//! back, before the first live bar. This reads the running total on the
//! drain's 30 s arm and writes one line as it doubles, then one with the day's
//! total after the last bars are sealed. A start before the open holds nothing
//! back and writes nothing. Log only: no page reads these lines. Honest limit:
//! on a Muhurat evening the day's line is already written, so bars held back
//! there show on the counter alone.

use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, TICK_PERSIST_END_SECS_OF_DAY_IST};
use tickvault_common::error_code::ErrorCode;
use tracing::warn;

use super::{CATCHUP_LATENESS_MARGIN_SECS, LiveIngest};

/// The day's line is written from here: the session end, the late-trade
/// margin, and two minutes for the closing seal to finish.
const DAY_TOTAL_AFTER_SECS_OF_DAY_IST: u32 =
    TICK_PERSIST_END_SECS_OF_DAY_IST + CATCHUP_LATENESS_MARGIN_SECS + 120;

/// One line to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    /// Bars held back so far today by this process, live.
    held_back: u64,
    /// `true` for the day's closing line.
    day_total: bool,
}

/// The read-out's memory: O(1), no allocation.
#[derive(Debug)]
pub(super) struct WithheldBars {
    /// The fold's total when this day's count began.
    base: u64,
    /// The count the last line carried.
    logged: u64,
    /// The day's closing line is done.
    day_closed: bool,
}

impl WithheldBars {
    /// Starts counting at the fold's present total, so the bars the hand-over
    /// line already reported are left out.
    pub(super) fn since(ingest: &LiveIngest) -> Self {
        Self::from_total(ingest.aggregator.withheld_bars_total())
    }

    const fn from_total(base: u64) -> Self {
        Self {
            base,
            logged: 0,
            day_closed: false,
        }
    }

    /// Reads the fold's total and writes a line when one is due. O(1), on the
    /// drain's 30 s arm.
    pub(super) fn observe(&mut self, ingest: &LiveIngest, now_millis: u64) {
        let ist_secs = i64::try_from(now_millis / 1_000)
            .unwrap_or(0)
            .saturating_add(IST_UTC_OFFSET_SECONDS_I64);
        let secs_of_day = u32::try_from(ist_secs.rem_euclid(86_400)).unwrap_or(0);
        let Some(line) = self.judge(ingest.aggregator.withheld_bars_total(), secs_of_day) else {
            return;
        };
        warn!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "candle_bars_withheld",
            held_back = line.held_back,
            day_total = line.day_total,
            "candle fold: bars held back because they began before this process was \
             receiving their instrument (a start during the session). They are missing \
             from the candle tables; the ticks received are all kept."
        );
    }

    /// The line due for `total` at IST `secs_of_day`, if any. Pure but for the
    /// memory above.
    fn judge(&mut self, total: u64, secs_of_day: u32) -> Option<Line> {
        if secs_of_day >= DAY_TOTAL_AFTER_SECS_OF_DAY_IST {
            if self.day_closed {
                return None;
            }
            self.day_closed = true;
            let held_back = total.saturating_sub(self.base);
            return (held_back > 0).then_some(Line {
                held_back,
                day_total: true,
            });
        }
        if self.day_closed {
            // A process still up the next morning: a new day's count.
            *self = Self::from_total(total);
        }
        let held_back = total.saturating_sub(self.base);
        if held_back == 0 || held_back < self.logged.saturating_mul(2) {
            return None;
        }
        self.logged = held_back;
        Some(Line {
            held_back,
            day_total: false,
        })
    }
}

#[cfg(test)]
mod tests {
    //! The drain's call is pinned with the 30 s arm's other calls, in
    //! `spawn_and_drain_wire_the_frame_silence_evidence`.
    use super::*;
    use tickvault_common::feed::Feed;
    use tickvault_storage::tick_persistence::TickWriter;

    const NOON: u32 = 12 * 3_600;

    #[test]
    fn test_regression_judge_reports_live_held_back_bars_as_they_double() {
        // 500 were reported at the hand-over.
        let mut w = WithheldBars::from_total(500);
        assert_eq!(w.judge(500, NOON), None, "nothing held back live yet");
        let mut lines = Vec::new();
        for total in 501..=1_500 {
            lines.extend(w.judge(total, NOON).map(|l| l.held_back));
        }
        assert_eq!(lines, [1, 2, 4, 8, 16, 32, 64, 128, 256, 512]);
        // The day's line carries the exact total, once.
        assert_eq!(
            w.judge(1_500, DAY_TOTAL_AFTER_SECS_OF_DAY_IST),
            Some(Line {
                held_back: 1_000,
                day_total: true
            })
        );
        assert_eq!(w.judge(1_600, DAY_TOTAL_AFTER_SECS_OF_DAY_IST + 30), None);
        // The next morning counts from there.
        assert_eq!(w.judge(1_600, NOON), None);
        assert_eq!(
            w.judge(1_601, NOON),
            Some(Line {
                held_back: 1,
                day_total: false
            })
        );
    }

    #[test]
    fn test_judge_a_clean_day_writes_nothing() {
        let mut w = WithheldBars::from_total(0);
        for secs in (0..86_400).step_by(30) {
            assert_eq!(w.judge(0, secs), None, "{secs}");
        }
    }

    #[test]
    fn test_observe_and_since_read_the_folds_own_total() {
        let ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
        let mut w = WithheldBars::since(&ingest);
        w.observe(&ingest, 1_779_321_600_000);
        assert_eq!((w.base, w.logged), (0, 0));
    }
}
