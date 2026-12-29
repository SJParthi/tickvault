//! Wave 51 `tickvault-storage` regression suite: Union Budget Saturday
//! (weekend `FullDay` with no MCX evening session) and US-DST summer/winter
//! midnight boundary parity across:
//! - `partition_archive::daily_export`
//! - `tick_spill_replay::hold_window`
//! - `raw_frame_upload`
//! - `host_capacity_minute::DayVerdict`

use std::sync::{Arc, OnceLock};

use chrono::NaiveDate;

use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::market_hours::{SessionDayInfo, set_market_calendar_for_session};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;

use tickvault_storage::host_capacity_minute::{
    DayVerdict, HostMinuteRow, SignalResult, VERDICT_AT_SECS_OF_DAY_IST,
};
use tickvault_storage::hot_path_latency_minute::{LatencyMinuteRow, LatencyMinuteRows};
use tickvault_storage::hot_path_telemetry::ALL_STAGES;
use tickvault_storage::partition_archive::daily_export::{
    ARRIVAL_SETTLE_SECS, EXPORT_FORBIDDEN_FROM_SECS_IST, EXPORT_OPEN_SECS_IST,
    MUHURAT_END_GRACE_SECS, archiver_sort_end_secs_on, archiver_sort_forbidden_on,
    arrival_close_secs_on, arrival_open_from, export_open_secs_on, export_window_open_at,
    export_window_open_on, in_trading_day_window_at, left_out_as_open,
};
use tickvault_storage::raw_frame_upload::{upload_window_open, upload_window_open_on};
use tickvault_storage::tick_spill_replay::{
    DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST, DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST,
    TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST, TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST,
    depth_replay_held_at_unix, depth_replay_held_on, tick_replay_window_on,
};

const NS_PER_SEC: i64 = 1_000_000_000;
const BUDGET_SAT_STOP_SECS: u32 = 16 * 3_600 + 45 * 60; // 16:45 IST
const SUMMER_MCX_PERSIST_END: u32 = MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS; // 23:34
const WINTER_MCX_PERSIST_END: u32 = MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS; // 23:59

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

/// UTC Unix seconds corresponding to `(date, secs_of_day_ist)` in IST (+05:30).
fn utc_at_ist_secs(date: NaiveDate, secs_of_day_ist: u32) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp()
        .saturating_add(i64::from(secs_of_day_ist))
        .saturating_sub(IST_UTC_OFFSET_SECONDS_I64)
}

/// IST-shifted epoch nanoseconds (matching `HostMinuteRow::minute_ist_nanos`).
fn ist_epoch_nanos(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
    date.and_hms_opt(h, m, s)
        .expect("valid hms")
        .and_utc()
        .timestamp()
        .saturating_mul(NS_PER_SEC)
}

fn build_wave51_calendar() -> Arc<TradingCalendar> {
    let trading = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![
            NseHolidayEntry {
                date: "2026-01-26".to_owned(),
                name: "Republic Day 2026".to_owned(),
            },
            NseHolidayEntry {
                date: "2026-10-02".to_owned(),
                name: "Gandhi Jayanti 2026".to_owned(),
            },
            NseHolidayEntry {
                date: "2027-01-26".to_owned(),
                name: "Republic Day 2027".to_owned(),
            },
        ],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-01-31".to_owned(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-02-08".to_owned(),
                name: "Union Budget Sunday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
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
                circular: "NSE/CMTR/WAVE51-BUDGET-SAT".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            },
            SpecialDayEntry {
                date: "2026-02-08".to_owned(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/CMTR/WAVE51-BUDGET-SUN".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            },
        ],
        strategy_rules: Vec::new(),
    };
    Arc::new(
        TradingCalendar::from_config(&trading)
            .expect("trading calendar")
            .with_special_days(&special)
            .expect("special days"),
    )
}

fn installed_wave51_calendar() -> Arc<TradingCalendar> {
    static CAL: OnceLock<Arc<TradingCalendar>> = OnceLock::new();
    Arc::clone(CAL.get_or_init(|| {
        let cal = build_wave51_calendar();
        let _ = set_market_calendar_for_session(Arc::clone(&cal));
        cal
    }))
}

fn latency_rows(minute_ist_nanos: i64) -> LatencyMinuteRows {
    ALL_STAGES.map(|stage| LatencyMinuteRow {
        minute_ist_nanos,
        stage,
        histogram: "log2",
        samples: 100,
        p50_ns: Some(512),
        p99_ns: Some(900),
        p999_ns: Some(900),
        max_ns: 900,
        samples_over_1024ns: Some(0),
        publishes: 60,
        strict_version: None,
        strict_samples: None,
        strict_samples_at_or_above_1000ns: None,
        mean_ns: None,
    })
}

