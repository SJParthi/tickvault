//! Wave 51 integration tests: MCX midnight rollover (`07:30` cutoff),
//! weekend `FullDay` (Union Budget Saturday) `15:45` close capping, dual-session
//! weekday Muhurat windows, and `own_session_secs` precedence across
//! `feed_scoreboard_boot`, `ws_connection_rollup`, `contract_quality::evening`,
//! `option_chain::{yesterday, history::saved}`, and `tf_consistency_retry`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use chrono::{FixedOffset, NaiveDate, TimeZone};
use tickvault_app::contract_quality::evening::{
    MARK_FROM_SECS_OF_DAY, days_to_look_at_session, mark_from_session_secs, session_of,
};
use tickvault_app::feed_scoreboard_boot::{
    ScoreboardStart, WsAuditEventLite, build_ws_events_day_sql, build_ws_events_reconcile_sql,
    decide_scoreboard_start, is_post_close_connect, post_boot_pairing_complete,
    post_close_clean_stop_min_last_minute_secs_for_nanos,
    post_close_reconnect_is_real_death_for_day, scoreboard_boot_session_day,
    scoreboard_trigger_after_auto_stop, scoreboard_trigger_for_date,
    synthesize_process_death_episodes,
};
use tickvault_app::option_chain::history::saved::{is_saved, is_saved_for_segment};
use tickvault_app::option_chain::yesterday::{
    Cells, options_close_ist_secs_for_segment, same_contracts_for_segments,
};
use tickvault_app::tf_consistency_retry::other_day_fits_on;
use tickvault_app::ws_connection_rollup::{open_outage_end_micros, rollup_retry_delay_secs};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM,
    EXCHANGE_SEGMENT_NSE_FNO, IST_UTC_OFFSET_SECONDS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
const SECS_PER_DAY: i64 = 86_400;

fn d(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
}

const fn hms(h: u32, m: u32, s: u32) -> u32 {
    h * 3_600 + m * 60 + s
}

fn ist_day_start_secs(date: NaiveDate) -> i64 {
    i64::from(date.to_epoch_days()) * SECS_PER_DAY
}

fn ist_nanos(date: NaiveDate, secs: i64) -> i64 {
    (ist_day_start_secs(date) + secs) * NANOS_PER_SEC
}

fn ist_micros(date: NaiveDate, secs: i64) -> i64 {
    (ist_day_start_secs(date) + secs) * MICROS_PER_SEC
}

fn ist_dt(
    year: i32,
    month: u32,
    day: u32,
    h: u32,
    m: u32,
    s: u32,
) -> chrono::DateTime<FixedOffset> {
    let offset = FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS).expect("IST offset");
    offset
        .with_ymd_and_hms(year, month, day, h, m, s)
        .single()
        .expect("valid IST datetime")
}

/// Shared Wave 51 test calendar covering 2026 & 2027 with:
/// - Holidays: `2026-12-25` (Fri), `2027-01-26` (Tue)
/// - Two-part drill Saturday: `2026-05-16` (Sat) `09:15..10:00`, break `10:00..11:30`, `11:30..12:30`
/// - Weekend `FullDay` (Union Budget Saturday): `2027-02-06` (Sat) `09:00..15:45`
/// - Closed-day Muhurat: `2026-11-08` (Sun) `18:00..19:15`
/// - Dual-session weekday Muhurat: `2026-11-11` (Wed) `18:00..19:00`
/// - Shortened trading day (`own_session_secs`): `2026-11-12` (Thu) `09:15..13:00`
fn wave51_calendar() -> Arc<TradingCalendar> {
    static CAL: OnceLock<Arc<TradingCalendar>> = OnceLock::new();
    Arc::clone(CAL.get_or_init(|| {
        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:45:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:45:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![
                NseHolidayEntry {
                    date: "2026-12-25".to_owned(),
                    name: "Christmas".to_owned(),
                },
                NseHolidayEntry {
                    date: "2027-01-26".to_owned(),
                    name: "Republic Day".to_owned(),
                },
            ],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-05-16".to_owned(),
                    name: "Two-Part Drill Saturday".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "12:30".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Diwali Muhurat".to_owned(),
                    session_start_ist: "18:00".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-11".to_owned(),
                    name: "Dual Session Evening".to_owned(),
                    session_start_ist: "18:00".to_owned(),
                    session_end_ist: "19:00".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-12".to_owned(),
                    name: "Shortened Session".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "13:00".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2027-02-06".to_owned(),
                    name: "Union Budget Saturday".to_owned(),
                    session_start_ist: "09:00".to_owned(),
                    session_end_ist: "15:45".to_owned(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            order_rules_enabled: false,
            days: vec![
                SpecialDayEntry {
                    date: "2026-05-16".to_owned(),
                    kind: SpecialDayKind::Drill,
                    circular: "NSE/FAOP/DRILL-2026".to_owned(),
                    break_start_ist: "10:00".to_owned(),
                    break_end_ist: "11:30".to_owned(),
                },
                SpecialDayEntry {
                    date: "2027-02-06".to_owned(),
                    kind: SpecialDayKind::FullDay,
                    circular: "NSE/FAOP/BUDGET-2027".to_owned(),
                    break_start_ist: String::new(),
                    break_end_ist: String::new(),
                },
            ],
            strategy_rules: vec![],
        };
        let cal = Arc::new(
            TradingCalendar::from_config(&trading)
                .expect("base calendar")
                .with_special_days(&special)
                .expect("special days"),
        );
        let _ = tickvault_common::market_hours::set_market_calendar_for_session(Arc::clone(&cal));
        cal
    }))
}

