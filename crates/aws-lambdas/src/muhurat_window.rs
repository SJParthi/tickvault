//! Muhurat box window — when the box runs on an NSE Muhurat trading date
//! (plan item J8, owner 2026-10-26: "yes capture muhurat").
//!
//! The box's normal schedule is Monday to Friday 08:30–16:30 IST
//! (`main.tf` `daily_start` / `daily_stop`). A Muhurat session can fall on a
//! weekend (2026: Sunday 2026-11-08), so on that date nothing starts the box
//! and nothing is captured. This module decides, for one configured Muhurat
//! session, when the box must be up:
//!
//! ```text
//! box start = session start - MUHURAT_BOX_START_LEAD_MINUTES (60 min)
//! box stop  = session end   + MUHURAT_BOX_STOP_TAIL_MINUTES  (60 min),
//!             never before 16:30 IST (MUHURAT_BOX_STOP_NOT_BEFORE_IST_MINUTES)
//! ```
//!
//! **Where the sessions come from.** Terraform's `muhurat_sessions` variable
//! (`start-watchdog-lambda.tf`), rendered into the `MUHURAT_SESSIONS` env var
//! of the start watchdog and the hard-stop guard as
//! `YYYY-MM-DD@HH:MM-HH:MM`, entries separated by `;`. Every date must also
//! be a `[[trading.muhurat_trading_dates]]` entry in `config/base.toml`
//! (pinned by `tests/muhurat_window_wiring_guard.rs`), so the box schedule and
//! the app's calendar cannot name different days.
//!
//! **Times not invented.** NSE announces each year's Muhurat timing in a
//! separate circular weeks before Diwali (2024 was 18:00–19:00 IST, 2025 was
//! 13:45–14:45 IST). An entry whose times are empty (`2026-11-08@-`) is
//! [`MuhuratPhase::TimingUnset`]: the start watchdog logs a coded
//! `LAMBDA-CONFIG-01` error and does NOT start the box (fail closed). The
//! times are filled from NSE's circular by the owner, never guessed here.
//!
//! **Who reads it.** The start watchdog's `muhurat_check` mode (a dated
//! EventBridge rule, every 15 minutes on each Muhurat date) starts the box
//! inside the window and stops a box it started once the window has passed
//! (keep-alive and drain hold honoured). The start watchdog's hourly curfew
//! and the hard-stop guard treat the window as in-hours, so neither stops the
//! box during the session; the hard-stop guard still runs its in-window
//! budget check, so the budget stop applies exactly as on a weekday.
//!
//! Pure functions only: no I/O, total on any input.

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveTime, Offset, TimeZone, Utc};

/// Env var carrying the rendered sessions (see the module header).
pub const MUHURAT_SESSIONS_ENV: &str = "MUHURAT_SESSIONS";

/// The box starts this long before the session's first NSE window. The
/// weekday schedule gives 30 minutes (08:30 start, 09:00 pre-open); a
/// one-off Sunday boot gets double that, so a slow boot, a capacity retry
/// (the rule fires every 15 minutes) or an after-start deploy still finishes
/// before the session.
pub const MUHURAT_BOX_START_LEAD_MINUTES: i64 = 60;

/// The box stops this long after the session ends: the candle close seal,
/// the writers' flush and the evening drain run inside it, and from 16:25 IST
/// the app's drain hold can keep the box up longer (`drain_hold`).
pub const MUHURAT_BOX_STOP_TAIL_MINUTES: i64 = 60;

/// The box never stops before this IST minute of the session's day: 16:30,
/// the weekday stop (2026-12-24). The app writes the last candles of any
/// session inside 09:00 to 15:45 only from 15:49:05, and leaves the open ones
/// unwritten when it is stopped before 15:45, so a session that ends at 12:30
/// (a drill Saturday) or 14:45 (Muhurat 2025) lost them. Costs at most a few
/// box hours on a listed date. Pinned to the app's own copy by
/// `shutdown_class`.
pub const MUHURAT_BOX_STOP_NOT_BEFORE_IST_MINUTES: i64 = 990;

