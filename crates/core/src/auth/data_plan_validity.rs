//! Days left on the Dhan Data API plan, read from `GET /v2/profile`.
//!
//! Dhan sends the plan's end date as `dataValidity` and nothing read it, so a
//! plan about to lapse was only seen when market data stopped (DATA-806). Each
//! profile answer (the boot check and the 15-minute in-session check) now sets
//! `tv_dhan_data_plan_days_left` and, at [`DATA_PLAN_WARN_DAYS`] days or less,
//! logs one coded `warn!` per IST day. Every readable date is also handed to
//! [`subscribe_data_plan_readings`], from which the app sends the owner's one
//! phone message a day (noise lock §2.25). This module sends nothing itself.
//!
//! Honest limits: the once-a-day log latch lives in memory, so a restart can
//! log the same day again; a date that cannot be read leaves the gauge at its
//! last value (absent when none was ever read), logs one coded `warn!` a day
//! and is never handed on.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{Datelike, NaiveDate, NaiveDateTime, Utc};
use tokio::sync::watch;
use tracing::warn;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::sanitize_audit_string;
use tickvault_common::trading_calendar::ist_offset;

/// Warn from this many days before the plan ends.
pub const DATA_PLAN_WARN_DAYS: i64 = 14;

/// Years outside this range are a placeholder (`0001-01-01`), not a plan end.
const PLAUSIBLE_YEARS: std::ops::RangeInclusive<i32> = 2020..=2100;

/// Characters of an unreadable value kept in the log line.
const LOGGED_VALUE_MAX_CHARS: usize = 40;

/// Latch value meaning "nothing logged yet".
const NEVER: i64 = i64::MIN;

/// The IST day each kind of line was last logged on.
struct DailyLatch {
    ending: AtomicI64,
    unreadable: AtomicI64,
}

impl DailyLatch {
    const fn new() -> Self {
        Self {
            ending: AtomicI64::new(NEVER),
            unreadable: AtomicI64::new(NEVER),
        }
    }
}

static LATCH: DailyLatch = DailyLatch::new();

/// `source` of the line logged near the plan's end.
const SOURCE_ENDING: &str = "data_plan_ending";
/// `source` of the line logged for a date that cannot be read.
const SOURCE_UNREADABLE: &str = "data_plan_end_unreadable";

/// One readable plan end date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPlanReading {
    /// The IST day it was read on.
    pub read_on: NaiveDate,
    /// The plan's end date. Dhan's clock time is dropped, so the plan can stop
    /// during this day.
    pub ends_on: NaiveDate,
}

impl DataPlanReading {
    /// Days from the reading to the plan's end date; negative once it is over.
    #[must_use]
    pub fn days_left(self) -> i64 {
        (self.ends_on - self.read_on).num_days()
    }
}

type Readings = watch::Sender<Option<DataPlanReading>>;

/// The newest readable date, `None` until one is read.
static READINGS: LazyLock<Readings> = LazyLock::new(|| watch::Sender::new(None));

/// Every readable plan end date from now on. The newest one read earlier is
/// already in the receiver.
#[must_use]
pub fn subscribe_data_plan_readings() -> watch::Receiver<Option<DataPlanReading>> {
    READINGS.subscribe()
}

/// Reads one `dataValidity` value against the IST calendar date.
pub(crate) fn note_data_plan_validity(raw: &str) {
    let today = Utc::now().with_timezone(&ist_offset()).date_naive();
    note_on(raw, today, &LATCH, &READINGS);
}

/// The data plan's end in words, from the newest readable date; `None` until
/// one was read. For the health page and the pre-market check's log line.
#[must_use]
pub fn data_plan_detail() -> Option<String> {
    let reading = (*READINGS.borrow())?;
    let today = Utc::now().with_timezone(&ist_offset()).date_naive();
    Some(describe_end(reading.ends_on, today))
}

fn describe_end(ends_on: NaiveDate, today: NaiveDate) -> String {
    match (ends_on - today).num_days() {
        days if days < 0 => format!("Dhan data plan ended {ends_on}"),
        1 => format!("Dhan data plan ends {ends_on} (1 day left)"),
        days => format!("Dhan data plan ends {ends_on} ({days} days left)"),
    }
}

