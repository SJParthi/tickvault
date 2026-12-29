//! Wave 48 Lane F regression & invariant test suite:
//! - C1: Post-MCX readiness off-by-one (`floor == day_start + 86_400`) & next-day spill
//! - C2: Winter cross-midnight export / contract-name repair / archive / drain-hold ordering
//! - C3: `tf_consistency_boot` MCX `09:00`-grid parity & `15:45` live-MCX exclusion
//! - C4 + H1 + H3: `raw_only_boot`, `deferred_depth_pass`, `disk_pressure_boot`
//! - Evening MCX observability, conservation, scoreboard/rollup, OMS reset/reconcile, expiry trim
//! - P0 safety nets: `deploy_restore` RAII `RestoreLock` (Issue #2395) & `ws_audit_consumer` backoff anchor

use chrono::NaiveDate;

use tickvault_app::brutex_export_boot::repair_session_window_active;
use tickvault_app::clock_offset_page::{
    ClockOffsetEpisode, ClockOffsetSample, ClockOffsetVerdict, is_clock_offset_session_at,
};
use tickvault_app::contract_name_repair_boot::{RepairDayState, next_repair_poll_secs};
use tickvault_app::daily_archive_boot::sweep_waits_for_mcx_with_repair;
use tickvault_app::dhan_feed_stack::deferred_depth_pass::{
    in_after_close_window_for_mcx, secs_until_window_for_mcx,
};
use tickvault_app::disk_pressure_boot::pressure_gate_on;
use tickvault_app::drain_hold::{
    DRAIN_HOLD_SSM_WRITE_START_SECS_IST, hold_session_day_from_ist, in_ssm_write_window,
    repair_settled_for_evening_restart_with, should_pause_drain_progress,
};
use tickvault_app::evening_drain::{is_mcx_trading_day, restart_blocked_by_mcx_session};
use tickvault_app::feed_scoreboard_boot::{
    MCX_MARKET_HOURS_END_SECS_OF_DAY_IST, SCOREBOARD_TRIGGER_AUTO_STOP_WARN_SECS,
    is_in_market_hours_secs, is_post_close_connect, scoreboard_trigger_after_auto_stop,
};
use tickvault_app::order_records_boot::days_to_check;
use tickvault_app::order_runtime::{daily_reset_secs_for_date, reset_epoch_at};
use tickvault_app::tf_consistency_boot::{
    CandleRow, Recomputed, TF_VERIFY_1M_ROW_LIMIT, TF_VERIFY_MCX_1M_ROW_LIMIT,
    bucket_grid_for_bounds, bucket_grid_for_segment, compare_tf_for_segment, detail_line,
    exclude_mcx_from_pass, has_out_of_session_1m_row_for_segment, is_mcx_segment_str,
    is_on_grid_for_bounds, is_on_grid_for_segment, ist_day_start_nanos, row_limit_1m_for_segment,
    segment_session_bounds, select_1m_sql_for_segment,
};
use tickvault_app::tf_consistency_readiness::{
    AttributedShape, attributed_wider_shape_with_open, sealed_through_secs_of_day,
};
use tickvault_app::tick_conservation::{
    TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST, TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST,
    conservation_check_secs_for_day, conservation_loop_target, conservation_session_day_and_secs,
    secs_until_check_for_day, session_window_nanos,
};
use tickvault_app::ws_connection_rollup::{
    ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST, ROLLUP_RETRY_INTERVAL_SECS, rollup_retry_delay_secs,
};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, IST_UTC_OFFSET_SECONDS, MCX_OPEN_SECS_OF_DAY_IST,
    SCHEDULED_DAILY_STOP_SESSION_SECS_IST, SECONDS_PER_DAY,
};
use tickvault_common::market_hours::SessionDayInfo;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::tf_consistency_audit_persistence::FindingCategory;
use tickvault_trading::candles::TfIndex;

const NANOS_PER_SEC: i64 = 1_000_000_000;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

fn ist_unix(y: i32, m: u32, day: u32, h: u32, mi: u32, s: u32) -> i64 {
    let dt = d(y, m, day).and_hms_opt(h, mi, s).expect("valid hms");
    dt.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn test_calendar() -> TradingCalendar {
    TradingCalendar::from_config(&TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-11-09".to_owned(),
            name: "Synthetic Holiday".to_owned(),
        }],
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Diwali Muhurat Sunday".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:15".to_owned(),
        }],
        nse_mock_trading_dates: Vec::new(),
    })
    .expect("calendar")
}