#[test]
fn test_post_close_clean_stop_min_last_minute_secs_for_nanos_and_is_real_death() {
    let winter_fri = d(2027, 2, 5);
    let summer_thu = d(2027, 7, 15);
    let budget_sat = d(2027, 2, 6);

    let winter_prior = ist_nanos(winter_fri, i64::from(hms(9, 15, 0)));
    let summer_prior = ist_nanos(summer_thu, i64::from(hms(9, 15, 0)));
    let sat_prior = ist_nanos(budget_sat, i64::from(hms(9, 15, 0)));

    // Exact thresholds: close - 120s (23:53 winter, 23:28 summer, 15:43 Budget Sat).
    assert_eq!(
        post_close_clean_stop_min_last_minute_secs_for_nanos(winter_prior),
        i64::from(hms(23, 53, 0))
    );
    assert_eq!(
        post_close_clean_stop_min_last_minute_secs_for_nanos(summer_prior),
        i64::from(hms(23, 28, 0))
    );
    assert_eq!(
        post_close_clean_stop_min_last_minute_secs_for_nanos(sat_prior),
        i64::from(hms(15, 43, 0))
    );

    // Budget Saturday post-close connect flips at 15:45 (not 23:55).
    assert!(!is_post_close_connect(
        sat_prior,
        ist_nanos(budget_sat, i64::from(hms(15, 44, 59)))
    ));
    assert!(is_post_close_connect(
        sat_prior,
        ist_nanos(budget_sat, i64::from(hms(15, 45, 0)))
    ));
}

#[test]
fn test_post_close_reconnect_is_real_death_for_day_winter_summer_and_budget_saturday() {
    let winter_prior = ist_nanos(d(2027, 2, 5), i64::from(hms(10, 0, 0)));
    let summer_prior = ist_nanos(d(2027, 7, 15), i64::from(hms(10, 0, 0)));
    let sat_prior = ist_nanos(d(2027, 2, 6), i64::from(hms(10, 0, 0)));

    // Winter MCX (close 23:55 -> min 23:53): 23:52 & 17:00 crash are real deaths; 23:53 clean.
    assert!(post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(23, 52, 0))),
        winter_prior
    ));
    assert!(post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(17, 0, 0))),
        winter_prior
    ));
    assert!(!post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(23, 53, 0))),
        winter_prior
    ));
    assert!(post_close_reconnect_is_real_death_for_day(
        None,
        winter_prior
    ));

    // Summer MCX (close 23:30 -> min 23:28): 23:27 real death; 23:28 clean.
    assert!(post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(23, 27, 0))),
        summer_prior
    ));
    assert!(!post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(23, 28, 0))),
        summer_prior
    ));
    assert!(post_close_reconnect_is_real_death_for_day(
        None,
        summer_prior
    ));

    // Budget Saturday (close 15:45 -> min 15:43): 15:42 real death; 15:43 clean.
    assert!(post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(15, 42, 0))),
        sat_prior
    ));
    assert!(!post_close_reconnect_is_real_death_for_day(
        Some(i64::from(hms(15, 43, 0))),
        sat_prior
    ));
    assert!(post_close_reconnect_is_real_death_for_day(None, sat_prior));
}

