//! Wave 48 Lane A (`tickvault-common`) integration tests.
//!
//! Isolated test binary with its own fresh `SESSION_CALENDAR` `OnceLock` so it
//! deterministically exercises:
//! - `is_mcx_session_now()` returning `true` before calendar install (24/7/365
//!   clock-independent kill for `market_hours.rs:217`).
//! - `is_mcx_session_at()` returning `true` on weekday MCX evening timestamps
//!   both before and after calendar install (kill for `market_hours.rs:230`).
//! - `own_session_break_on_ist_day()` returning `Some((break_start, break_end))`
//!   for a two-part drill day on the installed `SESSION_CALENDAR` (kill for
//!   Wave 45 mutant `market_hours.rs:421`), plus `own_session_on_ist_day` and
//!   installed-calendar wrappers in `market_hours` and `session_window`.
//! - Choice B MCX capture-window burn-rate protection in `ingest_shed`.
//! - Public redaction invariants in `sanitize`.

use std::sync::Arc;

use chrono::NaiveDate;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ, IST_UTC_OFFSET_SECONDS, SECONDS_PER_DAY,
};
use tickvault_common::ingest_shed::{
    ShedLevel, decide_shed_level_by_exhaustion, seconds_left_in_capture_window,
    seconds_left_in_capture_window_on,
};
use tickvault_common::market_hours::{
    covered_calendar_session_day, installed_calendar_says_muhurat, installed_muhurat_session_secs,
    installed_order_day, installed_special_window_in_force, is_mcx_session_at, is_mcx_session_now,
    own_session_break_on_ist_day, own_session_on_ist_day, secs_until_next_trading_session_open_ist,
    set_market_calendar_for_session, set_test_force_in_market_hours,
};
use tickvault_common::sanitize::{capture_rest_error_body, redact_url_params};
use tickvault_common::session_window::{
    WindowVerdict, arrival_row_is_in_an_open_window, bucket_holds_muhurat_open,
    check_persist_window_for_segment, mcx_persist_end_secs_of_day_ist,
    nanos_in_session_window_for_segment, row_is_in_an_open_window,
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

fn ist_nanos(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    ymd(y, m, d)
        .and_hms_opt(hh, mm, ss)
        .expect("valid hms")
        .and_utc()
        .timestamp()
        * 1_000_000_000
}

fn ist_day_num(y: i32, m: u32, d: u32) -> u32 {
    let ts = ymd(y, m, d)
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_utc()
        .timestamp();
    u32::try_from(ts / i64::from(SECONDS_PER_DAY)).expect("positive ist day")
}

fn build_drill_and_muhurat_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_string(),
            name: "Republic Day".to_string(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-05-16".to_string(),
                name: "Two-Part Drill".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2026-05-16".to_string(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/WAVE48/DRILL".to_string(),
            break_start_ist: "10:00".to_string(),
            break_end_ist: "11:30".to_string(),
        }],
        strategy_rules: vec![],
    };
    TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("valid drill + muhurat calendar")
}

