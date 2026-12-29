//! Wave 51 MCX Choice B midnight rollover (`07:30 IST`), weekend `FullDay`
//! (Union Budget Saturday/Sunday) calendar helpers, MCX-aware next-open sleep
//! schedule, and `ingest_shed` capture-window cap tests.

use std::sync::Arc;

use chrono::{Datelike, Days, NaiveDate, Utc, Weekday};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS, IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::ingest_shed::seconds_left_in_capture_window_on;
use tickvault_common::market_hours::{
    has_mcx_evening_session_on, installed_has_mcx_evening_session, installed_is_weekend_full_day,
    is_trading_or_mcx_session_at, is_trading_or_mcx_session_now,
    is_trading_or_mcx_session_with_calendar, is_weekend_date, is_weekend_full_day_on,
    ist_secs_and_mcx_recovery_close_at, now_ist_secs_and_mcx_recovery_close,
    secs_until_next_trading_or_mcx_open_ist, secs_until_next_trading_or_mcx_open_with,
    set_market_calendar_for_session, set_test_force_in_market_hours,
};
use tickvault_common::session_window::{
    ARCHIVE_ROLLOVER_SECS_IST, archive_session_day, archive_session_day_0730,
    mcx_persist_end_secs_of_day_ist, session_secs_since_midnight_0730,
    session_secs_since_trading_day_midnight,
};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;

fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid test date")
}

fn ist_unix(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    ymd(y, m, d)
        .and_hms_opt(hh, mm, ss)
        .expect("valid hms")
        .and_utc()
        .timestamp()
        - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn base_trading_config() -> TradingConfig {
    TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:45:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![],
        nse_mock_trading_dates: vec![],
    }
}