#[test]
fn test_scoreboard_boot_session_day_0730_rollover_and_year_end_boundary() {
    let dec31 = d(2026, 12, 31);
    let jan01 = d(2027, 1, 1);
    let dec31_day = u64::try_from(dec31.to_epoch_days()).expect("epoch day");
    let jan01_day = u64::try_from(jan01.to_epoch_days()).expect("epoch day");

    // 2027-01-01 00:05:00 IST -> targets 2026-12-31 with session_secs = 86_700.
    assert_eq!(
        scoreboard_boot_session_day(ist_dt(2027, 1, 1, 0, 5, 0)),
        (dec31, dec31_day, 86_400 + 300)
    );
    // 2027-01-01 07:29:59 IST -> last second of 2026-12-31 session tail.
    assert_eq!(
        scoreboard_boot_session_day(ist_dt(2027, 1, 1, 7, 29, 59)),
        (dec31, dec31_day, 86_400 + hms(7, 29, 59))
    );
    // 2027-01-01 07:30:00 IST -> flips cleanly to 2027-01-01.
    assert_eq!(
        scoreboard_boot_session_day(ist_dt(2027, 1, 1, 7, 30, 0)),
        (jan01, jan01_day, hms(7, 30, 0))
    );
    // Saturday 2027-01-02 00:05:00 IST -> targets Friday 2027-01-01 with 86_700.
    assert_eq!(
        scoreboard_boot_session_day(ist_dt(2027, 1, 2, 0, 5, 0)),
        (jan01, jan01_day, 86_400 + 300)
    );
}

#[test]
fn test_capture_minutes_choice_b_triggers_and_scoreboard_start_past_midnight() {
    let _cal = wave51_calendar();
    let regular_trigger = hms(15, 50, 0); // 57_000 = 15:45 + 5m

    // Choice B winter weekday (2026-12-29 Tue): 23:55 + 5m = 86_400 (00:00 D+1, NOT clamped to 86_399!).
    let winter_trigger = scoreboard_trigger_for_date(d(2026, 12, 29), regular_trigger);
    assert_eq!(winter_trigger, Some(86_400));
    assert!(!scoreboard_trigger_after_auto_stop(86_400));
    assert!(scoreboard_trigger_after_auto_stop(87_600));
    assert_eq!(
        decide_scoreboard_start(hms(8, 30, 0), true, false, 86_400),
        ScoreboardStart::SleepThenRun(u64::from(86_400 - hms(8, 30, 0)))
    );
    assert_eq!(
        decide_scoreboard_start(86_399, true, false, 86_400),
        ScoreboardStart::SleepThenRun(1)
    );
    assert_eq!(
        decide_scoreboard_start(86_400, true, false, 86_400),
        ScoreboardStart::RunCatchUp
    );
    // Saturday 00:05 boot after Friday winter MCX -> session_secs = 86_700 >= 86_400 -> RunCatchUp.
    let (_, _, sat_0005_secs) = scoreboard_boot_session_day(ist_dt(2027, 1, 2, 0, 5, 0));
    assert_eq!(
        decide_scoreboard_start(sat_0005_secs, true, false, 86_400),
        ScoreboardStart::RunCatchUp
    );

    // Choice B summer weekday (2027-07-15 Thu): 23:30 + 5m = 84_900 (23:35).
    assert_eq!(
        scoreboard_trigger_for_date(d(2027, 7, 15), regular_trigger),
        Some(84_900)
    );

    // Budget Saturday (2027-02-06 Sat, FullDay): capped at 15:45 -> trigger 15:50 (57_000).
    assert_eq!(
        scoreboard_trigger_for_date(d(2027, 2, 6), regular_trigger),
        Some(regular_trigger)
    );

    // Pre-Choice-B historical weekday (2026-12-24 Thu): stays 15:45 -> trigger 15:50 (57_000).
    assert_eq!(
        scoreboard_trigger_for_date(d(2026, 12, 24), regular_trigger),
        Some(regular_trigger)
    );
}