fn host_row(minute_ist_nanos: i64) -> HostMinuteRow {
    HostMinuteRow {
        minute_ist_nanos,
        sched_seconds: 60,
        reader_wait: Some((10_000, 10_000)),
        drain_wait: Some((10_000, 10_000)),
        wal_wait: Some((10_000, 10_000)),
        host_cpu_busy_pct: Some(40.0),
        disk_read_bytes_per_s: Some(0),
        disk_write_bytes_per_s: Some(10_000_000),
        questdb_backlog_txns: Some(0),
        questdb_backlog_growing_tables: Some(0),
        ticks_not_landed: Some(0),
        ticks_lost: Some(0),
        ..HostMinuteRow::default()
    }
}

// ============================================================================
// 1. partition_archive::daily_export — Budget Sat vs Winter/Summer/Closed/Muhurat
// ============================================================================

#[test]
fn test_wave51_daily_export_open_sort_and_arrival_close_across_day_kinds() {
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let budget_sun = d(2026, 2, 8);
    let summer_tue = d(2026, 7, 14);
    let muhurat_sun = d(2026, 11, 8);

    let trading = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };
    let closed = SessionDayInfo {
        trading: false,
        muhurat_end_secs: None,
    };
    let muhurat_only = SessionDayInfo {
        trading: false,
        muhurat_end_secs: Some(19 * 3_600 + 15 * 60),
    };
    let trading_and_muhurat = SessionDayInfo {
        trading: true,
        muhurat_end_secs: Some(19 * 3_600 + 15 * 60),
    };

    // Budget Saturday & Budget Sunday (weekend FullDay -> no MCX evening):
    // export opens at 15:50 (57_000), sort ends at 15:45 (56_700), arrival settles at 16:02 (57_720).
    for weekend_full in [budget_sat, budget_sun] {
        let open = export_open_secs_on(weekend_full, trading)
            .expect("weekend FullDay export must have an open time");
        assert_eq!(
            open, EXPORT_OPEN_SECS_IST,
            "weekend FullDay export must open at 15:50 IST"
        );
        assert_eq!(open, 57_000);
        assert!(open < BUDGET_SAT_STOP_SECS);
        assert!(export_window_open_on(
            weekend_full,
            trading,
            EXPORT_FORBIDDEN_FROM_SECS_IST - 1
        ));
        assert!(!export_window_open_on(
            weekend_full,
            trading,
            EXPORT_FORBIDDEN_FROM_SECS_IST
        ));
        assert!(!export_window_open_on(
            weekend_full,
            trading,
            EXPORT_OPEN_SECS_IST - 1
        ));
        assert!(export_window_open_on(
            weekend_full,
            trading,
            EXPORT_OPEN_SECS_IST
        ));

        assert_eq!(
            archiver_sort_end_secs_on(weekend_full, trading),
            Some(TICK_PERSIST_END_SECS_OF_DAY_IST),
            "weekend FullDay archiver sort end must be 15:45 IST"
        );
        assert!(archiver_sort_forbidden_on(
            weekend_full,
            trading,
            TICK_PERSIST_END_SECS_OF_DAY_IST - 1
        ));
        assert!(!archiver_sort_forbidden_on(
            weekend_full,
            trading,
            TICK_PERSIST_END_SECS_OF_DAY_IST
        ));

        let arr_close = arrival_close_secs_on(weekend_full, trading)
            .expect("weekend FullDay must have an arrival close");
        assert_eq!(
            arr_close, 57_720,
            "weekend FullDay arrival close must be 16:02 IST (T15 settled before 16:45 stop)"
        );
        assert!(arr_close < BUDGET_SAT_STOP_SECS);

        // If a weekend FullDay ever also carried a 19:15 Muhurat session, .max() wins.
        assert_eq!(
            export_open_secs_on(weekend_full, trading_and_muhurat),
            Some(19 * 3_600 + 15 * 60 + MUHURAT_END_GRACE_SECS)
        );
        assert_eq!(
            archiver_sort_end_secs_on(weekend_full, trading_and_muhurat),
            Some(19 * 3_600 + 15 * 60)
        );
        assert_eq!(
            arrival_close_secs_on(weekend_full, trading_and_muhurat),
            Some(20 * 3_600 + ARRIVAL_SETTLE_SECS)
        );
    }

    // Winter Friday (regular weekday -> MCX winter close 23:55, persist 23:59, open 00:01 D+1, arrival 00:02 D+1).
    assert_eq!(export_open_secs_on(winter_fri, trading), Some(86_460));
    assert!(!export_window_open_on(
        winter_fri,
        trading,
        23 * 3_600 + 59 * 60 + 59
    ));
    assert_eq!(
        archiver_sort_end_secs_on(winter_fri, trading),
        Some(WINTER_MCX_PERSIST_END)
    );
    assert!(archiver_sort_forbidden_on(
        winter_fri,
        trading,
        WINTER_MCX_PERSIST_END - 1
    ));
    assert!(!archiver_sort_forbidden_on(
        winter_fri,
        trading,
        WINTER_MCX_PERSIST_END
    ));
    assert_eq!(arrival_close_secs_on(winter_fri, trading), Some(86_520));

    // Summer Tuesday (regular weekday -> MCX summer close 23:30, persist 23:34, open 23:36, arrival 00:02 D+1).
    assert_eq!(export_open_secs_on(summer_tue, trading), Some(84_960));
    assert!(!export_window_open_on(summer_tue, trading, 84_959));
    assert!(export_window_open_on(summer_tue, trading, 84_960));
    assert_eq!(
        archiver_sort_end_secs_on(summer_tue, trading),
        Some(SUMMER_MCX_PERSIST_END)
    );
    assert!(archiver_sort_forbidden_on(
        summer_tue,
        trading,
        SUMMER_MCX_PERSIST_END - 1
    ));
    assert!(!archiver_sort_forbidden_on(
        summer_tue,
        trading,
        SUMMER_MCX_PERSIST_END
    ));
    assert_eq!(arrival_close_secs_on(summer_tue, trading), Some(86_520));

    // Closed Sunday: no session, all None, export open, sort not forbidden.
    assert_eq!(export_open_secs_on(closed_sun, closed), None);
    assert!(export_window_open_on(closed_sun, closed, 12 * 3_600));
    assert_eq!(archiver_sort_end_secs_on(closed_sun, closed), None);
    assert!(!archiver_sort_forbidden_on(closed_sun, closed, 12 * 3_600));
    assert_eq!(arrival_close_secs_on(closed_sun, closed), None);

    // Muhurat-only Sunday (18:15..19:15): open 19:21, sort end 19:15, arrival close 20:02.
    assert_eq!(
        export_open_secs_on(muhurat_sun, muhurat_only),
        Some(19 * 3_600 + 21 * 60)
    );
    assert_eq!(
        archiver_sort_end_secs_on(muhurat_sun, muhurat_only),
        Some(19 * 3_600 + 15 * 60)
    );
    assert_eq!(
        arrival_close_secs_on(muhurat_sun, muhurat_only),
        Some(20 * 3_600 + ARRIVAL_SETTLE_SECS)
    );
}