fn build_wave51_calendar() -> TradingCalendar {
    let mut cfg = base_trading_config();
    cfg.nse_holidays = vec![
        NseHolidayEntry {
            date: "2026-01-26".to_owned(),
            name: "Republic Day".to_owned(),
        },
        NseHolidayEntry {
            date: "2026-03-03".to_owned(),
            name: "Holi".to_owned(),
        },
    ];
    cfg.muhurat_trading_dates = vec![
        // Union Budget Saturday promoted to FullDay below (09:00..15:45, no MCX evening).
        MuhuratTradingEntry {
            date: "2026-01-31".to_owned(),
            name: "Union Budget Saturday".to_owned(),
            session_start_ist: "09:00".to_owned(),
            session_end_ist: "15:45".to_owned(),
        },
        // Two-part Saturday drill with midday break (10:00..11:30).
        MuhuratTradingEntry {
            date: "2026-05-16".to_owned(),
            name: "Two-Part Drill Saturday".to_owned(),
            session_start_ist: "09:15".to_owned(),
            session_end_ist: "12:30".to_owned(),
        },
        // Regular summer weekday with late special session past 23:30 summer MCX close.
        MuhuratTradingEntry {
            date: "2026-06-16".to_owned(),
            name: "Late Summer Special".to_owned(),
            session_start_ist: "23:35".to_owned(),
            session_end_ist: "23:50".to_owned(),
        },
        // Shortened weekday replacing ordinary hours (`own_session_secs == Some((10:00, 13:00))`).
        MuhuratTradingEntry {
            date: "2026-06-18".to_owned(),
            name: "Shortened Thursday".to_owned(),
            session_start_ist: "10:00".to_owned(),
            session_end_ist: "13:00".to_owned(),
        },
        // Diwali Sunday Muhurat (18:00..19:00).
        MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Diwali 2026".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:00".to_owned(),
        },
        // Dual-session winter Wednesday with pre-09:00 Muhurat window (07:30..08:30).
        MuhuratTradingEntry {
            date: "2026-11-18".to_owned(),
            name: "Early Weekday Muhurat".to_owned(),
            session_start_ist: "07:30".to_owned(),
            session_end_ist: "08:30".to_owned(),
        },
        // Dual-session winter Thursday with evening Muhurat window (18:00..19:00).
        MuhuratTradingEntry {
            date: "2026-11-19".to_owned(),
            name: "Evening Weekday Muhurat".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:00".to_owned(),
        },
    ];
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![
            SpecialDayEntry {
                date: "2026-01-31".to_owned(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/BUDGET/2026".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            },
            SpecialDayEntry {
                date: "2026-05-16".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/DRILL/2026".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            },
        ],
        strategy_rules: vec![],
    };
    TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("valid Wave 51 calendar")
}

#[test]
fn test_archive_session_day_0730() {
    assert_eq!(ARCHIVE_ROLLOVER_SECS_IST, 27_000);

    let dec28 = ymd(2026, 12, 28);
    let dec29 = ymd(2026, 12, 29);
    assert_eq!(archive_session_day_0730(dec29, 0), dec28);
    assert_eq!(archive_session_day_0730(dec29, 5 * 60), dec28);
    assert_eq!(archive_session_day_0730(dec29, 26_999), dec28);
    assert_eq!(archive_session_day_0730(dec29, 27_000), dec29);
    assert_eq!(archive_session_day_0730(dec29, 27_001), dec29);
    assert_eq!(archive_session_day_0730(dec29, 86_399), dec29);

    // Year boundary: 2027-01-01 before 07:30 rolls back to 2026-12-31.
    let dec31 = ymd(2026, 12, 31);
    let jan1 = ymd(2027, 1, 1);
    assert_eq!(archive_session_day_0730(jan1, 0), dec31);
    assert_eq!(archive_session_day_0730(jan1, 5 * 60), dec31);
    assert_eq!(archive_session_day_0730(jan1, 26_999), dec31);
    assert_eq!(archive_session_day_0730(jan1, 27_000), jan1);

    // Saturating fallback at NaiveDate::MIN (pred_opt() == None).
    assert_eq!(archive_session_day_0730(NaiveDate::MIN, 0), NaiveDate::MIN);

    // Legacy 08:00 cutoff helper remains completely unchanged.
    assert_eq!(archive_session_day(jan1, 27_000), dec31);
    assert_eq!(archive_session_day(jan1, 28_799), dec31);
    assert_eq!(archive_session_day(jan1, 28_800), jan1);
}

#[test]
fn test_session_secs_since_midnight_0730() {
    assert_eq!(session_secs_since_midnight_0730(0), SECONDS_PER_DAY);
    assert_eq!(
        session_secs_since_midnight_0730(5 * 60),
        SECONDS_PER_DAY + 300
    );
    assert_eq!(
        session_secs_since_midnight_0730(26_999),
        SECONDS_PER_DAY + 26_999
    );
    assert_eq!(session_secs_since_midnight_0730(27_000), 27_000);
    assert_eq!(session_secs_since_midnight_0730(27_001), 27_001);
    assert_eq!(session_secs_since_midnight_0730(86_399), 86_399);

    // Legacy 08:00 cutoff helper remains completely unchanged.
    assert_eq!(
        session_secs_since_trading_day_midnight(27_000),
        SECONDS_PER_DAY + 27_000
    );
    assert_eq!(session_secs_since_trading_day_midnight(28_800), 28_800);
}

#[test]
fn test_is_weekend_date() {
    // Mon 2026-06-15 through Sun 2026-06-21 covers all 7 weekdays.
    assert!(!is_weekend_date(ymd(2026, 6, 15))); // Mon
    assert!(!is_weekend_date(ymd(2026, 6, 16))); // Tue
    assert!(!is_weekend_date(ymd(2026, 6, 17))); // Wed
    assert!(!is_weekend_date(ymd(2026, 6, 18))); // Thu
    assert!(!is_weekend_date(ymd(2026, 6, 19))); // Fri
    assert!(is_weekend_date(ymd(2026, 6, 20))); // Sat
    assert!(is_weekend_date(ymd(2026, 6, 21))); // Sun
    assert!(is_weekend_date(ymd(2026, 1, 31))); // Union Budget Saturday
}

#[test]
fn test_has_mcx_evening_session_on() {
    // Exhaustive 16-row truth table across every day of the week (Mon..Sun).
    let week = [
        ymd(2026, 6, 15), // Mon
        ymd(2026, 6, 16), // Tue
        ymd(2026, 6, 17), // Wed
        ymd(2026, 6, 18), // Thu
        ymd(2026, 6, 19), // Fri
        ymd(2026, 6, 20), // Sat
        ymd(2026, 6, 21), // Sun
    ];
    for date in week {
        let weekend = matches!(date.weekday(), Weekday::Sat | Weekday::Sun);
        for trading in [false, true] {
            for is_muhurat in [false, true] {
                for has_own_session in [false, true] {
                    let expected = trading && !weekend && !is_muhurat && !has_own_session;
                    assert_eq!(
                        has_mcx_evening_session_on(date, trading, is_muhurat, has_own_session),
                        expected,
                        "mismatch for {date} trading={trading} is_muhurat={is_muhurat} has_own_session={has_own_session}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_is_weekend_full_day_on() {
    // Exhaustive 16-row truth table across every day of the week (Mon..Sun).
    let week = [
        ymd(2026, 6, 15), // Mon
        ymd(2026, 6, 16), // Tue
        ymd(2026, 6, 17), // Wed
        ymd(2026, 6, 18), // Thu
        ymd(2026, 6, 19), // Fri
        ymd(2026, 6, 20), // Sat
        ymd(2026, 6, 21), // Sun
    ];
    for date in week {
        let weekend = matches!(date.weekday(), Weekday::Sat | Weekday::Sun);
        for trading in [false, true] {
            for is_muhurat in [false, true] {
                for has_own_session in [false, true] {
                    let expected = weekend && trading && !is_muhurat && !has_own_session;
                    assert_eq!(
                        is_weekend_full_day_on(date, trading, is_muhurat, has_own_session),
                        expected,
                        "mismatch for {date} trading={trading} is_muhurat={is_muhurat} has_own_session={has_own_session}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_is_trading_or_mcx_session_with_calendar() {
    let cal = build_wave51_calendar();

    // Regular summer weekday (Wed 2026-06-17): open [09:00, 23:30) IST,
    // including 15:53 IST deploy restart during live MCX evening.
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 8, 59, 59),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 9, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 15, 44, 59),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 15, 53, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 23, 29, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 23, 30, 0),
        false
    ));

    // Regular winter weekday (Wed 2026-12-16): open [09:00, 23:55) IST.
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 30, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 54, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 55, 0),
        false
    ));

    // US DST spring-forward (2026-03-08 Sun -> 2026-03-09 Mon) & fall-back (2026-11-01 Sun -> 2026-11-02 Mon).
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 3, 6, 23, 54, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 3, 6, 23, 55, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 3, 8, 12, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 3, 9, 23, 29, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 3, 9, 23, 30, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 10, 30, 23, 29, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 10, 30, 23, 30, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 1, 12, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 2, 23, 54, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 2, 23, 55, 0),
        false
    ));

    // Union Budget Saturday FullDay (2026-01-31): capped at 15:45 IST (no evening MCX).
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 8, 59, 59),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 9, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 15, 44, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 15, 45, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 18, 30, 0),
        false
    ));

    // Closed Sunday, NSE Holiday, Diwali Sunday Muhurat, dual-session weekday Muhurat, and own_session.
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 21, 12, 0, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 26, 12, 0, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 26, 12, 0, 0),
        true
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 17, 59, 59),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 59, 59),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 19, 0, 0),
        false
    ));
    // Pre-09:00 dual-session weekday Muhurat (2026-11-18 07:30..08:30 + 09:00..23:55).
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 18, 7, 30, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 18, 8, 30, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 18, 16, 0, 0),
        false
    ));
    // Shortened Thursday own_session_secs (2026-06-18 10:00..13:00).
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 9, 59, 59),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 10, 0, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 13, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 14, 0, 0),
        true
    ));

    // None calendar fallback & fail-closed extreme timestamps.
    assert!(is_trading_or_mcx_session_with_calendar(
        None,
        ist_unix(2026, 6, 17, 15, 53, 0),
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        None,
        ist_unix(2026, 6, 20, 12, 0, 0),
        false
    ));
    assert!(is_trading_or_mcx_session_with_calendar(
        None,
        ist_unix(2026, 6, 20, 12, 0, 0),
        true
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        None,
        i64::MAX,
        true
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        None,
        i64::MIN,
        true
    ));
}

