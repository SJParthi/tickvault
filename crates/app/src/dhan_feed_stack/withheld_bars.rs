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

use chrono::NaiveDate;
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tracing::warn;

use super::{CATCHUP_LATENESS_MARGIN_SECS, LiveIngest};

/// Post-close grace added after persist end for the closing seal to finish.
const CLOSING_SEAL_GRACE_SECS: u32 = CATCHUP_LATENESS_MARGIN_SECS + 120;

/// Session-extended IST second of day at which [`WithheldBars`] writes the
/// day's closing total on `session_date` (Wave 49).
///
/// Mirrors `ingest_shed::seconds_left_in_capture_window_on`:
/// - Own-session special/drill day (`own_session_end == Some(own_end)`):
///   `own_end + CLOSING_SEAL_GRACE_SECS`.
/// - Regular Choice B trading day (`is_trading_day == true`, including a
///   dual-session weekday Muhurat): `mcx_persist_end_secs_of_day_ist(date)
///   .max(muhurat_end) + CLOSING_SEAL_GRACE_SECS` (`23:40:00 IST` = `85_200`
///   in US DST summer; `00:05:00 D+1 IST` = `86_700` session-extended in
///   winter), so MCX evening bars held back after a mid-evening restart stay
///   reportable instead of closing prematurely at `15:51` or `19:36 IST`.
/// - Non-trading Muhurat day with published hours:
///   `muhurat_end + CLOSING_SEAL_GRACE_SECS`.
/// - Non-trading Muhurat day with no published hours yet:
///   `MUHURAT_PERSIST_END_SECS_OF_DAY_IST + CLOSING_SEAL_GRACE_SECS` (`19:36 IST`).
/// - Other closed day / calendarless fallback:
///   `mcx_persist_end_secs_of_day_ist(date) + CLOSING_SEAL_GRACE_SECS`.
///
/// Pure, O(1), zero allocation.
#[must_use]
pub fn withheld_bars_day_total_after_secs_on(
    session_date: NaiveDate,
    is_trading_day: bool,
    muhurat_session: Option<(u32, u32)>,
    is_muhurat_day: bool,
    own_session_end: Option<u32>,
) -> u32 {
    let mcx_end =
        tickvault_common::market_hours::effective_session_persist_end_secs_ist(session_date);
    let base_end = if let Some(own_end) = own_session_end {
        own_end
    } else if is_trading_day {
        mcx_end.max(muhurat_session.map_or(0, |(_, e)| e))
    } else if let Some((_, m_end)) = muhurat_session {
        m_end
    } else if is_muhurat_day {
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST
    } else {
        mcx_end
    };
    base_end.saturating_add(CLOSING_SEAL_GRACE_SECS)
}