/// Returns the `source` of the line it logged, `None` when it logged nothing.
fn note_on(
    raw: &str,
    today: NaiveDate,
    latch: &DailyLatch,
    readings: &Readings,
) -> Option<&'static str> {
    let day = i64::from(today.num_days_from_ce());
    let Some(ends_on) = parse_data_validity(raw) else {
        if latch.unreadable.swap(day, Ordering::Relaxed) == day {
            return None;
        }
        let shown: String = raw.chars().take(LOGGED_VALUE_MAX_CHARS).collect();
        warn!(
            code = ErrorCode::Data806NotSubscribed.code_str(),
            source = SOURCE_UNREADABLE,
            value = %sanitize_audit_string(&shown),
            "DATA-806: Dhan's data plan end date could not be read; the days left are unknown"
        );
        return Some(SOURCE_UNREADABLE);
    };
    let reading = DataPlanReading {
        read_on: today,
        ends_on,
    };
    readings.send_replace(Some(reading));
    let days_left = reading.days_left();
    metrics::gauge!("tv_dhan_data_plan_days_left").set(days_left as f64);
    if days_left > DATA_PLAN_WARN_DAYS || latch.ending.swap(day, Ordering::Relaxed) == day {
        return None;
    }
    warn!(
        code = ErrorCode::Data806NotSubscribed.code_str(),
        source = SOURCE_ENDING,
        days_left,
        ends_on = %ends_on,
        "DATA-806: the Dhan data plan ends soon or has ended; renew it on the Dhan portal or market data stops"
    );
    Some(SOURCE_ENDING)
}