#[test]
fn test_secs_until_next_mcx_aware_open() {
    let cal = build_wave51_calendar();

    // Regular summer weekday (Wed 2026-06-17): pre-open, 15:53 deploy restart, exact 23:29:59 vs 23:30:00.
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 17, 8, 59, 59)),
        Some(1)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 17, 9, 0, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 17, 15, 53, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 17, 23, 29, 59)),
        Some(0)
    );
    // Next day is shortened Thu 2026-06-18 (own_session 10:00..13:00), so Wed 23:30 wakes Thu 10:00 (10h30m = 37_800s)!
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 17, 23, 30, 0)),
        Some(10 * 3_600 + 30 * 60)
    );

    // Regular summer Monday 2026-06-15 23:30:00 -> Tue 2026-06-16 09:00:00 (9h30m = 34_200s).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 15, 23, 29, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 15, 23, 30, 0)),
        Some(9 * 3_600 + 30 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 15, 23, 30, 1)),
        Some(9 * 3_600 + 30 * 60 - 1)
    );

    // Regular winter weekday (Wed 2026-12-16): 23:54:59 open vs 23:55:00 closed -> Thu 09:00 (9h05m = 32_700s).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 12, 16, 23, 54, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 12, 16, 23, 55, 0)),
        Some(9 * 3_600 + 5 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 12, 16, 23, 55, 1)),
        Some(9 * 3_600 + 5 * 60 - 1)
    );

    // US DST spring-forward (2026-03-08 -> 2026-03-09) & fall-back (2026-11-01 -> 2026-11-02).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 3, 6, 23, 54, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 3, 6, 23, 55, 0)),
        Some(
            u64::try_from(ist_unix(2026, 3, 9, 9, 0, 0) - ist_unix(2026, 3, 6, 23, 55, 0))
                .expect("pos")
        )
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 3, 8, 12, 0, 0)),
        Some(21 * 3_600)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 3, 9, 23, 29, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 3, 9, 23, 30, 0)),
        Some(9 * 3_600 + 30 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 10, 30, 23, 29, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 10, 30, 23, 30, 0)),
        Some(
            u64::try_from(ist_unix(2026, 11, 2, 9, 0, 0) - ist_unix(2026, 10, 30, 23, 30, 0))
                .expect("pos")
        )
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 1, 12, 0, 0)),
        Some(21 * 3_600)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 2, 23, 54, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 2, 23, 55, 0)),
        Some(9 * 3_600 + 5 * 60)
    );

    // Union Budget Saturday FullDay (2026-01-31):
    // Fri 23:55 wakes Sat 09:00; Sat 15:44:59 open, Sat 15:45:00 sleeps to Mon 2026-02-02 09:00!
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 30, 23, 55, 0)),
        Some(9 * 3_600 + 5 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 31, 8, 59, 59)),
        Some(1)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 31, 9, 0, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 31, 15, 44, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 31, 15, 45, 0)),
        Some(
            u64::try_from(ist_unix(2026, 2, 2, 9, 0, 0) - ist_unix(2026, 1, 31, 15, 45, 0))
                .expect("pos")
        )
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 31, 18, 30, 0)),
        Some(
            u64::try_from(ist_unix(2026, 2, 2, 9, 0, 0) - ist_unix(2026, 1, 31, 18, 30, 0))
                .expect("pos")
        )
    );

    // Closed holiday (Mon 2026-01-26 Republic Day) + weekend: Fri 23:55 -> Tue 2026-01-27 09:00.
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 23, 23, 55, 0)),
        Some(
            u64::try_from(ist_unix(2026, 1, 27, 9, 0, 0) - ist_unix(2026, 1, 23, 23, 55, 0))
                .expect("pos")
        )
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 1, 26, 12, 0, 0)),
        Some(21 * 3_600)
    );

    // Diwali Sunday Muhurat (2026-11-08 18:00..19:00).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 7, 12, 0, 0)),
        Some(30 * 3_600)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 8, 17, 59, 59)),
        Some(1)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 8, 18, 0, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 8, 18, 59, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 8, 19, 0, 0)),
        Some(14 * 3_600)
    );

    // Two-part Saturday drill (2026-05-16 09:15..10:00, break 10:00..11:30, 11:30..12:30).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 5, 16, 9, 14, 59)),
        Some(1)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 5, 16, 9, 30, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 5, 16, 10, 0, 0)),
        Some(90 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 5, 16, 11, 30, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 5, 16, 12, 30, 0)),
        Some(
            u64::try_from(ist_unix(2026, 5, 18, 9, 0, 0) - ist_unix(2026, 5, 16, 12, 30, 0))
                .expect("pos")
        )
    );

    // Dual-session weekdays: pre-09:00 Muhurat (2026-11-18), evening Muhurat (2026-11-19),
    // and late post-summer-MCX special session (2026-06-16 23:35..23:50).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 17, 23, 55, 0)),
        Some(7 * 3_600 + 35 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 18, 7, 0, 0)),
        Some(30 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 18, 7, 30, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 18, 8, 30, 0)),
        Some(30 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 18, 23, 55, 0)),
        Some(9 * 3_600 + 5 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 19, 8, 0, 0)),
        Some(3_600)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 11, 19, 16, 0, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 16, 23, 30, 0)),
        Some(5 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 16, 23, 35, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 16, 23, 50, 0)),
        Some(9 * 3_600 + 10 * 60)
    );

    // Custom own_session_secs shortened weekday (Thu 2026-06-18 10:00..13:00).
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 18, 9, 15, 0)),
        Some(45 * 60)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 18, 10, 0, 0)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 18, 12, 59, 59)),
        Some(0)
    );
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(ist_unix(2026, 6, 18, 13, 0, 0)),
        Some(20 * 3_600)
    );

    // 14-day lookahead boundary: 13 closed days + 14th open -> Some; 14 closed days -> None.
    let mut shut13 = base_trading_config();
    // Mon 2026-07-06 through Fri 2026-07-17 (10 weekdays -> 13 calendar days from Sun 2026-07-05:
    // Mon 6..Sun 19 = 14 days if we also close Mon 20, or Sun 5 -> 13 closed days Mon 6..Sat 18,
    // wait: Sun 2026-07-05 + 14 = Sun 2026-07-19 (weekend). Use Mon 2026-07-06 + 14 = Mon 2026-07-20!).
    let mut d = ymd(2026, 7, 7);
    for _ in 0..13 {
        if !is_weekend_date(d) {
            shut13.nse_holidays.push(NseHolidayEntry {
                date: d.format("%Y-%m-%d").to_string(),
                name: "Closed".to_owned(),
            });
        }
        d = d.succ_opt().expect("next day");
    }
    let cal_day14_open = TradingCalendar::from_config(&shut13).expect("valid");
    // Mon 2026-07-06 23:30 IST -> 13 closed days (Tue Jul 7 .. Sun Jul 19), day 14 = Mon Jul 20 09:00!
    assert_eq!(
        cal_day14_open.secs_until_next_mcx_aware_open(ist_unix(2026, 7, 6, 23, 30, 0)),
        Some(
            u64::try_from(ist_unix(2026, 7, 20, 9, 0, 0) - ist_unix(2026, 7, 6, 23, 30, 0))
                .expect("pos")
        )
    );
    // Closing Mon 2026-07-20 makes all 14 lookahead days closed -> returns None.
    shut13.nse_holidays.push(NseHolidayEntry {
        date: "2026-07-20".to_owned(),
        name: "Closed Day 14".to_owned(),
    });
    let cal_all14_closed = TradingCalendar::from_config(&shut13).expect("valid");
    assert_eq!(
        cal_all14_closed.secs_until_next_mcx_aware_open(ist_unix(2026, 7, 6, 23, 30, 0)),
        None
    );

    // Out-of-range timestamps return None cleanly.
    assert_eq!(cal.secs_until_next_mcx_aware_open(i64::MAX), None);
    assert_eq!(cal.secs_until_next_mcx_aware_open(i64::MIN), None);

    // Legacy `secs_until_next_market_open` stays completely unchanged (16:00 is post-close).
    assert!(
        cal.secs_until_next_market_open(ist_unix(2026, 6, 17, 16, 0, 0))
            .expect("some")
            > 0
    );
}