/// One Muhurat date with its NSE session times (IST).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuhuratSession {
    pub date: NaiveDate,
    pub start_ist: NaiveTime,
    pub end_ist: NaiveTime,
}

/// The parsed `MUHURAT_SESSIONS` value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MuhuratSchedule {
    /// Dates with valid session times.
    pub sessions: Vec<MuhuratSession>,
    /// Dates listed with empty times (NSE timing not yet filled in).
    pub unset_dates: Vec<NaiveDate>,
    /// Entries that could not be read at all (kept verbatim for the log).
    pub malformed: Vec<String>,
}

/// What the box should be doing right now with respect to Muhurat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuhuratPhase {
    /// No Muhurat entry names today's IST date.
    NotToday,
    /// Today is listed but its session times are empty: fail closed.
    TimingUnset { date: NaiveDate },
    /// An entry could not be parsed and none valid names today: fail closed.
    Malformed { entries: Vec<String> },
    /// Today's session, before the box window opens.
    BeforeWindow { box_start: DateTime<Utc> },
    /// Inside `[box start, box stop]`: the box should be running.
    InWindow {
        box_start: DateTime<Utc>,
        box_stop: DateTime<Utc>,
    },
    /// Today's session, after the box window closed.
    AfterWindow {
        box_start: DateTime<Utc>,
        box_stop: DateTime<Utc>,
    },
}

fn ist() -> FixedOffset {
    FixedOffset::east_opt(crate::time::IST_OFFSET_SECS).unwrap_or_else(|| Utc.fix())
}

fn parse_hhmm(raw: &str) -> Option<NaiveTime> {
    let raw = raw.trim();
    // Exactly HH:MM, so "9:5" or "09:05:00" are refused rather than guessed.
    if raw.len() != 5 || raw.as_bytes()[2] != b':' {
        return None;
    }
    NaiveTime::parse_from_str(raw, "%H:%M").ok()
}

/// Parse the rendered `MUHURAT_SESSIONS` value. Total: an empty value is an
/// empty schedule, and every unreadable entry lands in `malformed`.
#[must_use]
pub fn parse_muhurat_sessions(raw: &str) -> MuhuratSchedule {
    let mut schedule = MuhuratSchedule::default();
    for entry in raw.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let Some((date_raw, times_raw)) = entry.split_once('@') else {
            schedule.malformed.push(entry.to_string());
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(date_raw.trim(), "%Y-%m-%d") else {
            schedule.malformed.push(entry.to_string());
            continue;
        };
        let times = times_raw.trim();
        if times.is_empty() || times == "-" {
            schedule.unset_dates.push(date);
            continue;
        }
        let parsed = times
            .split_once('-')
            .and_then(|(s, e)| Some((parse_hhmm(s)?, parse_hhmm(e)?)));
        match parsed {
            Some((start_ist, end_ist)) if start_ist < end_ist => {
                schedule.sessions.push(MuhuratSession {
                    date,
                    start_ist,
                    end_ist,
                });
            }
            _ => schedule.malformed.push(entry.to_string()),
        }
    }
    schedule
}

/// The box window `[start, stop]` in UTC for one session.
#[must_use]
pub fn box_window_utc(session: &MuhuratSession) -> (DateTime<Utc>, DateTime<Utc>) {
    let at = |t: NaiveTime| {
        ist()
            .from_local_datetime(&session.date.and_time(t))
            .single()
            .map(|dt| dt.with_timezone(&Utc))
            // Unreachable: a fixed offset has no gaps or folds.
            .unwrap_or_else(|| Utc.from_utc_datetime(&session.date.and_time(t)))
    };
    let not_before =
        at(NaiveTime::MIN) + Duration::minutes(MUHURAT_BOX_STOP_NOT_BEFORE_IST_MINUTES);
    (
        at(session.start_ist) - Duration::minutes(MUHURAT_BOX_START_LEAD_MINUTES),
        (at(session.end_ist) + Duration::minutes(MUHURAT_BOX_STOP_TAIL_MINUTES)).max(not_before),
    )
}