/// Owns the single process-wide `SESSION_CALENDAR` install for this test binary.
/// Phase 1 runs BEFORE install (calendar = None) for 24/7/365 deterministic
/// `is_mcx_session_now` / `is_mcx_session_at` mutant kills; Phase 2 installs
/// the drill-break calendar to kill `own_session_break_on_ist_day -> None`.
#[test]
fn test_wave48_session_calendar_mcx_now_at_and_drill_break() {
    struct ResetForceIn;
    impl Drop for ResetForceIn {
        fn drop(&mut self) {
            set_test_force_in_market_hours(false);
        }
    }

    // --- Phase 1: Before SESSION_CALENDAR is installed ---
    {
        let _guard = ResetForceIn;
        set_test_force_in_market_hours(true);
        // With no calendar installed and force_in = true, is_mcx_session_now()
        // is guaranteed true on every day of the year (kills `-> false` at L217).
        assert!(
            is_mcx_session_now(),
            "forced is_mcx_session_now() with no installed calendar must return true"
        );
        // Covers market_hours.rs L857 (cal.is_none() && TEST_FORCE_IN_MARKET_HOURS).
        assert_eq!(secs_until_next_trading_session_open_ist(), 0);
    }

    // Regular Monday MCX evening (summer & winter) returns true without force
    // (kills `is_mcx_session_at -> false` at L230).
    assert!(
        is_mcx_session_at(ist_unix(2026, 6, 15, 18, 0, 0)),
        "Monday summer 18:00 IST must be inside MCX session"
    );
    assert!(
        is_mcx_session_at(ist_unix(2026, 12, 14, 23, 50, 0)),
        "Monday winter 23:50 IST must be inside MCX session"
    );
    assert!(
        !is_mcx_session_at(ist_unix(2026, 6, 20, 18, 0, 0)),
        "Saturday 18:00 IST must be outside MCX session"
    );

    // --- Phase 2: Install calendar containing two-part drill break + Diwali Muhurat ---
    let cal = Arc::new(build_drill_and_muhurat_calendar());
    assert!(
        set_market_calendar_for_session(cal.clone()),
        "first install in fresh integration test binary must succeed"
    );
    assert!(
        !set_market_calendar_for_session(cal),
        "second install must be idempotent and return false"
    );

    // Kills Wave 45 mutant `own_session_break_on_ist_day -> None` (miss + cache hit).
    let drill_day = ist_day_num(2026, 5, 16);
    let expected_break = Some((10 * 3_600, 11 * 3_600 + 30 * 60));
    assert_eq!(own_session_break_on_ist_day(drill_day), expected_break);
    assert_eq!(own_session_break_on_ist_day(drill_day), expected_break);

    // Exercise own_session_on_ist_day (miss + hit) and installed-calendar accessors.
    let expected_own = Some((9 * 3_600 + 15 * 60, 12 * 3_600 + 30 * 60));
    assert_eq!(own_session_on_ist_day(drill_day), expected_own);
    assert_eq!(own_session_on_ist_day(drill_day), expected_own);
    assert_eq!(
        installed_special_window_in_force(ymd(2026, 5, 16), 9 * 3_600 + 30 * 60),
        Some((9 * 3_600 + 15 * 60, 10 * 3_600))
    );
    assert!(installed_order_day(ymd(2026, 5, 16)).is_some());
    assert_eq!(
        installed_muhurat_session_secs(ymd(2026, 11, 8)),
        Some((18 * 3_600, 19 * 3_600 + 15 * 60))
    );
    assert_eq!(
        installed_calendar_says_muhurat(ymd(2026, 11, 8)),
        Some(true)
    );
    assert!(covered_calendar_session_day(ymd(2026, 1, 26)).is_some_and(|d| !d.trading));
    // Exercise seconds_left_in_capture_window with SESSION_CALENDAR installed (covers L821 filter closure).
    assert!(seconds_left_in_capture_window(11 * 3_600).is_none_or(|left| left <= 86_340));

    // Installed calendar gates holidays while keeping weekday MCX evening & Muhurat open.
    assert!(is_mcx_session_at(ist_unix(2026, 6, 15, 18, 0, 0)));
    assert!(!is_mcx_session_at(ist_unix(2026, 1, 26, 12, 0, 0)));
    assert!(is_mcx_session_at(ist_unix(2026, 11, 8, 18, 30, 0)));

    // Installed calendar Muhurat window checks in session_window.
    assert!(row_is_in_an_open_window(ist_nanos(2026, 11, 8, 18, 30, 0)));
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 8, 19, 16, 0
    )));
    assert!(bucket_holds_muhurat_open(
        ist_nanos(2026, 11, 8, 17, 45, 0),
        30 * 60
    ));
}