// ---------------------------------------------------------------------------
// C1 — Post-MCX Readiness Off-by-One (floor == day_start + 86_400)
// ---------------------------------------------------------------------------

#[test]
fn test_wave48_c1_readiness_floor_at_86400_is_final_and_inside_target_day() {
    let day_start_fold_secs = ist_day_start_nanos(d(2026, 11, 10)).div_euclid(NANOS_PER_SEC);
    let exact_midnight_next = day_start_fold_secs + i64::from(SECONDS_PER_DAY);
    let one_past = exact_midnight_next + 1;

    // Post-MCX winter floor == day_start + 86_400 is inside target day; 86_401 is next day.
    let exact_u32 = u32::try_from(exact_midnight_next).expect("u32");
    let one_past_u32 = u32::try_from(one_past).expect("u32");
    assert_eq!(
        sealed_through_secs_of_day(exact_u32, day_start_fold_secs),
        Some(86_400)
    );
    assert_eq!(
        sealed_through_secs_of_day(one_past_u32, day_start_fold_secs),
        None
    );

    // Source-level pin: inclusive <= 86_400 in both classify_completeness and past_close,
    // plus next-day spill file lookup after IST midnight.
    let src = include_str!("../src/dhan_live_crossverify_boot.rs");
    let prod = src.split("\n#[cfg(test)]").next().unwrap_or(src);
    assert!(
        prod.contains(".then(|| date.succ_opt())"),
        "post-midnight winter seal spills on D+1 must be counted for day D"
    );
    assert!(
        prod.contains("<= day.day_start_fold_secs.saturating_add(SECS_PER_DAY as i64)"),
        "classify_completeness upper bound must be inclusive of day_start + 86_400"
    );
    assert!(
        prod.contains("<= self\n                    .day\n                    .day_start_fold_secs\n                    .saturating_add(SECS_PER_DAY as i64)"),
        "ReadinessTracker::past_close upper bound must be inclusive of day_start + 86_400"
    );
}

// ---------------------------------------------------------------------------
// C2 — Winter Cross-Midnight Export / Repair / Archive / Drain-Hold Ordering
// ---------------------------------------------------------------------------

#[test]
fn test_wave48_c2_repair_session_window_active_and_next_repair_poll_secs() {
    let winter_day = d(2026, 11, 10);
    let summer_day = d(2026, 7, 15);
    let trading = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };
    // Winter 00:01..02:18 D+1 (up to repair_start 86_640 + EXPORT_SOFT_WAIT_SECS 8_100 = 94_740):
    // HARD repair gate stays active; closes cleanly at cutoff 94_740.
    assert!(repair_session_window_active(winter_day, trading, 86_460));
    assert!(repair_session_window_active(winter_day, trading, 87_000));
    assert!(repair_session_window_active(winter_day, trading, 94_739));
    assert!(!repair_session_window_active(winter_day, trading, 94_740));
    // Summer 23:39 (85_140 < 86_400): same-day window active.
    assert!(repair_session_window_active(summer_day, trading, 85_140));

    // Poll cadence tightens to 60s when approaching/past winter repair_start_secs (86_640 = 00:04 D+1).
    let start_secs = 86_640_u32;
    assert_eq!(next_repair_poll_secs(40_000, start_secs, true), 600);
    assert_eq!(
        next_repair_poll_secs(start_secs - 600, start_secs, true),
        60
    );
    assert_eq!(next_repair_poll_secs(start_secs, start_secs, true), 60);
    assert_eq!(
        next_repair_poll_secs(start_secs + 120, start_secs, true),
        60
    );
    // Once repair is settled (not Pending), back to normal 600s cadence.
    assert_eq!(
        next_repair_poll_secs(start_secs + 120, start_secs, false),
        600
    );
}

#[test]
fn test_wave48_c2_sweep_waits_for_mcx_with_repair_holds_pending_repair() {
    let winter = d(2026, 11, 10);
    // At 00:02 D+1 (86_520): MCX persist ended (86_340), repair still Pending -> WAIT!
    assert!(sweep_waits_for_mcx_with_repair(
        winter,
        86_520,
        RepairDayState::Pending
    ));
    // Once repair completes (Clean / GaveUpWithFailures), archive proceeds immediately!
    assert!(!sweep_waits_for_mcx_with_repair(
        winter,
        86_520,
        RepairDayState::Clean
    ));
    assert!(!sweep_waits_for_mcx_with_repair(
        winter,
        86_520,
        RepairDayState::GaveUpWithFailures
    ));
    // While MCX is still live (22:00 = 79_200), always wait even if repair says Clean.
    assert!(sweep_waits_for_mcx_with_repair(
        winter,
        79_200,
        RepairDayState::Clean
    ));
}