/// Resolves [`withheld_bars_day_total_after_secs_on`] against the installed
/// calendar for `session_date`. O(1), zero allocation.
fn day_total_after_secs_for_date(session_date: NaiveDate) -> u32 {
    let is_trading_day =
        tickvault_common::market_hours::installed_calendar_session_day(session_date)
            .is_none_or(|d| d.trading);
    let muhurat_session =
        tickvault_common::market_hours::installed_muhurat_session_secs(session_date);
    let is_muhurat_day =
        tickvault_common::market_hours::installed_calendar_says_muhurat(session_date)
            .unwrap_or(false);
    let ist_day = u32::try_from(
        session_date
            .signed_duration_since(NaiveDate::default())
            .num_days(),
    )
    .ok();
    let own_session_end = ist_day
        .and_then(tickvault_common::market_hours::own_session_on_ist_day)
        .map(|(_, end)| end);
    withheld_bars_day_total_after_secs_on(
        session_date,
        is_trading_day,
        muhurat_session,
        is_muhurat_day,
        own_session_end,
    )
}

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
        let date_ist = chrono::DateTime::from_timestamp(ist_secs, 0)
            .map_or_else(NaiveDate::default, |dt| dt.date_naive());
        // Choice B session day (rolls at 07:30 IST): `00:00..07:29 D+1` carries
        // session-extended seconds `86_400..113_399` on Day `D`, allowing winter
        // MCX's `00:05 D+1` (`86_700`) closing line to fire once and then reset
        // cleanly at `07:30 D+1`.
        let (session_date, session_secs) =
            crate::daily_archive_boot::archive_session_day(date_ist, secs_of_day);
        let day_total_after = day_total_after_secs_for_date(session_date);
        let Some(line) = self.judge(
            ingest.aggregator.withheld_bars_total(),
            session_secs,
            day_total_after,
        ) else {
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

    /// The line due for `total` at session-extended IST `session_secs` against
    /// `day_total_after_secs`, if any. Pure but for the memory above.
    fn judge(&mut self, total: u64, session_secs: u32, day_total_after_secs: u32) -> Option<Line> {
        if session_secs >= day_total_after_secs {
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
            // A process still up the next morning (at or after 07:30 IST): a new day's count.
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
    const EVENING_2100: u32 = 21 * 3_600;

    #[test]
    fn test_regression_judge_reports_live_held_back_bars_as_they_double() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let summer_cutoff = withheld_bars_day_total_after_secs_on(summer, true, None, false, None);
        assert_eq!(summer_cutoff, 23 * 3_600 + 40 * 60); // 23:40:00 IST

        // 500 were reported at the hand-over.
        let mut w = WithheldBars::from_total(500);
        assert_eq!(
            w.judge(500, NOON, summer_cutoff),
            None,
            "nothing held back live yet"
        );
        let mut lines = Vec::new();
        for total in 501..=1_500 {
            lines.extend(w.judge(total, NOON, summer_cutoff).map(|l| l.held_back));
        }
        assert_eq!(lines, [1, 2, 4, 8, 16, 32, 64, 128, 256, 512]);
        // MCX evening (21:00 IST) stays open and keeps reporting live doublings.
        assert_eq!(
            w.judge(1_524, EVENING_2100, summer_cutoff),
            Some(Line {
                held_back: 1_024,
                day_total: false
            })
        );
        // The day's line carries the exact total, once, after Choice B MCX close.
        assert_eq!(
            w.judge(1_524, summer_cutoff, summer_cutoff),
            Some(Line {
                held_back: 1_024,
                day_total: true
            })
        );
        assert_eq!(w.judge(1_600, summer_cutoff + 30, summer_cutoff), None);
        // The next morning counts from there.
        assert_eq!(w.judge(1_600, NOON, summer_cutoff), None);
        assert_eq!(
            w.judge(1_601, NOON, summer_cutoff),
            Some(Line {
                held_back: 1,
                day_total: false
            })
        );
    }

    #[test]
    fn test_winter_cutoff_spans_midnight_to_0005_and_resets_at_0730() {
        let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
        let winter_cutoff = withheld_bars_day_total_after_secs_on(winter, true, None, false, None);
        assert_eq!(winter_cutoff, 86_400 + 5 * 60); // 00:05:00 D+1 session-extended

        let mut w = WithheldBars::from_total(0);
        // 15:51 IST and 23:58 IST are still open (live MCX).
        assert_eq!(
            w.judge(1, 15 * 3_600 + 51 * 60, winter_cutoff),
            Some(Line {
                held_back: 1,
                day_total: false
            })
        );
        assert_eq!(
            w.judge(2, 23 * 3_600 + 58 * 60, winter_cutoff),
            Some(Line {
                held_back: 2,
                day_total: false
            })
        );
        // 00:02 D+1 (`86_520`) is still inside winter closing seal grace.
        assert_eq!(
            w.judge(4, 86_400 + 120, winter_cutoff),
            Some(Line {
                held_back: 4,
                day_total: false
            })
        );
        // 00:05 D+1 (`86_700`) closes the day once.
        assert_eq!(
            w.judge(4, winter_cutoff, winter_cutoff),
            Some(Line {
                held_back: 4,
                day_total: true
            })
        );
        assert_eq!(w.judge(5, 86_400 + 35 * 60, winter_cutoff), None);
        // 07:30 D+1 (`27_000`) begins the new session day.
        assert_eq!(
            w.judge(
                6,
                crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST,
                winter_cutoff
            ),
            Some(Line {
                held_back: 0,
                day_total: false
            })
            .filter(|l| l.held_back > 0)
        );
        assert_eq!(
            w.judge(
                7,
                crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST + 30,
                winter_cutoff
            ),
            Some(Line {
                held_back: 1,
                day_total: false
            })
        );
    }

    #[test]
    fn test_muhurat_and_own_session_cutoffs_are_preserved() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        // Non-trading Muhurat day with published evening or afternoon hours.
        assert_eq!(
            withheld_bars_day_total_after_secs_on(
                day,
                false,
                Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
                true,
                None
            ),
            19 * 3_600 + 30 * 60 + CLOSING_SEAL_GRACE_SECS
        );
        assert_eq!(
            withheld_bars_day_total_after_secs_on(
                day,
                false,
                Some((14 * 3_600 + 5 * 60, 15 * 3_600 + 40 * 60)),
                true,
                None
            ),
            15 * 3_600 + 40 * 60 + CLOSING_SEAL_GRACE_SECS
        );
        // Non-trading Muhurat day without published hours falls back to MUHURAT_PERSIST_END.
        assert_eq!(
            withheld_bars_day_total_after_secs_on(day, false, None, true, None),
            MUHURAT_PERSIST_END_SECS_OF_DAY_IST + CLOSING_SEAL_GRACE_SECS
        );
        // Dual-session weekday Muhurat (`is_trading_day = true`): stays open through MCX close.
        assert_eq!(
            withheld_bars_day_total_after_secs_on(
                day,
                true,
                Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
                true,
                None
            ),
            86_400 + 5 * 60
        );
        assert_eq!(
            withheld_bars_day_total_after_secs_on(
                summer,
                true,
                Some((23 * 3_600 + 50 * 60, 23 * 3_600 + 55 * 60)),
                true,
                None
            ),
            23 * 3_600 + 55 * 60 + CLOSING_SEAL_GRACE_SECS
        );
        // Own-session special/drill day wins over both trading-day and Muhurat flags.
        assert_eq!(
            withheld_bars_day_total_after_secs_on(
                day,
                true,
                Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
                true,
                Some(12 * 3_600 + 30 * 60)
            ),
            12 * 3_600 + 30 * 60 + CLOSING_SEAL_GRACE_SECS
        );
        // Plain closed holiday without Muhurat falls back to MCX persist end.
        assert_eq!(
            withheld_bars_day_total_after_secs_on(summer, false, None, false, None),
            23 * 3_600 + 40 * 60
        );
    }

    #[test]
    fn test_judge_a_clean_day_writes_nothing() {
        let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
        let cutoff = withheld_bars_day_total_after_secs_on(winter, true, None, false, None);
        let mut w = WithheldBars::from_total(0);
        for secs in (27_000..113_400).step_by(30) {
            assert_eq!(w.judge(0, secs, cutoff), None, "{secs}");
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
