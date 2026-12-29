//! Wave 51 integration tests for `crates/app` Part 1 schedulers:
//! drain_hold, evening_drain, close_seal, mid_session_exit, deferred_depth_pass,
//! daily_archive_boot, tick_conservation, brutex_export_boot,
//! contract_name_repair_boot, order_records_boot, and order_runtime.
//!
//! Pins Budget Saturday `FullDay` (`2026-01-31`), closed Sunday (`2026-02-01`),
//! winter Friday (`2026-01-30`), summer Tuesday (`2026-07-14`), Diwali Muhurat
//! Sunday (`2026-11-08`), weekday holiday (`2026-01-26`), shortened/drill
//! `own_session` days, and the Dec 31 -> Jan 1 (`07:29:59` vs `07:30:00` IST)
//! rollover boundary across all 11 scheduler modules.

use std::sync::{Arc, Once};

use chrono::NaiveDate;
use tickvault_app::brutex_export_boot::{
    EXPORT_OPEN_SECS_IST, candle_final_target_secs, candle_final_target_secs_on,
    post_mcx_export_due,
};
use tickvault_app::contract_name_repair_boot::{
    REPAIR_START_SECS_OF_DAY_IST, RepairRunState, repair_is_due,
};
use tickvault_app::daily_archive_boot::{
    ARCHIVE_WINDOW_END_SECS_IST, should_measure_session_on, sweep_waits_for_mcx,
};
use tickvault_app::dhan_feed_stack::close_seal::{ClosePlan, mcx_close_seal_cutoff};
use tickvault_app::dhan_feed_stack::deferred_depth_pass::{
    AFTER_CLOSE_DEPTH_START_SECS_IST, AFTER_CLOSE_DEPTH_STOP_SECS_IST,
    in_after_close_window_for_mcx, in_after_close_window_installed, secs_until_window_for_mcx,
    secs_until_window_installed,
};
use tickvault_app::dhan_feed_stack::mid_session_exit::is_mid_session_exit_for_segment_at;
use tickvault_app::drain_hold::{
    hold_session_day_at, in_ssm_write_window, stop_follows_tonights_hold_at,
    uses_early_ssm_write_window,
};
use tickvault_app::evening_drain::{is_mcx_trading_day, restart_blocked_by_mcx_session};
use tickvault_app::order_records_boot::{RECORDS_OPEN_SECS_IST, days_to_check};
use tickvault_app::order_runtime::{
    daily_reset_secs_for_date, mark_channel_close_is_mid_session, reset_epoch_at,
};
use tickvault_app::tick_conservation::{
    TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST, conservation_check_secs_for_day,
    conservation_loop_target, conservation_session_day_and_secs, secs_until_check_for_day,
    session_window_nanos,
};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ, IST_UTC_OFFSET_SECONDS,
    MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS, SECONDS_PER_DAY,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::market_hours::{SessionDayInfo, set_market_calendar_for_session};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;

const NANOS_PER_SEC: i64 = 1_000_000_000;

const TRADING: SessionDayInfo = SessionDayInfo {
    trading: true,
    muhurat_end_secs: None,
};
const CLOSED: SessionDayInfo = SessionDayInfo {
    trading: false,
    muhurat_end_secs: None,
};

fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid test date")
}

fn hms(h: u32, m: u32, s: u32) -> u32 {
    h * 3_600 + m * 60 + s
}

fn ist_epoch_secs(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
    date.and_hms_opt(h, m, s)
        .expect("valid hms")
        .and_utc()
        .timestamp()
}

fn ist_utc_secs(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
    ist_epoch_secs(date, h, m, s) - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn ist_day_of(date: NaiveDate) -> i64 {
    ist_epoch_secs(date, 0, 0, 0).div_euclid(i64::from(SECONDS_PER_DAY))
}

fn build_wave51_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:15:00".to_owned(),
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
            // Promoted to FullDay below (Union Budget Saturday, 09:00..15:45, no MCX evening).
            MuhuratTradingEntry {
                date: "2026-01-31".to_owned(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            },
            // Two-part Saturday drill (own_session_secs).
            MuhuratTradingEntry {
                date: "2026-05-16".to_owned(),
                name: "Two-Part Drill Saturday".to_owned(),
                session_start_ist: "09:15".to_owned(),
                session_end_ist: "12:30".to_owned(),
            },
            // Shortened weekday (own_session_secs).
            MuhuratTradingEntry {
                date: "2026-06-18".to_owned(),
                name: "Shortened Thursday".to_owned(),
                session_start_ist: "10:00".to_owned(),
                session_end_ist: "13:00".to_owned(),
            },
            // Diwali Muhurat Sunday (18:00..19:00).
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali 2026".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:00".to_owned(),
            },
            // Dual-session open weekday Muhurat (regular weekday + 18:00..19:00 evening).
            MuhuratTradingEntry {
                date: "2026-11-11".to_owned(),
                name: "Dual Session Weekday Muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:00".to_owned(),
            },
        ],
        nse_mock_trading_dates: Vec::new(),
    };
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
        strategy_rules: Vec::new(),
    };
    TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("valid Wave 51 calendar")
}

