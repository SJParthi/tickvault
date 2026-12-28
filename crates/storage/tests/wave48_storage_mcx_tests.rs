//! Wave 48 Lane D (`tickvault-storage`) Choice B MCX parity, lockstep, and
//! edge-case regression suite.
//!
//! Pins all 9 live MCX storage modules aligned to
//! `mcx_persist_end_secs_of_day_ist(date)` (`23:34 IST` US-DST summer /
//! `23:59 IST` winter), verifies lockstep between `raw_frame_upload`,
//! `raw_upload_watch`, and `archive_quiesce`, and exercises edge/error paths
//! across storage modules to preserve and grow crate coverage headroom.

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;

use tickvault_common::config::{
    LttUtcAutocorrect, MuhuratTradingEntry, NseHolidayEntry, TradingConfig,
};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ,
    EXCHANGE_SEGMENT_NSE_FNO, IST_UTC_OFFSET_SECONDS_I64, MCX_ARRIVAL_GRACE_SECS,
    MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    TICK_PERSIST_END_SECS_OF_DAY_IST, TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::trading_calendar::TradingCalendar;

use tickvault_storage::archive_quiesce::{
    QuiesceWriter, WRITER_QUIESCE_WAIT, note_quiesce_held, register_quiesce_counters,
    replay_quiesce_wait, replay_quiesce_wait_at_unix, replay_quiesce_wait_on,
};
use tickvault_storage::disk_health_watcher::{
    DiskHealthOutcome, hours_until_session_end, probe_disk_free_bytes, probe_disk_free_inodes,
};
use tickvault_storage::disk_pressure::{
    PRESSURE_EMERGENCY_USED_PCT, PRESSURE_SESSION_GATE_END_SECS_IST,
    PRESSURE_SESSION_GATE_START_SECS_IST, PressureGateReason, PressureSessionDay, PressureState,
    REGULAR_SESSION_GATE, hours_to_stop, lift_rearm_limit, pressure_pass_limits, projected_short,
    rearm_window_key, refresh_rearm_budget, regular_session_gate_on, used_pct_from,
};
use tickvault_storage::host_capacity_minute::{
    DayVerdict, HostMinuteRow, SESSION_END_SECS_OF_DAY_IST, SESSION_START_SECS_OF_DAY_IST,
    SignalResult, VERDICT_AT_SECS_OF_DAY_IST, Verdict, mcx_trading_day_window_secs_ist,
    verdict_reasons,
};
use tickvault_storage::hot_path_latency_minute::{LatencyMinuteRow, LatencyMinuteRows};
use tickvault_storage::hot_path_telemetry::{
    ALL_STAGES, Stage, is_in_session_at_installed, is_in_session_at_with_calendar,
    is_in_session_now_calendar_aware, is_in_session_secs_of_day, is_in_session_secs_of_day_on,
};
use tickvault_storage::ltt_correction::{
    DHAN_LTT_UTC_FROM_RECEIPT_NANOS, LttController, LttDetector, MIN_VOTES, SEGMENT_IDX_I,
    SEGMENT_MCX_COMM, SEGMENT_NSE_EQ, SEGMENT_NSE_FNO, Verdict as LttVerdict,
    in_guard_window_for_segment, in_guard_window_for_segment_with_calendar,
};
use tickvault_storage::raw_frame_upload::{
    upload_pass_gate, upload_window_open, upload_window_open_on,
};
use tickvault_storage::raw_upload_watch::{STALLED_AFTER_SECS, quiet_secs};
use tickvault_storage::shadow_seal_columns::ShadowSealRow;
use tickvault_trading::candles::{BufferedSeal, LiveCandleState, TfIndex};

const NS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
const SUMMER_MCX_END_SECS: u32 = MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS;
const WINTER_MCX_END_SECS: u32 = MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS;

/// UTC Unix seconds corresponding to `date` at `h:m:s` IST.
fn utc_at_ist(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    let dt = NaiveDate::from_ymd_opt(y, mo, d)
        .expect("valid date")
        .and_hms_opt(h, m, s)
        .expect("valid hms");
    dt.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64
}

/// IST-shifted epoch seconds (as stored in `bucket_start_ist_secs` and
/// `HostMinuteRow::minute_ist_nanos / 1e9`).
fn ist_epoch_secs(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, mo, d)
        .expect("valid date")
        .and_hms_opt(h, m, s)
        .expect("valid hms")
        .and_utc()
        .timestamp()
}

fn base_trading_config() -> TradingConfig {
    let config: toml::Value =
        toml::from_str(include_str!("../../../config/base.toml")).expect("base.toml");
    config["trading"].clone().try_into().expect("trading")
}

fn test_calendar() -> Arc<TradingCalendar> {
    let mut cfg = base_trading_config();
    cfg.nse_holidays.push(NseHolidayEntry {
        date: "2026-07-16".to_owned(),
        name: "Wave48 Summer Holiday".to_owned(),
    });
    cfg.nse_holidays.push(NseHolidayEntry {
        date: "2026-12-17".to_owned(),
        name: "Wave48 Winter Holiday".to_owned(),
    });
    cfg.muhurat_trading_dates = vec![
        MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Published Muhurat Sunday".to_owned(),
            session_start_ist: "18:15".to_owned(),
            session_end_ist: "19:15".to_owned(),
        },
        MuhuratTradingEntry {
            date: "2026-11-15".to_owned(),
            name: "Unpublished Muhurat Sunday".to_owned(),
            session_start_ist: String::new(),
            session_end_ist: String::new(),
        },
        MuhuratTradingEntry {
            date: "2026-12-18".to_owned(),
            name: "Own-Session Weekday Special".to_owned(),
            session_start_ist: "10:00".to_owned(),
            session_end_ist: "12:00".to_owned(),
        },
    ];
    Arc::new(TradingCalendar::from_config(&cfg).expect("calendar"))
}

fn mk_seal(
    segment: u8,
    tf: TfIndex,
    bucket_ist_secs: u32,
    first_ns: i64,
    last_ns: i64,
) -> BufferedSeal {
    let mut state = LiveCandleState::empty();
    state.bucket_start_ist_secs = bucket_ist_secs;
    state.open = 100.0;
    state.high = 105.0;
    state.low = 99.0;
    state.close = 102.0;
    state.volume = 1_234;
    state.bucket_start_cumulative = 1_000;
    state.oi = 50_000;
    state.tick_count = 5;
    state.first_receipt_ist_nanos = first_ns;
    state.last_receipt_ist_nanos = last_ns;
    BufferedSeal::new(
        42_001,
        segment,
        tf,
        state,
        tickvault_common::feed::Feed::Dhan,
    )
}

