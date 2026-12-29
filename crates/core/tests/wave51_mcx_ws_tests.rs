//! Wave 51 `crates/core` MCX Choice B evening-session & Budget Saturday
//! weekend-`FullDay` integration tests.
//!
//! Covers:
//! 1. [`main_recovery_sample_ms_until`] across summer/winter MCX close,
//!    Budget Saturday `15:30` close, `09:15` continuous open, non-main feed,
//!    never-delivered first dial, negative/huge elapsed ms, and parity with
//!    4-arg [`main_recovery_sample_ms`].
//! 2. [`segment_session_end_secs_ist`] for `McxComm` on winter Friday,
//!    summer Tuesday, Union Budget Saturday, and Sunday vs NSE/BSE segments.
//! 3. MCX-aware calendar session & next-open sleep semantics matching
//!    `order_update_connection` (`15:53` weekday MCX restart, summer
//!    `23:29:59`/`23:30:00`, winter `23:54:59`/`23:55:00`, Budget Saturday
//!    `15:44:59`/`15:45:00`, Diwali Sunday Muhurat, closed holiday).
//! 4. Production source-scan wiring guards across `market_hours_gate.rs`,
//!    `order_update_connection.rs`, `activity_watchdog.rs`, and
//!    `pool_supervisor.rs`.

use std::fs;
use std::path::PathBuf;

use chrono::NaiveDate;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::market_hours::is_trading_or_mcx_session_with_calendar;
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::pipeline::tick_gap_detector::segment_session_end_secs_ist;
use tickvault_core::websocket::pool_supervisor::{
    CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST, MAIN_RECOVERY_WINDOW_CLOSE_SECS_OF_DAY_IST,
    main_recovery_sample_ms, main_recovery_sample_ms_until,
};

fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid test date")
}

fn ist_unix(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
    ymd(year, month, day)
        .and_hms_opt(hour, min, sec)
        .expect("valid hms")
        .and_utc()
        .timestamp()
        - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn build_wave51_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:45:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_owned(),
            name: "Republic Day".to_owned(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-01-31".to_owned(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2026-01-31".to_owned(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/BUDGET/2026".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        strategy_rules: vec![],
    };
    TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("wave51 calendar builds")
}

fn read_core_prod_source(rel_from_core: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel_from_core);
    let src = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    tickvault_common::source_scan::production_region(&src)
        .unwrap_or_else(|| src.split("#[cfg(test)]").next().unwrap_or(&src).to_owned())
}

// ---------------------------------------------------------------------------
// 1. pool_supervisor::main_recovery_sample_ms_until
// ---------------------------------------------------------------------------