fn ensure_wave51_calendar_installed() -> TradingCalendar {
    static INIT: Once = Once::new();
    let cal = build_wave51_calendar();
    INIT.call_once(|| {
        let _ = set_market_calendar_for_session(Arc::new(build_wave51_calendar()));
    });
    cal
}

#[test]
fn test_wave51_evening_drain_mcx_trading_day_and_restart_blocked() {
    let _cal = ensure_wave51_calendar_installed();
    let holiday_mon = ymd(2026, 1, 26);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let drill_sat = ymd(2026, 5, 16);
    let shortened_thu = ymd(2026, 6, 18);
    let summer_tue = ymd(2026, 7, 14);
    let muhurat_sun = ymd(2026, 11, 8);
    let dec31 = ymd(2026, 12, 31);
    let jan1 = ymd(2027, 1, 1);

    // Only regular weekday trading days (no Muhurat / no own_session / not weekend) run MCX evening.
    assert!(is_mcx_trading_day(winter_fri));
    assert!(is_mcx_trading_day(summer_tue));
    assert!(is_mcx_trading_day(dec31));
    assert!(is_mcx_trading_day(jan1));
    assert!(!is_mcx_trading_day(budget_sat));
    assert!(!is_mcx_trading_day(closed_sun));
    assert!(!is_mcx_trading_day(holiday_mon));
    assert!(!is_mcx_trading_day(muhurat_sun));
    assert!(!is_mcx_trading_day(drill_sat));
    assert!(!is_mcx_trading_day(shortened_thu));

    // Budget Saturday never blocks evening WAL drain restarts (neither evening nor Sunday 00:02).
    assert!(!restart_blocked_by_mcx_session(budget_sat, hms(16, 30, 0)));
    assert!(!restart_blocked_by_mcx_session(budget_sat, hms(20, 0, 0)));
    assert!(!restart_blocked_by_mcx_session(budget_sat, hms(23, 55, 0)));
    assert!(!restart_blocked_by_mcx_session(closed_sun, hms(0, 2, 0)));
    assert!(!restart_blocked_by_mcx_session(closed_sun, hms(16, 30, 0)));

    // Winter Friday blocks through 00:03:59 Saturday (session day = Friday), clears at 00:04:00.
    assert!(restart_blocked_by_mcx_session(winter_fri, hms(16, 30, 0)));
    assert!(restart_blocked_by_mcx_session(winter_fri, hms(23, 55, 0)));
    assert!(restart_blocked_by_mcx_session(budget_sat, hms(0, 3, 59)));
    assert!(!restart_blocked_by_mcx_session(budget_sat, hms(0, 4, 0)));

    // Summer Tuesday clears at 23:39:00.
    assert!(restart_blocked_by_mcx_session(summer_tue, hms(23, 38, 59)));
    assert!(!restart_blocked_by_mcx_session(summer_tue, hms(23, 39, 0)));

    // Dec 31 -> Jan 1 year rollover: Jan 1 00:03:59 still belongs to winter Dec 31.
    assert!(restart_blocked_by_mcx_session(jan1, hms(0, 3, 59)));
    assert!(!restart_blocked_by_mcx_session(jan1, hms(0, 4, 0)));
}

