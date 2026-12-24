//! Times and wording of the daily open-position check.
//!
//! The page used to carry typed-in clock times ("3:25 PM", "before the
//! 3:30 PM close"). The check moved to 3:40 PM with the session close
//! (3:45 PM) and the words stayed behind. Every clock time in the page now
//! comes from the same value the check is scheduled with.
//!
//! Cold path: rendered once per trading day.

use chrono::NaiveTime;

use tickvault_common::constants::{
    CAS_WINDOW_OPEN_SECS_OF_DAY_IST, ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST, SECONDS_PER_DAY,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};

/// How long before the session close the check runs (5 minutes today). The
/// regular day defines it; a special session uses the same lead.
const PRE_CLOSE_LEAD_SECS: u32 =
    TICK_PERSIST_END_SECS_OF_DAY_IST - ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST;

// `exit_advice` says shares and index contracts expiring today have already
// stopped normal trading. That is true only while the check runs after it.
const _: () = assert!(
    CAS_WINDOW_OPEN_SECS_OF_DAY_IST < ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST,
    "the open-position check must run after normal trading in shares ends, or its text is wrong"
);

/// When one day's open-position check runs and when that day's session closes
/// (IST seconds of day). Both the schedule and the page text read this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionCheckTimes {
    check_secs: u32,
    close_secs: u32,
    special_session: bool,
}

impl PositionCheckTimes {
    /// A regular trading day.
    #[must_use]
    pub const fn regular() -> Self {
        Self {
            check_secs: ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST,
            close_secs: TICK_PERSIST_END_SECS_OF_DAY_IST,
            special_session: false,
        }
    }

    /// A Muhurat day whose session ends at `session_end_secs`.
    #[must_use]
    pub const fn special_session(session_end_secs: u32) -> Self {
        Self {
            check_secs: session_end_secs.saturating_sub(PRE_CLOSE_LEAD_SECS),
            close_secs: session_end_secs,
            special_session: true,
        }
    }

    /// IST second of day at which the check runs.
    #[must_use]
    pub const fn check_secs(self) -> u32 {
        self.check_secs
    }

    /// The check time as a 12-hour clock, e.g. "3:40 PM".
    #[must_use]
    pub fn check_clock(self) -> String {
        clock_12h(self.check_secs)
    }

    /// The session close as a 12-hour clock, e.g. "3:45 PM".
    #[must_use]
    pub fn close_clock(self) -> String {
        clock_12h(self.close_secs)
    }

    /// What can still be closed at the time the page is sent, and until when.
    #[must_use]
    pub fn exit_advice(self) -> String {
        let close = self.close_clock();
        if self.special_session {
            return format!("Act before {close} IST, when today's special session closes.");
        }
        let normal_end = clock_12h(CAS_WINDOW_OPEN_SECS_OF_DAY_IST);
        format!(
            "Act before {close} IST: stock futures and options, and index futures and \
             options not expiring today, trade until then. Shares and index contracts \
             expiring today already stopped normal trading at {normal_end}."
        )
    }
}

/// IST second of day as a 12-hour clock ("3:40 PM").
#[must_use]
pub fn clock_12h(secs_of_day: u32) -> String {
    NaiveTime::from_num_seconds_from_midnight_opt(secs_of_day % SECONDS_PER_DAY, 0)
        .unwrap_or_default()
        .format("%-I:%M %p")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::super::events::NotificationEvent;
    use super::*;

    #[test]
    fn test_regular_check_clock_and_close_clock_come_from_the_schedule_constants() {
        let t = PositionCheckTimes::regular();
        assert_eq!(t.check_secs(), ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST);
        assert_eq!(
            t.check_clock(),
            clock_12h(ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST)
        );
        assert_eq!(t.close_clock(), clock_12h(TICK_PERSIST_END_SECS_OF_DAY_IST));
        // Today's values, so a wrong clock helper cannot agree with itself.
        assert_eq!(t.check_clock(), "3:40 PM");
        assert_eq!(t.close_clock(), "3:45 PM");
        assert_eq!(clock_12h(0), "12:00 AM");
        assert_eq!(clock_12h(12 * 3600 + 5 * 60), "12:05 PM");
    }

    #[test]
    fn test_clock_12h_wraps_at_midnight_and_drops_the_seconds() {
        assert_eq!(clock_12h(15 * 3600 + 45 * 60 + 59), "3:45 PM");
        assert_eq!(clock_12h(9 * 3600 + 5 * 60), "9:05 AM");
        assert_eq!(clock_12h(SECONDS_PER_DAY), "12:00 AM");
    }

    #[test]
    fn test_special_session_keeps_the_same_lead_and_names_its_own_close() {
        let t = PositionCheckTimes::special_session(19 * 3600 + 15 * 60);
        assert_eq!(t.check_secs(), 19 * 3600 + 10 * 60);
        assert_eq!(t.check_clock(), "7:10 PM");
        let advice = t.exit_advice();
        assert!(advice.contains("before 7:15 PM IST"), "{advice}");
        assert!(!advice.contains("3:4"), "{advice}");
    }

    #[test]
    fn test_exit_advice_says_what_still_trades_and_until_when() {
        let advice = PositionCheckTimes::regular().exit_advice();
        assert!(advice.contains("Act before 3:45 PM IST"), "{advice}");
        assert!(advice.contains("not expiring today"), "{advice}");
        assert!(
            advice.contains("already stopped normal trading at 3:30 PM"),
            "{advice}"
        );
    }

    /// Regression: the page was sent at 3:40 PM and said "AT 15:25 IST" and
    /// "before 15:30 IST close".
    #[test]
    fn test_regression_position_pages_carry_the_time_they_are_sent_at() {
        for times in [
            PositionCheckTimes::regular(),
            PositionCheckTimes::special_session(19 * 3600 + 15 * 60),
        ] {
            let open = NotificationEvent::OrphanPositionDetected {
                count: 1,
                total_abs_net_qty: 50,
                sample_symbols: vec!["NIFTY-Jun2026-28500-CE".to_string()],
                dry_run: true,
                times,
            }
            .to_message();
            let flat = NotificationEvent::OrphanPositionsClean { times }.to_message();
            let at = format!("{} IST", times.check_clock());
            assert!(open.contains(&at), "{open}");
            assert!(flat.contains(&at), "{flat}");
            assert!(open.contains(&times.exit_advice()), "{open}");
            for stale in ["15:25", "15:30", "3:25 PM"] {
                assert!(!open.contains(stale), "stale {stale}: {open}");
                assert!(!flat.contains(stale), "stale {stale}: {flat}");
            }
        }
    }
}