#[test]
fn test_hold_session_day_from_ist_and_repair_settled_for_evening_restart_with() {
    // SSM write window opens at 00:00 IST on regular days so 00:04..00:35 D+1 restarts work.
    assert_eq!(DRAIN_HOLD_SSM_WRITE_START_SECS_IST, 0);
    assert!(in_ssm_write_window(0, false));
    assert!(in_ssm_write_window(10 * 60, false));

    // Single-snapshot session day resolution across midnight.
    let wed = d(2026, 11, 11);
    let tue = d(2026, 11, 10);
    assert_eq!(hold_session_day_from_ist(wed, 5 * 60), tue);
    assert_eq!(hold_session_day_from_ist(wed, 8 * 3_600), wed);

    // Repair settlement gate holds evening restart while Pending inside the post-MCX repair window.
    let winter_repair_start = 24 * 3_600 + 4 * 60; // 00:04 D+1 = 86_640
    let session_0005 = 24 * 3_600 + 5 * 60; // 00:05 D+1 = 86_700
    assert!(!repair_settled_for_evening_restart_with(
        RepairDayState::Pending,
        false,
        session_0005,
        winter_repair_start
    ));
    assert!(!repair_settled_for_evening_restart_with(
        RepairDayState::Clean,
        true, // actively running
        session_0005,
        winter_repair_start
    ));
    assert!(repair_settled_for_evening_restart_with(
        RepairDayState::Clean,
        false,
        session_0005,
        winter_repair_start
    ));
    assert!(repair_settled_for_evening_restart_with(
        RepairDayState::GaveUpWithFailures,
        false,
        session_0005,
        winter_repair_start
    ));

    // Source-level pin: repair_start_secs_for exists and drain_hold uses single Utc::now() snapshot.
    let repair_src = include_str!("../src/contract_name_repair_boot.rs");
    assert!(repair_src.contains("pub(crate) fn repair_start_secs_for("));
    let hold_src = include_str!("../src/drain_hold.rs");
    assert!(hold_src.contains("hold_session_day_from_ist("));
    assert!(hold_src.contains("repair_settled_for_evening_restart("));
}

#[test]
fn test_is_mcx_trading_day_gates_evening_drain_weekends_vs_weekdays() {
    let sat = d(2026, 11, 14);
    let sun = d(2026, 11, 1);
    let mon_winter = d(2026, 11, 2);
    assert!(!is_mcx_trading_day(sat));
    assert!(!is_mcx_trading_day(sun));
    assert!(is_mcx_trading_day(mon_winter));
    assert!(!restart_blocked_by_mcx_session(sat, 18 * 3_600));
    assert!(!restart_blocked_by_mcx_session(sun, 18 * 3_600));
    assert!(restart_blocked_by_mcx_session(mon_winter, 18 * 3_600));
    assert!(restart_blocked_by_mcx_session(d(2026, 11, 3), 2 * 60));
    assert!(!restart_blocked_by_mcx_session(d(2026, 11, 3), 5 * 60));
}

// ---------------------------------------------------------------------------
// C3 — tf_consistency_boot MCX 09:00-Grid Parity & 15:45 Exclusion
// ---------------------------------------------------------------------------

#[test]
fn test_is_mcx_segment_str_row_limit_1m_for_segment_and_segment_session_bounds() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 11, 10);

    assert!(is_mcx_segment_str("MCX_COMM"));
    assert!(!is_mcx_segment_str("NSE_EQ"));
    assert_eq!(
        row_limit_1m_for_segment("MCX_COMM"),
        TF_VERIFY_MCX_1M_ROW_LIMIT
    );
    assert_eq!(row_limit_1m_for_segment("NSE_EQ"), TF_VERIFY_1M_ROW_LIMIT);
    assert_eq!(TF_VERIFY_MCX_1M_ROW_LIMIT, 1_000);

    // Bounds: [09:00, 23:34) summer, [09:00, 23:59) winter; NSE stays [09:15, 15:45).
    assert_eq!(
        segment_session_bounds("MCX_COMM", summer),
        (MCX_OPEN_SECS_OF_DAY_IST, 23 * 3_600 + 34 * 60)
    );
    assert_eq!(
        segment_session_bounds("MCX_COMM", winter),
        (MCX_OPEN_SECS_OF_DAY_IST, 23 * 3_600 + 59 * 60)
    );
    assert_eq!(
        segment_session_bounds("NSE_FNO", winter),
        (9 * 3_600 + 15 * 60, 15 * 3_600 + 45 * 60)
    );
}