#[test]
fn test_uses_early_ssm_write_window_budget_saturday_and_drain_hold() {
    let _cal = ensure_wave51_calendar_installed();
    let holiday_mon = ymd(2026, 1, 26);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let drill_sat = ymd(2026, 5, 16);
    let summer_tue = ymd(2026, 7, 14);
    let muhurat_sun = ymd(2026, 11, 8);
    let dec31 = ymd(2026, 12, 31);
    let jan1 = ymd(2027, 1, 1);

    // Budget Saturday FullDay, Diwali Muhurat, and Saturday Drill all use the early 16:15 SSM write window.
    assert!(uses_early_ssm_write_window(budget_sat));
    assert!(uses_early_ssm_write_window(muhurat_sun));
    assert!(uses_early_ssm_write_window(drill_sat));
    // Closed weekends, holidays, and regular weekdays do NOT.
    assert!(!uses_early_ssm_write_window(closed_sun));
    assert!(!uses_early_ssm_write_window(holiday_mon));
    assert!(!uses_early_ssm_write_window(winter_fri));
    assert!(!uses_early_ssm_write_window(summer_tue));

    // Early SSM write window opens at 16:15 IST for Budget Sat vs 00:00 IST for regular weekdays.
    let early_sat = uses_early_ssm_write_window(budget_sat);
    let early_fri = uses_early_ssm_write_window(winter_fri);
    assert!(!in_ssm_write_window(u64::from(hms(16, 14, 59)), early_sat));
    assert!(in_ssm_write_window(u64::from(hms(16, 15, 0)), early_sat));
    assert!(in_ssm_write_window(u64::from(hms(23, 59, 59)), early_sat));
    assert!(in_ssm_write_window(u64::from(hms(7, 29, 59)), early_sat));
    assert!(!in_ssm_write_window(u64::from(hms(7, 30, 0)), early_sat));

    assert!(!in_ssm_write_window(u64::from(hms(16, 15, 0)), early_fri));
    assert!(!in_ssm_write_window(u64::from(hms(23, 59, 59)), early_fri));
    assert!(in_ssm_write_window(0, early_fri));
    assert!(in_ssm_write_window(u64::from(hms(7, 29, 59)), early_fri));
    assert!(!in_ssm_write_window(u64::from(hms(7, 30, 0)), early_fri));

    // Dec 31 -> Jan 1 rollover boundary on hold_session_day_at and fail-loud stop_follows_tonights_hold_at.
    assert_eq!(hold_session_day_at(jan1, hms(7, 29, 59)), dec31);
    assert_eq!(hold_session_day_at(jan1, hms(7, 39, 59)), dec31);
    assert_eq!(hold_session_day_at(jan1, hms(7, 40, 0)), jan1);
    assert!(!stop_follows_tonights_hold_at(budget_sat, hms(16, 45, 0)));
}

#[test]
fn test_wave51_close_seal_mcx_budget_saturday_seals_at_154905() {
    let _cal = ensure_wave51_calendar_installed();
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let summer_tue = ymd(2026, 7, 14);
    let muhurat_sun = ymd(2026, 11, 8);

    // Budget Saturday FullDay: MCX seals at 15:49:05 IST (not 23:59:05).
    let sat_day = ist_day_of(budget_sat);
    let sat_plan = ClosePlan::build(sat_day, true, None);
    let sat_wm = u32::try_from(ist_epoch_secs(budget_sat, 15, 39, 50)).expect("u32");
    let sat_before_open_wm = u32::try_from(ist_epoch_secs(budget_sat, 8, 59, 59)).expect("u32");
    let sat_154904 = u32::try_from(ist_epoch_secs(budget_sat, 15, 49, 4)).expect("u32");
    let sat_154905 = u32::try_from(ist_epoch_secs(budget_sat, 15, 49, 5)).expect("u32");
    let sat_164500 = u32::try_from(ist_epoch_secs(budget_sat, 16, 45, 0)).expect("u32");

    assert_eq!(mcx_close_seal_cutoff(sat_154904, sat_wm, sat_day), 0);
    assert_eq!(
        mcx_close_seal_cutoff(sat_154905, sat_before_open_wm, sat_day),
        0
    );
    assert_eq!(
        mcx_close_seal_cutoff(sat_154905, sat_wm, sat_day),
        sat_164500
    );
    assert_eq!(
        sat_plan.cutoff_for_segment(sat_154904, sat_wm, EXCHANGE_SEGMENT_MCX_COMM),
        0
    );
    assert_eq!(
        sat_plan.cutoff_for_segment(sat_154905, sat_wm, EXCHANGE_SEGMENT_MCX_COMM),
        sat_164500
    );

    // Winter Friday: MCX must NOT seal at 15:49:05; seals at 23:59:05.
    let fri_day = ist_day_of(winter_fri);
    let fri_wm = u32::try_from(ist_epoch_secs(winter_fri, 15, 20, 0)).expect("u32");
    let fri_154905 = u32::try_from(ist_epoch_secs(winter_fri, 15, 49, 5)).expect("u32");
    let fri_235904 = u32::try_from(ist_epoch_secs(winter_fri, 23, 59, 4)).expect("u32");
    let fri_235905 = u32::try_from(ist_epoch_secs(winter_fri, 23, 59, 5)).expect("u32");
    assert_eq!(mcx_close_seal_cutoff(fri_154905, fri_wm, fri_day), 0);
    assert_eq!(mcx_close_seal_cutoff(fri_235904, fri_wm, fri_day), 0);
    assert!(mcx_close_seal_cutoff(fri_235905, fri_wm, fri_day) > 0);

    // Summer Tuesday: MCX must NOT seal at 15:49:05; seals at 23:34:05.
    let tue_day = ist_day_of(summer_tue);
    let tue_wm = u32::try_from(ist_epoch_secs(summer_tue, 15, 20, 0)).expect("u32");
    let tue_154905 = u32::try_from(ist_epoch_secs(summer_tue, 15, 49, 5)).expect("u32");
    let tue_233404 = u32::try_from(ist_epoch_secs(summer_tue, 23, 34, 4)).expect("u32");
    let tue_233405 = u32::try_from(ist_epoch_secs(summer_tue, 23, 34, 5)).expect("u32");
    assert_eq!(mcx_close_seal_cutoff(tue_154905, tue_wm, tue_day), 0);
    assert_eq!(mcx_close_seal_cutoff(tue_233404, tue_wm, tue_day), 0);
    assert!(mcx_close_seal_cutoff(tue_233405, tue_wm, tue_day) > 0);

    // Muhurat Sunday (18:00..19:00): seals at 19:04:05.
    let muh_day = ist_day_of(muhurat_sun);
    let muh_wm = u32::try_from(ist_epoch_secs(muhurat_sun, 18, 30, 0)).expect("u32");
    let muh_183000 = u32::try_from(ist_epoch_secs(muhurat_sun, 18, 30, 0)).expect("u32");
    let muh_190405 = u32::try_from(ist_epoch_secs(muhurat_sun, 19, 4, 5)).expect("u32");
    assert_eq!(mcx_close_seal_cutoff(muh_183000, muh_wm, muh_day), 0);
    assert!(mcx_close_seal_cutoff(muh_190405, muh_wm, muh_day) > 0);
}