#[test]
fn test_secs_until_next_trading_or_mcx_open_with() {
    let cal = build_wave51_calendar();

    // With calendar: matches secs_until_next_mcx_aware_open on weekday MCX evening & Budget Saturday.
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), ist_unix(2026, 6, 17, 15, 53, 0)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), ist_unix(2026, 1, 31, 15, 44, 59)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), ist_unix(2026, 1, 31, 15, 45, 0)),
        u64::try_from(ist_unix(2026, 2, 2, 9, 0, 0) - ist_unix(2026, 1, 31, 15, 45, 0))
            .expect("pos")
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), ist_unix(2026, 11, 8, 18, 30, 0)),
        0
    );

    // Without calendar (`None`): Mon–Fri open [09:00, mcx_close(today)), weekend sleeps to Mon 09:00.
    // Summer Wed 2026-06-17.
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 17, 8, 59, 59)),
        1
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 17, 9, 0, 0)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 17, 15, 53, 0)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 17, 23, 29, 59)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 17, 23, 30, 0)),
        9 * 3_600 + 30 * 60
    );
    // Winter Wed 2026-12-16.
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 12, 16, 23, 54, 59)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 12, 16, 23, 55, 0)),
        9 * 3_600 + 5 * 60
    );
    // Fri post-close -> Mon 09:00 (3 days), Sat -> Mon 09:00 (2 days), Sun -> Mon 09:00 (1 day).
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 19, 23, 30, 0)),
        57 * 3_600 + 30 * 60
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 12, 18, 23, 55, 0)),
        57 * 3_600 + 5 * 60
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 20, 12, 0, 0)),
        45 * 3_600
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 6, 21, 12, 0, 0)),
        21 * 3_600
    );
    // US DST transitions with calendar = None.
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 3, 8, 12, 0, 0)),
        21 * 3_600
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 3, 9, 23, 30, 0)),
        9 * 3_600 + 30 * 60
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 11, 1, 12, 0, 0)),
        21 * 3_600
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 11, 2, 23, 54, 59)),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(None, ist_unix(2026, 11, 2, 23, 55, 0)),
        9 * 3_600 + 5 * 60
    );

    // Out-of-range fallback executes cleanly without panic (both Some and None calendar).
    assert!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), i64::MAX)
            <= u64::from(SECONDS_PER_DAY)
    );
    assert!(secs_until_next_trading_or_mcx_open_with(None, i64::MIN) <= u64::from(SECONDS_PER_DAY));
}