fn latency_rows(minute_ist_nanos: i64, p99_ns: u64, max_ns: u64) -> LatencyMinuteRows {
    ALL_STAGES.map(|stage| LatencyMinuteRow {
        minute_ist_nanos,
        stage,
        histogram: "log2",
        samples: 100,
        p50_ns: Some(512.min(p99_ns)),
        p99_ns: Some(p99_ns),
        p999_ns: Some(p99_ns),
        max_ns,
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
        host_cpu_busy_pct: Some(45.0),
        disk_read_bytes_per_s: Some(0),
        disk_write_bytes_per_s: Some(10_000_000),
        questdb_backlog_txns: Some(2),
        questdb_backlog_growing_tables: Some(0),
        ticks_not_landed: Some(0),
        ticks_lost: Some(0),
        ..HostMinuteRow::default()
    }
}

// ============================================================================
// 1. hot_path_telemetry — Choice B MCX session window + DayVerdict wiring
// ============================================================================

#[test]
fn test_wave48_hot_path_telemetry_choice_b_mcx_session_windows() {
    let cal = test_calendar();
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");

    // NSE helper stays [09:00, 15:45) for clock_offset_page backward compatibility.
    assert!(is_in_session_secs_of_day(
        TICK_PERSIST_START_SECS_OF_DAY_IST
    ));
    assert!(is_in_session_secs_of_day(
        TICK_PERSIST_END_SECS_OF_DAY_IST - 1
    ));
    assert!(!is_in_session_secs_of_day(TICK_PERSIST_END_SECS_OF_DAY_IST));

    // Date-aware Choice B helper widens to 23:34 (summer) / 23:59 (winter).
    assert!(!is_in_session_secs_of_day_on(
        summer,
        TICK_PERSIST_START_SECS_OF_DAY_IST - 1
    ));
    assert!(is_in_session_secs_of_day_on(summer, 16 * 3_600));
    assert!(is_in_session_secs_of_day_on(
        summer,
        SUMMER_MCX_END_SECS - 1
    ));
    assert!(!is_in_session_secs_of_day_on(summer, SUMMER_MCX_END_SECS));

    assert!(is_in_session_secs_of_day_on(winter, SUMMER_MCX_END_SECS));
    assert!(is_in_session_secs_of_day_on(
        winter,
        WINTER_MCX_END_SECS - 1
    ));
    assert!(!is_in_session_secs_of_day_on(winter, WINTER_MCX_END_SECS));

    // Explicit calendar: summer regular trading day (2026-07-15 Wed).
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 15, 8, 59, 59)
    ));
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 15, 9, 0, 0)
    ));
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 15, 16, 0, 0)
    ));
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 15, 23, 33, 59)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 15, 23, 34, 0)
    ));

    // Explicit calendar: winter regular trading day (2026-12-16 Wed).
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 12, 16, 23, 34, 0)
    ));
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 12, 16, 23, 58, 59)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 12, 16, 23, 59, 0)
    ));

    // Holidays and weekends stay closed even during evening MCX hours.
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 16, 12, 0, 0)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 16, 20, 0, 0)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 7, 18, 20, 0, 0)
    ));

    // Published Muhurat Sunday (2026-11-08 18:15..19:15 -> persist window 18:00..19:30).
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 11, 8, 18, 30, 0)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 11, 8, 20, 0, 0)
    ));

    // Unpublished Muhurat Sunday (2026-11-15 -> fallback [18:00, 19:30)).
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 11, 15, 18, 30, 0)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 11, 15, 20, 0, 0)
    ));

    // Own-session special day (2026-12-18 10:00..12:00) suppresses regular evening MCX.
    assert!(is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 12, 18, 10, 30, 0)
    ));
    assert!(!is_in_session_at_with_calendar(
        &cal,
        utc_at_ist(2026, 12, 18, 20, 0, 0)
    ));

    // Overflow fails closed.
    assert!(!is_in_session_at_with_calendar(&cal, i64::MAX));
    assert!(!is_in_session_at_installed(i64::MAX));

    // Installed-calendar Choice B helper stays armed through evening MCX AND 4-min grace tail.
    assert!(is_in_session_at_installed(utc_at_ist(
        2026, 7, 15, 16, 0, 0
    )));
    assert!(is_in_session_at_installed(utc_at_ist(
        2026, 7, 15, 23, 32, 0
    )));
    assert!(!is_in_session_at_installed(utc_at_ist(
        2026, 7, 15, 23, 34, 0
    )));
    assert!(is_in_session_at_installed(utc_at_ist(
        2026, 12, 16, 23, 57, 0
    )));
    assert!(!is_in_session_at_installed(utc_at_ist(
        2026, 12, 16, 23, 59, 0
    )));
    assert!(!is_in_session_at_installed(utc_at_ist(
        2026, 7, 18, 20, 0, 0
    )));
    let _now_flag: bool = is_in_session_now_calendar_aware();

    // Source-wiring ratchet: hot_path_telemetry must instantiate Choice B DayVerdict.
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hot_path_telemetry.rs"),
    )
    .expect("read hot_path_telemetry.rs");
    assert!(
        src.contains("DayVerdict::with_calendar_mcx_choice_b("),
        "hot_path_telemetry::spawn_publisher must wire DayVerdict::with_calendar_mcx_choice_b"
    );
}

// ============================================================================
// 2. ltt_correction — SEGMENT_MCX_COMM voting & Choice B guard window
// ============================================================================

#[test]
fn test_wave48_ltt_correction_admits_mcx_and_widens_guard_window() {
    assert_eq!(SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_MCX_COMM);
    assert_eq!(SEGMENT_MCX_COMM, 5);

    // LttDetector::vote admits SEGMENT_MCX_COMM and ignores non-voting segments (3, 4, 255).
    let receipt_summer_2000 = utc_at_ist(2026, 7, 15, 20, 0, 0) * NS_PER_SEC;
    let raw_ist = (ist_epoch_secs(2026, 7, 15, 20, 0, 0) - 2) as u32;
    let raw_utc = (utc_at_ist(2026, 7, 15, 20, 0, 0) - 2) as u32;

    let mut det = LttDetector::new();
    for bad_seg in [3u8, 4u8, 255u8] {
        for i in 0..u64::from(MIN_VOTES) + 5 {
            assert_eq!(
                det.vote(bad_seg, 100 + i, raw_ist, receipt_summer_2000),
                None
            );
        }
    }
    let mut normal_verdict = None;
    for i in 0..u64::from(MIN_VOTES) + 5 {
        let inst = 10_000 + (i % 5);
        if let Some(v) = det.vote(SEGMENT_MCX_COMM, inst, raw_ist, receipt_summer_2000) {
            normal_verdict = Some(v);
            break;
        }
    }
    assert_eq!(normal_verdict, Some(LttVerdict::Normal));

    let mut det_utc = LttDetector::new();
    let mut utc_verdict = None;
    for i in 0..u64::from(MIN_VOTES) + 5 {
        let inst = 20_000 + (i % 5);
        if let Some(v) = det_utc.vote(SEGMENT_MCX_COMM, inst, raw_utc, receipt_summer_2000) {
            utc_verdict = Some(v);
            break;
        }
    }
    assert_eq!(utc_verdict, Some(LttVerdict::Utc));

    // Calendar-aware segment guard window.
    let cal = test_calendar();
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 15, 8, 59, 59) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 15, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 15, 23, 33, 59) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 15, 23, 34, 0) * NS_PER_SEC
    ));
    // Winter regular day stays armed through 23:58:59 IST and closes at 23:59:00 IST.
    assert!(in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 16, 23, 58, 59) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 16, 23, 59, 0) * NS_PER_SEC
    ));
    // NSE segments stay strictly [09:00, 15:45) on regular trading days.
    for nse_seg in [SEGMENT_IDX_I, SEGMENT_NSE_EQ, SEGMENT_NSE_FNO] {
        assert!(in_guard_window_for_segment_with_calendar(
            &cal,
            nse_seg,
            utc_at_ist(2026, 7, 15, 15, 44, 59) * NS_PER_SEC
        ));
        assert!(!in_guard_window_for_segment_with_calendar(
            &cal,
            nse_seg,
            utc_at_ist(2026, 7, 15, 15, 45, 0) * NS_PER_SEC
        ));
        assert!(!in_guard_window_for_segment_with_calendar(
            &cal,
            nse_seg,
            utc_at_ist(2026, 7, 15, 20, 0, 0) * NS_PER_SEC
        ));
    }
    // Holiday, weekend, own-session outside special, and Muhurat sessions.
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 16, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 7, 18, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 18, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 11, 8, 18, 30, 0) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 11, 15, 18, 30, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        i64::MIN
    ));
    assert!(!in_guard_window_for_segment(SEGMENT_MCX_COMM, i64::MIN));

    // Installed-calendar guard helper.
    assert!(in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 16, 23, 58, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 16, 23, 59, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 12, 19, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_NSE_EQ,
        utc_at_ist(2026, 12, 16, 20, 0, 0) * NS_PER_SEC
    ));

    // End-to-end LttController: post-20-Nov-2026 evening MCX reversion pages in Act mode
    // and warns-only in Shadow mode, while NSE evening reversion does NOT page.
    let receipt_winter_2000 = utc_at_ist(2026, 12, 16, 20, 0, 0) * NS_PER_SEC;
    assert!(receipt_winter_2000 >= DHAN_LTT_UTC_FROM_RECEIPT_NANOS);
    let raw_winter_ist = (ist_epoch_secs(2026, 12, 16, 20, 0, 0) - 2) as u32;

    let mut act = LttController::new(LttUtcAutocorrect::Act);
    act.on_frame(receipt_winter_2000);
    for i in 0..u64::from(MIN_VOTES) + 5 {
        act.observe(
            SEGMENT_MCX_COMM,
            50_000 + (i % 5),
            raw_winter_ist,
            receipt_winter_2000,
        );
    }
    assert_eq!(act.counts().reversion_reports, 1);
    assert_eq!(act.counts().reversion_pages, 1);

    // NSE stock reversion at 20:00 IST does NOT page (outside NSE [09:00, 15:45)).
    for i in 0..u64::from(MIN_VOTES) + 5 {
        act.observe(
            SEGMENT_NSE_EQ,
            60_000 + (i % 5),
            raw_winter_ist,
            receipt_winter_2000,
        );
    }
    assert_eq!(act.counts().reversion_reports, 1);
    assert_eq!(act.counts().reversion_pages, 1);

    // Shadow mode reports without paging.
    let mut shadow = LttController::new(LttUtcAutocorrect::Shadow);
    shadow.on_frame(receipt_winter_2000);
    for i in 0..u64::from(MIN_VOTES) + 5 {
        shadow.observe(
            SEGMENT_MCX_COMM,
            70_000 + (i % 5),
            raw_winter_ist,
            receipt_winter_2000,
        );
    }
    assert_eq!(shadow.counts().reversion_reports, 1);
    assert_eq!(shadow.counts().reversion_pages, 0);
}