#[test]
fn test_wave51_mid_session_exit_budget_saturday_and_closed_sunday() {
    let _cal = ensure_wave51_calendar_installed();
    let holiday_mon = ymd(2026, 1, 26);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);
    let muhurat_sun = ymd(2026, 11, 8);

    // Budget Saturday FullDay: MCX is mid-session ONLY in [09:00, 15:45), so a clean 16:45 stop seals!
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 8, 59, 59),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 9, 0, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 15, 44, 59),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 15, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 16, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));

    // Non-MCX segment on Budget Sat matches [09:00, 15:45).
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 15, 44, 59),
        EXCHANGE_SEGMENT_NSE_EQ
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(budget_sat, 15, 45, 0),
        EXCHANGE_SEGMENT_NSE_EQ
    ));

    // Closed Sunday & NSE holiday: manual runs are NEVER mid-session for MCX.
    for closed in [closed_sun, holiday_mon] {
        for (h, m) in [(10, 0), (15, 0), (18, 0), (22, 0)] {
            assert!(
                !is_mid_session_exit_for_segment_at(
                    ist_epoch_secs(closed, h, m, 0),
                    EXCHANGE_SEGMENT_MCX_COMM
                ),
                "{closed} {h:02}:{m:02} must not be mid-session"
            );
        }
    }

    // Winter Friday & Summer Tuesday retain evening MCX protection.
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(winter_fri, 16, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(winter_fri, 23, 58, 59),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(winter_fri, 23, 59, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(summer_tue, 23, 33, 59),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(summer_tue, 23, 34, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));

    // Muhurat Sunday (18:00..19:00): mid-session during Muhurat, seals after close.
    assert!(is_mid_session_exit_for_segment_at(
        ist_epoch_secs(muhurat_sun, 18, 30, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_epoch_secs(muhurat_sun, 19, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
}

#[test]
fn test_wave51_deferred_depth_pass_budget_saturday_opens_at_1550() {
    let _cal = ensure_wave51_calendar_installed();
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);

    let start = u32::try_from(AFTER_CLOSE_DEPTH_START_SECS_IST).expect("u32");
    // Budget Saturday FullDay opens at 15:50 IST (not 23:59).
    assert!(!in_after_close_window_for_mcx(budget_sat, start - 1));
    assert!(in_after_close_window_for_mcx(budget_sat, start));
    assert!(in_after_close_window_installed(
        budget_sat,
        AFTER_CLOSE_DEPTH_START_SECS_IST
    ));
    assert_eq!(
        secs_until_window_for_mcx(budget_sat, u64::from(hms(15, 0, 0)), None),
        50 * 60
    );
    assert_eq!(
        secs_until_window_for_mcx(budget_sat, AFTER_CLOSE_DEPTH_START_SECS_IST, None),
        0
    );
    assert_eq!(
        secs_until_window_installed(budget_sat, AFTER_CLOSE_DEPTH_START_SECS_IST),
        0
    );

    // Closed Sunday also opens at 15:50 and keeps the overnight [00:00, 07:15) tail.
    assert!(in_after_close_window_for_mcx(closed_sun, start));
    assert_eq!(
        secs_until_window_for_mcx(closed_sun, AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1, None),
        0
    );

    // Winter Friday waits until 23:59; Summer Tuesday waits until 23:34.
    assert!(!in_after_close_window_for_mcx(winter_fri, start));
    assert!(!in_after_close_window_for_mcx(winter_fri, hms(23, 58, 59)));
    assert!(in_after_close_window_for_mcx(winter_fri, hms(23, 59, 0)));
    assert_eq!(
        secs_until_window_for_mcx(winter_fri, AFTER_CLOSE_DEPTH_START_SECS_IST, None),
        u64::from(hms(23, 59, 0)) - AFTER_CLOSE_DEPTH_START_SECS_IST
    );

    assert!(!in_after_close_window_for_mcx(summer_tue, start));
    assert!(!in_after_close_window_for_mcx(summer_tue, hms(23, 33, 59)));
    assert!(in_after_close_window_for_mcx(summer_tue, hms(23, 34, 0)));
    assert_eq!(
        secs_until_window_for_mcx(summer_tue, AFTER_CLOSE_DEPTH_START_SECS_IST, None),
        u64::from(hms(23, 34, 0)) - AFTER_CLOSE_DEPTH_START_SECS_IST
    );

    // Dual-session open weekday Muhurat (2026-11-11 Wed regular + 18:00..19:00):
    // must NOT open at 15:50 or 19:15 while MCX is still live; waits until 23:59 winter end.
    let dual_wed = ymd(2026, 11, 11);
    assert!(!in_after_close_window_for_mcx(dual_wed, start));
    assert!(!in_after_close_window_for_mcx(dual_wed, hms(19, 15, 0)));
    assert!(!in_after_close_window_for_mcx(dual_wed, hms(23, 58, 59)));
    assert!(in_after_close_window_for_mcx(dual_wed, hms(23, 59, 0)));
    assert!(!in_after_close_window_installed(
        dual_wed,
        AFTER_CLOSE_DEPTH_START_SECS_IST
    ));
    assert!(!in_after_close_window_installed(
        dual_wed,
        u64::from(hms(19, 15, 0))
    ));
    assert!(in_after_close_window_installed(
        dual_wed,
        u64::from(hms(23, 59, 0))
    ));
    assert_eq!(
        secs_until_window_for_mcx(
            dual_wed,
            AFTER_CLOSE_DEPTH_START_SECS_IST,
            Some(Some((hms(18, 0, 0), hms(19, 0, 0))))
        ),
        u64::from(hms(23, 59, 0)) - AFTER_CLOSE_DEPTH_START_SECS_IST
    );
    assert_eq!(
        secs_until_window_installed(dual_wed, u64::from(hms(19, 15, 0))),
        u64::from(hms(23, 59, 0)) - u64::from(hms(19, 15, 0))
    );
    assert_eq!(
        secs_until_window_installed(dual_wed, u64::from(hms(23, 59, 0))),
        0
    );
}

#[test]
fn test_wave51_daily_archive_boot_sweep_and_measure_budget_saturday() {
    let _cal = ensure_wave51_calendar_installed();
    let holiday_mon = ymd(2026, 1, 26);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);
    let muhurat_sun = ymd(2026, 11, 8);

    // Budget Saturday FullDay does NOT wait for MCX evening close (23:59).
    assert!(!sweep_waits_for_mcx(budget_sat, hms(15, 50, 0)));
    assert!(!sweep_waits_for_mcx(budget_sat, hms(16, 30, 0)));
    assert!(!sweep_waits_for_mcx(closed_sun, hms(16, 0, 0)));
    assert!(!sweep_waits_for_mcx(holiday_mon, hms(16, 0, 0)));
    assert!(!sweep_waits_for_mcx(muhurat_sun, hms(16, 0, 0)));

    // Regular weekdays still wait through MCX close.
    assert!(sweep_waits_for_mcx(winter_fri, hms(16, 0, 0)));
    assert!(sweep_waits_for_mcx(winter_fri, hms(23, 58, 59)));
    assert!(sweep_waits_for_mcx(summer_tue, hms(16, 0, 0)));
    assert!(sweep_waits_for_mcx(summer_tue, hms(23, 33, 59)));

    // should_measure_session_on: Budget Saturday opens at 15:45 IST (TICK_PERSIST_END_SECS_OF_DAY_IST).
    let cap = SECONDS_PER_DAY + ARCHIVE_WINDOW_END_SECS_IST;
    assert!(!should_measure_session_on(
        budget_sat,
        false,
        TICK_PERSIST_END_SECS_OF_DAY_IST - 1,
        true
    ));
    assert!(should_measure_session_on(
        budget_sat,
        false,
        TICK_PERSIST_END_SECS_OF_DAY_IST,
        true
    ));
    assert!(should_measure_session_on(budget_sat, false, cap - 1, true));
    assert!(!should_measure_session_on(budget_sat, false, cap, true));
    assert!(should_measure_session_on(
        closed_sun,
        false,
        TICK_PERSIST_END_SECS_OF_DAY_IST,
        true
    ));

    // Regular weekdays defer measurement until 23:59 (winter) / 23:34 (summer).
    assert!(!should_measure_session_on(
        winter_fri,
        false,
        TICK_PERSIST_END_SECS_OF_DAY_IST,
        true
    ));
    assert!(!should_measure_session_on(
        winter_fri,
        false,
        hms(23, 58, 59),
        true
    ));
    assert!(should_measure_session_on(
        winter_fri,
        false,
        hms(23, 59, 0),
        true
    ));
    assert!(!should_measure_session_on(
        summer_tue,
        false,
        hms(23, 33, 59),
        true
    ));
    assert!(should_measure_session_on(
        summer_tue,
        false,
        hms(23, 34, 0),
        true
    ));
}

#[test]
fn test_wave51_tick_conservation_0730_rollover_and_budget_saturday() {
    let cal = ensure_wave51_calendar_installed();
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);
    let dec31 = ymd(2026, 12, 31);
    let jan1 = ymd(2027, 1, 1);

    // 07:30 IST rollover across Dec 31 -> Jan 1 (kills any 08:00 rollover mutant!).
    assert_eq!(
        conservation_session_day_and_secs(jan1, 0),
        (dec31, SECONDS_PER_DAY)
    );
    assert_eq!(
        conservation_session_day_and_secs(jan1, hms(7, 29, 59)),
        (dec31, SECONDS_PER_DAY + hms(7, 29, 59))
    );
    assert_eq!(
        conservation_session_day_and_secs(jan1, hms(7, 30, 0)),
        (jan1, hms(7, 30, 0))
    );
    assert_eq!(
        conservation_session_day_and_secs(jan1, hms(7, 59, 59)),
        (jan1, hms(7, 59, 59))
    );
    assert_eq!(
        conservation_loop_target(&cal, jan1, hms(7, 29, 59), None),
        (dec31, SECONDS_PER_DAY + hms(7, 29, 59))
    );
    assert_eq!(
        conservation_loop_target(&cal, jan1, hms(7, 30, 0), None),
        (jan1, hms(7, 30, 0))
    );

    // conservation_check_secs_for_day: Budget Saturday runs at 15:50 IST (not 00:04 D+1).
    assert_eq!(
        conservation_check_secs_for_day(&cal, budget_sat),
        TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
    );
    assert_eq!(
        secs_until_check_for_day(&cal, budget_sat, hms(15, 49, 0)),
        Some(60)
    );
    assert_eq!(
        secs_until_check_for_day(&cal, budget_sat, TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST),
        None
    );
    assert_eq!(
        conservation_check_secs_for_day(&cal, closed_sun),
        TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
    );
    assert_eq!(
        conservation_check_secs_for_day(&cal, winter_fri),
        SECONDS_PER_DAY + 4 * 60
    );
    assert_eq!(
        conservation_check_secs_for_day(&cal, summer_tue),
        hms(23, 39, 0)
    );

    // session_window_nanos: Budget Saturday caps at NSE close (15:30), weekdays extend to MCX close.
    assert_eq!(
        session_window_nanos(&cal, budget_sat),
        Some((MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS))
    );
    assert_eq!(session_window_nanos(&cal, closed_sun), None);
    assert_eq!(
        session_window_nanos(&cal, winter_fri),
        Some((
            MARKET_OPEN_IST_NANOS,
            i64::from(hms(23, 55, 0)) * NANOS_PER_SEC
        ))
    );
    assert_eq!(
        session_window_nanos(&cal, summer_tue),
        Some((
            MARKET_OPEN_IST_NANOS,
            i64::from(hms(23, 30, 0)) * NANOS_PER_SEC
        ))
    );
}

#[test]
fn test_wave51_brutex_export_boot_budget_saturday_and_year_rollover() {
    let _cal = ensure_wave51_calendar_installed();
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);
    let dec31 = ymd(2026, 12, 31);
    let jan1 = ymd(2027, 1, 1);

    // candle_final_target_secs_on: Budget Saturday targets NSE 16:15 (not MCX 24:00).
    let expected_nse_target = candle_final_target_secs(TRADING).expect("nse target");
    assert_eq!(
        candle_final_target_secs_on(budget_sat, TRADING),
        Some(expected_nse_target)
    );
    assert_ne!(
        candle_final_target_secs_on(budget_sat, TRADING),
        Some(SECONDS_PER_DAY)
    );
    assert_eq!(candle_final_target_secs_on(closed_sun, CLOSED), None);
    assert_eq!(
        candle_final_target_secs_on(winter_fri, TRADING),
        Some(SECONDS_PER_DAY)
    );
    assert_eq!(
        candle_final_target_secs_on(summer_tue, TRADING),
        Some(SECONDS_PER_DAY)
    );

    // post_mcx_export_due: Budget Saturday opens at 15:50 IST (EXPORT_OPEN_SECS_IST), not 23:55/00:01!
    assert_eq!(
        post_mcx_export_due(budget_sat, EXPORT_OPEN_SECS_IST - 1),
        (budget_sat, EXPORT_OPEN_SECS_IST - 1, false)
    );
    assert_eq!(
        post_mcx_export_due(budget_sat, EXPORT_OPEN_SECS_IST),
        (budget_sat, EXPORT_OPEN_SECS_IST, true)
    );
    assert_eq!(
        post_mcx_export_due(budget_sat, hms(16, 30, 0)),
        (budget_sat, hms(16, 30, 0), true)
    );
    // Closed Sunday: never due.
    assert_eq!(
        post_mcx_export_due(closed_sun, hms(16, 30, 0)),
        (closed_sun, hms(16, 30, 0), false)
    );
    // Winter Friday opens at 00:01 D+1 (86_460); Summer Tuesday opens at 23:36 (84_960).
    assert_eq!(
        post_mcx_export_due(winter_fri, hms(16, 30, 0)),
        (winter_fri, hms(16, 30, 0), false)
    );
    assert_eq!(
        post_mcx_export_due(budget_sat, 59),
        (winter_fri, SECONDS_PER_DAY + 59, false)
    );
    assert_eq!(
        post_mcx_export_due(budget_sat, 60),
        (winter_fri, SECONDS_PER_DAY + 60, true)
    );
    assert_eq!(
        post_mcx_export_due(summer_tue, hms(23, 35, 59)),
        (summer_tue, hms(23, 35, 59), false)
    );
    assert_eq!(
        post_mcx_export_due(summer_tue, hms(23, 36, 0)),
        (summer_tue, hms(23, 36, 0), true)
    );

    // Dec 31 -> Jan 1 07:29:59 vs 07:30:00 rollover boundary.
    assert_eq!(
        post_mcx_export_due(jan1, hms(7, 29, 59)),
        (dec31, SECONDS_PER_DAY + hms(7, 29, 59), true)
    );
    assert_eq!(
        post_mcx_export_due(jan1, hms(7, 30, 0)),
        (jan1, hms(7, 30, 0), false)
    );
}