#[test]
fn test_main_recovery_sample_ms_until_summer_winter_budget_sat_and_guards() {
    let summer_close = mcx_close_secs_of_day_ist(ymd(2026, 6, 16));
    let winter_close = mcx_close_secs_of_day_ist(ymd(2026, 12, 18));
    let budget_sat_close = MAIN_RECOVERY_WINDOW_CLOSE_SECS_OF_DAY_IST;

    assert_eq!(summer_close, 23 * 3_600 + 30 * 60);
    assert_eq!(winter_close, 23 * 3_600 + 55 * 60);
    assert_eq!(budget_sat_close, 15 * 3_600 + 30 * 60);
    assert_eq!(CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST, 9 * 3_600 + 15 * 60);

    // Summer weekday: 23:29:59 sampled, 23:30:00 excluded.
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1_500, summer_close - 1, summer_close),
        Some(1_500)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1_500, summer_close, summer_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1_500, summer_close + 1, summer_close),
        None
    );

    // Winter weekday: 23:30:00 and 23:54:59 sampled, 23:55:00 excluded.
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 2_250, summer_close, winter_close),
        Some(2_250)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 2_250, winter_close - 1, winter_close),
        Some(2_250)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 2_250, winter_close, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 2_250, winter_close + 1, winter_close),
        None
    );

    // Budget Saturday FullDay (15:30 close): 15:29:59 sampled, 15:30:00 excluded.
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 750, budget_sat_close - 1, budget_sat_close),
        Some(750)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 750, budget_sat_close, budget_sat_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 750, 16 * 3_600, budget_sat_close),
        None
    );

    // Pre-open boundary: 09:14:59 excluded, 09:15:00 included only if dial started >= 09:15:00.
    let open = CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST;
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 0, open - 1, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 0, open, winter_close),
        Some(0)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1, open, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1_000, open + 1, winter_close),
        Some(1_000)
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, 1_001, open + 1, winter_close),
        None
    );

    // Non-main feed, never-delivered, negative elapsed, and huge elapsed are always rejected.
    let evening_ist = 20 * 3_600;
    assert_eq!(
        main_recovery_sample_ms_until(false, true, 500, evening_ist, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, false, 500, evening_ist, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, -1, evening_ist, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, i64::MIN, evening_ist, winter_close),
        None
    );
    assert_eq!(
        main_recovery_sample_ms_until(true, true, i64::MAX, evening_ist, winter_close),
        None
    );

    // Legacy 4-arg wrapper delegates identically to budget_sat_close (15:30 IST).
    for secs in [
        open - 1,
        open,
        budget_sat_close - 1,
        budget_sat_close,
        evening_ist,
    ] {
        assert_eq!(
            main_recovery_sample_ms(true, true, 500, secs),
            main_recovery_sample_ms_until(true, true, 500, secs, budget_sat_close),
            "4-arg wrapper must match 5-arg helper at secs={secs}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. tick_gap_detector::segment_session_end_secs_ist
// ---------------------------------------------------------------------------

#[test]
fn test_segment_session_end_secs_ist_mcx_weekday_vs_weekend_and_nse_segments() {
    let winter_friday = ymd(2026, 12, 18); // Friday (winter US EST)
    let summer_tuesday = ymd(2026, 6, 16); // Tuesday (summer US EDT)
    let budget_saturday = ymd(2026, 1, 31); // Saturday (winter Budget FullDay)
    let summer_saturday = ymd(2026, 6, 20); // Saturday (summer)
    let winter_sunday = ymd(2026, 2, 1); // Sunday (winter)
    let summer_sunday = ymd(2026, 6, 21); // Sunday (summer)

    assert_eq!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST, 86_100);
    assert_eq!(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, 84_600);
    assert_eq!(TICK_PERSIST_END_SECS_OF_DAY_IST, 56_700);

    // MCX_COMM: full evening session on weekdays, capped at 15:45 IST on Sat/Sun.
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, winter_friday),
        86_100
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, summer_tuesday),
        84_600
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, budget_saturday),
        56_700
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, summer_saturday),
        56_700
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, winter_sunday),
        56_700
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, summer_sunday),
        56_700
    );

    // Non-MCX segments always close at 15:45 IST (56_700) on every date.
    for seg in [
        ExchangeSegment::IdxI,
        ExchangeSegment::NseEquity,
        ExchangeSegment::NseFno,
        ExchangeSegment::BseEquity,
        ExchangeSegment::BseFno,
        ExchangeSegment::NseCurrency,
        ExchangeSegment::BseCurrency,
    ] {
        for date in [
            winter_friday,
            summer_tuesday,
            budget_saturday,
            summer_saturday,
            winter_sunday,
            summer_sunday,
        ] {
            assert_eq!(
                segment_session_end_secs_ist(seg, date),
                56_700,
                "{seg:?} on {date} must close at 15:45 IST"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 3. MCX-aware session & next-open sleep contract for order_update_connection
// ---------------------------------------------------------------------------

#[test]
fn test_order_update_mcx_session_and_post_close_sleep_boundaries() {
    let cal = build_wave51_calendar();

    // 15:53 IST weekday MCX restart: active session, 0s sleep.
    let restart_1553 = ist_unix(2026, 6, 16, 15, 53, 0);
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        restart_1553,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(restart_1553), Some(0));

    // Summer Tuesday 2026-06-16: 23:29:59 active, 23:30:00 closed -> sleeps 9h30m to Wed 09:00.
    let sum_before = ist_unix(2026, 6, 16, 23, 29, 59);
    let sum_close = ist_unix(2026, 6, 16, 23, 30, 0);
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        sum_before,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(sum_before), Some(0));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        sum_close,
        false
    ));
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(sum_close),
        Some(9 * 3_600 + 30 * 60)
    );

    // Winter Friday 2026-12-18: 23:54:59 active, 23:55:00 closed -> sleeps to Monday 09:00.
    let win_before = ist_unix(2026, 12, 18, 23, 54, 59);
    let win_close = ist_unix(2026, 12, 18, 23, 55, 0);
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        win_before,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(win_before), Some(0));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        win_close,
        false
    ));
    // Friday 23:55 -> Monday 09:00 = 57h 05m = 205_500s.
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(win_close),
        Some(57 * 3_600 + 5 * 60)
    );

    // Union Budget Saturday 2026-01-31 FullDay: 15:44:59 active, 15:45:00 closed (no MCX evening).
    let budget_before = ist_unix(2026, 1, 31, 15, 44, 59);
    let budget_close = ist_unix(2026, 1, 31, 15, 45, 0);
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        budget_before,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(budget_before), Some(0));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        budget_close,
        false
    ));
    // Saturday 15:45 -> Monday 2026-02-02 09:00 = 41h 15m = 148_500s.
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(budget_close),
        Some(41 * 3_600 + 15 * 60)
    );

    // Diwali Sunday 2026-11-08 Muhurat 18:00..19:15 IST.
    let diwali_pre = ist_unix(2026, 11, 8, 17, 59, 59);
    let diwali_in = ist_unix(2026, 11, 8, 18, 0, 0);
    let diwali_post = ist_unix(2026, 11, 8, 19, 15, 0);
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        diwali_pre,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(diwali_pre), Some(1));
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        diwali_in,
        false
    ));
    assert_eq!(cal.secs_until_next_mcx_aware_open(diwali_in), Some(0));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        diwali_post,
        false
    ));
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(diwali_post),
        Some(13 * 3_600 + 45 * 60)
    );

    // Closed NSE holiday (Republic Day 2026-01-26): closed both daytime and evening.
    let holiday_day = ist_unix(2026, 1, 26, 12, 0, 0);
    let holiday_eve = ist_unix(2026, 1, 26, 20, 0, 0);
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        holiday_day,
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        holiday_eve,
        false
    ));
    assert_eq!(
        cal.secs_until_next_mcx_aware_open(holiday_day),
        Some(21 * 3_600)
    );
}