// ============================================================================
// 3. shadow_seal_columns — MCX M60/M30 close_latency_ns no longer clamps at 15:45
// ============================================================================

#[test]
fn test_wave48_shadow_seal_columns_mcx_segment_aware_close_clamp() {
    // Summer day: 2026-07-15 (MCX persist end 23:34 IST).
    let m60_1500 = ist_epoch_secs(2026, 7, 15, 15, 0, 0) as u32;
    let first_1500 = (i64::from(m60_1500) + 1) * NS_PER_SEC;
    let last_1559 = ist_epoch_secs(2026, 7, 15, 15, 59, 59) * NS_PER_SEC;
    let mcx_m60 = ShadowSealRow::from_buffered_seal(&mk_seal(
        EXCHANGE_SEGMENT_MCX_COMM,
        TfIndex::M60,
        m60_1500,
        first_1500,
        last_1559,
    ));
    assert_eq!(
        mcx_m60.close_latency_ns,
        Some(NS_PER_SEC),
        "MCX 15:00..16:00 M60 must measure against 16:00, never negative against 15:45"
    );

    // MCX 15:30..16:00 M30 bar with trade at 15:59:59 -> +1s, not -14m59s.
    let m30_1530 = ist_epoch_secs(2026, 7, 15, 15, 30, 0) as u32;
    let mcx_m30 = ShadowSealRow::from_buffered_seal(&mk_seal(
        EXCHANGE_SEGMENT_MCX_COMM,
        TfIndex::M30,
        m30_1530,
        (i64::from(m30_1530) + 1) * NS_PER_SEC,
        last_1559,
    ));
    assert_eq!(mcx_m30.close_latency_ns, Some(NS_PER_SEC));

    // Summer MCX final M60 (23:00..24:00) clamps at 23:34 IST.
    let summer_2300 = ist_epoch_secs(2026, 7, 15, 23, 0, 0) as u32;
    let summer_last = ist_epoch_secs(2026, 7, 15, 23, 33, 59) * NS_PER_SEC;
    let mcx_summer_last = ShadowSealRow::from_buffered_seal(&mk_seal(
        EXCHANGE_SEGMENT_MCX_COMM,
        TfIndex::M60,
        summer_2300,
        (i64::from(summer_2300) + 1) * NS_PER_SEC,
        summer_last,
    ));
    assert_eq!(mcx_summer_last.close_latency_ns, Some(NS_PER_SEC));

    // Winter MCX (2026-12-16) final M60 (23:00..24:00) clamps at 23:59 IST.
    let winter_2300 = ist_epoch_secs(2026, 12, 16, 23, 0, 0) as u32;
    let winter_last = ist_epoch_secs(2026, 12, 16, 23, 58, 59) * NS_PER_SEC;
    let mcx_winter_last = ShadowSealRow::from_buffered_seal(&mk_seal(
        EXCHANGE_SEGMENT_MCX_COMM,
        TfIndex::M60,
        winter_2300,
        (i64::from(winter_2300) + 1) * NS_PER_SEC,
        winter_last,
    ));
    assert_eq!(mcx_winter_last.close_latency_ns, Some(NS_PER_SEC));

    // Post-close MCX bucket (bucket_start >= 23:34 summer) does not clamp backwards.
    let post_2335 = ist_epoch_secs(2026, 7, 15, 23, 35, 0) as u32;
    let mcx_post = ShadowSealRow::from_buffered_seal(&mk_seal(
        EXCHANGE_SEGMENT_MCX_COMM,
        TfIndex::M5,
        post_2335,
        (i64::from(post_2335) + 1) * NS_PER_SEC,
        (i64::from(post_2335) + 299) * NS_PER_SEC,
    ));
    assert_eq!(mcx_post.close_latency_ns, Some(NS_PER_SEC));

    // NSE/IDX segments STILL clamp 15:00..16:00 M60 at 15:45 IST.
    let nse_last = ist_epoch_secs(2026, 7, 15, 15, 44, 59) * NS_PER_SEC;
    for seg in [
        EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_EQ,
        EXCHANGE_SEGMENT_NSE_FNO,
    ] {
        let row = ShadowSealRow::from_buffered_seal(&mk_seal(
            seg,
            TfIndex::M60,
            m60_1500,
            first_1500,
            nse_last,
        ));
        assert_eq!(row.close_latency_ns, Some(NS_PER_SEC), "segment={seg}");
    }
}

// ============================================================================
// 4. archive_quiesce — Choice B try-only window on live MCX evenings
// ============================================================================

#[test]
fn test_wave48_archive_quiesce_mcx_summer_winter_and_calendar_edges() {
    let cal = test_calendar();
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
    let holiday = NaiveDate::from_ymd_opt(2026, 7, 16).expect("holiday");
    let sat = NaiveDate::from_ymd_opt(2026, 7, 18).expect("sat");
    let muhurat_pub = NaiveDate::from_ymd_opt(2026, 11, 8).expect("pub muhurat");
    let muhurat_unpub = NaiveDate::from_ymd_opt(2026, 11, 15).expect("unpub muhurat");
    let own_day = NaiveDate::from_ymd_opt(2026, 12, 18).expect("own session");

    // Summer regular day: try-only (None) through 23:33:59, blocking at 23:34:00.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), summer, u64::from(SUMMER_MCX_END_SECS - 1)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), summer, u64::from(SUMMER_MCX_END_SECS)),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(None, summer, u64::from(SUMMER_MCX_END_SECS - 1)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(None, summer, u64::from(SUMMER_MCX_END_SECS)),
        Some(WRITER_QUIESCE_WAIT)
    );

    // Winter regular day: try-only through 23:58:59, blocking at 23:59:00.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), winter, u64::from(SUMMER_MCX_END_SECS)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), winter, u64::from(WINTER_MCX_END_SECS - 1)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), winter, u64::from(WINTER_MCX_END_SECS)),
        Some(WRITER_QUIESCE_WAIT)
    );

    // Holiday, weekend, out-of-range, own-session, and Muhurat edges.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), holiday, 20 * 3_600),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), sat, 20 * 3_600),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), own_day, 20 * 3_600),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), own_day, 10 * 3_600 + 1_800),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), muhurat_pub, 18 * 3_600 + 1_800),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), muhurat_unpub, 18 * 3_600 + 1_800),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), summer, 86_400),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(replay_quiesce_wait(86_400), Some(WRITER_QUIESCE_WAIT));

    // Single-timestamp replay_quiesce_wait_at_unix (including overflow & DateTime::None fallback).
    assert_eq!(
        replay_quiesce_wait_at_unix(utc_at_ist(2026, 7, 15, 23, 33, 59)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_at_unix(utc_at_ist(2026, 7, 15, 23, 34, 0)),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_at_unix(utc_at_ist(2026, 12, 16, 23, 58, 59)),
        None
    );
    assert_eq!(
        replay_quiesce_wait_at_unix(utc_at_ist(2026, 12, 16, 23, 59, 0)),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_at_unix(i64::MAX),
        Some(WRITER_QUIESCE_WAIT)
    );
    // Out of chrono NaiveDate range (~3.17M years), aligned to 12:00 IST vs 01:00 IST.
    let far_base = 100_000_000_000_000_i64
        - (100_000_000_000_000_i64.rem_euclid(SECS_PER_DAY))
        - IST_UTC_OFFSET_SECONDS_I64;
    assert_eq!(replay_quiesce_wait_at_unix(far_base + 12 * 3_600), None);
    assert_eq!(
        replay_quiesce_wait_at_unix(far_base + 3_600),
        Some(WRITER_QUIESCE_WAIT)
    );

    // Metric registration & counters (no-panic coverage).
    register_quiesce_counters();
    note_quiesce_held(QuiesceWriter::SpillReplay);
    assert_eq!(WRITER_QUIESCE_WAIT, Duration::from_secs(60));
}