#[test]
fn test_exclude_mcx_from_pass_live_vs_post_mcx_and_past_day() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 11, 10);
    // 15:45 NSE pass excludes MCX_COMM while live MCX is open; post-MCX & past-day include it!
    assert!(exclude_mcx_from_pass(winter, winter, 15 * 3_600 + 45 * 60));
    assert!(exclude_mcx_from_pass(winter, winter, 23 * 3_600 + 58 * 60));
    assert!(!exclude_mcx_from_pass(winter, winter, 23 * 3_600 + 59 * 60));
    assert!(!exclude_mcx_from_pass(summer, summer, 23 * 3_600 + 34 * 60));
    assert!(!exclude_mcx_from_pass(winter, d(2026, 11, 11), 60));
}

#[test]
fn test_bucket_grid_for_bounds_bucket_grid_for_segment_is_on_grid_for_bounds_is_on_grid_for_segment()
 {
    let winter = d(2026, 11, 10);
    // Cross-pin MCX grid independently against TfIndex::bucket_start_for_segment!
    for tf in [
        TfIndex::M3,
        TfIndex::M5,
        TfIndex::M15,
        TfIndex::M30,
        TfIndex::M60,
    ] {
        let tf_secs = tf.seconds_per_bucket();
        let grid = bucket_grid_for_segment(tf_secs, "MCX_COMM", winter);
        assert_eq!(
            grid[0].start_secs_of_day, 32_400,
            "09:00 MCX open for {tf:?}"
        );
        assert!(is_on_grid_for_segment(32_400, tf_secs, "MCX_COMM", winter));
        assert!(is_on_grid_for_bounds(
            32_400 + i64::from(tf_secs),
            tf_secs,
            32_400,
            86_340
        ));
        let manual = bucket_grid_for_bounds(tf_secs, 32_400, 86_340);
        assert_eq!(grid, manual);
        for w in &grid {
            let live_bucket =
                tf.bucket_start_for_segment(w.start_secs_of_day, EXCHANGE_SEGMENT_MCX_COMM);
            assert_eq!(
                live_bucket, w.start_secs_of_day,
                "MCX verifier grid must match TfIndex::bucket_start_for_segment for {tf:?}"
            );
        }
    }
}