#[test]
fn test_seconds_left_in_capture_window_on_budget_saturday_and_winter_friday() {
    let cal = build_wave51_calendar();

    // Budget Saturday FullDay (2026-01-31): capped at TICK_PERSIST_END_SECS_OF_DAY_IST (15:45 = 56_700).
    let budget_sat = ymd(2026, 1, 31);
    assert_eq!(TICK_PERSIST_END_SECS_OF_DAY_IST, 56_700);
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), budget_sat, 9 * 3_600),
        Some(56_700 - 32_400)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), budget_sat, 56_699),
        Some(1)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), budget_sat, 56_700),
        Some(0)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), budget_sat, 56_701),
        None
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), budget_sat, 18 * 3_600),
        None
    );

    // Winter Friday (2026-01-30): armed through MCX persist end (23:59 = 86_340).
    let winter_fri = ymd(2026, 1, 30);
    assert_eq!(mcx_persist_end_secs_of_day_ist(winter_fri), 86_340);
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), winter_fri, 86_339),
        Some(1)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), winter_fri, 86_340),
        Some(0)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), winter_fri, 86_341),
        None
    );

    // Summer weekday (2026-06-17): armed through 23:34 (84_840).
    let summer_wed = ymd(2026, 6, 17);
    assert_eq!(mcx_persist_end_secs_of_day_ist(summer_wed), 84_840);
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_wed, 84_839),
        Some(1)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_wed, 84_840),
        Some(0)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_wed, 84_841),
        None
    );

    // Summer weekday with late special session (2026-06-16 23:35..23:50) preserves `.max(special_end)`.
    let summer_late = ymd(2026, 6, 16);
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_late, 23 * 3_600 + 49 * 60 + 59),
        Some(1)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_late, 23 * 3_600 + 50 * 60 + 1),
        None
    );

    // Custom own_session_secs shortened weekday (2026-06-18 10:00..13:00) preserves own_end.
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), ymd(2026, 6, 18), 13 * 3_600 - 1),
        Some(1)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), ymd(2026, 6, 18), 13 * 3_600 + 1),
        None
    );

    // None calendar preserves fallback to mcx_persist_end_secs_of_day_ist.
    assert_eq!(
        seconds_left_in_capture_window_on(None, budget_sat, 86_339),
        Some(1)
    );
}