// ============================================================================
// 5. disk_health_watcher — RESOURCE-03 hours_until_session_end
// ============================================================================

#[test]
fn test_wave48_disk_health_watcher_hours_until_mcx_session_end() {
    // Summer 2026-07-15 (MCX persist end 23:34 IST).
    let summer_1545 = utc_at_ist(2026, 7, 15, 15, 45, 0) as u64;
    let summer_2234 = utc_at_ist(2026, 7, 15, 22, 34, 0) as u64;
    let summer_2334 = utc_at_ist(2026, 7, 15, 23, 34, 0) as u64;
    assert!(
        (hours_until_session_end(summer_1545) - (7.0 + 49.0 / 60.0)).abs() < 1e-6,
        "RESOURCE-03 must stay armed with ~7.82h left at 15:45 IST in summer"
    );
    assert!((hours_until_session_end(summer_2234) - 1.0).abs() < 1e-6);
    assert_eq!(hours_until_session_end(summer_2334), 0.0);

    // Winter 2026-12-16 (MCX persist end 23:59 IST).
    let winter_1545 = utc_at_ist(2026, 12, 16, 15, 45, 0) as u64;
    let winter_2259 = utc_at_ist(2026, 12, 16, 22, 59, 0) as u64;
    let winter_2359 = utc_at_ist(2026, 12, 16, 23, 59, 0) as u64;
    assert!(
        (hours_until_session_end(winter_1545) - (8.0 + 14.0 / 60.0)).abs() < 1e-6,
        "RESOURCE-03 must stay armed with ~8.23h left at 15:45 IST in winter"
    );
    assert!((hours_until_session_end(winter_2259) - 1.0).abs() < 1e-6);
    assert_eq!(hours_until_session_end(winter_2359), 0.0);

    // Overflow fallback stays finite and non-negative.
    let overflow_hrs = hours_until_session_end(u64::MAX);
    assert!(overflow_hrs.is_finite() && overflow_hrs >= 0.0);

    // Probe error path on nonexistent directory.
    let missing = std::path::Path::new("/nonexistent_wave48_probe_dir_xyz");
    assert!(matches!(
        probe_disk_free_bytes(missing),
        DiskHealthOutcome::ProbeFailed { .. }
    ));
    assert_eq!(probe_disk_free_inodes(missing), None);
}

// ============================================================================
// 6. disk_pressure — Choice B gate, regular_session_gate_on, rearm_window_key
// ============================================================================

#[test]
fn test_wave48_disk_pressure_choice_b_gate_and_rearm_window_key() {
    assert_eq!(PRESSURE_SESSION_GATE_END_SECS_IST, WINTER_MCX_END_SECS);
    assert_eq!(
        REGULAR_SESSION_GATE,
        (PRESSURE_SESSION_GATE_START_SECS_IST, WINTER_MCX_END_SECS)
    );

    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
    assert_eq!(
        regular_session_gate_on(summer),
        (PRESSURE_SESSION_GATE_START_SECS_IST, SUMMER_MCX_END_SECS)
    );
    assert_eq!(
        regular_session_gate_on(winter),
        (PRESSURE_SESSION_GATE_START_SECS_IST, WINTER_MCX_END_SECS)
    );

    // Evening MCX hours (21:00, 22:00, 23:00) advance rearm_window_key monotonically
    // as hourly depth partitions age past their 4h hot window, and after_close lifts
    // at 23:34 (summer) vs 23:59 (winter).
    let k_1900 = rearm_window_key(utc_at_ist(2026, 7, 15, 19, 0, 0), 4);
    let k_2000 = rearm_window_key(utc_at_ist(2026, 7, 15, 20, 0, 0), 4);
    let k_2100 = rearm_window_key(utc_at_ist(2026, 7, 15, 21, 0, 0), 4);
    let k_2200 = rearm_window_key(utc_at_ist(2026, 7, 15, 22, 0, 0), 4);
    let k_2300 = rearm_window_key(utc_at_ist(2026, 7, 15, 23, 0, 0), 4);
    let k_2333 = rearm_window_key(utc_at_ist(2026, 7, 15, 23, 33, 59), 4);
    let k_2334 = rearm_window_key(utc_at_ist(2026, 7, 15, 23, 34, 0), 4);
    let k_next = rearm_window_key(utc_at_ist(2026, 7, 16, 0, 0, 0), 4);
    assert!(k_1900 < k_2000 && k_2000 < k_2100 && k_2100 < k_2200 && k_2200 < k_2300);
    assert_eq!(k_2300, k_2333);
    assert!(k_2333 < k_2334, "summer 23:34 close must advance rearm key");
    assert!(k_2334 < k_next, "midnight rollover must advance rearm key");

    // Winter 23:34 stays pre-close; 23:59 flips after_close.
    let w_2334 = rearm_window_key(utc_at_ist(2026, 12, 16, 23, 34, 0), 4);
    let w_2358 = rearm_window_key(utc_at_ist(2026, 12, 16, 23, 58, 59), 4);
    let w_2359 = rearm_window_key(utc_at_ist(2026, 12, 16, 23, 59, 0), 4);
    assert_eq!(w_2334, w_2358);
    assert!(w_2358 < w_2359, "winter 23:59 close must advance rearm key");
    // Day-path depth (hot_hours = 0) and extreme timestamp fallback.
    let k_day_only = rearm_window_key(utc_at_ist(2026, 7, 15, 21, 0, 0), 0);
    assert!(k_day_only < k_2100);
    assert!(rearm_window_key(i64::MAX, 4) > 0);

    // pressure_pass_limits throttles live evening MCX and unlocks after close.
    let summer_day = PressureSessionDay {
        today_gate: Some(regular_session_gate_on(summer)),
        next_gate_start_unix: Some(utc_at_ist(2026, 7, 16, 8, 45, 0)),
    };
    let (lim_eve, reason_eve) =
        pressure_pass_limits(utc_at_ist(2026, 7, 15, 20, 0, 0), summer_day, 82);
    assert_eq!(reason_eve, Some(PressureGateReason::InSession));
    assert_eq!(lim_eve.max_partitions, Some(1));
    assert!(lim_eve.skip_depth);

    let (lim_emerg, reason_emerg) = pressure_pass_limits(
        utc_at_ist(2026, 7, 15, 20, 0, 0),
        summer_day,
        PRESSURE_EMERGENCY_USED_PCT,
    );
    assert_eq!(reason_emerg, Some(PressureGateReason::InSessionEmergency));
    assert!(!lim_emerg.skip_depth);

    let (lim_after, reason_after) =
        pressure_pass_limits(utc_at_ist(2026, 7, 15, 23, 34, 0), summer_day, 82);
    assert_eq!(reason_after, Some(PressureGateReason::OffSessionDeadline));
    assert_eq!(lim_after.max_partitions, None);

    // Edge cases on helpers.
    assert_eq!(used_pct_from(0, 0), None);
    assert_eq!(used_pct_from(100, 50), None);
    assert_eq!(used_pct_from(50, 100), Some(50));
    assert!(!projected_short(None, 2.0));
    assert!(!projected_short(Some(f64::NAN), 2.0));
    assert!(projected_short(Some(1.5), 2.0));
    assert!(
        hours_to_stop(
            utc_at_ist(2026, 7, 15, 22, 0, 0),
            Some(regular_session_gate_on(summer)),
            86_400 + 35 * 60,
            86_400 + 2 * 3_600
        ) > 2.0
    );
    let mut state = PressureState::default();
    assert!(!lift_rearm_limit(&mut state));
    assert!(!refresh_rearm_budget(&mut state, k_2100));
}