#[test]
fn test_open_outage_end_micros_budget_saturday_vs_winter_friday_and_summer() {
    let winter_fri = d(2027, 2, 5);
    let budget_sat = d(2027, 2, 6);
    let summer_thu = d(2027, 7, 15);

    let sat_start = ist_micros(budget_sat, 0);
    let sat_late = ist_micros(budget_sat, i64::from(hms(20, 0, 0)));
    assert_eq!(
        open_outage_end_micros(sat_start, sat_late),
        ist_micros(budget_sat, i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST)),
        "Budget Saturday caps unfinished outages at 15:45 IST"
    );

    let fri_start = ist_micros(winter_fri, 0);
    let fri_late = ist_micros(winter_fri, i64::from(hms(23, 59, 0)));
    assert_eq!(
        open_outage_end_micros(fri_start, fri_late),
        ist_micros(winter_fri, i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST)),
        "winter Friday caps unfinished outages at 23:55 IST"
    );

    let sum_start = ist_micros(summer_thu, 0);
    let sum_late = ist_micros(summer_thu, i64::from(hms(23, 59, 0)));
    assert_eq!(
        open_outage_end_micros(sum_start, sum_late),
        ist_micros(summer_thu, i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST)),
        "summer Thursday caps unfinished outages at 23:30 IST"
    );

    // Earlier `now` still wins over the close cap.
    let sat_noon = ist_micros(budget_sat, i64::from(hms(12, 0, 0)));
    assert_eq!(open_outage_end_micros(sat_start, sat_noon), sat_noon);
}

#[test]
fn test_rollup_retry_delay_secs_0730_cutoff_boundary() {
    // 07:29:59 IST belongs to previous trading day's post-midnight tail (113_399 > 87_600 -> None).
    assert_eq!(rollup_retry_delay_secs(hms(7, 29, 59)), None);
    // 07:30:00 IST starts the new trading day (27_000 + 300 <= 87_600 -> Some(300)).
    assert_eq!(rollup_retry_delay_secs(hms(7, 30, 0)), Some(300));
    // 00:15:00 D+1 fits (87_300 + 300 == 87_600), 00:15:01 does not.
    assert_eq!(rollup_retry_delay_secs(hms(0, 15, 0)), Some(300));
    assert_eq!(rollup_retry_delay_secs(hms(0, 15, 1)), None);
}

#[test]
fn test_mark_from_session_secs_mcx_winter_summer_budget_sat_and_muhurat() {
    let cal = wave51_calendar();

    // `session_of` honors `own_session_secs` FIRST (shortened Thu 2026-11-12: 09:15..13:00 = 225m).
    let shortened = session_of(&cal, d(2026, 11, 12)).expect("shortened session");
    assert_eq!(
        (shortened.open(), shortened.close()),
        (hms(9, 15, 0), hms(13, 0, 0))
    );

    // Winter weekday (2026-12-29 Tue): 23:59 + 10m = 00:09 D+1 (86_940).
    assert_eq!(
        mark_from_session_secs(&cal, d(2026, 12, 29)),
        86_400 + hms(0, 9, 0)
    );
    // Summer weekday (2027-07-15 Thu): 23:34 + 10m = 23:44 (85_440).
    assert_eq!(mark_from_session_secs(&cal, d(2027, 7, 15)), hms(23, 44, 0));
    // Budget Saturday FullDay (2027-02-06 Sat): 16:02 (57_720 = MARK_FROM_SECS_OF_DAY).
    assert_eq!(
        mark_from_session_secs(&cal, d(2027, 2, 6)),
        MARK_FROM_SECS_OF_DAY
    );
    // Muhurat evening (2026-11-08 Sun 18:00..19:15): 19:15 + 17m = 19:32 (70_320).
    assert_eq!(mark_from_session_secs(&cal, d(2026, 11, 8)), hms(19, 32, 0));
    // Dual-session weekday Muhurat (2026-11-11 Wed 18:00..19:00): 19:00 + 17m = 19:17 (69_420).
    assert_eq!(
        mark_from_session_secs(&cal, d(2026, 11, 11)),
        hms(19, 17, 0)
    );
}