#[test]
fn test_select_1m_sql_for_segment_has_out_of_session_1m_row_for_segment_compare_tf_for_segment_attributed_wider_shape_with_open()
 {
    let winter = d(2026, 11, 10);
    // 1m SQL uses LIMIT 1001 for MCX_COMM and LIMIT 501 for NSE_EQ.
    let day_nanos = ist_day_start_nanos(winter);
    assert!(select_1m_sql_for_segment("dhan", 42, "MCX_COMM", day_nanos).contains("LIMIT 1001"));
    assert!(select_1m_sql_for_segment("dhan", 42, "NSE_EQ", day_nanos).contains("LIMIT 501"));

    // Out-of-session check admits 09:00 and 23:58 on winter MCX_COMM, rejects 08:59 and 23:59.
    let mk_row = |sod: i64, p: f64, v: i64| CandleRow {
        ts_nanos: day_nanos + sod * NANOS_PER_SEC,
        open: p,
        high: p + 1.0,
        low: p - 1.0,
        close: p,
        volume: v,
        tick_count: 1,
    };
    let in_mcx = vec![
        mk_row(32_400, 100.0, 10),
        mk_row(23 * 3_600 + 58 * 60, 101.0, 5),
    ];
    assert!(!has_out_of_session_1m_row_for_segment(
        &in_mcx, day_nanos, "MCX_COMM", winter
    ));
    let before_mcx = vec![mk_row(32_340, 100.0, 10)];
    assert!(has_out_of_session_1m_row_for_segment(
        &before_mcx,
        day_nanos,
        "MCX_COMM",
        winter
    ));

    // compare_tf_for_segment verifies an MCX 09:00-anchored 15m bar cleanly with 0 findings.
    let m1_mcx = vec![
        mk_row(32_400, 100.0, 10), // 09:00
        mk_row(32_460, 102.0, 15), // 09:01
    ];
    let stored_m15 = vec![CandleRow {
        ts_nanos: day_nanos + 32_400 * NANOS_PER_SEC,
        open: 100.0,
        high: 103.0,
        low: 99.0,
        close: 102.0,
        volume: 25,
        tick_count: 2,
    }];
    let (drafts, counts) = compare_tf_for_segment(
        TfIndex::M15,
        "MCX_COMM",
        winter,
        &m1_mcx,
        &stored_m15,
        day_nanos,
        Some(86_400),
    );
    assert!(
        drafts.is_empty(),
        "valid 09:00 MCX M15 must have 0 findings: {drafts:?}"
    );
    assert_eq!(counts.buckets_compared, 1);

    // Off-grid MCX timestamp reports "9:00 grid" in detail_line.
    let bad_m15 = vec![CandleRow {
        ts_nanos: day_nanos + 32_460 * NANOS_PER_SEC, // 09:01 (off 09:00 15m grid)
        ..stored_m15[0]
    }];
    let (off_drafts, _) = compare_tf_for_segment(
        TfIndex::M15,
        "MCX_COMM",
        winter,
        &m1_mcx,
        &bad_m15,
        day_nanos,
        Some(86_400),
    );
    assert!(
        off_drafts
            .iter()
            .any(|f| f.category == FindingCategory::OffGridTs)
    );
    let line = detail_line("dhan", "MCX_COMM", 42, &off_drafts[0]);
    assert!(line.contains("off the 9:00 grid"), "{line}");

    // FirstTrade attribution honors 09:00 (32_400) for MCX.
    let stored_open = CandleRow {
        ts_nanos: day_nanos + 32_400 * NANOS_PER_SEC,
        open: 99.0,
        high: 103.0,
        low: 99.0,
        close: 102.0,
        volume: 30,
        tick_count: 3,
    };
    let rec_open = Recomputed {
        open: 100.0,
        high: 103.0,
        low: 99.0,
        close: 102.0,
        volume: 25,
        tick_count: 2,
    };
    // FirstTrade attribution honors 09:00 (32_400) for MCX when first 1m bar came after 09:00.
    assert_eq!(
        attributed_wider_shape_with_open(&stored_open, &rec_open, 32_400, Some(32_460), 32_400),
        Some(AttributedShape::FirstTrade)
    );
    assert_eq!(
        attributed_wider_shape_with_open(&stored_open, &rec_open, 32_400, Some(32_400), 32_400),
        None
    );
}

// ---------------------------------------------------------------------------
// C4 + H1 + H3 — raw_only_boot, deferred_depth_pass, disk_pressure_boot
// ---------------------------------------------------------------------------

#[test]
fn test_wave48_h1_h3_deferred_depth_and_disk_pressure_mcx_and_muhurat() {
    let cal = test_calendar();
    let sun_muhurat = d(2026, 11, 8);
    let mon_holiday = d(2026, 11, 9);
    let tue_winter = d(2026, 11, 10);
    let wed_summer = d(2026, 7, 15);

    // Non-trading weekend/Muhurat does NOT sleep 8h waiting for 23:59 MCX close.
    assert!(in_after_close_window_for_mcx(
        sun_muhurat,
        19 * 3_600 + 30 * 60
    ));
    assert_eq!(
        secs_until_window_for_mcx(
            sun_muhurat,
            19 * 3_600 + 25 * 60,
            Some(Some((18 * 3_600, 19 * 3_600 + 15 * 60)))
        ),
        0
    );
    // Regular winter weekday stays blocked during live MCX evening (18:00), opens at 23:59.
    assert!(!in_after_close_window_for_mcx(tue_winter, 18 * 3_600));
    assert!(in_after_close_window_for_mcx(
        tue_winter,
        23 * 3_600 + 59 * 60
    ));

    // disk_pressure_boot::pressure_gate_on extends through MCX persist end on trading days only.
    assert_eq!(pressure_gate_on(&cal, mon_holiday), None);
    assert_eq!(
        pressure_gate_on(&cal, tue_winter),
        Some((8 * 3_600 + 45 * 60, 23 * 3_600 + 59 * 60))
    );
    assert_eq!(
        pressure_gate_on(&cal, wed_summer),
        Some((8 * 3_600 + 45 * 60, 23 * 3_600 + 34 * 60))
    );

    // Source pin: raw_only_boot uses arrival_close_secs_on.
    let raw_src = include_str!("../src/raw_only_boot.rs");
    assert!(raw_src.contains("arrival_close_secs_on(day, session_info(day))"));
}