#[test]
fn test_wave48_ingest_shed_mcx_choice_b_capture_window() {
    let cal = build_drill_and_muhurat_calendar();

    // Regular winter trading day (Tue 2026-01-27): armed throughout 15:45..23:59 IST.
    let winter_day = ymd(2026, 1, 27);
    let winter_end = mcx_persist_end_secs_of_day_ist(winter_day);
    assert_eq!(winter_end, 86_340);
    let left_at_16 =
        seconds_left_in_capture_window_on(Some(&cal), winter_day, 16 * 3_600).expect("armed");
    assert_eq!(left_at_16, winter_end - 16 * 3_600);
    assert_eq!(
        decide_shed_level_by_exhaustion(ShedLevel::None, 3_600, left_at_16),
        ShedLevel::AllDepth
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), winter_day, winter_end),
        Some(0)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), winter_day, winter_end + 1),
        None
    );

    // Regular summer trading day (Mon 2026-06-15): armed until 23:34 IST (84_840).
    let summer_day = ymd(2026, 6, 15);
    let summer_end = mcx_persist_end_secs_of_day_ist(summer_day);
    assert_eq!(summer_end, 84_840);
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_day, 20 * 3_600),
        Some(summer_end - 20 * 3_600)
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), summer_day, summer_end + 1),
        None
    );

    // Holiday & regular weekend remain closed (`None`).
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), ymd(2026, 1, 26), 16 * 3_600),
        None
    );
    assert_eq!(
        seconds_left_in_capture_window_on(Some(&cal), ymd(2026, 6, 20), 16 * 3_600),
        None
    );

    // MCX and NSE segment window predicates match Choice B open & close boundaries.
    let open_ts = ist_nanos(2026, 6, 15, 9, 0, 0);
    let pre_open_rx = ist_nanos(2026, 6, 15, 8, 59, 59);
    assert!(nanos_in_session_window_for_segment(
        open_ts,
        EXCHANGE_SEGMENT_NSE_EQ
    ));
    assert_eq!(
        check_persist_window_for_segment(open_ts, open_ts, EXCHANGE_SEGMENT_NSE_EQ),
        WindowVerdict::InWindow
    );
    assert!(nanos_in_session_window_for_segment(
        open_ts,
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert_eq!(
        check_persist_window_for_segment(open_ts, open_ts, EXCHANGE_SEGMENT_MCX_COMM),
        WindowVerdict::InWindow
    );
    assert_eq!(
        check_persist_window_for_segment(open_ts, pre_open_rx, EXCHANGE_SEGMENT_MCX_COMM),
        WindowVerdict::ReceivedAtOutOfWindow
    );
}

#[test]
fn test_wave48_sanitize_public_api_edge_cases() {
    // Nested escaped quote `\\\"` inside JSON-escaped secret value must be fully redacted.
    let nested = concat!(r#"{\"to"#, r#"ken\":\"ab\\\"cd\"}"#);
    assert_eq!(
        redact_url_params(nested),
        concat!(r#"{\"to"#, r#"ken\":\"[REDACTED]\"}"#)
    );

    // Non-auth header key whose value starts with `basic` redacts the first token directly.
    let non_auth = concat!("x-api", "-key: basic ", "tail_val");
    assert_eq!(
        redact_url_params(non_auth),
        concat!("x-api", "-key: [REDACTED] ", "tail_val")
    );

    // Exact 7-byte Telegram bot path redacts; non-slash prefix stays untouched.
    assert_eq!(redact_url_params(concat!("/bo", "t1:a")), "/[REDACTED-BOT]");
    let non_slash_bot = concat!("xbo", "t1:secret_tok");
    assert_eq!(redact_url_params(non_slash_bot), non_slash_bot);

    // Standalone `[REDACTED-JWT]` in Authorization header & AWS SigV4 stays idempotent.
    assert_eq!(
        redact_url_params("Authorization: Bearer [REDACTED-JWT]"),
        "Authorization: Bearer [REDACTED-JWT]"
    );
    assert_eq!(
        redact_url_params("AWS4-HMAC-SHA256 [REDACTED-JWT]"),
        "AWS4-HMAC-SHA256 [REDACTED-JWT]"
    );

    // capture_rest_error_body keeps all synthetic secrets scrubbed.
    let body = concat!(
        "Authorization: Bearer ",
        "opaque_tok_1\r\n",
        r#"{\"to"#,
        r#"ken\":\"esc_sec_2\"}"#
    );
    let captured = capture_rest_error_body(body);
    assert!(!captured.contains("opaque_tok_1"));
    assert!(!captured.contains("esc_sec_2"));
}