#[test]
fn test_days_to_look_at_session_rollover_mcx_and_budget_saturday() {
    let cal = wave51_calendar();

    // Winter weekday 2026-12-29 (Tue): blocked at 16:02 and 23:59 while MCX is live/settling.
    assert!(days_to_look_at_session(&cal, d(2026, 12, 29), hms(16, 2, 0)).is_empty());
    assert!(days_to_look_at_session(&cal, d(2026, 12, 29), hms(23, 59, 0)).is_empty());
    // 2026-12-30 00:08:59 -> still waiting for Tue's 00:09 D+1 mark time.
    assert!(days_to_look_at_session(&cal, d(2026, 12, 30), hms(0, 8, 59)).is_empty());
    // 2026-12-30 00:09:00 -> grades Tue 2026-12-29 (then Mon 2026-12-28).
    assert_eq!(
        days_to_look_at_session(&cal, d(2026, 12, 30), hms(0, 9, 0)),
        vec![d(2026, 12, 29), d(2026, 12, 28)]
    );

    // Summer weekday 2027-07-15 (Thu): blocked at 23:43:59, grades at 23:44:00.
    assert!(days_to_look_at_session(&cal, d(2027, 7, 15), hms(23, 43, 59)).is_empty());
    assert_eq!(
        days_to_look_at_session(&cal, d(2027, 7, 15), hms(23, 44, 0)),
        vec![d(2027, 7, 15), d(2027, 7, 14)]
    );

    // Budget Saturday 2027-02-06 (FullDay): blocked at 16:01:59, grades at 16:02:00 (before 16:45 stop).
    assert!(days_to_look_at_session(&cal, d(2027, 2, 6), hms(16, 1, 59)).is_empty());
    assert_eq!(
        days_to_look_at_session(&cal, d(2027, 2, 6), hms(16, 2, 0)),
        vec![d(2027, 2, 6), d(2027, 2, 5)]
    );

    // Pre-open morning catch-up at 08:30 looks only at the previous session day.
    assert_eq!(
        days_to_look_at_session(&cal, d(2026, 12, 30), hms(8, 30, 0)),
        vec![d(2026, 12, 29)]
    );
}

#[test]
fn test_options_close_ist_secs_for_segment_budget_saturday_and_weekdays() {
    let cal = wave51_calendar();
    let budget_sat = d(2027, 2, 6);
    let winter_fri = d(2027, 2, 5);
    let summer_thu = d(2027, 7, 15);

    assert_eq!(
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_MCX_COMM),
        Some(ist_day_start_secs(budget_sat) + i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST))
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, winter_fri, EXCHANGE_SEGMENT_MCX_COMM),
        Some(ist_day_start_secs(winter_fri) + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST))
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, summer_thu, EXCHANGE_SEGMENT_MCX_COMM),
        Some(ist_day_start_secs(summer_thu) + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST))
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_BSE_FNO),
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_NSE_FNO)
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, winter_fri, EXCHANGE_SEGMENT_BSE_FNO),
        options_close_ist_secs_for_segment(&cal, winter_fri, EXCHANGE_SEGMENT_NSE_FNO)
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, summer_thu, EXCHANGE_SEGMENT_BSE_FNO),
        options_close_ist_secs_for_segment(&cal, summer_thu, EXCHANGE_SEGMENT_NSE_FNO)
    );
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_BSE_EQ),
        None
    );
}

#[test]
fn test_same_contracts_for_segments_monday_after_budget_sat_and_winter_friday() {
    let cal = wave51_calendar();
    let budget_sat = d(2027, 2, 6);
    let winter_fri = d(2027, 2, 5);
    let mcx_row = |date: NaiveDate, secs: u32| -> Cells {
        (
            501,
            "MCX_COMM".to_owned(),
            Some("CRUDEOIL-19Feb2027-6000-CE".to_owned()),
            1_200,
            ist_micros(date, i64::from(secs)),
        )
    };
    let name = |key: (u64, u8)| {
        (key == (501, EXCHANGE_SEGMENT_MCX_COMM)).then(|| "CRUDEOIL-19Feb2027-6000-CE".to_owned())
    };

    // Monday after Budget Saturday: MCX close = 15:45 -> slack 5m -> 15:40+.
    let sat_nse_close =
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_NSE_FNO)
            .expect("sat NSE close");
    let sat_mcx_close =
        options_close_ist_secs_for_segment(&cal, budget_sat, EXCHANGE_SEGMENT_MCX_COMM);
    let accepted = same_contracts_for_segments(
        &[mcx_row(budget_sat, hms(15, 44, 0))],
        sat_nse_close,
        sat_mcx_close,
        name,
    )
    .expect("15:44 MCX bar on Budget Saturday must be accepted");
    assert_eq!(
        accepted,
        HashMap::from([((501, EXCHANGE_SEGMENT_MCX_COMM), 1_200)])
    );
    assert!(
        same_contracts_for_segments(
            &[mcx_row(budget_sat, hms(15, 39, 0))],
            sat_nse_close,
            sat_mcx_close,
            name,
        )
        .is_err(),
        "15:39 MCX bar on Budget Saturday is >5m before 15:45 close and must be rejected"
    );

    // Winter Friday: MCX close = 23:55 -> requires 23:50+ (23:49 rejected, 23:50 accepted).
    let fri_nse_close =
        options_close_ist_secs_for_segment(&cal, winter_fri, EXCHANGE_SEGMENT_NSE_FNO)
            .expect("fri NSE close");
    let fri_mcx_close =
        options_close_ist_secs_for_segment(&cal, winter_fri, EXCHANGE_SEGMENT_MCX_COMM);
    assert!(
        same_contracts_for_segments(
            &[mcx_row(winter_fri, hms(23, 49, 0))],
            fri_nse_close,
            fri_mcx_close,
            name,
        )
        .is_err()
    );
    let fri_ok = same_contracts_for_segments(
        &[mcx_row(winter_fri, hms(23, 50, 0))],
        fri_nse_close,
        fri_mcx_close,
        name,
    )
    .expect("23:50 MCX bar on winter Friday meets 5m slack");
    assert_eq!(
        fri_ok,
        HashMap::from([((501, EXCHANGE_SEGMENT_MCX_COMM), 1_200)])
    );
}