#[test]
fn test_wave51_contract_name_repair_boot_budget_saturday() {
    let _cal = ensure_wave51_calendar_installed();
    let fresh = RepairRunState::default();

    // Budget Saturday FullDay ("2026-01-31"): repair due at 15:50 IST (not 00:04 D+1).
    assert!(!repair_is_due(
        REPAIR_START_SECS_OF_DAY_IST - 1,
        "2026-01-31",
        &fresh,
        None
    ));
    assert!(repair_is_due(
        REPAIR_START_SECS_OF_DAY_IST,
        "2026-01-31",
        &fresh,
        None
    ));

    // Closed Sunday ("2026-02-01"): 15:50 IST.
    assert!(repair_is_due(
        REPAIR_START_SECS_OF_DAY_IST,
        "2026-02-01",
        &fresh,
        None
    ));

    // Winter Friday ("2026-01-30"): waits until 00:04 D+1 (86_640).
    assert!(!repair_is_due(
        REPAIR_START_SECS_OF_DAY_IST,
        "2026-01-30",
        &fresh,
        None
    ));
    assert!(!repair_is_due(
        SECONDS_PER_DAY + 4 * 60 - 1,
        "2026-01-30",
        &fresh,
        None
    ));
    assert!(repair_is_due(
        SECONDS_PER_DAY + 4 * 60,
        "2026-01-30",
        &fresh,
        None
    ));

    // Summer Tuesday ("2026-07-14"): waits until 23:39 IST (85_140).
    assert!(!repair_is_due(hms(23, 38, 59), "2026-07-14", &fresh, None));
    assert!(repair_is_due(hms(23, 39, 0), "2026-07-14", &fresh, None));
}