#[test]
fn test_wave51_daily_export_window_open_at_fri_winter_to_budget_sat_to_sun_and_year_rollover() {
    let cal = installed_wave51_calendar();
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let summer_tue = d(2026, 7, 14);
    let summer_wed = d(2026, 7, 15);
    let jan1 = d(2027, 1, 1);

    assert!(cal.is_trading_day(winter_fri));
    assert!(cal.is_trading_day(budget_sat));
    assert!(!cal.is_trading_day(closed_sun));

    // Fri winter (open 00:01 D+1 = 86_460) -> Budget Sat:
    // 00:00:00..00:00:59 blocked by Fri carry; 00:01:00..08:29:59 open;
    // 08:30:00..15:49:59 blocked by Budget Sat session; 15:50:00+ open before 16:45 stop.
    assert!(!export_window_open_at(budget_sat, 0));
    assert!(!export_window_open_at(budget_sat, 59));
    assert!(export_window_open_at(budget_sat, 60));
    assert!(export_window_open_at(
        budget_sat,
        EXPORT_FORBIDDEN_FROM_SECS_IST - 1
    ));
    assert!(!export_window_open_at(
        budget_sat,
        EXPORT_FORBIDDEN_FROM_SECS_IST
    ));
    assert!(!export_window_open_at(budget_sat, EXPORT_OPEN_SECS_IST - 1));
    assert!(export_window_open_at(budget_sat, EXPORT_OPEN_SECS_IST));
    assert!(export_window_open_at(budget_sat, 16 * 3_600 + 2 * 60));
    assert!(export_window_open_at(budget_sat, 23 * 3_600 + 59 * 60 + 59));

    // Budget Sat (open 15:50 = 57_000 <= 86_400 -> carry = 0!) -> Closed Sun 00:00:00:
    // Must be open immediately at 00:00:00 (not blocked by a phantom winter carry).
    assert!(export_window_open_at(closed_sun, 0));
    assert!(export_window_open_at(closed_sun, 30));
    assert!(export_window_open_at(closed_sun, 59));
    assert!(export_window_open_at(closed_sun, 12 * 3_600));

    // Summer Tuesday (open 23:36 = 84_960 <= 86_400 -> carry = 0) -> Summer Wednesday 00:00:00.
    assert!(!export_window_open_at(
        summer_tue,
        23 * 3_600 + 35 * 60 + 59
    ));
    assert!(export_window_open_at(summer_tue, 23 * 3_600 + 36 * 60));
    assert!(export_window_open_at(summer_wed, 0));

    // Year rollover: Thu 2026-12-31 (winter weekday) -> Fri 2027-01-01 carries 60s.
    assert!(!export_window_open_at(jan1, 0));
    assert!(!export_window_open_at(jan1, 59));
    assert!(export_window_open_at(jan1, 60));

    // Installed-calendar `in_trading_day_window_at` agrees on Budget Sat, Winter Fri, Summer Tue, Closed Sun.
    assert!(in_trading_day_window_at(
        budget_sat,
        TICK_PERSIST_END_SECS_OF_DAY_IST - 1
    ));
    assert!(!in_trading_day_window_at(
        budget_sat,
        TICK_PERSIST_END_SECS_OF_DAY_IST
    ));
    assert!(in_trading_day_window_at(
        winter_fri,
        WINTER_MCX_PERSIST_END - 1
    ));
    assert!(!in_trading_day_window_at(
        winter_fri,
        WINTER_MCX_PERSIST_END
    ));
    assert!(in_trading_day_window_at(
        summer_tue,
        SUMMER_MCX_PERSIST_END - 1
    ));
    assert!(!in_trading_day_window_at(
        summer_tue,
        SUMMER_MCX_PERSIST_END
    ));
    assert!(!in_trading_day_window_at(closed_sun, 12 * 3_600));
}