/// Post-window stop horizon carried across IST midnight for a late Muhurat
/// session whose `box_stop` fell near or past 00:00 IST (`box_stop < now <=
/// box_stop + 60m` still reports `AfterWindow` so `muhurat_check` stops the
/// box it started instead of returning `NotToday`).
pub const MUHURAT_YESTERDAY_AFTER_WINDOW_MINUTES: i64 = 60;

/// Classify `now` against the schedule. A valid session for today wins over
/// an unset or malformed entry, so one bad line cannot block a good one.
#[must_use]
pub fn muhurat_phase(now_utc: DateTime<Utc>, schedule: &MuhuratSchedule) -> MuhuratPhase {
    let today = now_utc.with_timezone(&ist()).date_naive();
    if let Some(session) = schedule.sessions.iter().find(|s| s.date == today) {
        let (box_start, box_stop) = box_window_utc(session);
        return if now_utc < box_start {
            MuhuratPhase::BeforeWindow { box_start }
        } else if now_utc <= box_stop {
            MuhuratPhase::InWindow {
                box_start,
                box_stop,
            }
        } else {
            MuhuratPhase::AfterWindow {
                box_start,
                box_stop,
            }
        };
    }
    if let Some(yesterday) = today.pred_opt()
        && let Some(session) = schedule.sessions.iter().find(|s| s.date == yesterday)
    {
        let (box_start, box_stop) = box_window_utc(session);
        if now_utc >= box_start && now_utc <= box_stop {
            return MuhuratPhase::InWindow {
                box_start,
                box_stop,
            };
        }
        if now_utc > box_stop
            && now_utc <= box_stop + Duration::minutes(MUHURAT_YESTERDAY_AFTER_WINDOW_MINUTES)
        {
            return MuhuratPhase::AfterWindow {
                box_start,
                box_stop,
            };
        }
    }
    if schedule.unset_dates.contains(&today) {
        return MuhuratPhase::TimingUnset { date: today };
    }
    if !schedule.malformed.is_empty() {
        return MuhuratPhase::Malformed {
            entries: schedule.malformed.clone(),
        };
    }
    MuhuratPhase::NotToday
}

/// True inside a configured Muhurat box window. Used by the curfew and the
/// hard-stop guard so neither stops the box during the session.
#[must_use]
pub fn in_muhurat_up_window(now_utc: DateTime<Utc>, schedule: &MuhuratSchedule) -> bool {
    matches!(
        muhurat_phase(now_utc, schedule),
        MuhuratPhase::InWindow { .. }
    )
}

/// True on the whole IST date of any listed Muhurat session, its times filled
/// in or not, over the raw env value. For a guard that must hold all of that
/// day, as `aws-control.yml`'s does.
#[must_use]
pub fn is_muhurat_date_raw(now_utc: DateTime<Utc>, raw: &str) -> bool {
    let today = now_utc.with_timezone(&ist()).date_naive();
    let schedule = parse_muhurat_sessions(raw);
    schedule.sessions.iter().any(|s| s.date == today) || schedule.unset_dates.contains(&today)
}