#[test]
fn test_is_saved_dual_session_weekday_muhurat_and_shortened_session() {
    let cal = wave51_calendar();
    let dual_wed = d(2026, 11, 11); // regular trading + 18:00..19:00 Muhurat
    let at = |date: NaiveDate, h: u32, m: u32| ist_day_start_secs(date) + i64::from(hms(h, m, 0));

    // Dual-session weekday NSE_FNO: 15:44 saved, 15:45 rejected, 18:30 saved, 19:00 rejected.
    assert!(is_saved(&cal, at(dual_wed, 15, 44)));
    assert!(!is_saved(&cal, at(dual_wed, 15, 45)));
    assert!(!is_saved(&cal, at(dual_wed, 17, 59)));
    assert!(is_saved(&cal, at(dual_wed, 18, 0)));
    assert!(is_saved(&cal, at(dual_wed, 18, 30)));
    assert!(!is_saved(&cal, at(dual_wed, 19, 0)));

    // Shortened trading day (`own_session_secs` 09:15..13:00): 12:59 saved, 13:00 rejected.
    let shortened = d(2026, 11, 12);
    assert!(is_saved(&cal, at(shortened, 12, 59)));
    assert!(!is_saved(&cal, at(shortened, 13, 0)));
}

#[test]
fn test_is_saved_for_segment_budget_sat_mcx_and_dual_session_muhurat() {
    let cal = wave51_calendar();
    let budget_sat = d(2027, 2, 6);
    let dual_wed = d(2026, 11, 11);
    let at = |date: NaiveDate, h: u32, m: u32| ist_day_start_secs(date) + i64::from(hms(h, m, 0));

    // Budget Saturday MCX_COMM: [09:00, 15:45) — 15:44 accepted, 15:45 rejected.
    assert!(!is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_MCX_COMM,
        at(budget_sat, 8, 59)
    ));
    assert!(is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_MCX_COMM,
        at(budget_sat, 9, 0)
    ));
    assert!(is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_MCX_COMM,
        at(budget_sat, 15, 44)
    ));
    assert!(!is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_MCX_COMM,
        at(budget_sat, 15, 45)
    ));

    // Dual-session weekday NSE_FNO through is_saved_for_segment: 18:30 accepted, 15:45/19:00 rejected.
    assert!(is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_NSE_FNO,
        at(dual_wed, 18, 30)
    ));
    assert!(!is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_NSE_FNO,
        at(dual_wed, 15, 45)
    ));
    assert!(!is_saved_for_segment(
        &cal,
        EXCHANGE_SEGMENT_NSE_FNO,
        at(dual_wed, 19, 0)
    ));
}