#[test]
fn test_wave51_arrival_open_from_budget_sat_summer_winter_and_year_rollover() {
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let summer_tue = d(2026, 7, 14);
    let summer_wed = d(2026, 7, 15);
    let dec31 = d(2026, 12, 31);
    let jan1 = d(2027, 1, 1);

    // Budget Saturday 16:01:59 vs 16:02:00: T15 settles cleanly at 16:02:00.
    let sat_160159 = arrival_open_from(budget_sat, budget_sat, 16 * 3_600 + 60 + 59);
    let sat_160200 = arrival_open_from(budget_sat, budget_sat, 16 * 3_600 + 2 * 60);
    assert_eq!(sat_160159, budget_sat.and_hms_opt(15, 0, 0));
    assert_eq!(sat_160200, budget_sat.and_hms_opt(16, 0, 0));
    assert!(left_out_as_open("tick_quotes", "2026-01-31T15", sat_160159));
    assert!(!left_out_as_open(
        "tick_quotes",
        "2026-01-31T14",
        sat_160159
    ));
    assert!(!left_out_as_open(
        "tick_quotes",
        "2026-01-31T15",
        sat_160200
    ));
    assert!(left_out_as_open("tick_quotes", "2026-01-31T16", sat_160200));

    // Budget Saturday checked on Sunday 00:00:30: returns BudgetSat 23:00:00 so
    // T15 (< T23) stays closed while any stray T23 receipt finishes its 120s grace.
    let sat_on_sun_000030 = arrival_open_from(budget_sat, closed_sun, 30);
    assert_eq!(sat_on_sun_000030, budget_sat.and_hms_opt(23, 0, 0));
    assert!(!left_out_as_open(
        "tick_quotes",
        "2026-01-31T15",
        sat_on_sun_000030
    ));
    assert!(left_out_as_open(
        "tick_quotes",
        "2026-01-31T23",
        sat_on_sun_000030
    ));
    assert_eq!(
        arrival_open_from(budget_sat, closed_sun, ARRIVAL_SETTLE_SECS),
        None
    );

    // Summer Tuesday: at 23:36 (export open), T23 is still open; on D+1 at 00:01:59
    // T23 is still settling; at D+1 00:02:00 all hours are closed.
    let sum_2336 = arrival_open_from(summer_tue, summer_tue, 23 * 3_600 + 36 * 60);
    assert_eq!(sum_2336, summer_tue.and_hms_opt(23, 0, 0));
    assert!(left_out_as_open("tick_quotes", "2026-07-14T23", sum_2336));
    assert!(!left_out_as_open("tick_quotes", "2026-07-14T22", sum_2336));

    let sum_d1_000159 = arrival_open_from(summer_tue, summer_wed, ARRIVAL_SETTLE_SECS - 1);
    let sum_d1_000200 = arrival_open_from(summer_tue, summer_wed, ARRIVAL_SETTLE_SECS);
    assert_eq!(sum_d1_000159, summer_tue.and_hms_opt(23, 0, 0));
    assert_eq!(sum_d1_000200, None);
    assert!(left_out_as_open(
        "feed_aux_packets",
        "2026-07-14T23",
        sum_d1_000159
    ));
    assert!(!left_out_as_open(
        "feed_aux_packets",
        "2026-07-14T23",
        sum_d1_000200
    ));

    // Winter Friday -> Budget Sat 00:01:59 vs 00:02:00.
    assert_eq!(
        arrival_open_from(winter_fri, budget_sat, ARRIVAL_SETTLE_SECS - 1),
        winter_fri.and_hms_opt(23, 0, 0)
    );
    assert_eq!(
        arrival_open_from(winter_fri, budget_sat, ARRIVAL_SETTLE_SECS),
        None
    );

    // Year rollover: Dec 31 -> Jan 1 00:01:59 vs 00:02:00.
    let ny_000159 = arrival_open_from(dec31, jan1, ARRIVAL_SETTLE_SECS - 1);
    let ny_000200 = arrival_open_from(dec31, jan1, ARRIVAL_SETTLE_SECS);
    assert_eq!(ny_000159, dec31.and_hms_opt(23, 0, 0));
    assert_eq!(ny_000200, None);
    assert!(left_out_as_open("tick_quotes", "2026-12-31T23", ny_000159));
    assert!(!left_out_as_open("tick_quotes", "2026-12-31T23", ny_000200));
}