/// `in_muhurat_up_window` over the raw env value (parse included).
#[must_use]
pub fn in_muhurat_up_window_raw(now_utc: DateTime<Utc>, raw: &str) -> bool {
    in_muhurat_up_window(now_utc, &parse_muhurat_sessions(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn test_parse_muhurat_sessions_valid_session() {
        let s = parse_muhurat_sessions("2026-11-08@14:05-15:30");
        assert_eq!(
            s.sessions,
            vec![MuhuratSession {
                date: date(2026, 11, 8),
                start_ist: hm(14, 5),
                end_ist: hm(15, 30),
            }]
        );
        assert!(s.unset_dates.is_empty() && s.malformed.is_empty());
    }

    #[test]
    fn test_parse_unset_times_is_timing_unset_not_a_session() {
        for raw in ["2026-11-08@-", "2026-11-08@", " 2026-11-08 @ - "] {
            let s = parse_muhurat_sessions(raw);
            assert!(s.sessions.is_empty(), "{raw}");
            assert_eq!(s.unset_dates, vec![date(2026, 11, 8)], "{raw}");
            assert!(s.malformed.is_empty(), "{raw}");
        }
    }

    #[test]
    fn test_is_muhurat_date_raw_covers_the_whole_ist_date() {
        let raw = "2026-11-08@14:05-15:40;2027-10-29@-";
        assert!(!is_muhurat_date_raw(utc(2026, 11, 7, 18, 29), raw)); // Sat 23:59 IST
        assert!(is_muhurat_date_raw(utc(2026, 11, 7, 18, 30), raw)); // Sun 00:00 IST
        assert!(is_muhurat_date_raw(utc(2026, 11, 8, 18, 29), raw)); // Sun 23:59 IST
        assert!(!is_muhurat_date_raw(utc(2026, 11, 8, 18, 30), raw));
        assert!(is_muhurat_date_raw(utc(2027, 10, 29, 6, 0), raw)); // times not set yet
        assert!(!is_muhurat_date_raw(utc(2026, 11, 8, 6, 0), ""));
    }

    #[test]
    fn test_parse_empty_value_is_empty_schedule() {
        assert_eq!(parse_muhurat_sessions(""), MuhuratSchedule::default());
        assert_eq!(parse_muhurat_sessions(" ; ;"), MuhuratSchedule::default());
    }

    #[test]
    fn test_parse_malformed_entries_are_refused_never_guessed() {
        for raw in [
            "2026-11-08",                // no @
            "2026-13-08@14:05-15:30",    // bad month
            "2026-11-08@14:05",          // no end
            "2026-11-08@9:05-15:30",     // not HH:MM
            "2026-11-08@14:05:00-15:30", // seconds
            "2026-11-08@15:30-14:05",    // end before start
            "2026-11-08@14:05-14:05",    // empty session
            "2026-11-08@25:00-26:00",    // not a time
        ] {
            let s = parse_muhurat_sessions(raw);
            assert!(s.sessions.is_empty(), "{raw}");
            assert!(s.unset_dates.is_empty(), "{raw}");
            assert_eq!(s.malformed, vec![raw.to_string()], "{raw}");
        }
    }

    #[test]
    fn test_parse_multiple_entries() {
        let s = parse_muhurat_sessions("2026-11-08@14:05-15:30;2027-10-29@-;junk");
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.unset_dates, vec![date(2027, 10, 29)]);
        assert_eq!(s.malformed, vec!["junk".to_string()]);
    }

    #[test]
    fn test_box_window_utc_is_lead_before_start_and_tail_after_end() {
        let session = MuhuratSession {
            date: date(2026, 11, 8),
            start_ist: hm(14, 5),
            end_ist: hm(15, 30),
        };
        let (start, stop) = box_window_utc(&session);
        // 13:05 IST = 07:35 UTC; 16:30 IST = 11:00 UTC.
        assert_eq!(start, utc(2026, 11, 8, 7, 35));
        assert_eq!(stop, utc(2026, 11, 8, 11, 0));
    }

    /// 2026-12-24: a session over before 15:30 keeps the box until 16:30 IST,
    /// so its last candles are written.
    #[test]
    fn test_box_window_utc_never_stops_before_the_last_candles_are_written() {
        for raw in [
            "2026-05-16@09:15-12:30",
            "2026-05-16@13:45-14:45",
            "2026-05-16@14:05-15:30",
        ] {
            let schedule = parse_muhurat_sessions(raw);
            let (_, stop) = box_window_utc(&schedule.sessions[0]);
            assert_eq!(stop, utc(2026, 5, 16, 11, 0), "{raw}"); // 16:30 IST
        }
        // A full weekend market day runs one hour past 15:45, as any session.
        let full = parse_muhurat_sessions("2026-05-16@09:00-15:45");
        let (start, stop) = box_window_utc(&full.sessions[0]);
        assert_eq!(start, utc(2026, 5, 16, 2, 30)); // 08:00 IST
        assert_eq!(stop, utc(2026, 5, 16, 11, 15)); // 16:45 IST
    }

    #[test]
    fn test_box_window_evening_session() {
        let session = MuhuratSession {
            date: date(2026, 11, 8),
            start_ist: hm(18, 0),
            end_ist: hm(19, 15),
        };
        let (start, stop) = box_window_utc(&session);
        assert_eq!(start, utc(2026, 11, 8, 11, 30)); // 17:00 IST
        assert_eq!(stop, utc(2026, 11, 8, 14, 45)); // 20:15 IST
    }

    #[test]
    fn test_muhurat_phase_walks_before_in_after_with_inclusive_edges() {
        let s = parse_muhurat_sessions("2026-11-08@14:05-15:30");
        let start = utc(2026, 11, 8, 7, 35);
        let stop = utc(2026, 11, 8, 11, 0);
        assert_eq!(
            muhurat_phase(start - Duration::minutes(1), &s),
            MuhuratPhase::BeforeWindow { box_start: start }
        );
        for now in [start, stop] {
            assert_eq!(
                muhurat_phase(now, &s),
                MuhuratPhase::InWindow {
                    box_start: start,
                    box_stop: stop
                }
            );
            assert!(in_muhurat_up_window(now, &s));
        }
        assert_eq!(
            muhurat_phase(stop + Duration::minutes(1), &s),
            MuhuratPhase::AfterWindow {
                box_start: start,
                box_stop: stop
            }
        );
        assert!(!in_muhurat_up_window(stop + Duration::minutes(1), &s));
    }

    #[test]
    fn test_phase_uses_the_ist_date_not_the_utc_date() {
        // 2026-11-07 19:00 UTC is 2026-11-08 00:30 IST: today is the Muhurat
        // date in IST, before the window.
        let s = parse_muhurat_sessions("2026-11-08@14:05-15:30");
        assert!(matches!(
            muhurat_phase(utc(2026, 11, 7, 19, 0), &s),
            MuhuratPhase::BeforeWindow { .. }
        ));
        // 2026-11-08 18:45 UTC is 2026-11-09 00:15 IST: not today.
        assert_eq!(
            muhurat_phase(utc(2026, 11, 8, 18, 45), &s),
            MuhuratPhase::NotToday
        );
    }

    #[test]
    fn test_phase_other_day_is_not_today() {
        let s = parse_muhurat_sessions("2026-11-08@14:05-15:30");
        assert_eq!(
            muhurat_phase(utc(2026, 11, 9, 9, 0), &s),
            MuhuratPhase::NotToday
        );
        assert!(!in_muhurat_up_window(utc(2026, 11, 9, 9, 0), &s));
    }

    #[test]
    fn test_phase_unset_and_malformed_fail_closed() {
        let unset = parse_muhurat_sessions("2026-11-08@-");
        let now = utc(2026, 11, 8, 9, 0);
        assert_eq!(
            muhurat_phase(now, &unset),
            MuhuratPhase::TimingUnset {
                date: date(2026, 11, 8)
            }
        );
        assert!(!in_muhurat_up_window(now, &unset));
        let bad = parse_muhurat_sessions("2026-11-08@15:30-14:05");
        assert!(matches!(
            muhurat_phase(now, &bad),
            MuhuratPhase::Malformed { .. }
        ));
        assert!(!in_muhurat_up_window(now, &bad));
    }

    #[test]
    fn test_in_muhurat_up_window_valid_session_wins_over_a_bad_neighbour() {
        let s = parse_muhurat_sessions("junk;2026-11-08@14:05-15:30");
        assert!(in_muhurat_up_window(utc(2026, 11, 8, 9, 0), &s));
    }

    #[test]
    fn test_in_muhurat_up_window_raw_matches_parsed() {
        let now = utc(2026, 11, 8, 9, 0);
        assert!(in_muhurat_up_window_raw(now, "2026-11-08@14:05-15:30"));
        assert!(!in_muhurat_up_window_raw(now, ""));
        assert!(!in_muhurat_up_window_raw(now, "2026-11-08@-"));
    }

    #[test]
    fn test_parse_never_panics_on_garbage() {
        for raw in [
            "@",
            "@@@",
            "-",
            ";;@-;",
            "\u{0}",
            "2026-11-08@-@-",
            "日本@-",
        ] {
            let _ = parse_muhurat_sessions(raw);
            let _ = muhurat_phase(utc(2026, 11, 8, 9, 0), &parse_muhurat_sessions(raw));
        }
    }

    #[test]
    fn test_muhurat_phase_midnight_ist_rollover_keeps_post_close_tail_in_window() {
        // Late evening session ending at 23:00 IST -> +60 min tail runs until 00:00 IST (18:30 UTC),
        // and ending at 23:15 IST -> +60 min tail runs until 00:15 IST (18:45 UTC).
        let sched = parse_muhurat_sessions("2026-11-08@22:00-23:15");
        let expected_start = utc(2026, 11, 8, 15, 30); // 21:00 IST
        let expected_stop = utc(2026, 11, 8, 18, 45); // 2026-11-09 00:15 IST

        // Exactly 00:00 IST on 2026-11-09 (18:30 UTC on 2026-11-08): still in tail window.
        let midnight_ist = utc(2026, 11, 8, 18, 30);
        assert_eq!(
            muhurat_phase(midnight_ist, &sched),
            MuhuratPhase::InWindow {
                box_start: expected_start,
                box_stop: expected_stop,
            }
        );
        assert!(in_muhurat_up_window(midnight_ist, &sched));

        // Exact inclusive stop edge 00:15 IST (18:45 UTC): still in window.
        assert_eq!(
            muhurat_phase(expected_stop, &sched),
            MuhuratPhase::InWindow {
                box_start: expected_start,
                box_stop: expected_stop,
            }
        );
        assert!(in_muhurat_up_window(expected_stop, &sched));

        // Wave-32 W32-A5-04: 1 minute..=60 minutes past tail across IST midnight
        // returns AfterWindow (so muhurat_check stops the box it started) while
        // still returning false for in_muhurat_up_window.
        for mins in [1_i64, 15, 60] {
            let t = expected_stop + Duration::minutes(mins);
            assert_eq!(
                muhurat_phase(t, &sched),
                MuhuratPhase::AfterWindow {
                    box_start: expected_start,
                    box_stop: expected_stop,
                },
                "expected AfterWindow at +{mins}m"
            );
            assert!(!in_muhurat_up_window(t, &sched));
        }

        // 61 minutes past tail (01:16 IST / 19:46 UTC): beyond bounded horizon -> NotToday.
        let past_horizon =
            expected_stop + Duration::minutes(MUHURAT_YESTERDAY_AFTER_WINDOW_MINUTES + 1);
        assert_eq!(muhurat_phase(past_horizon, &sched), MuhuratPhase::NotToday);
        assert!(!in_muhurat_up_window(past_horizon, &sched));

        // Session ending at 22:45 IST (box_stop = 23:45 IST): at 00:00 IST next day
        // (15 min past box_stop), yesterday's AfterWindow still catches it!
        let late_valid = parse_muhurat_sessions("2026-11-08@21:00-22:45");
        let late_start = utc(2026, 11, 8, 14, 30); // 20:00 IST
        let late_stop = utc(2026, 11, 8, 18, 15); // 23:45 IST
        assert_eq!(
            muhurat_phase(utc(2026, 11, 8, 18, 30), &late_valid), // 2026-11-09 00:00 IST
            MuhuratPhase::AfterWindow {
                box_start: late_start,
                box_stop: late_stop,
            }
        );
        assert_eq!(
            muhurat_phase(late_stop + Duration::minutes(61), &late_valid),
            MuhuratPhase::NotToday
        );
    }
}