/// Owns the single process-wide `SESSION_CALENDAR` `OnceLock` in this integration
/// test binary so Phase 1 exercises the uninstalled (`None`) branch and Phase 2
/// exercises the installed (`Some(cal)`) branch deterministically 24/7/365.
#[test]
fn test_installed_has_mcx_evening_session_and_installed_is_weekend_full_day_and_clock_helpers() {
    struct ResetOverrides;
    impl Drop for ResetOverrides {
        fn drop(&mut self) {
            set_test_force_in_market_hours(false);
        }
    }

    // --- Phase 1: Before SESSION_CALENDAR is installed ---
    assert!(installed_has_mcx_evening_session(ymd(2025, 6, 18))); // Wed
    assert!(!installed_has_mcx_evening_session(ymd(2026, 1, 31))); // Sat
    assert!(!installed_has_mcx_evening_session(ymd(2026, 11, 8))); // Sun
    assert!(!installed_is_weekend_full_day(ymd(2025, 6, 18)));
    assert!(!installed_is_weekend_full_day(ymd(2026, 1, 31)));
    assert!(!installed_is_weekend_full_day(ymd(2026, 11, 8)));

    {
        let _guard = ResetOverrides;
        set_test_force_in_market_hours(true);
        assert!(is_trading_or_mcx_session_now());
        assert!(is_trading_or_mcx_session_at(ist_unix(2025, 6, 18, 2, 0, 0)));
        assert!(!is_trading_or_mcx_session_at(i64::MIN));
        assert_eq!(secs_until_next_trading_or_mcx_open_ist(), 0);
    }

    assert!(is_trading_or_mcx_session_at(ist_unix(
        2025, 6, 18, 15, 53, 0
    )));
    assert!(!is_trading_or_mcx_session_at(ist_unix(
        2025, 6, 18, 23, 30, 0
    )));
    assert!(secs_until_next_trading_or_mcx_open_ist() <= 3 * u64::from(SECONDS_PER_DAY));

    // --- Phase 2: Install synthetic calendar closing today_ist & tomorrow_ist (if weekdays) ---
    let now_ist_secs = Utc::now().timestamp() + IST_UTC_OFFSET_SECONDS_I64;
    let today_ist = chrono::DateTime::from_timestamp(now_ist_secs, 0)
        .expect("valid IST timestamp")
        .date_naive();
    let tomorrow_ist = today_ist
        .checked_add_days(Days::new(1))
        .expect("tomorrow date");

    let mut cfg = base_trading_config();
    cfg.nse_holidays.push(NseHolidayEntry {
        date: "2025-03-14".to_owned(),
        name: "Holi 2025".to_owned(),
    });
    for (idx, day) in [today_ist, tomorrow_ist].into_iter().enumerate() {
        if !is_weekend_date(day) && day != ymd(2025, 3, 14) {
            cfg.nse_holidays.push(NseHolidayEntry {
                date: day.format("%Y-%m-%d").to_string(),
                name: format!("Wave51 Closed Day {idx}"),
            });
        }
    }
    cfg.muhurat_trading_dates = vec![
        MuhuratTradingEntry {
            date: "2025-06-19".to_owned(),
            name: "Shortened Own Session".to_owned(),
            session_start_ist: "10:00".to_owned(),
            session_end_ist: "13:00".to_owned(),
        },
        MuhuratTradingEntry {
            date: "2026-01-31".to_owned(),
            name: "Union Budget Saturday".to_owned(),
            session_start_ist: "09:00".to_owned(),
            session_end_ist: "15:45".to_owned(),
        },
        MuhuratTradingEntry {
            date: "2026-05-16".to_owned(),
            name: "Drill Saturday".to_owned(),
            session_start_ist: "09:15".to_owned(),
            session_end_ist: "12:30".to_owned(),
        },
        MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Diwali Sunday Muhurat".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:00".to_owned(),
        },
    ];
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![
            SpecialDayEntry {
                date: "2026-01-31".to_owned(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/BUDGET/2026".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            },
            SpecialDayEntry {
                date: "2026-05-16".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/DRILL/2026".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            },
        ],
        strategy_rules: vec![],
    };
    let cal = Arc::new(
        TradingCalendar::from_config(&cfg)
            .and_then(|c| c.with_special_days(&special))
            .expect("valid Phase 2 calendar"),
    );
    assert!(
        set_market_calendar_for_session(cal.clone()),
        "first install in isolated integration test binary must succeed"
    );
    assert!(!set_market_calendar_for_session(cal));

    // installed_has_mcx_evening_session with installed calendar.
    assert!(installed_has_mcx_evening_session(ymd(2025, 6, 18))); // Regular Wed
    assert!(!installed_has_mcx_evening_session(ymd(2025, 3, 14))); // Holiday Fri
    assert!(!installed_has_mcx_evening_session(ymd(2025, 6, 19))); // Own-session Thu
    assert!(!installed_has_mcx_evening_session(ymd(2026, 1, 31))); // Budget Sat FullDay
    assert!(!installed_has_mcx_evening_session(ymd(2026, 5, 16))); // Drill Sat
    assert!(!installed_has_mcx_evening_session(ymd(2026, 11, 8))); // Diwali Sun Muhurat

    // installed_is_weekend_full_day with installed calendar.
    assert!(installed_is_weekend_full_day(ymd(2026, 1, 31))); // Budget Sat FullDay
    assert!(!installed_is_weekend_full_day(ymd(2026, 1, 24))); // Regular Sat
    assert!(!installed_is_weekend_full_day(ymd(2026, 5, 16))); // Drill Sat
    assert!(!installed_is_weekend_full_day(ymd(2026, 11, 8))); // Diwali Sun Muhurat
    assert!(!installed_is_weekend_full_day(ymd(2025, 6, 18))); // Regular Wed

    // is_trading_or_mcx_session_at uses installed calendar.
    assert!(is_trading_or_mcx_session_at(ist_unix(
        2026, 1, 31, 15, 44, 59
    )));
    assert!(!is_trading_or_mcx_session_at(ist_unix(
        2026, 1, 31, 15, 45, 0
    )));
    assert!(!is_trading_or_mcx_session_at(ist_unix(
        2025, 3, 14, 12, 0, 0
    )));
    assert!(is_trading_or_mcx_session_at(ist_unix(
        2026, 11, 8, 18, 30, 0
    )));
    assert!(!is_trading_or_mcx_session_at(ist_unix(
        2026, 11, 8, 19, 0, 0
    )));

    // With today_ist closed in the installed calendar, force_in must NOT make
    // is_trading_or_mcx_session_now return true, secs_until_next_trading_or_mcx_open_ist return 0,
    // or now_ist_secs_and_mcx_recovery_close leak the MCX evening close.
    {
        let _guard = ResetOverrides;
        set_test_force_in_market_hours(true);
        assert!(
            !is_trading_or_mcx_session_now(),
            "installed calendar with today closed must keep is_trading_or_mcx_session_now() false"
        );
        assert!(
            secs_until_next_trading_or_mcx_open_ist() > 0,
            "installed calendar with today closed must return > 0 even when force_in is true"
        );
        let (sod_closed, close_closed) = now_ist_secs_and_mcx_recovery_close(55_800);
        assert!(sod_closed < SECONDS_PER_DAY);
        assert_eq!(
            close_closed, 55_800,
            "installed calendar with today closed must return default_close even when force_in is true"
        );
        let (sod_closed2, close_closed2) = now_ist_secs_and_mcx_recovery_close(55_801);
        assert!(sod_closed2 < SECONDS_PER_DAY);
        assert_eq!(close_closed2, 55_801);
    }
}

#[test]
fn test_ist_secs_and_mcx_recovery_close_at() {
    let cal = build_wave51_calendar();
    const DEFAULT_CLOSE: u32 = 55_800; // 15:30:00 IST

    // Summer regular weekday (Tue 2026-07-14 20:15:30 IST -> 23:30 = 84_600).
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 7, 14, 20, 15, 30),
            DEFAULT_CLOSE,
        ),
        (72_930, 84_600)
    );

    // Winter regular weekday (Tue 2026-12-29 20:15:30 IST -> 23:55 = 86_100).
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 12, 29, 20, 15, 30),
            DEFAULT_CLOSE,
        ),
        (72_930, 86_100)
    );

    // Single-timestamp midnight consistency across Winter Friday -> Budget Saturday FullDay.
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 1, 30, 23, 59, 59),
            DEFAULT_CLOSE,
        ),
        (86_399, 86_100)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 1, 31, 0, 0, 0),
            DEFAULT_CLOSE,
        ),
        (0, DEFAULT_CLOSE)
    );

    // Budget Saturday FullDay (2026-01-31 14:00:00 IST -> default_close).
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 1, 31, 14, 0, 0),
            DEFAULT_CLOSE,
        ),
        (50_400, DEFAULT_CLOSE)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(Some(&cal), ist_unix(2026, 1, 31, 14, 0, 0), 55_801),
        (50_400, 55_801)
    );

    // Closed Sunday (2026-02-01 12:00:00 IST -> default_close).
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 2, 1, 12, 0, 0),
            DEFAULT_CLOSE,
        ),
        (43_200, DEFAULT_CLOSE)
    );

    // Diwali Sunday Muhurat (2026-11-08) AND weekday Muhurat (2026-11-19) -> default_close.
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 11, 8, 18, 30, 0),
            DEFAULT_CLOSE,
        ),
        (66_600, DEFAULT_CLOSE)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 11, 19, 18, 30, 0),
            DEFAULT_CLOSE,
        ),
        (66_600, DEFAULT_CLOSE)
    );

    // Shortened own_session weekday (Thu 2026-06-18 11:00:00 IST) -> default_close.
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 6, 18, 11, 0, 0),
            DEFAULT_CLOSE,
        ),
        (39_600, DEFAULT_CLOSE)
    );

    // NSE weekday holiday (Mon 2026-01-26 Republic Day) -> default_close.
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(
            Some(&cal),
            ist_unix(2026, 1, 26, 12, 0, 0),
            DEFAULT_CLOSE,
        ),
        (43_200, DEFAULT_CLOSE)
    );

    // None calendar fallback: weekday uses MCX close, weekend uses default_close.
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(None, ist_unix(2026, 7, 14, 20, 15, 30), DEFAULT_CLOSE,),
        (72_930, 84_600)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(None, ist_unix(2026, 12, 29, 20, 15, 30), DEFAULT_CLOSE,),
        (72_930, 86_100)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(None, ist_unix(2026, 1, 31, 14, 0, 0), DEFAULT_CLOSE),
        (50_400, DEFAULT_CLOSE)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(None, ist_unix(2026, 2, 1, 12, 0, 0), DEFAULT_CLOSE),
        (43_200, DEFAULT_CLOSE)
    );

    // Out-of-range timestamps fail closed to default_close without panicking.
    let (sod_max, close_max) =
        ist_secs_and_mcx_recovery_close_at(Some(&cal), i64::MAX, DEFAULT_CLOSE);
    assert!(sod_max < SECONDS_PER_DAY);
    assert_eq!(close_max, DEFAULT_CLOSE);
    let (sod_min, close_min) = ist_secs_and_mcx_recovery_close_at(None, i64::MIN, 55_801);
    assert!(sod_min < SECONDS_PER_DAY);
    assert_eq!(close_min, 55_801);
}

#[test]
fn test_now_ist_secs_and_mcx_recovery_close() {
    let (sod, close) = now_ist_secs_and_mcx_recovery_close(55_800);
    assert!(sod < SECONDS_PER_DAY);
    assert!(close >= 55_800);
    assert!(
        close == 55_800 || close == 84_600 || close == 86_100,
        "unexpected recovery close: {close}"
    );

    let (sod2, close2) = now_ist_secs_and_mcx_recovery_close(55_801);
    assert!(sod2 < SECONDS_PER_DAY);
    assert!(close2 >= 55_801);
    assert!(
        close2 == 55_801 || close2 == 84_600 || close2 == 86_100,
        "unexpected recovery close for 55_801: {close2}"
    );
}