// ============================================================================
// 2. tick_spill_replay::hold_window — Budget Sat vs Winter/Summer/Closed
// ============================================================================

#[test]
fn test_wave51_hold_window_budget_sat_winter_fri_summer_tue_and_closed_sun() {
    let cal = installed_wave51_calendar();
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let closed_sat = d(2026, 2, 7);
    let budget_sun = d(2026, 2, 8);
    let summer_tue = d(2026, 7, 14);

    assert_eq!(
        DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST,
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST,
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );

    // Budget Saturday & Budget Sunday (FullDay):
    // Depth holds [08:00, 15:45), Tick holds [09:00, 15:45), both release at 15:45:00 before 16:45 stop.
    for weekend_full in [budget_sat, budget_sun] {
        // Explicit calendar — depth hold
        assert!(!depth_replay_held_on(
            Some(&cal),
            weekend_full,
            DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST - 1
        ));
        assert!(depth_replay_held_on(
            Some(&cal),
            weekend_full,
            DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST
        ));
        assert!(depth_replay_held_on(
            Some(&cal),
            weekend_full,
            TICK_PERSIST_START_SECS_OF_DAY_IST
        ));
        assert!(depth_replay_held_on(
            Some(&cal),
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST - 1 // 15:44:59
        ));
        assert!(!depth_replay_held_on(
            Some(&cal),
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST // 15:45:00
        ));
        assert!(!depth_replay_held_on(Some(&cal), weekend_full, 20 * 3_600));

        // Installed calendar single-timestamp — depth hold
        assert!(depth_replay_held_at_unix(utc_at_ist_secs(
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST - 1
        )));
        assert!(!depth_replay_held_at_unix(utc_at_ist_secs(
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST
        )));

        // Explicit calendar — tick hold [09:00, 15:45)
        assert!(!tick_replay_window_on(
            Some(&cal),
            weekend_full,
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST - 1
        ));
        assert!(tick_replay_window_on(
            Some(&cal),
            weekend_full,
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST
        ));
        assert!(tick_replay_window_on(
            Some(&cal),
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST - 1 // 15:44:59
        ));
        assert!(!tick_replay_window_on(
            Some(&cal),
            weekend_full,
            TICK_PERSIST_END_SECS_OF_DAY_IST // 15:45:00
        ));
        assert!(!tick_replay_window_on(Some(&cal), weekend_full, 20 * 3_600));
    }

    // Winter Friday: 23:58:59 held vs 23:59:00 released (both depth and tick).
    assert!(depth_replay_held_on(
        Some(&cal),
        winter_fri,
        WINTER_MCX_PERSIST_END - 1
    ));
    assert!(!depth_replay_held_on(
        Some(&cal),
        winter_fri,
        WINTER_MCX_PERSIST_END
    ));
    assert!(depth_replay_held_at_unix(utc_at_ist_secs(
        winter_fri,
        WINTER_MCX_PERSIST_END - 1
    )));
    assert!(!depth_replay_held_at_unix(utc_at_ist_secs(
        winter_fri,
        WINTER_MCX_PERSIST_END
    )));
    assert!(tick_replay_window_on(
        Some(&cal),
        winter_fri,
        WINTER_MCX_PERSIST_END - 1
    ));
    assert!(!tick_replay_window_on(
        Some(&cal),
        winter_fri,
        WINTER_MCX_PERSIST_END
    ));

    // Summer Tuesday: 23:33:59 held vs 23:34:00 released (both depth and tick).
    assert!(depth_replay_held_on(
        Some(&cal),
        summer_tue,
        SUMMER_MCX_PERSIST_END - 1
    ));
    assert!(!depth_replay_held_on(
        Some(&cal),
        summer_tue,
        SUMMER_MCX_PERSIST_END
    ));
    assert!(depth_replay_held_at_unix(utc_at_ist_secs(
        summer_tue,
        SUMMER_MCX_PERSIST_END - 1
    )));
    assert!(!depth_replay_held_at_unix(utc_at_ist_secs(
        summer_tue,
        SUMMER_MCX_PERSIST_END
    )));
    assert!(tick_replay_window_on(
        Some(&cal),
        summer_tue,
        SUMMER_MCX_PERSIST_END - 1
    ));
    assert!(!tick_replay_window_on(
        Some(&cal),
        summer_tue,
        SUMMER_MCX_PERSIST_END
    ));

    // Closed Sunday & ordinary Saturday: NOT held at 12:00.
    for closed_wknd in [closed_sun, closed_sat] {
        assert!(!depth_replay_held_on(Some(&cal), closed_wknd, 12 * 3_600));
        assert!(!depth_replay_held_at_unix(utc_at_ist_secs(
            closed_wknd,
            12 * 3_600
        )));
        assert!(!tick_replay_window_on(Some(&cal), closed_wknd, 12 * 3_600));
    }
}