// ---------------------------------------------------------------------------
// C2/C4 + H3 — tick_conservation, clock_offset_page, scoreboard/rollup, OMS
// ---------------------------------------------------------------------------

#[test]
fn test_conservation_session_day_and_secs_conservation_check_secs_for_day_secs_until_check_for_day()
{
    let cal = test_calendar();
    let summer = d(2026, 7, 15);
    let winter = d(2026, 11, 10);
    let sun_muhurat = d(2026, 11, 8);

    // tick_conservation: post-MCX check scheduling & cross-midnight session resolution.
    assert_eq!(
        conservation_check_secs_for_day(&cal, summer),
        23 * 3_600 + 39 * 60
    );
    assert_eq!(
        conservation_check_secs_for_day(&cal, winter),
        24 * 3_600 + 4 * 60
    );
    assert_eq!(
        conservation_check_secs_for_day(&cal, sun_muhurat),
        19 * 3_600 + 20 * 60
    );
    assert_eq!(
        TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST,
        24 * 3_600 + 30 * 60
    );
    assert_eq!(
        TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST,
        15 * 3_600 + 50 * 60
    );
    assert_eq!(
        conservation_session_day_and_secs(d(2026, 11, 11), 4 * 60),
        (winter, 24 * 3_600 + 4 * 60)
    );
    assert_eq!(
        secs_until_check_for_day(&cal, winter, 24 * 3_600 + 60),
        Some(180)
    );
    assert_eq!(
        secs_until_check_for_day(&cal, winter, 24 * 3_600 + 4 * 60),
        None
    );
    assert_eq!(
        session_window_nanos(&cal, winter),
        Some((
            (9 * 3_600 + 15 * 60) * NANOS_PER_SEC,
            (23 * 3_600 + 55 * 60) * NANOS_PER_SEC
        ))
    );
}

#[test]
fn test_wave48_c4_evening_observability_scoreboard_rollup_and_oms_mcx_parity() {
    let cal = test_calendar();
    let summer = d(2026, 7, 15);
    let winter = d(2026, 11, 10);

    // clock_offset_page: protects live MCX through 23:30 summer / 23:55 winter.
    assert!(is_clock_offset_session_at(
        Some(&cal),
        ist_unix(2026, 11, 10, 22, 0, 0)
    ));
    assert!(!is_clock_offset_session_at(
        Some(&cal),
        ist_unix(2026, 11, 10, 23, 55, 0)
    ));
    assert!(!is_clock_offset_session_at(
        Some(&cal),
        ist_unix(2026, 11, 9, 20, 0, 0) // holiday
    ));
    let mut ep = ClockOffsetEpisode::new();
    let high = ClockOffsetSample::Offset(2_000_000);
    let mut paged = 0;
    for m in 0..5 {
        if matches!(
            ep.observe(m, 22 * 3_600, high),
            ClockOffsetVerdict::Page { .. }
        ) {
            paged += 1;
        }
    }
    assert_eq!(
        paged, 1,
        "CLOCK-SKEW-01 must page during 22:00 IST live MCX"
    );

    // feed_scoreboard_boot & ws_connection_rollup: MCX close & 00:20 D+1 deadline.
    assert_eq!(MCX_MARKET_HOURS_END_SECS_OF_DAY_IST, 23 * 3_600 + 55 * 60);
    assert!(is_in_market_hours_secs(23 * 3_600));
    assert!(!is_in_market_hours_secs(23 * 3_600 + 55 * 60));
    assert_eq!(
        SCOREBOARD_TRIGGER_AUTO_STOP_WARN_SECS,
        SCHEDULED_DAILY_STOP_SESSION_SECS_IST - 15 * 60
    );
    assert!(!scoreboard_trigger_after_auto_stop(23 * 3_600 + 55 * 60));
    assert!(scoreboard_trigger_after_auto_stop(20 * 60)); // 00:20 D+1
    assert_eq!(ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST, 24 * 3_600 + 20 * 60);
    assert_eq!(
        rollup_retry_delay_secs(15 * 60),
        Some(ROLLUP_RETRY_INTERVAL_SECS)
    );
    assert_eq!(rollup_retry_delay_secs(15 * 60 + 1), None);
    // Winter day 2026-11-10: 23:54:59 is in-session, 23:55:00 is post-close.
    let winter_midnight = ist_day_start_nanos(winter);
    assert!(!is_post_close_connect(
        winter_midnight + 36_000 * NANOS_PER_SEC,
        winter_midnight + (23 * 3_600 + 54 * 60 + 59) * NANOS_PER_SEC
    ));
    assert!(is_post_close_connect(
        winter_midnight + 36_000 * NANOS_PER_SEC,
        winter_midnight + (23 * 3_600 + 55 * 60) * NANOS_PER_SEC
    ));

    // order_runtime: daily reset does not wipe live MCX at 16:00.
    assert_eq!(
        daily_reset_secs_for_date(&cal, summer),
        23 * 3_600 + 35 * 60
    );
    assert_eq!(daily_reset_secs_for_date(&cal, winter), SECONDS_PER_DAY);
    let ep_1559 = reset_epoch_at(&cal, ist_unix(2026, 7, 15, 15, 59, 0));
    let ep_1605 = reset_epoch_at(&cal, ist_unix(2026, 7, 15, 16, 5, 0));
    let ep_2335 = reset_epoch_at(&cal, ist_unix(2026, 7, 15, 23, 35, 0));
    assert_eq!(ep_1559, ep_1605, "16:00 must not reset live summer MCX");
    assert_eq!(
        ep_2335,
        ep_1605 + 1,
        "23:35 resets after summer MCX persist end"
    );
}