#[test]
fn test_wave51_order_records_boot_budget_saturday_and_sunday_rollover() {
    let _cal = ensure_wave51_calendar_installed();
    let winter_thu = ymd(2026, 1, 29);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);

    // Budget Saturday FullDay: today becomes final at 16:02 IST (RECORDS_OPEN_SECS_IST).
    let sat_before = days_to_check(
        budget_sat,
        TRADING,
        Some(TRADING),
        RECORDS_OPEN_SECS_IST - 1,
    );
    assert_eq!(sat_before.first(), Some(&winter_fri));
    let sat_at = days_to_check(budget_sat, TRADING, Some(TRADING), RECORDS_OPEN_SECS_IST);
    assert_eq!(sat_at.first(), Some(&budget_sat));

    // Closed Sunday 00:00:00: Budget Saturday settled at 16:02, so it is NOT deferred past midnight!
    let sun_0000 = days_to_check(closed_sun, CLOSED, Some(TRADING), 0);
    assert_eq!(sun_0000.first(), Some(&budget_sat));

    // Budget Saturday 00:01:59 vs 00:02:00: Winter Friday DOES still settle until 00:02 D+1.
    let sat_0001_59 = days_to_check(budget_sat, TRADING, Some(TRADING), 119);
    assert_eq!(sat_0001_59.first(), Some(&winter_thu));
    let sat_0002 = days_to_check(budget_sat, TRADING, Some(TRADING), 120);
    assert_eq!(sat_0002.first(), Some(&winter_fri));

    // Summer Tuesday: opens at 23:37 IST (not 16:02).
    assert_ne!(
        days_to_check(summer_tue, TRADING, Some(TRADING), RECORDS_OPEN_SECS_IST).first(),
        Some(&summer_tue)
    );
    assert_ne!(
        days_to_check(summer_tue, TRADING, Some(TRADING), hms(23, 36, 59)).first(),
        Some(&summer_tue)
    );
    assert_eq!(
        days_to_check(summer_tue, TRADING, Some(TRADING), hms(23, 37, 0)).first(),
        Some(&summer_tue)
    );
}