#[test]
fn test_other_day_fits_on_mcx_weekdays_budget_saturday_muhurat_and_holidays() {
    let cal = wave51_calendar();
    let winter_tue = d(2026, 12, 29);
    let summer_thu = d(2027, 7, 15);
    let budget_sat = d(2027, 2, 6);
    let muhurat_sun = d(2026, 11, 8);
    let holiday_fri = d(2026, 12, 25);

    // Winter weekday (MCX live until 23:59): 16:05 & 23:30 blocked; 00:05/00:15 D+1 (outside
    // Quote 73 16:25..16:45 stop window), 08:00 & 23:59 allowed.
    assert!(!other_day_fits_on(&cal, winter_tue, hms(16, 5, 0)));
    assert!(!other_day_fits_on(&cal, winter_tue, hms(23, 30, 0)));
    assert!(!other_day_fits_on(&cal, winter_tue, hms(23, 58, 0)));
    assert!(other_day_fits_on(&cal, winter_tue, hms(23, 59, 0)));
    assert!(other_day_fits_on(&cal, winter_tue, hms(0, 5, 0)));
    assert!(other_day_fits_on(&cal, winter_tue, hms(0, 15, 0)));
    assert!(other_day_fits_on(&cal, winter_tue, hms(8, 0, 0)));
    assert!(!other_day_fits_on(&cal, winter_tue, hms(8, 45, 0)));

    // Summer weekday (MCX persist end 23:34): 23:33 blocked, 23:35 allowed.
    assert!(!other_day_fits_on(&cal, summer_thu, hms(16, 5, 0)));
    assert!(!other_day_fits_on(&cal, summer_thu, hms(23, 33, 0)));
    assert!(other_day_fits_on(&cal, summer_thu, hms(23, 35, 0)));

    // Budget Saturday FullDay (stop at 16:45, cutoff end <= 16:44): 16:05 allowed, 16:40 blocked.
    assert!(other_day_fits_on(&cal, budget_sat, hms(8, 0, 0)));
    assert!(!other_day_fits_on(&cal, budget_sat, hms(12, 0, 0)));
    assert!(other_day_fits_on(&cal, budget_sat, hms(16, 5, 0)));
    assert!(other_day_fits_on(&cal, budget_sat, hms(16, 28, 0)));
    assert!(!other_day_fits_on(&cal, budget_sat, hms(16, 29, 0)));
    assert!(!other_day_fits_on(&cal, budget_sat, hms(16, 40, 0)));

    // Muhurat Sunday (18:00..19:15): 16:05 allowed, 18:10 blocked, 19:15 allowed.
    assert!(other_day_fits_on(&cal, muhurat_sun, hms(16, 5, 0)));
    assert!(!other_day_fits_on(&cal, muhurat_sun, hms(18, 10, 0)));
    assert!(other_day_fits_on(&cal, muhurat_sun, hms(19, 15, 0)));

    // Dual-session open weekday Muhurat (2026-11-11 Wed regular + 18:00..19:00):
    // live MCX evening stays blocked through 23:59 winter persist end!
    let dual_wed = d(2026, 11, 11);
    assert!(other_day_fits_on(&cal, dual_wed, hms(8, 0, 0)));
    assert!(!other_day_fits_on(&cal, dual_wed, hms(16, 5, 0)));
    assert!(!other_day_fits_on(&cal, dual_wed, hms(18, 10, 0)));
    assert!(!other_day_fits_on(&cal, dual_wed, hms(19, 15, 0)));
    assert!(!other_day_fits_on(&cal, dual_wed, hms(23, 58, 0)));
    assert!(other_day_fits_on(&cal, dual_wed, hms(23, 59, 0)));

    // Shortened weekday (2026-11-12 Thu own_session 09:15..13:00): opens at 13:00.
    let shortened_thu = d(2026, 11, 12);
    assert!(other_day_fits_on(&cal, shortened_thu, hms(8, 0, 0)));
    assert!(!other_day_fits_on(&cal, shortened_thu, hms(11, 0, 0)));
    assert!(other_day_fits_on(&cal, shortened_thu, hms(13, 0, 0)));

    // Holiday: clear outside Quote 73 16:25..16:45 stop window (16:09..16:45 blocked).
    assert!(other_day_fits_on(&cal, holiday_fri, hms(12, 0, 0)));
    assert!(other_day_fits_on(&cal, holiday_fri, hms(0, 35, 0)));
    assert!(!other_day_fits_on(&cal, holiday_fri, hms(16, 15, 0)));
    assert!(!other_day_fits_on(&cal, holiday_fri, hms(16, 35, 0)));
    assert!(other_day_fits_on(&cal, holiday_fri, hms(16, 45, 0)));
}