/// The calendar date in `dataValidity` (IST wall clock, as Dhan sends it).
/// The documented shape is `"2024-12-05 09:37:52.0"`; the day-first shape of
/// the neighbouring `tokenValidity` and date-only values are read too.
/// Anything else, or a placeholder year, is `None`.
fn parse_data_validity(raw: &str) -> Option<NaiveDate> {
    let text = raw.trim();
    let date = [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%d/%m/%Y %H:%M:%S",
        "%d/%m/%Y %H:%M",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
    .map(|at| at.date())
    .or_else(|| {
        ["%Y-%m-%d", "%d/%m/%Y"]
            .iter()
            .find_map(|format| NaiveDate::parse_from_str(text, format).ok())
    })?;
    PLAUSIBLE_YEARS.contains(&date.year()).then_some(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(year: i32, month: u32, date: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, date).unwrap()
    }

    fn note(raw: &str, today: NaiveDate, latch: &DailyLatch) -> Option<&'static str> {
        note_on(raw, today, latch, &watch::Sender::new(None))
    }

    #[test]
    fn test_parse_data_validity_reads_every_documented_shape() {
        let expected = Some(day(2026, 12, 31));
        for raw in [
            "2026-12-31 09:37:52.0",
            "2026-12-31 09:37:52",
            "2026-12-31T09:37:52.000",
            "31/12/2026 23:59",
            "31/12/2026 23:59:00",
            "2026-12-31",
            "31/12/2026",
            "  31/12/2026  ",
        ] {
            assert_eq!(parse_data_validity(raw), expected, "{raw}");
        }
    }

    #[test]
    fn test_parse_data_validity_refuses_garbage_and_placeholder_years() {
        for raw in [
            "",
            "NA",
            "null",
            "31/02/2026",
            "2026-13-01",
            "12/31/2026",
            "0001-01-01 00:00:00.0",
            "9999-12-31",
            "1735600000000",
            "2026-12-31 25:00:00",
            "₹₹₹₹₹₹",
        ] {
            assert_eq!(parse_data_validity(raw), None, "{raw}");
        }
    }

    #[test]
    fn test_note_on_warns_at_fourteen_days_once_a_day() {
        let latch = DailyLatch::new();
        let raw = "2026-12-31 09:37:52.0";
        for (today, logged, why) in [
            (day(2026, 12, 16), None, "15 days left"),
            (day(2026, 12, 17), Some(SOURCE_ENDING), "14 days left"),
            (day(2026, 12, 17), None, "already said today"),
            (day(2026, 12, 18), Some(SOURCE_ENDING), "a new day"),
            (day(2026, 12, 31), Some(SOURCE_ENDING), "the last day"),
            (day(2027, 1, 2), Some(SOURCE_ENDING), "already over"),
        ] {
            assert_eq!(note(raw, today, &latch), logged, "{why}");
        }
    }

    #[test]
    fn test_note_on_unreadable_value_never_hides_a_later_readable_one() {
        let latch = DailyLatch::new();
        let today = day(2026, 12, 30);
        assert_eq!(note("", today, &latch), Some(SOURCE_UNREADABLE));
        assert_eq!(note("NA", today, &latch), None);
        assert_eq!(note("31/12/2026", today, &latch), Some(SOURCE_ENDING));
    }

    #[test]
    fn test_note_on_gauge_goes_negative_and_ignores_unreadable_values() {
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let latch = DailyLatch::new();
        let days_left = || totals.gauge("tv_dhan_data_plan_days_left");
        metrics::with_local_recorder(&totals, || {
            note("NA", day(2027, 1, 2), &latch);
            assert_eq!(days_left(), None, "never read: no value, not 0");
            note("31/12/2026", day(2027, 1, 2), &latch);
            assert_eq!(days_left(), Some(-2.0));
            note("NA", day(2027, 1, 3), &latch);
            assert_eq!(days_left(), Some(-2.0));
        });
    }

    /// Only a readable date is handed on, and the same date read again is a
    /// new reading (the day's message may still be owed).
    #[test]
    fn test_note_on_hands_on_every_readable_date_and_no_unreadable_one() {
        let latch = DailyLatch::new();
        let (sender, mut readings) = watch::channel(None);
        let today = day(2026, 12, 27);
        for unreadable in ["", "NA", "0001-01-01 00:00:00.0"] {
            note_on(unreadable, today, &latch, &sender);
            assert!(!readings.has_changed().unwrap(), "{unreadable}");
        }
        for _ in 0..2 {
            note_on("31/12/2026", today, &latch, &sender);
            assert!(readings.has_changed().unwrap());
            let held = *readings.borrow_and_update();
            let reading = held.unwrap();
            assert_eq!(reading.ends_on, day(2026, 12, 31));
            assert_eq!(reading.days_left(), 4);
        }
        note_on("NA", today, &latch, &sender);
        assert!(!readings.has_changed().unwrap());
    }

    #[test]
    fn test_days_left_counts_calendar_days_and_goes_negative() {
        for (read_on, expected) in [
            (day(2026, 12, 17), 14),
            (day(2026, 12, 31), 0),
            (day(2027, 1, 5), -5),
        ] {
            let reading = DataPlanReading {
                read_on,
                ends_on: day(2026, 12, 31),
            };
            assert_eq!(reading.days_left(), expected);
        }
    }

    #[test]
    fn test_data_plan_detail_words_say_the_date_and_the_days() {
        let end = day(2027, 1, 8);
        for (today, words) in [
            (
                day(2026, 12, 24),
                "Dhan data plan ends 2027-01-08 (15 days left)",
            ),
            (
                day(2027, 1, 7),
                "Dhan data plan ends 2027-01-08 (1 day left)",
            ),
            (
                day(2027, 1, 8),
                "Dhan data plan ends 2027-01-08 (0 days left)",
            ),
            (day(2027, 1, 9), "Dhan data plan ended 2027-01-08"),
        ] {
            assert_eq!(describe_end(end, today), words);
        }
    }

    #[test]
    fn test_note_data_plan_validity_reaches_subscribe_data_plan_readings() {
        // Other tests of this process publish too, so only presence is judged;
        // the value handed on is pinned by the `note_on` test above.
        note_data_plan_validity("2099-01-31 09:37:52.0");
        let held = *subscribe_data_plan_readings().borrow();
        assert!(held.is_some(), "the newest reading is already held");
        // The words come from that same reading, not from a store of their own.
        let words = data_plan_detail().unwrap();
        assert!(words.starts_with("Dhan data plan ends 2"), "{words}");
    }

    #[test]
    fn test_note_data_plan_validity_sets_the_days_left_from_today() {
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let ends = Utc::now().with_timezone(&ist_offset()).date_naive() + chrono::Days::new(400);
        metrics::with_local_recorder(&totals, || {
            note_data_plan_validity(&ends.format("%Y-%m-%d 09:37:52.0").to_string());
        });
        let left = totals.gauge("tv_dhan_data_plan_days_left");
        // One day of slack for a run that crosses IST midnight.
        assert!(
            matches!(left, Some(days) if (399.0..=400.0).contains(&days)),
            "{left:?}"
        );
    }
}
