//! When a WAL replay paces itself on the writer threads (audit R1,
//! 2026-10-03), made calendar-aware (2026-11-15 audit, live-5).
//!
//! Inside the 09:00 to 15:40 IST capture window the replay runs unpaced: it
//! runs before the sockets dial, so a wait there is live data nobody
//! receives. That reason holds only on a session day. On Saturday 14 Nov
//! 2026 four deploy boots started the box at about 14:23 IST; the boot refold
//! ran unpaced, the writer fell behind, 864,000 rows were rescued to a spill
//! file with 576 coded ERROR lines, and each short-lived process re-posted
//! the same 230 MB spill file and left one more waiting WAL segment. On a
//! weekend or NSE holiday there is no live data to protect, so the replay is
//! paced there with the full catch-up budget, as after the close.
//!
//! The caller passes whether today is a session day. Production passes the
//! trading calendar's verdict, or `true` when no calendar is installed, so a
//! box with no calendar behaves exactly as before. A Muhurat date is an NSE
//! holiday in the calendar, so its daytime replay is paced OUTSIDE the session.
//!
//! 2026-12-24 audit: inside the published Muhurat session there IS live data,
//! daytime (8 Nov 2026 ran 14:05 to 15:40) or evening, and a restart there was
//! paced for up to 300 s, and in the evening drained the backlog for another
//! 300 s, before the sockets dialled. The session now gets the same rules as a
//! trading day's: unpaced and on the short budget inside it, and stopping two
//! minutes before it opens ([`budget_near_muhurat`]). A Muhurat date with no
//! published times keeps the holiday rules.
//!
//! Honest limit: the repeated spill re-post and the WAL segment each
//! short-lived deploy boot leaves are about short process lifetimes; this
//! does not address them. Pure, O(1), no allocation.

use std::time::{Duration, Instant};

use chrono::NaiveDate;
use tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST;

use super::{
    WAL_CATCHUP_BUDGET_SECS, WAL_CATCHUP_IN_SESSION_BUDGET_SECS,
    WAL_CATCHUP_PREOPEN_STOP_SECS_OF_DAY_IST,
};

/// Today's published Muhurat session as `(start, end)` IST seconds of day, or
/// `None` on every other day. One calendar probe, cold.
pub(super) fn muhurat_today() -> Option<(u32, u32)> {
    let ist_secs = chrono::Utc::now().timestamp().saturating_add(i64::from(
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
    ));
    let date = chrono::DateTime::from_timestamp(ist_secs, 0)?.date_naive();
    tickvault_common::market_hours::installed_muhurat_session_secs(date)
}

/// `budget_secs` for a replay at `ist_secs_of_day`, cut short around a Muhurat
/// session: the in-session budget inside it, and before it only up to the same
/// two minutes ahead of the open as 08:58 is ahead of 09:00. Never raises a
/// budget; unchanged after the session and on a day without one. Pure, O(1).
#[must_use]
pub(super) fn budget_near_muhurat(
    budget_secs: u64,
    ist_secs_of_day: u64,
    session: Option<(u32, u32)>,
) -> u64 {
    let Some((start, end)) = session else {
        return budget_secs;
    };
    if ist_secs_of_day >= u64::from(end) {
        return budget_secs;
    }
    let lead = (TICK_PERSIST_START_SECS_OF_DAY_IST as u64)
        .saturating_sub(WAL_CATCHUP_PREOPEN_STOP_SECS_OF_DAY_IST);
    let until_stop = u64::from(start)
        .saturating_sub(lead)
        .saturating_sub(ist_secs_of_day);
    budget_secs.min(until_stop.max(WAL_CATCHUP_IN_SESSION_BUDGET_SECS))
}