// ============================================================================
// 7. raw_frame_upload + raw_upload_watch — LOCKSTEP across summer/winter/midnight
// ============================================================================

#[test]
fn test_wave48_raw_frame_upload_and_watch_lockstep_and_calendar_parity() {
    let cal = test_calendar();

    // Minute-by-minute lockstep on summer (2026-07-15) and winter (2026-12-16) trading days:
    // upload_window_open and raw_upload_watch::quiet_secs MUST agree on every single minute,
    // and quiet_secs MUST reset to 0 at the exact opening minute (23:34 summer / 23:59 winter).
    for (y, mo, d, expected_open_min) in [(2026, 7, 15, 23 * 60 + 34), (2026, 12, 16, 23 * 60 + 59)]
    {
        for minute in 0..(24 * 60) {
            let h = (minute / 60) as u32;
            let m = (minute % 60) as u32;
            let t = utc_at_ist(y, mo, d, h, m, 0);
            let open = upload_window_open(t);
            let q = quiet_secs(t, 100_000, None);
            assert_eq!(
                open,
                q.is_some(),
                "upload_window_open and raw_upload_watch::quiet_secs disagreed at {y}-{mo:02}-{d:02} {h:02}:{m:02} IST"
            );
            if minute == expected_open_min {
                assert!(open, "window must open at {y}-{mo:02}-{d:02} {h:02}:{m:02}");
                assert_eq!(
                    q,
                    Some(0),
                    "quiet_secs must start at 0s on exact opening minute"
                );
            } else if minute == expected_open_min - 1 {
                assert!(!open, "window must still be closed one minute before close");
                assert_eq!(q, None);
            }
        }
    }

    // Midnight rollover in winter: 23:59 IST -> 00:10 IST next day is 660s (< STALLED_AFTER_SECS),
    // 00:14 IST next day is 900s (== STALLED_AFTER_SECS) — zero false raw_upload_stalled pages!
    let winter_0010 = utc_at_ist(2026, 12, 17, 0, 10, 0);
    let winter_0014 = utc_at_ist(2026, 12, 17, 0, 14, 0);
    let q_0010 = quiet_secs(winter_0010, 100_000, None);
    assert_eq!(q_0010, Some(660));
    assert!(q_0010.is_some_and(|s| s < STALLED_AFTER_SECS));
    assert_eq!(
        quiet_secs(winter_0014, 100_000, None),
        Some(STALLED_AFTER_SECS)
    );

    // Midnight rollover in summer: 23:34 IST -> 00:10 IST next day is 36m = 2_160s.
    let summer_0010 = utc_at_ist(2026, 7, 16, 0, 10, 0);
    assert_eq!(quiet_secs(summer_0010, 100_000, None), Some(2_160));

    // Lockstep between upload_window_open_on and archive_quiesce::replay_quiesce_wait_on
    // across regular summer/winter, holidays, weekends, published/unpublished Muhurat, and own-session.
    for (y, mo, d) in [
        (2026, 7, 15),  // summer weekday
        (2026, 7, 16),  // summer holiday
        (2026, 7, 18),  // weekend
        (2026, 11, 8),  // published Muhurat Sunday
        (2026, 11, 15), // unpublished Muhurat Sunday
        (2026, 12, 16), // winter weekday
        (2026, 12, 18), // own-session weekday
    ] {
        let date = NaiveDate::from_ymd_opt(y, mo, d).expect("date");
        for (h, m) in [
            (8, 59),
            (9, 0),
            (10, 30),
            (15, 44),
            (15, 45),
            (18, 30),
            (20, 0),
            (23, 33),
            (23, 34),
            (23, 58),
            (23, 59),
        ] {
            let utc = utc_at_ist(y, mo, d, h, m, 0);
            let sod = u64::from(h) * 3_600 + u64::from(m) * 60;
            assert_eq!(
                upload_window_open_on(Some(&cal), utc),
                replay_quiesce_wait_on(Some(&cal), date, sod).is_some(),
                "calendar gates disagreed on {date} {h:02}:{m:02} IST"
            );
            assert_eq!(
                upload_window_open_on(None, utc),
                replay_quiesce_wait_on(None, date, sod).is_some(),
                "fallback gates disagreed on {date} {h:02}:{m:02} IST"
            );
        }
    }

    // Out-of-chrono-range fallback in BOTH raw_frame_upload and raw_upload_watch.
    let far_base = 100_000_000_000_000_i64
        - (100_000_000_000_000_i64.rem_euclid(SECS_PER_DAY))
        - IST_UTC_OFFSET_SECONDS_I64;
    let far_0100 = far_base + 3_600;
    let far_1200 = far_base + 12 * 3_600;
    assert!(upload_window_open_on(Some(&cal), far_0100));
    assert!(!upload_window_open_on(Some(&cal), far_1200));
    assert!(upload_window_open(far_0100));
    assert!(!upload_window_open(far_1200));
    assert_eq!(quiet_secs(far_0100, 100_000, None), Some(3_660));
    assert_eq!(quiet_secs(far_1200, 100_000, None), None);

    // upload_pass_gate sanity.
    let pressure_gate = upload_pass_gate(true, false);
    assert!(pressure_gate());
}

// ============================================================================
// 8. host_capacity_minute — Choice B DayVerdict folds full MCX evening
// ============================================================================