// ---------------------------------------------------------------------------
// Source-level wiring pins for P0 safety nets & evening MCX gates
// ---------------------------------------------------------------------------

#[test]
fn test_wave48_p0_safety_nets_and_evening_mcx_wiring_pins() {
    let restore_src = include_str!("../src/bin/smoke_test/deploy_restore.rs");
    assert!(restore_src.contains("struct RestoreLock(File);"));
    assert!(restore_src.contains("let _ = self.0.unlock();"));

    let ws_audit_src = include_str!("../src/ws_audit_consumer.rs");
    assert!(ws_audit_src.contains("backoff.anchor_retry_from("));
    assert!(ws_audit_src.contains("is_mcx_session_now()"));

    let mem_src = include_str!("../src/subsystem_memory.rs");
    assert!(mem_src.contains("is_mcx_session_now()"));

    let order_obs_src = include_str!("../src/order_observability.rs");
    assert!(order_obs_src.contains("is_mcx_session_now()"));

    let order_rec_src = include_str!("../src/order_records_boot.rs");
    assert!(order_rec_src.contains("export_window_open_on(date, info, secs)"));
    let run_daily_body = order_rec_src
        .split("async fn run_daily(")
        .nth(1)
        .and_then(|rest| rest.split("#[cfg(test)]").next())
        .expect("run_daily body");
    assert!(
        run_daily_body.contains("records_window_open_at("),
        "run_daily must gate on records_window_open_at("
    );

    let order_rt_src = include_str!("../src/order_runtime.rs");
    assert!(order_rt_src.contains("Some(Seg::McxComm) => (\"MCX\", \"M\")"));
}

// ---------------------------------------------------------------------------
// Wave 48 RT2 regression tests (drain_hold, order_records_boot, tick_conservation)
// ---------------------------------------------------------------------------

#[test]
fn test_should_pause_drain_progress_outside_ssm_window_and_drain_hold_rt2_pins() {
    // RT2 #3: off-day / pre-midnight regular evening waits (`!in_ssm_write_window`)
    // MUST pause progress tracking even when `mcx_blocked == false` so the 1h
    // stall timer never burns or latches `stalled = true` before `00:00 IST`.
    assert!(should_pause_drain_progress(false, 18 * 3_600, false));
    assert!(should_pause_drain_progress(
        false,
        23 * 3_600 + 40 * 60,
        false
    ));
    assert!(should_pause_drain_progress(true, 3 * 60, false));
    assert!(!should_pause_drain_progress(false, 3 * 60, false));
    assert!(should_pause_drain_progress(false, 16 * 3_600, true));
    assert!(!should_pause_drain_progress(
        false,
        16 * 3_600 + 15 * 60,
        true
    ));

    // RT2 #4 & #7 source pins in drain_hold.rs: D+1 seal spill summation after
    // midnight and Muhurat-only repair protection.
    let hold_src = include_str!("../src/drain_hold.rs");
    let hold_prod = hold_src.split("\n#[cfg(test)]").next().unwrap_or(hold_src);
    assert!(
        hold_prod.contains("should_pause_drain_progress(mcx_blocked, secs_ist, is_muhurat_day)")
    );
    assert!(hold_prod.contains("day.succ_opt()"));
    assert!(hold_prod.contains("if !info.trading && info.muhurat_end_secs.is_none()"));
    assert!(hold_prod.contains("repair_start_secs_for(\n        day,\n        info.trading,\n        info.muhurat_end_secs,"));
}