#[test]
fn test_build_ws_events_reconcile_sql_widens_post_midnight_and_synthesizes_death() {
    let day_d = d(2026, 12, 29); // winter Tuesday (MCX closes 23:55)
    let day_next = d(2026, 12, 30);
    let target_day = u64::try_from(day_d.to_epoch_days()).expect("epoch day");

    // Same-day boot stays identical to build_ws_events_day_sql.
    let same_day_boot = ist_nanos(day_d, i64::from(hms(11, 0, 0)));
    assert_eq!(
        build_ws_events_reconcile_sql(target_day, same_day_boot),
        build_ws_events_day_sql(target_day)
    );

    // Post-midnight boot (00:05 D+1) targeting winter Day D widens the upper bound
    // past D+1 00:00 to D+1 00:20 (boot_ts + 900s) so this boot's connect row is visible.
    let boot_0005 = ist_nanos(day_next, i64::from(hms(0, 5, 0)));
    let sql = build_ws_events_reconcile_sql(target_day, boot_0005);
    let d_start_micros = ist_micros(day_d, 0);
    let d_next_midnight_micros = ist_micros(day_next, 0);
    let expected_upper_micros = ist_micros(day_next, i64::from(hms(0, 20, 0)));
    assert!(expected_upper_micros > d_next_midnight_micros);
    assert!(
        sql.contains(&format!(
            "ts >= {d_start_micros} and ts < {expected_upper_micros}"
        )),
        "post-midnight reconcile SQL must widen upper bound past D+1 00:00: {sql}"
    );

    // Winter 23:45 crash -> 00:05:30 D+1 reconnect: pairing succeeds, episode synthesizes,
    // and last streamed minute 23:45 (< 23:53) reclassifies it as a real in-market crash.
    let up_prior = ist_nanos(day_d, i64::from(hms(23, 40, 0)));
    let connect_000530 = ist_nanos(day_next, i64::from(hms(0, 5, 30)));
    assert!(connect_000530 / 1_000 < expected_upper_micros);
    let rows = vec![
        WsAuditEventLite {
            ts_ist_nanos: up_prior,
            feed: "dhan".to_owned(),
            ws_type: "main_feed".to_owned(),
            connection_index: 0,
            event_kind: "connected".to_owned(),
            source: "dhan".to_owned(),
            dhan_code: -1,
            down_secs: 0,
            market_hours: true,
            reason: String::new(),
        },
        WsAuditEventLite {
            ts_ist_nanos: connect_000530,
            feed: "dhan".to_owned(),
            ws_type: "main_feed".to_owned(),
            connection_index: 0,
            event_kind: "connected".to_owned(),
            source: "dhan".to_owned(),
            dhan_code: -1,
            down_secs: 0,
            market_hours: false,
            reason: String::new(),
        },
    ];
    assert!(post_boot_pairing_complete(&rows, boot_0005));
    let deaths = synthesize_process_death_episodes(&rows, boot_0005);
    assert_eq!(deaths.len(), 1);
    assert_eq!(deaths[0].prior_ts_ist_nanos, up_prior);
    assert_eq!(deaths[0].ts_ist_nanos, connect_000530);
    assert!(deaths[0].post_close_restart);
    assert!(
        post_close_reconnect_is_real_death_for_day(Some(i64::from(hms(23, 45, 0))), up_prior),
        "winter 23:45 crash leaves a hole before 23:53 and must classify as a real death"
    );
}

#[test]
fn test_two_part_drill_day_break_is_not_saved_for_nse_or_mcx() {
    let cal = wave51_calendar();
    let drill = d(2026, 5, 16); // 09:15..10:00, break 10:00..11:30, 11:30..12:30
    let at = |h: u32, m: u32| ist_day_start_secs(drill) + i64::from(hms(h, m, 0));

    for (h, m, expected) in [
        (9, 14, false),
        (9, 15, true),
        (9, 30, true),
        (9, 59, true),
        (10, 0, false),
        (10, 30, false), // break!
        (11, 29, false),
        (11, 30, true),
        (12, 0, true),
        (12, 29, true),
        (12, 30, false),
    ] {
        assert_eq!(
            is_saved(&cal, at(h, m)),
            expected,
            "is_saved on two-part drill day at {h:02}:{m:02}"
        );
        assert_eq!(
            is_saved_for_segment(&cal, EXCHANGE_SEGMENT_MCX_COMM, at(h, m)),
            expected,
            "is_saved_for_segment(MCX_COMM) on two-part drill day at {h:02}:{m:02}"
        );
    }
}