// ---------------------------------------------------------------------------
// 4. Wave 51 core WebSocket wiring guards
// ---------------------------------------------------------------------------

#[test]
fn test_wave51_core_ws_modules_wire_mcx_aware_helpers() {
    let gate = read_core_prod_source("src/websocket/market_hours_gate.rs");
    assert!(gate.contains("if is_trading_or_mcx_session_now()"));
    assert!(gate.contains("secs_until_next_trading_or_mcx_open_ist()"));
    assert!(!gate.contains("if is_trading_session_now()"));

    let order_ws = read_core_prod_source("src/websocket/order_update_connection.rs");
    assert!(order_ws.contains("market_hours_gate::defer_until_market_open_ist("));
    assert!(
        order_ws.contains(
            "market_hours: tickvault_common::market_hours::is_trading_or_mcx_session_now()"
        )
    );
    assert!(order_ws.contains(".secs_until_next_mcx_aware_open(now_utc)"));
    assert!(order_ws.contains("is_trading_or_mcx_session_with_calendar("));

    let watchdog = read_core_prod_source("src/websocket/activity_watchdog.rs");
    assert!(watchdog.contains("if is_trading_or_mcx_session_now()"));
    assert!(!watchdog.contains("if is_trading_session_now()"));

    let supervisor = read_core_prod_source("src/websocket/pool_supervisor.rs");
    assert!(supervisor.contains("pub const fn main_recovery_sample_ms_until("));
    assert!(supervisor.contains("now_ist_secs_and_mcx_recovery_close("));
    assert!(supervisor.contains("if let Some(sample_ms) = main_recovery_sample_ms_until("));
    assert!(!supervisor.contains("main_recovery_close_secs_ist_now"));
}