#[test]
fn test_days_to_check_defers_winter_prev_day_until_0002_post_reset_settle_window() {
    let trading = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };
    let holiday = SessionDayInfo {
        trading: false,
        muhurat_end_secs: None,
    };
    let winter_d = d(2026, 12, 24);
    let winter_d1 = d(2026, 12, 25);

    // 00:00:00 and 00:01:59 D+1: winter D's paper reset ran at 00:00 D+1 and its
    // 2-minute settle window closes at 00:02 D+1 -> D must NOT be checked yet!
    let at_0000 = days_to_check(winter_d1, holiday, Some(trading), 0);
    assert!(!at_0000.contains(&winter_d));
    assert_eq!(at_0000.first(), Some(&d(2026, 12, 23)));

    let at_0001_59 = days_to_check(winter_d1, trading, Some(trading), 119);
    assert!(!at_0001_59.contains(&winter_d));
    assert_eq!(at_0001_59.first(), Some(&d(2026, 12, 23)));

    // At 00:02:00 D+1: winter D is settled and checked first!
    let at_0002 = days_to_check(winter_d1, trading, Some(trading), 120);
    assert_eq!(at_0002.first(), Some(&winter_d));

    // Summer D (2026-07-15) settled at 23:37 D -> already eligible at 00:00:00 D+1!
    let summer_d = d(2026, 7, 15);
    let summer_d1 = d(2026, 7, 16);
    let summer_0000 = days_to_check(summer_d1, trading, Some(trading), 0);
    assert_eq!(summer_0000.first(), Some(&summer_d));
}

#[test]
fn test_conservation_loop_target_catches_up_winter_day_past_0004_without_spin_loop() {
    let cal = test_calendar();
    let winter_d = d(2026, 11, 10);
    let winter_d1 = d(2026, 11, 11);

    // 1. Before 00:04 D+1 (00:02 D+1): targets winter D with wait = Some(120).
    let (day_before, secs_before) = conservation_loop_target(&cal, winter_d1, 2 * 60, None);
    assert_eq!(day_before, winter_d);
    assert_eq!(secs_before, 24 * 3_600 + 2 * 60);
    assert_eq!(
        secs_until_check_for_day(&cal, day_before, secs_before),
        Some(120)
    );

    // 2. RT2 #6: post-midnight winter restart at 00:10 D+1 (past 00:04 D+1) with
    //    `last_checked_day == None` MUST still target winter D (with wait == None)
    //    so `run_daily_checks` enters the `day_has_no_row` catch-up branch!
    let (day_after, secs_after) = conservation_loop_target(&cal, winter_d1, 10 * 60, None);
    assert_eq!(day_after, winter_d);
    assert_eq!(secs_after, 24 * 3_600 + 10 * 60);
    assert_eq!(secs_until_check_for_day(&cal, day_after, secs_after), None);

    // 3. Once `last_checked_day == Some(winter_d)` (set unconditionally even when
    //    `day_has_no_row` returns false), advances immediately to D+1 (no spin-loop!).
    let (next_day, next_secs) = conservation_loop_target(&cal, winter_d1, 10 * 60, Some(winter_d));
    assert_eq!(next_day, winter_d1);
    assert_eq!(next_secs, 10 * 60);

    // Source pin: `last_checked_day = Some(day);` is unconditional after `day_has_no_row`.
    let tc_src = include_str!("../src/tick_conservation.rs");
    let tc_prod = tc_src.split("\n#[cfg(test)]").next().unwrap_or(tc_src);
    assert!(tc_prod.contains("if restart_rows::day_has_no_row(questdb, day).await {"));
    let branch = tc_prod
        .split("if restart_rows::day_has_no_row(questdb, day).await {")
        .nth(1)
        .expect("catch-up branch");
    let end_if = branch.find("\n            }").expect("end if");
    let after_if = &branch[end_if..];
    assert!(
        after_if.starts_with("\n            }\n            last_checked_day = Some(day);"),
        "last_checked_day must be set unconditionally after day_has_no_row to prevent spin-loop"
    );
}