// ============================================================================
// 3. raw_frame_upload — Budget Sat vs Winter/Summer/Closed
// ============================================================================

#[test]
fn test_wave51_raw_frame_upload_budget_sat_winter_fri_summer_tue_and_closed_sun() {
    let cal = installed_wave51_calendar();
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let closed_sat = d(2026, 2, 7);
    let budget_sun = d(2026, 2, 8);
    let summer_tue = d(2026, 7, 14);

    // Budget Saturday & Budget Sunday: closed [09:00, 15:45), open at 15:45:00 before 16:45 stop.
    for weekend_full in [budget_sat, budget_sun] {
        let pre_open = utc_at_ist_secs(weekend_full, TICK_PERSIST_START_SECS_OF_DAY_IST - 1);
        let at_open = utc_at_ist_secs(weekend_full, TICK_PERSIST_START_SECS_OF_DAY_IST);
        let at_154459 = utc_at_ist_secs(weekend_full, TICK_PERSIST_END_SECS_OF_DAY_IST - 1);
        let at_154500 = utc_at_ist_secs(weekend_full, TICK_PERSIST_END_SECS_OF_DAY_IST);
        let at_200000 = utc_at_ist_secs(weekend_full, 20 * 3_600);

        // Explicit calendar (`upload_window_open_on`)
        assert!(upload_window_open_on(Some(&cal), pre_open));
        assert!(!upload_window_open_on(Some(&cal), at_open));
        assert!(!upload_window_open_on(Some(&cal), at_154459));
        assert!(upload_window_open_on(Some(&cal), at_154500));
        assert!(upload_window_open_on(Some(&cal), at_200000));

        // Installed calendar (`upload_window_open`)
        assert!(upload_window_open(pre_open));
        assert!(!upload_window_open(at_open));
        assert!(!upload_window_open(at_154459));
        assert!(upload_window_open(at_154500));
        assert!(upload_window_open(at_200000));

        // No-calendar fallback treats weekends as open.
        assert!(upload_window_open_on(None, at_154459));
    }

    // Winter Friday: 15:45:00 still closed, 23:58:59 closed, 23:59:00 open.
    let fri_154500 = utc_at_ist_secs(winter_fri, TICK_PERSIST_END_SECS_OF_DAY_IST);
    let fri_235859 = utc_at_ist_secs(winter_fri, WINTER_MCX_PERSIST_END - 1);
    let fri_235900 = utc_at_ist_secs(winter_fri, WINTER_MCX_PERSIST_END);
    assert!(!upload_window_open_on(Some(&cal), fri_154500));
    assert!(!upload_window_open_on(Some(&cal), fri_235859));
    assert!(upload_window_open_on(Some(&cal), fri_235900));
    assert!(!upload_window_open(fri_154500));
    assert!(!upload_window_open(fri_235859));
    assert!(upload_window_open(fri_235900));

    // Summer Tuesday: 15:45:00 still closed, 23:33:59 closed, 23:34:00 open.
    let tue_154500 = utc_at_ist_secs(summer_tue, TICK_PERSIST_END_SECS_OF_DAY_IST);
    let tue_233359 = utc_at_ist_secs(summer_tue, SUMMER_MCX_PERSIST_END - 1);
    let tue_233400 = utc_at_ist_secs(summer_tue, SUMMER_MCX_PERSIST_END);
    assert!(!upload_window_open_on(Some(&cal), tue_154500));
    assert!(!upload_window_open_on(Some(&cal), tue_233359));
    assert!(upload_window_open_on(Some(&cal), tue_233400));
    assert!(!upload_window_open(tue_154500));
    assert!(!upload_window_open(tue_233359));
    assert!(upload_window_open(tue_233400));

    // Closed Sunday & ordinary Saturday: open all day including 12:00.
    for closed_wknd in [closed_sun, closed_sat] {
        let noon = utc_at_ist_secs(closed_wknd, 12 * 3_600);
        assert!(upload_window_open_on(Some(&cal), noon));
        assert!(upload_window_open(noon));
    }
}