#[test]
fn test_wave51_order_runtime_mark_channel_close_and_daily_reset_budget_saturday() {
    let cal = ensure_wave51_calendar_installed();
    let holiday_mon = ymd(2026, 1, 26);
    let winter_fri = ymd(2026, 1, 30);
    let budget_sat = ymd(2026, 1, 31);
    let closed_sun = ymd(2026, 2, 1);
    let summer_tue = ymd(2026, 7, 14);
    let shortened_thu = ymd(2026, 6, 18);
    let muhurat_sun = ymd(2026, 11, 8);

    // mark_channel_close_is_mid_session: Budget Saturday caps at 15:45 IST (TICK_PERSIST_END_SECS_OF_DAY_IST).
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        budget_sat, 15, 44, 59
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        budget_sat, 15, 45, 0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        budget_sat, 16, 30, 0
    )));

    // Closed Sunday & NSE holiday: always false when calendar is installed.
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        closed_sun, 10, 0, 0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        holiday_mon,
        10,
        0,
        0
    )));

    // Shortened weekday (own_session 10:00..13:00): mid-session only inside [10:00, 13:00),
    // so clean stop at 14:00 never fires false OMS-GAP-02.
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        shortened_thu,
        9,
        59,
        59
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        shortened_thu,
        10,
        0,
        0
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        shortened_thu,
        12,
        59,
        59
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        shortened_thu,
        13,
        0,
        0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        shortened_thu,
        14,
        0,
        0
    )));

    // Diwali Muhurat Sunday (18:00..19:00): pre-open 12:00 is false, mid-session only in [18:00, 19:00).
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        12,
        0,
        0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        17,
        59,
        59
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        18,
        0,
        0
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        18,
        30,
        0
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        18,
        59,
        59
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        19,
        0,
        0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        muhurat_sun,
        19,
        30,
        0
    )));

    // Regular winter Friday & summer Tuesday keep evening MCX OMS-GAP-02 coverage.
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        winter_fri, 23, 58, 59
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        winter_fri, 23, 59, 0
    )));
    assert!(mark_channel_close_is_mid_session(ist_utc_secs(
        summer_tue, 23, 33, 59
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        summer_tue, 23, 34, 0
    )));

    // daily_reset_secs_for_date & reset_epoch_at: Budget Saturday resets at 16:00 IST.
    assert_eq!(daily_reset_secs_for_date(&cal, budget_sat), hms(16, 0, 0));
    assert_eq!(daily_reset_secs_for_date(&cal, closed_sun), hms(16, 0, 0));
    assert_eq!(daily_reset_secs_for_date(&cal, winter_fri), SECONDS_PER_DAY);
    assert_eq!(daily_reset_secs_for_date(&cal, summer_tue), hms(23, 35, 0));

    let sat_1559 = reset_epoch_at(&cal, ist_utc_secs(budget_sat, 15, 59, 59));
    let sat_1600 = reset_epoch_at(&cal, ist_utc_secs(budget_sat, 16, 0, 0));
    assert_eq!(
        sat_1600,
        sat_1559 + 1,
        "Budget Saturday daily reset must advance at 16:00:00 IST"
    );

    let fri_1559 = reset_epoch_at(&cal, ist_utc_secs(winter_fri, 15, 59, 59));
    let fri_1600 = reset_epoch_at(&cal, ist_utc_secs(winter_fri, 16, 0, 0));
    assert_eq!(fri_1559, fri_1600, "Winter Friday must not reset at 16:00");

    let tue_1600 = reset_epoch_at(&cal, ist_utc_secs(summer_tue, 16, 0, 0));
    let tue_2335 = reset_epoch_at(&cal, ist_utc_secs(summer_tue, 23, 35, 0));
    assert_eq!(tue_2335, tue_1600 + 1, "Summer Tuesday resets at 23:35");
}