#[test]
fn test_wave48_host_capacity_minute_choice_b_summer_and_winter_verdicts() {
    let cal = test_calendar();
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");

    let summer_win = mcx_trading_day_window_secs_ist(summer);
    let winter_win = mcx_trading_day_window_secs_ist(winter);
    assert_eq!(
        summer_win,
        (
            SESSION_START_SECS_OF_DAY_IST,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            SUMMER_MCX_END_SECS
        )
    );
    assert_eq!(
        winter_win,
        (
            SESSION_START_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
            WINTER_MCX_END_SECS
        )
    );
    assert!(summer_win.2 < 86_400 && winter_win.2 < 86_400);
    assert_eq!(summer_win.2 % 60, 0);
    assert_eq!(winter_win.2 % 60, 0);

    // Summer regular day (2026-07-15): 09:15..23:30 = 855 minutes, verdict due at 23:34 IST.
    // An evening MCX CPU wait spike at 21:00 IST must be captured in the daily verdict!
    let mut verdict_summer = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
    let mut cur = ist_epoch_secs(2026, 7, 15, 9, 15, 0) * NS_PER_SEC;
    let summer_end = ist_epoch_secs(2026, 7, 15, 23, 30, 0) * NS_PER_SEC;
    let spike_2100 = ist_epoch_secs(2026, 7, 15, 21, 0, 0) * NS_PER_SEC;
    while cur < summer_end {
        let l = latency_rows(cur, 1_024, 900);
        let mut h = host_row(cur);
        if cur == spike_2100 {
            h.drain_wait = Some((500_000_000, 500_000_000));
        }
        assert!(
            verdict_summer.observe(&l, &h).is_none(),
            "Choice B DayVerdict must NOT emit early (e.g., at 15:45 IST)"
        );
        cur += 60 * NS_PER_SEC;
    }
    let due_summer = ist_epoch_secs(2026, 7, 15, 23, 34, 0) * NS_PER_SEC;
    let row_summer = verdict_summer
        .observe(&latency_rows(due_summer, 1_024, 900), &host_row(due_summer))
        .expect("summer Choice B verdict must emit at 23:34 IST");
    assert_eq!(row_summer.session_minutes, 855);
    assert_eq!(row_summer.coverage.expected_minutes, Some(855));
    assert_eq!(
        row_summer.coverage.verdict_at_secs,
        Some(SUMMER_MCX_END_SECS)
    );
    assert_eq!(row_summer.cpu_wait.0, SignalResult::Fail);
    assert_eq!(row_summer.cpu_wait.2, Some(500_000_000));
    assert!(verdict_reasons(&row_summer).contains("cpu wait fail"));

    // Winter regular day (2026-12-16): 09:15..23:55 = 880 minutes, verdict due at 23:59 IST.
    let mut verdict_winter = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
    let mut cur = ist_epoch_secs(2026, 12, 16, 9, 15, 0) * NS_PER_SEC;
    let winter_end = ist_epoch_secs(2026, 12, 16, 23, 55, 0) * NS_PER_SEC;
    while cur < winter_end {
        let l = latency_rows(cur, 1_024, 900);
        let h = host_row(cur);
        assert!(
            verdict_winter.observe(&l, &h).is_none(),
            "winter Choice B DayVerdict must NOT emit at 15:45 or 23:34"
        );
        cur += 60 * NS_PER_SEC;
    }
    let due_winter = ist_epoch_secs(2026, 12, 16, 23, 59, 0) * NS_PER_SEC;
    let row_winter = verdict_winter
        .observe(&latency_rows(due_winter, 1_024, 900), &host_row(due_winter))
        .expect("winter Choice B verdict must emit at 23:59 IST");
    assert_eq!(row_winter.session_minutes, 880);
    assert_eq!(row_winter.coverage.expected_minutes, Some(880));
    assert_eq!(
        row_winter.coverage.verdict_at_secs,
        Some(WINTER_MCX_END_SECS)
    );
    assert_eq!(row_winter.cpu_wait.0, SignalResult::Pass);
    assert_eq!(row_winter.backlog.0, SignalResult::Pass);

    // Muhurat day (2026-11-08 18:15..19:15) keeps exact calendar Muhurat window (60 min, due 19:30).
    let mut verdict_muhurat = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
    let mut cur = ist_epoch_secs(2026, 11, 8, 18, 15, 0) * NS_PER_SEC;
    let muhurat_end = ist_epoch_secs(2026, 11, 8, 19, 15, 0) * NS_PER_SEC;
    while cur < muhurat_end {
        assert!(
            verdict_muhurat
                .observe(&latency_rows(cur, 1_024, 900), &host_row(cur))
                .is_none()
        );
        cur += 60 * NS_PER_SEC;
    }
    let due_muhurat = ist_epoch_secs(2026, 11, 8, 19, 30, 0) * NS_PER_SEC;
    let row_muhurat = verdict_muhurat
        .observe(
            &latency_rows(due_muhurat, 1_024, 900),
            &host_row(due_muhurat),
        )
        .expect("Muhurat verdict emits at 19:30 IST");
    assert_eq!(row_muhurat.session_minutes, 60);
    assert_eq!(row_muhurat.coverage.expected_minutes, Some(60));

    // Backward compatibility: DayVerdict::with_calendar stays NSE [09:15, 15:30) / 15:45.
    let mut verdict_nse = DayVerdict::with_calendar(Arc::clone(&cal));
    let start_nse = ist_epoch_secs(2026, 7, 15, 9, 15, 0) * NS_PER_SEC;
    assert!(
        verdict_nse
            .observe(&latency_rows(start_nse, 1_024, 900), &host_row(start_nse))
            .is_none()
    );
    let due_nse = ist_epoch_secs(2026, 7, 15, 15, 45, 0) * NS_PER_SEC;
    let row_nse = verdict_nse
        .observe(&latency_rows(due_nse, 1_024, 900), &host_row(due_nse))
        .expect("legacy NSE DayVerdict emits at 15:45");
    assert_eq!(
        row_nse.coverage.expected_minutes,
        Some(u64::from(
            (SESSION_END_SECS_OF_DAY_IST - SESSION_START_SECS_OF_DAY_IST) / 60
        ))
    );
    assert_eq!(
        row_nse.coverage.verdict_at_secs,
        Some(VERDICT_AT_SECS_OF_DAY_IST)
    );
    assert_eq!(row_nse.verdict, Verdict::Unknown);
    assert_eq!(Stage::DrainMainFrame.as_str(), "drain_main_frame");
}

// ============================================================================
// 9. Coverage-boosting edge & error-path tests across storage modules
// ============================================================================