// ============================================================================
// 4. host_capacity_minute::DayVerdict — Budget Sat NSE 375m vs Fri MCX 880m
// ============================================================================

#[test]
fn test_wave51_host_capacity_minute_day_verdict_budget_sat_vs_winter_fri_and_summer_tue() {
    let cal = build_wave51_calendar();
    let winter_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let closed_sun = d(2026, 2, 1);
    let budget_sun = d(2026, 2, 8);
    let summer_tue = d(2026, 7, 14);

    // Budget Saturday & Budget Sunday under `with_calendar_mcx_choice_b`:
    // MUST keep NSE [09:15, 15:30) = 375 expected minutes and emit at 15:45 IST (before 16:45 stop).
    for weekend_full in [budget_sat, budget_sun] {
        let mut verdict = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
        let mut cur = ist_epoch_nanos(weekend_full, 9, 15, 0);
        let session_end = ist_epoch_nanos(weekend_full, 15, 30, 0);
        while cur < session_end {
            assert!(
                verdict
                    .observe(&latency_rows(cur), &host_row(cur))
                    .is_none(),
                "must not emit during NSE session on {weekend_full}"
            );
            cur += 60 * NS_PER_SEC;
        }
        assert_eq!(verdict.evidence().coverage.expected_minutes, Some(375));
        assert_eq!(
            verdict.evidence().coverage.verdict_at_secs,
            Some(VERDICT_AT_SECS_OF_DAY_IST)
        );
        // 15:30 (end-of-session tick-loss minute) and 15:44 must NOT emit yet.
        let at_1530 = ist_epoch_nanos(weekend_full, 15, 30, 0);
        let at_1544 = ist_epoch_nanos(weekend_full, 15, 44, 0);
        assert!(
            verdict
                .observe(&latency_rows(at_1530), &host_row(at_1530))
                .is_none()
        );
        assert!(
            verdict
                .observe(&latency_rows(at_1544), &host_row(at_1544))
                .is_none()
        );

        // 15:45 emits the complete 375-minute verdict.
        let at_1545 = ist_epoch_nanos(weekend_full, 15, 45, 0);
        let row = verdict
            .observe(&latency_rows(at_1545), &host_row(at_1545))
            .expect("weekend FullDay verdict must emit at 15:45 IST");
        assert_eq!(row.session_minutes, 375);
        assert_eq!(row.coverage.expected_minutes, Some(375));
        assert_eq!(
            row.coverage.verdict_at_secs,
            Some(VERDICT_AT_SECS_OF_DAY_IST)
        );
        assert_eq!(row.cpu_wait.0, SignalResult::Pass);
        assert_eq!(row.backlog.0, SignalResult::Pass);

        // Subsequent minutes on the same day must not emit a duplicate verdict.
        let at_1600 = ist_epoch_nanos(weekend_full, 16, 0, 0);
        assert!(
            verdict
                .observe(&latency_rows(at_1600), &host_row(at_1600))
                .is_none()
        );
    }

    // Cross-day continuity on ONE DayVerdict instance:
    // Winter Friday (880 expected, due 23:59) -> Budget Sat (375 expected, due 15:45) -> Closed Sun (none).
    let mut continuous = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));

    let mut cur = ist_epoch_nanos(winter_fri, 9, 15, 0);
    let fri_end = ist_epoch_nanos(winter_fri, 23, 55, 0);
    while cur < fri_end {
        assert!(
            continuous
                .observe(&latency_rows(cur), &host_row(cur))
                .is_none(),
            "winter Friday must NOT emit early (including at 15:45 or 23:34)"
        );
        cur += 60 * NS_PER_SEC;
    }
    let fri_2358 = ist_epoch_nanos(winter_fri, 23, 58, 0);
    assert!(
        continuous
            .observe(&latency_rows(fri_2358), &host_row(fri_2358))
            .is_none()
    );
    let fri_2359 = ist_epoch_nanos(winter_fri, 23, 59, 0);
    let fri_row = continuous
        .observe(&latency_rows(fri_2359), &host_row(fri_2359))
        .expect("winter Friday must emit at 23:59 IST");
    assert_eq!(fri_row.session_minutes, 880);
    assert_eq!(fri_row.coverage.expected_minutes, Some(880));
    assert_eq!(
        fri_row.coverage.verdict_at_secs,
        Some(WINTER_MCX_PERSIST_END)
    );

    // Roll into Budget Saturday on the same instance -> resets to 375 expected, due 15:45.
    let mut cur = ist_epoch_nanos(budget_sat, 9, 15, 0);
    let sat_end = ist_epoch_nanos(budget_sat, 15, 30, 0);
    while cur < sat_end {
        assert!(
            continuous
                .observe(&latency_rows(cur), &host_row(cur))
                .is_none()
        );
        cur += 60 * NS_PER_SEC;
    }
    let sat_1545 = ist_epoch_nanos(budget_sat, 15, 45, 0);
    let sat_row = continuous
        .observe(&latency_rows(sat_1545), &host_row(sat_1545))
        .expect("Budget Saturday must emit at 15:45 IST after Fri rollover");
    assert_eq!(sat_row.session_minutes, 375);
    assert_eq!(sat_row.coverage.expected_minutes, Some(375));
    assert_eq!(
        sat_row.coverage.verdict_at_secs,
        Some(VERDICT_AT_SECS_OF_DAY_IST)
    );

    // Roll into Closed Sunday -> resets to Closed (never emits).
    for (h, m) in [(9, 15), (12, 0), (15, 45), (23, 34), (23, 59)] {
        let ts = ist_epoch_nanos(closed_sun, h, m, 0);
        assert!(
            continuous
                .observe(&latency_rows(ts), &host_row(ts))
                .is_none()
        );
    }
    assert_eq!(continuous.evidence().coverage.expected_minutes, None);

    // Summer Tuesday (2026-07-14): 09:15..23:30 = 855 expected, due 23:34 IST.
    let mut summer_verdict = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
    let mut cur = ist_epoch_nanos(summer_tue, 9, 15, 0);
    let sum_end = ist_epoch_nanos(summer_tue, 23, 30, 0);
    while cur < sum_end {
        assert!(
            summer_verdict
                .observe(&latency_rows(cur), &host_row(cur))
                .is_none()
        );
        cur += 60 * NS_PER_SEC;
    }
    let sum_2333 = ist_epoch_nanos(summer_tue, 23, 33, 0);
    assert!(
        summer_verdict
            .observe(&latency_rows(sum_2333), &host_row(sum_2333))
            .is_none()
    );
    let sum_2334 = ist_epoch_nanos(summer_tue, 23, 34, 0);
    let sum_row = summer_verdict
        .observe(&latency_rows(sum_2334), &host_row(sum_2334))
        .expect("summer Tuesday must emit at 23:34 IST");
    assert_eq!(sum_row.session_minutes, 855);
    assert_eq!(sum_row.coverage.expected_minutes, Some(855));
    assert_eq!(
        sum_row.coverage.verdict_at_secs,
        Some(SUMMER_MCX_PERSIST_END)
    );
}