/// Until when a replay started at `ist_secs_of_day` on `date` paces itself,
/// given whether today is a regular session day (`session_day`) and any
/// published `muhurat` session (Wave 49).
///
/// `None` (unpaced) inside the Choice B capture window
/// `[09:00, mcx_persist_end(date))` (`23:34` summer / `23:59` winter IST) on a
/// regular session day, and inside a published `muhurat` session. Inside the
/// window on any non-session day (weekend/holiday): the full catch-up budget.
/// Outside the window: `wal_catchup_budget_secs_on`. Both end before a Muhurat
/// session opens.
#[must_use]
pub fn wal_replay_pace_until_on(
    ist_secs_of_day: u64,
    now: Instant,
    date: NaiveDate,
    session_day: bool,
    muhurat: Option<(u32, u32)>,
) -> Option<Instant> {
    let start = u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
    let end =
        u64::from(tickvault_common::market_hours::effective_session_persist_end_secs_ist(date));
    let in_window = ist_secs_of_day >= start && ist_secs_of_day < end;
    let in_muhurat =
        muhurat.is_some_and(|(s, e)| (u64::from(s)..u64::from(e)).contains(&ist_secs_of_day));
    if (in_window && session_day) || in_muhurat {
        return None;
    }
    let budget = if in_window {
        WAL_CATCHUP_BUDGET_SECS
    } else {
        super::catchup_stop::wal_catchup_budget_secs_on(
            ist_secs_of_day,
            date,
            session_day,
            muhurat.is_some(),
        )
    };
    let budget = budget_near_muhurat(budget, ist_secs_of_day, muhurat);
    now.checked_add(Duration::from_secs(budget))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summer_date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer")
    }

    fn winter_date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 28).expect("winter")
    }

    /// Regression, 2026-12-24 audit: a crash restart inside a Muhurat session
    /// (a holiday or Sunday in the calendar) was paced and drained on holiday
    /// rules, so its sockets could dial minutes late. Bites: without the
    /// Muhurat arm both in-session cases return a deadline.
    #[test]
    fn test_regression_wal_replay_pace_until_on_is_unpaced_inside_a_muhurat_session() {
        let now = Instant::now();
        let day = winter_date();
        let hm = |h: u64, m: u64| h * 3_600 + m * 60;
        let afternoon = Some((14 * 3_600 + 5 * 60, 15 * 3_600 + 40 * 60));
        let evening = Some((18 * 3_600, 19 * 3_600 + 30 * 60));
        for (at, session) in [(hm(14, 30), afternoon), (hm(18, 20), evening)] {
            assert_eq!(wal_replay_pace_until_on(at, now, day, false, session), None);
        }
        // Before the session it stops two minutes ahead of the open; after it,
        // the usual budget.
        assert_eq!(
            wal_replay_pace_until_on(hm(14, 0), now, day, false, afternoon),
            Some(now + Duration::from_secs(180))
        );
        assert_eq!(
            wal_replay_pace_until_on(hm(19, 30), now, day, false, evening),
            Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
        );
    }

    #[test]
    fn test_budget_near_muhurat_only_ever_shortens() {
        let evening = Some((64_800, 70_200));
        assert_eq!(budget_near_muhurat(300, 66_000, evening), 20, "18:20");
        assert_eq!(budget_near_muhurat(300, 64_500, evening), 180, "17:55");
        assert_eq!(budget_near_muhurat(300, 64_799, evening), 20, "17:59:59");
        assert_eq!(budget_near_muhurat(300, 70_200, evening), 300, "19:30");
        assert_eq!(budget_near_muhurat(300, 66_000, None), 300);
        assert_eq!(budget_near_muhurat(10, 66_000, evening), 10, "never raised");
        for at in (0..86_400).step_by(60) {
            assert!(budget_near_muhurat(300, at, evening) <= 300);
        }
    }

    /// No calendar is installed in a unit test, so no day is a Muhurat day.
    #[test]
    fn test_muhurat_today_is_none_without_a_calendar() {
        assert_eq!(muhurat_today(), None);
    }

    /// Moved here from `dhan_feed_stack.rs` (2026-11-15), updated for Wave 49
    /// Choice B MCX evening: on a regular session day the entire `[09:00,
    /// mcx_persist_end(date))` window (including MCX evening) is unpaced, and
    /// outside it the catch-up budget applies.
    #[test]
    fn test_wal_replay_pace_until_on_is_none_inside_the_capture_window() {
        let now = Instant::now();
        let start = u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
        for day in [summer_date(), winter_date()] {
            let end =
                u64::from(tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(day));
            assert_eq!(
                wal_replay_pace_until_on(start, now, day, true, None),
                None,
                "09:00 is live"
            );
            assert_eq!(
                wal_replay_pace_until_on(15 * 3_600 + 53 * 60, now, day, true, None),
                None,
                "15:53 MCX evening is live"
            );
            assert_eq!(
                wal_replay_pace_until_on(21 * 3_600, now, day, true, None),
                None,
                "21:00 MCX evening is live"
            );
            assert_eq!(
                wal_replay_pace_until_on(end - 1, now, day, true, None),
                None
            );
            // After MCX persist close: the full catch-up budget.
            assert_eq!(
                wal_replay_pace_until_on(end, now, day, true, None),
                Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
            );
            // 08:30 pre-open: never past the 08:58 stop.
            let at_0830 = 8 * 3_600 + 30 * 60;
            let until =
                wal_replay_pace_until_on(at_0830, now, day, true, None).expect("pre-open is paced");
            assert!(
                until.duration_since(now).as_secs()
                    <= WAL_CATCHUP_PREOPEN_STOP_SECS_OF_DAY_IST.saturating_sub(at_0830)
            );
        }
    }

    /// 2026-11-15 audit (live-5): the Saturday 14 Nov 14:23 IST deploy boot
    /// refolded unpaced and rescued 864,000 rows to the spill file. On a day
    /// that is not a session day the window is paced with the full catch-up
    /// budget; a weekday 14:23 (and 21:00 MCX evening) is unpaced.
    #[test]
    fn test_regression_wal_replay_pace_until_on_paces_a_weekend_boot_in_the_window() {
        let now = Instant::now();
        let day = winter_date();
        for at in [14 * 3_600 + 23 * 60, 21 * 3_600] {
            assert_eq!(
                wal_replay_pace_until_on(at, now, day, false, None),
                Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS)),
                "a weekend or holiday boot at {at} is paced"
            );
            assert_eq!(
                wal_replay_pace_until_on(at, now, day, true, None),
                None,
                "a trading-day boot at {at} is unpaced"
            );
        }
        // Outside the window a non-session day keeps the usual budget.
        let at_0830 = 8 * 3_600 + 30 * 60;
        assert_eq!(
            wal_replay_pace_until_on(at_0830, now, day, false, None),
            wal_replay_pace_until_on(at_0830, now, day, true, None)
        );
    }

    #[test]
    fn test_wave47_replay_pace_never_halts_at_1630_and_handles_choice_b_cross_midnight() {
        use tickvault_common::constants::{
            MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST, SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
        };
        use tickvault_common::session_window::session_secs_since_trading_day_midnight;

        let now = Instant::now();
        let expected = Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS));
        // During active Choice B MCX evening on a regular trading day: unpaced (`None`).
        for (day, live_secs) in [
            (summer_date(), 16 * 3_600 + 30 * 60),
            (summer_date(), u64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST)),
            (winter_date(), 16 * 3_600 + 30 * 60),
            (winter_date(), u64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST)),
        ] {
            assert_eq!(
                wal_replay_pace_until_on(live_secs, now, day, true, None),
                None,
                "live MCX secs={live_secs} on {day} must stay unpaced"
            );
        }
        // Post-MCX persist end and cross-midnight tail (`00:05`/`00:35` D+1): paced full 300s.
        for (day, post_secs) in [
            (
                summer_date(),
                u64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS),
            ),
            (
                winter_date(),
                u64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS),
            ),
            (winter_date(), 5 * 60),
            (winter_date(), 35 * 60),
            (
                winter_date(),
                u64::from(session_secs_since_trading_day_midnight(5 * 60)),
            ),
            (
                winter_date(),
                u64::from(session_secs_since_trading_day_midnight(35 * 60)),
            ),
            (
                winter_date(),
                u64::from(SCHEDULED_DAILY_STOP_SESSION_SECS_IST),
            ),
        ] {
            assert_eq!(
                wal_replay_pace_until_on(post_secs, now, day, true, None),
                expected,
                "post-MCX secs={post_secs} on {day} must pace cleanly"
            );
        }
    }
}