#[test]
fn test_wave48_cas_dlq_rescue_and_pending_edge_paths() {
    use tickvault_common::constants::{CAS_INDEX_NAME_LEN, MARKET_DEPTH_LEVELS};
    use tickvault_common::tick_types::MarketDepthLevel;
    use tickvault_storage::cas_dlq::{
        CAS_DLQ_REPLAYING_SUBDIR, CAS_DLQ_SUBDIR, cas_dlq_path_for_date, pending_cas_dlq_files,
        prewarm_cas_dlq_counters, rescue_cas_index_to_dlq, rescue_cas_stock_to_dlq,
    };
    use tickvault_storage::cas_persistence::{CasIndexRow, CasRowKind, CasStockRow};

    prewarm_cas_dlq_counters();

    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("tv_wave48_cas_dlq_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);

    let dlq_root = root.join("dlq");
    let spill_dir = root.join("spill").join("ticks");

    // Nonexistent root returns 0 pending files without error.
    assert_eq!(pending_cas_dlq_files(&spill_dir), 0);

    let expected_path = cas_dlq_path_for_date(&dlq_root, "2026-07-15");
    assert!(
        expected_path
            .to_string_lossy()
            .contains(&format!("{CAS_DLQ_SUBDIR}/cas_v1-2026-07-15.ndjson"))
    );

    let ts = ist_epoch_secs(2026, 7, 15, 10, 0, 0) * NS_PER_SEC;
    let stock = CasStockRow {
        security_id: 1_234,
        segment: "NSE_EQ",
        ts_ist_nanos: ts,
        received_at_ist_nanos: Some(ts + 500),
        capture_seq: 11,
        iep: 100.5,
        buy_qty_at_iep: 50,
        sell_qty_at_iep: 40,
        imbalance_qty: 10,
        reference_price: 99.0,
        has_market_orders: true,
        depth: [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS],
    };
    let written_stock = rescue_cas_stock_to_dlq(&dlq_root, "dhan", &stock, "wave48_stock_test")
        .expect("rescue stock");
    assert!(written_stock.exists());

    let mut name_buf = [0u8; CAS_INDEX_NAME_LEN];
    name_buf[..8].copy_from_slice(b"NIFTY 50");
    let idx = CasIndexRow {
        kind: CasRowKind::IndexCasName,
        security_id: 0,
        segment: "IDX_I",
        ts_ist_nanos: ts,
        received_at_ist_nanos: None,
        capture_seq: 12,
        indicative_close: 24_500.25,
        index_name: name_buf,
        index_name_len: 8,
    };
    let written_idx = rescue_cas_index_to_dlq(&dlq_root, "dhan", &idx, "wave48_index_test")
        .expect("rescue index");
    assert_eq!(written_idx, written_stock);

    // Active file + non-empty file in replaying/ both count; unrelated extensions are ignored.
    let replaying_dir = dlq_root.join(CAS_DLQ_SUBDIR).join(CAS_DLQ_REPLAYING_SUBDIR);
    std::fs::create_dir_all(&replaying_dir).expect("mkdir replaying");
    std::fs::write(replaying_dir.join("cas_v1-2026-07-14.ndjson"), b"{}\n").expect("write rep");
    std::fs::write(dlq_root.join(CAS_DLQ_SUBDIR).join("ignore.txt"), b"x").expect("write txt");
    assert_eq!(pending_cas_dlq_files(&spill_dir), 2);
    assert_eq!(pending_cas_dlq_files(&root), 2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_wave48_tick_spill_replay_pure_and_error_edge_paths() {
    use tickvault_storage::tick_spill_replay::{
        drained_file_waits_to_be_emptied, ilp_chunk_ranges, is_depth_spill_dir,
        is_permanent_refusal, list_spill_files, register_replay_baseline,
        replay_max_isolation_posts, replay_policy_for_dir, spill_file_held_for_unensured_table,
        spill_file_older_than, spill_file_pending, spill_max_bytes_for_dir, split_at_line_boundary,
        write_url,
    };

    register_replay_baseline();

    // Chunk splitting edge cases: empty, zero max_chunk, oversize single line, multi-chunk.
    assert!(ilp_chunk_ranges(b"", 64).is_empty());
    assert_eq!(ilp_chunk_ranges(b"line1\nline2\n", 100), vec![0..12]);
    assert_eq!(ilp_chunk_ranges(b"abcdef\nghijkl\n", 8), vec![0..7, 7..14]);
    assert_eq!(ilp_chunk_ranges(b"oversize_single_line\n", 4), vec![0..21]);
    assert_eq!(split_at_line_boundary(b"one\ntwo\n", 0..8), Some(4));
    assert_eq!(split_at_line_boundary(b"single\n", 0..7), None);

    // Isolation budget & HTTP status classification.
    assert!(replay_max_isolation_posts(0) <= replay_max_isolation_posts(100));
    assert!(is_permanent_refusal(400));
    assert!(is_permanent_refusal(413));
    assert!(is_permanent_refusal(422));
    assert!(!is_permanent_refusal(429));
    assert!(!is_permanent_refusal(500));
    assert!(!is_permanent_refusal(503));

    // URL formatting.
    assert_eq!(write_url("127.0.0.1", 9000), "http://127.0.0.1:9000/write");
    assert_eq!(write_url("[::1]", 9000), "http://[::1]:9000/write");

    // Spill dir classification, ceilings, and age checks.
    let depth_dir = std::path::Path::new("/tmp/nonexistent_wave48/depth");
    let tick_dir = std::path::Path::new("/tmp/nonexistent_wave48/ticks");
    assert!(is_depth_spill_dir(depth_dir));
    assert!(!is_depth_spill_dir(tick_dir));
    assert_ne!(
        replay_policy_for_dir(depth_dir),
        replay_policy_for_dir(tick_dir)
    );
    assert!(spill_max_bytes_for_dir(depth_dir) > 0);
    assert!(spill_max_bytes_for_dir(tick_dir) > 0);
    assert!(list_spill_files(tick_dir).is_empty());

    assert!(!spill_file_older_than(100, 3_600, 102 * 3_600));
    assert!(spill_file_older_than(100, 3_600, 102 * 3_600 + 1));
    assert!(!spill_file_older_than(100, 3_600, 100 * 3_600));
    assert!(!spill_file_older_than(u64::MAX, 3_600, 100));

    let ghost = tick_dir.join("spill_20260715_10.ilp");
    assert!(!spill_file_pending(&ghost, 0));
    assert!(spill_file_pending(&ghost, 128));
    assert!(!drained_file_waits_to_be_emptied(
        &ghost,
        128,
        1_784_000_000
    ));
    assert!(!spill_file_held_for_unensured_table(&ghost));
}

#[test]
fn test_wave48_partition_archive_limits_keys_and_crossverify_edges() {
    use tickvault_storage::partition_archive::{
        ArchivePassLimits, CrossverifyHold, apply_pass_limits, archive_drops_total,
        canonical_archive_key, count_depth_partitions_held, crossverify_hold_decision,
        deferred_depth_marks_waiting, last_archive_drop_unix, partition_archive_audit_create_ddl,
        partition_archive_audit_self_heal_ddl, register_archive_snapshot_wait_gauge,
        sidecar_archive_key,
    };

    register_archive_snapshot_wait_gauge();
    count_depth_partitions_held(0);
    let _ = archive_drops_total();
    let _ = last_archive_drop_unix();
    let _ = deferred_depth_marks_waiting();

    let key = canonical_archive_key("ticks", "2026-07-15");
    assert!(key.contains("ticks") && key.contains("2026-07-15"));
    let sidecar = sidecar_archive_key("ticks", "2026-07-15", "deadbeef");
    assert!(sidecar.contains("deadbeef"));

    let create_ddl = partition_archive_audit_create_ddl();
    assert!(create_ddl.contains("CREATE TABLE IF NOT EXISTS"));
    let heal_ddl = partition_archive_audit_self_heal_ddl();
    assert!(!heal_ddl.is_empty());

    let work = vec![
        ("market_depth", "2026-07-15T10".to_owned()),
        ("market_depth_book", "2026-07-15T10".to_owned()),
        ("ticks", "2026-07-14".to_owned()),
        ("tick_quotes", "2026-07-14".to_owned()),
    ];
    let (kept, skipped) = apply_pass_limits(
        work,
        ArchivePassLimits {
            skip_depth: true,
            max_partitions: Some(1),
            stop_at_unix_secs: None,
        },
    );
    assert_eq!(skipped, 3);
    assert_eq!(kept.len(), 1);
    assert!(
        kept.iter()
            .all(|(t, _)| *t != "market_depth" && *t != "market_depth_book")
    );

    let today = NaiveDate::from_ymd_opt(2026, 7, 15).expect("today");
    assert_eq!(
        crossverify_hold_decision("bad", today, |_| false),
        CrossverifyHold::Unparseable
    );
    assert_eq!(
        crossverify_hold_decision("not-a-date", today, |_| false),
        CrossverifyHold::Unparseable
    );
    assert_eq!(
        crossverify_hold_decision("2026-07-14", today, |_| true),
        CrossverifyHold::Proceed
    );
    assert_eq!(
        crossverify_hold_decision("2026-07-14", today, |_| false),
        CrossverifyHold::Hold
    );
    assert_eq!(
        crossverify_hold_decision("2026-07-01", today, |_| false),
        CrossverifyHold::OverrideAfterCeiling
    );
}

#[tokio::test]
async fn test_wave48_raw_frame_upload_error_and_marker_edge_paths() {
    use anyhow::anyhow;
    use tickvault_storage::raw_frame_upload::{
        ColdObjectStore, RawCopyGap, cold_file_key, marker_matches, marker_matches_file,
        markers_dir, read_sibling_marker, remove_marker, run_pass, segment_key,
        segments_without_copy, sibling_markers_dir,
    };
    use tickvault_storage::s3_cold::{ColdObjectBody, S3ObjectMeta};

    struct AlwaysFailStore;

    impl ColdObjectStore for AlwaysFailStore {
        fn bucket_name(&self) -> &str {
            "wave48-fail-bucket"
        }

        async fn head_object(&self, _key: &str) -> anyhow::Result<Option<S3ObjectMeta>> {
            Err(anyhow!("simulated head_object error"))
        }

        async fn put_object_if_absent(
            &self,
            _key: &str,
            _body: Vec<u8>,
            _sha256_b64: &str,
            _metadata: &[(&'static str, String)],
        ) -> anyhow::Result<()> {
            Err(anyhow!("simulated put_object error"))
        }

        async fn get_object_bytes(
            &self,
            _key: &str,
            _max_bytes: u64,
        ) -> anyhow::Result<ColdObjectBody> {
            Err(anyhow!("simulated get_object error"))
        }
    }

    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tv_wave48_raw_upload_{}_{}",
        std::process::id(),
        uniq
    ));
    let _ = std::fs::remove_dir_all(&dir);

    // Missing directory returns empty RawCopyGap cleanly.
    assert_eq!(
        segments_without_copy(&dir, 0, i64::MAX).expect("missing dir gap"),
        RawCopyGap::default()
    );

    std::fs::create_dir_all(&dir).expect("mkdir");
    let seg = dir.join("ws-frames-01790000000000000000.wal");
    std::fs::write(&seg, b"wave48-raw-frame-bytes").expect("write seg");

    let mdir = markers_dir(&dir);
    assert_eq!(sibling_markers_dir(&seg), Some(mdir.clone()));
    assert!(!marker_matches(&mdir, &seg, 22));
    assert!(!marker_matches_file(&mdir, &seg, 22, 1_784_000_000));
    assert!(read_sibling_marker(&seg).is_none());

    // Corrupt marker JSON fails closed (does NOT claim verified).
    std::fs::create_dir_all(&mdir).expect("mkdir markers");
    let marker_file = mdir.join("ws-frames-01790000000000000000.wal");
    std::fs::write(&marker_file, b"{not valid json").expect("write corrupt marker");
    assert!(read_sibling_marker(&seg).is_none());
    assert!(!marker_matches(&mdir, &seg, 22));
    remove_marker(&mdir, &seg);
    assert!(!marker_file.exists());

    // Key helpers.
    let skey = segment_key("ws-frames-01790000000000000000.wal", 1_784_000_000);
    assert!(skey.contains("ws-frames-01790000000000000000.wal"));
    let ckey = cold_file_key("spill/ticks", "spill_20260715_10.ilp", 1_784_000_000);
    assert!(ckey.contains("spill/ticks") && ckey.contains("spill_20260715_10.ilp"));

    // Freshly written segment is still within the quietness guard (skipped, not failed).
    let fresh = run_pass(&AlwaysFailStore, &dir, 4, &|| true).await;
    assert_eq!(fresh.uploaded, 0);
    assert_eq!(fresh.failed, 0);

    // Backdate mtime by 1 hour so the closed segment is eligible for upload.
    let f = std::fs::File::options()
        .write(true)
        .open(&seg)
        .expect("open seg");
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
        .expect("set mtime");

    // Failing store pass records failed=1, uploaded=0, and leaves no verified marker.
    let summary = run_pass(&AlwaysFailStore, &dir, 4, &|| true).await;
    assert_eq!(summary.uploaded, 0);
    assert_eq!(summary.failed, 1);
    assert!(read_sibling_marker(&seg).is_none());

    // Early stop via should_continue = false makes zero uploads and zero failures.
    let stopped = run_pass(&AlwaysFailStore, &dir, 4, &|| false).await;
    assert_eq!(stopped.uploaded, 0);
    assert_eq!(stopped.failed, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave48_regular_session_gate_on_summer_and_winter() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
    assert_eq!(
        regular_session_gate_on(summer),
        (PRESSURE_SESSION_GATE_START_SECS_IST, SUMMER_MCX_END_SECS)
    );
    assert_eq!(
        regular_session_gate_on(winter),
        (PRESSURE_SESSION_GATE_START_SECS_IST, WINTER_MCX_END_SECS)
    );
}

#[test]
fn test_wave48_mcx_trading_day_window_secs_ist_boundaries() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
    assert_eq!(
        mcx_trading_day_window_secs_ist(summer),
        (
            SESSION_START_SECS_OF_DAY_IST,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            SUMMER_MCX_END_SECS
        )
    );
    assert_eq!(
        mcx_trading_day_window_secs_ist(winter),
        (
            SESSION_START_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
            WINTER_MCX_END_SECS
        )
    );
}

#[test]
fn test_wave48_with_calendar_mcx_choice_b_holiday_and_weekend() {
    let cal = test_calendar();
    let mut verdict = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
    // Summer holiday (2026-07-16): Choice B must NOT emit a trading-day verdict.
    let hol_midday = ist_epoch_secs(2026, 7, 16, 12, 0, 0) * NS_PER_SEC;
    let hol_late = ist_epoch_secs(2026, 7, 16, 23, 35, 0) * NS_PER_SEC;
    assert!(
        verdict
            .observe(&latency_rows(hol_midday, 512, 600), &host_row(hol_midday))
            .is_none()
    );
    assert!(
        verdict
            .observe(&latency_rows(hol_late, 512, 600), &host_row(hol_late))
            .is_none()
    );
    // Weekend Saturday (2026-07-18) likewise emits no verdict.
    let sat_late = ist_epoch_secs(2026, 7, 18, 23, 59, 0) * NS_PER_SEC;
    assert!(
        verdict
            .observe(&latency_rows(sat_late, 512, 600), &host_row(sat_late))
            .is_none()
    );
}

#[test]
fn test_wave48_is_in_session_secs_of_day_on_summer_winter_boundaries() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
    assert!(!is_in_session_secs_of_day_on(
        summer,
        TICK_PERSIST_START_SECS_OF_DAY_IST - 1
    ));
    assert!(is_in_session_secs_of_day_on(
        summer,
        TICK_PERSIST_START_SECS_OF_DAY_IST
    ));
    assert!(is_in_session_secs_of_day_on(
        summer,
        SUMMER_MCX_END_SECS - 1
    ));
    assert!(!is_in_session_secs_of_day_on(summer, SUMMER_MCX_END_SECS));
    assert!(is_in_session_secs_of_day_on(winter, SUMMER_MCX_END_SECS));
    assert!(is_in_session_secs_of_day_on(
        winter,
        WINTER_MCX_END_SECS - 1
    ));
    assert!(!is_in_session_secs_of_day_on(winter, WINTER_MCX_END_SECS));
}

#[test]
fn test_wave48_in_guard_window_for_segment_with_calendar_midnight_tail_and_lead() {
    // RT4 #3: Cover `ltt_correction.rs:1551-1558` (`prev_published` at [00:00, 00:10) IST
    // and `next_published` at [23:45, 24:00) IST) on `in_guard_window_for_segment_with_calendar`.
    let cal = test_calendar();
    // 00:05 IST on 2026-11-09 (day after published 18:15..19:15 Muhurat on 2026-11-08)
    // evaluates `prev_published` closure and returns false (19:15 + 600s ended well before midnight).
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 11, 9, 0, 5, 0) * NS_PER_SEC
    ));
    // 23:50 IST on 2026-11-07 (Saturday before 2026-11-08 Muhurat) evaluates `next_published` closure.
    assert!(!in_guard_window_for_segment_with_calendar(
        &cal,
        SEGMENT_MCX_COMM,
        utc_at_ist(2026, 11, 7, 23, 50, 0) * NS_PER_SEC
    ));

    // Late-night Muhurat ending at 23:58 IST: its +600s tail reaches 00:08 IST next day!
    let mut late_cfg = base_trading_config();
    late_cfg.muhurat_trading_dates = vec![MuhuratTradingEntry {
        date: "2026-11-14".to_owned(),
        name: "Late-Night Muhurat Tail".to_owned(),
        session_start_ist: "23:00".to_owned(),
        session_end_ist: "23:58".to_owned(),
    }];
    let late_cal = TradingCalendar::from_config(&late_cfg).expect("late calendar");
    assert!(
        in_guard_window_for_segment_with_calendar(
            &late_cal,
            SEGMENT_MCX_COMM,
            utc_at_ist(2026, 11, 15, 0, 5, 0) * NS_PER_SEC
        ),
        "00:05 IST next day lies inside 23:58 + 600s tail of previous Muhurat day"
    );
    assert!(
        !in_guard_window_for_segment_with_calendar(
            &late_cal,
            SEGMENT_MCX_COMM,
            utc_at_ist(2026, 11, 15, 0, 8, 0) * NS_PER_SEC
        ),
        "00:08 IST next day is at/past exclusive 23:58 + 600s tail end"
    );
}
