//! Wave 53 (`Quote 73`) isolated `tickvault-storage` MCX-pause integration tests.
//!
//! Runs in its own integration test binary with a process-local `Mutex<()>` and
//! RAII `Drop` guard that always restores `set_mcx_subscription_enabled(true)`,
//! verifying that pausing MCX (`subscribe_mcx = false`) cleanly collapses every
//! storage evening window back to the NSE `15:45 IST` boundary and re-enabling
//! MCX restores full US-DST-aware Choice B summer (`23:34 IST`) and winter
//! (`23:59 IST`) windows across:
//! - `archive_quiesce::replay_quiesce_wait_on` & `replay_quiesce_wait_at_unix`
//! - `host_capacity_minute::DayVerdict::with_calendar_mcx_choice_b`
//! - `disk_pressure::regular_session_gate_on`
//! - `disk_health_watcher::hours_until_session_end`
//! - `hot_path_telemetry::is_in_session_secs_of_day_on`
//! - `raw_frame_upload::upload_window_open_on`
//! - `tick_spill_replay::{depth_replay_held_on, tick_replay_window_on}` (driving
//!   `hold_window::trading_day_replay_hold_end_secs_ist`)

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::NaiveDate;

use tickvault_common::config::{NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::market_hours::set_mcx_subscription_enabled;
use tickvault_common::trading_calendar::TradingCalendar;

use tickvault_storage::archive_quiesce::{
    WRITER_QUIESCE_WAIT, replay_quiesce_wait_at_unix, replay_quiesce_wait_on,
};
use tickvault_storage::disk_health_watcher::hours_until_session_end;
use tickvault_storage::disk_pressure::{
    PRESSURE_SESSION_GATE_START_SECS_IST, regular_session_gate_on,
};
use tickvault_storage::host_capacity_minute::{DayVerdict, HostMinuteRow};
use tickvault_storage::hot_path_latency_minute::{LatencyMinuteRow, LatencyMinuteRows};
use tickvault_storage::hot_path_telemetry::{ALL_STAGES, is_in_session_secs_of_day_on};
use tickvault_storage::raw_frame_upload::upload_window_open_on;
use tickvault_storage::tick_spill_replay::{depth_replay_held_on, tick_replay_window_on};

const NS_PER_SEC: i64 = 1_000_000_000;
const SUMMER_MCX_PERSIST_END: u32 = MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS; // 23:34 IST
const WINTER_MCX_PERSIST_END: u32 = MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS; // 23:59 IST
const T_1545_IST: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST; // 15:45 IST
const T_1600_IST: u32 = 16 * 3_600; // 16:00 IST

static MCX_FLAG_LOCK: Mutex<()> = Mutex::new(());

struct McxFlagGuard {
    _lock: MutexGuard<'static, ()>,
}

impl McxFlagGuard {
    fn set(enabled: bool) -> Self {
        let lock = MCX_FLAG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        set_mcx_subscription_enabled(enabled);
        Self { _lock: lock }
    }
}

impl Drop for McxFlagGuard {
    fn drop(&mut self) {
        set_mcx_subscription_enabled(true);
    }
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

fn utc_at_ist_secs(date: NaiveDate, secs_of_day_ist: u32) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp()
        .saturating_add(i64::from(secs_of_day_ist))
        .saturating_sub(IST_UTC_OFFSET_SECONDS_I64)
}

fn ist_epoch_nanos(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
    date.and_hms_opt(h, m, s)
        .expect("valid hms")
        .and_utc()
        .timestamp()
        .saturating_mul(NS_PER_SEC)
}

fn regular_calendar() -> Arc<TradingCalendar> {
    let trading = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_owned(),
            name: "Republic Day 2026".to_owned(),
        }],
        muhurat_trading_dates: Vec::new(),
        nse_mock_trading_dates: Vec::new(),
    };
    Arc::new(TradingCalendar::from_config(&trading).expect("valid calendar"))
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

#[test]
fn test_wave53_archive_quiesce_mcx_pause_and_resume() {
    let cal = regular_calendar();
    let summer_wed = d(2026, 7, 15);
    let winter_wed = d(2026, 12, 16);

    // Out-of-range chrono timestamp whose IST secs-of-day lands at 16:00 IST.
    let base_oor: i64 = 1_000_000_000_000_000;
    let day_secs = i64::from(SECONDS_PER_DAY);
    let oor_ist_1600_utc = base_oor
        - ((base_oor + IST_UTC_OFFSET_SECONDS_I64).rem_euclid(day_secs))
        + i64::from(T_1600_IST);
    assert!(
        chrono::DateTime::from_timestamp(oor_ist_1600_utc + IST_UTC_OFFSET_SECONDS_I64, 0)
            .is_none()
    );

    // MCX paused (`false`): both summer & winter weekdays stop at 15:45 IST.
    {
        let _guard = McxFlagGuard::set(false);
        for day in [summer_wed, winter_wed] {
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(T_1545_IST - 1)),
                None
            );
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(T_1545_IST)),
                Some(WRITER_QUIESCE_WAIT)
            );
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(T_1600_IST)),
                Some(WRITER_QUIESCE_WAIT)
            );
            assert_eq!(
                replay_quiesce_wait_on(None, day, u64::from(T_1600_IST)),
                Some(WRITER_QUIESCE_WAIT)
            );
            assert_eq!(
                replay_quiesce_wait_at_unix(utc_at_ist_secs(day, T_1600_IST)),
                Some(WRITER_QUIESCE_WAIT)
            );
        }
        assert_eq!(
            replay_quiesce_wait_at_unix(oor_ist_1600_utc),
            Some(WRITER_QUIESCE_WAIT)
        );
    }

    // MCX enabled (`true`): summer runs to 23:34 IST, winter runs to 23:59 IST.
    {
        let _guard = McxFlagGuard::set(true);
        for (day, end) in [
            (summer_wed, SUMMER_MCX_PERSIST_END),
            (winter_wed, WINTER_MCX_PERSIST_END),
        ] {
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(T_1600_IST)),
                None
            );
            assert_eq!(
                replay_quiesce_wait_on(None, day, u64::from(T_1600_IST)),
                None
            );
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(end - 1)),
                None
            );
            assert_eq!(
                replay_quiesce_wait_on(Some(&cal), day, u64::from(end)),
                Some(WRITER_QUIESCE_WAIT)
            );
            assert_eq!(
                replay_quiesce_wait_at_unix(utc_at_ist_secs(day, T_1600_IST)),
                None
            );
        }
        assert_eq!(replay_quiesce_wait_at_unix(oor_ist_1600_utc), None);
    }
}

#[test]
fn test_wave53_day_verdict_mcx_choice_b_pause_and_resume() {
    let cal = regular_calendar();
    let summer_wed = d(2026, 7, 15);
    let winter_wed = d(2026, 12, 16);

    // MCX paused (`false`): emits NSE daily verdict at 15:45 IST (375 expected minutes).
    {
        let _guard = McxFlagGuard::set(false);
        for day in [summer_wed, winter_wed] {
            let mut verdict = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
            let t0915 = ist_epoch_nanos(day, 9, 15, 0);
            let t1544 = ist_epoch_nanos(day, 15, 44, 0);
            let t1545 = ist_epoch_nanos(day, 15, 45, 0);
            assert!(
                verdict
                    .observe(&latency_rows(t0915), &host_row(t0915))
                    .is_none()
            );
            assert_eq!(verdict.evidence().coverage.expected_minutes, Some(375));
            assert!(
                verdict
                    .observe(&latency_rows(t1544), &host_row(t1544))
                    .is_none()
            );
            let row = verdict
                .observe(&latency_rows(t1545), &host_row(t1545))
                .expect("NSE-only verdict must emit at 15:45 IST when MCX is paused");
            assert_eq!(row.coverage.expected_minutes, Some(375));
        }
    }

    // MCX enabled (`true`): holds past 15:45 IST and emits at 23:34 (summer) / 23:59 (winter).
    {
        let _guard = McxFlagGuard::set(true);
        for (day, due_h, due_m, expected_mins) in [
            (summer_wed, 23_u32, 34_u32, 855_u64),
            (winter_wed, 23_u32, 59_u32, 880_u64),
        ] {
            let mut verdict = DayVerdict::with_calendar_mcx_choice_b(Arc::clone(&cal));
            let t0915 = ist_epoch_nanos(day, 9, 15, 0);
            let t1545 = ist_epoch_nanos(day, 15, 45, 0);
            let t_before_due = ist_epoch_nanos(day, due_h, due_m - 1, 0);
            let t_due = ist_epoch_nanos(day, due_h, due_m, 0);
            assert!(
                verdict
                    .observe(&latency_rows(t0915), &host_row(t0915))
                    .is_none()
            );
            assert_eq!(
                verdict.evidence().coverage.expected_minutes,
                Some(expected_mins)
            );
            assert!(
                verdict
                    .observe(&latency_rows(t1545), &host_row(t1545))
                    .is_none(),
                "MCX-enabled verdict must NOT emit early at 15:45 IST"
            );
            assert!(
                verdict
                    .observe(&latency_rows(t_before_due), &host_row(t_before_due))
                    .is_none()
            );
            let row = verdict
                .observe(&latency_rows(t_due), &host_row(t_due))
                .expect("MCX-enabled verdict must emit at Choice B due time");
            assert_eq!(row.coverage.expected_minutes, Some(expected_mins));
        }
    }
}

#[test]
fn test_wave53_disk_pressure_health_telemetry_upload_and_spill_hold_mcx_toggle() {
    let cal = regular_calendar();
    let summer_wed = d(2026, 7, 15);
    let winter_wed = d(2026, 12, 16);
    let sat = d(2026, 1, 31);

    // --- MCX paused (`false`) ---
    {
        let _guard = McxFlagGuard::set(false);

        // 1. disk_pressure::regular_session_gate_on (weekday + Saturday -> 08:45..15:45 IST).
        assert_eq!(
            regular_session_gate_on(summer_wed),
            (PRESSURE_SESSION_GATE_START_SECS_IST, T_1545_IST)
        );
        assert_eq!(
            regular_session_gate_on(winter_wed),
            (PRESSURE_SESSION_GATE_START_SECS_IST, T_1545_IST)
        );
        assert_eq!(
            regular_session_gate_on(sat),
            (PRESSURE_SESSION_GATE_START_SECS_IST, T_1545_IST)
        );

        // 2. disk_health_watcher::hours_until_session_end (0.0 at 16:00 IST, 1.0 at 14:45 IST).
        for day in [summer_wed, winter_wed] {
            let t1445_u64 = u64::try_from(utc_at_ist_secs(day, 14 * 3_600 + 45 * 60)).expect("pos");
            let t1600_u64 = u64::try_from(utc_at_ist_secs(day, T_1600_IST)).expect("pos");
            assert!((hours_until_session_end(t1445_u64) - 1.0).abs() < 1e-9);
            assert_eq!(hours_until_session_end(t1600_u64), 0.0);
        }

        // 3. hot_path_telemetry::is_in_session_secs_of_day_on.
        for day in [summer_wed, winter_wed] {
            assert!(is_in_session_secs_of_day_on(day, T_1545_IST - 1));
            assert!(!is_in_session_secs_of_day_on(day, T_1545_IST));
            assert!(!is_in_session_secs_of_day_on(day, T_1600_IST));
        }

        // 4. raw_frame_upload::upload_window_open_on (open from 15:45 IST onward).
        for day in [summer_wed, winter_wed] {
            assert!(!upload_window_open_on(
                Some(&cal),
                utc_at_ist_secs(day, T_1545_IST - 1)
            ));
            assert!(upload_window_open_on(
                Some(&cal),
                utc_at_ist_secs(day, T_1545_IST)
            ));
            assert!(upload_window_open_on(
                Some(&cal),
                utc_at_ist_secs(day, T_1600_IST)
            ));
            assert!(upload_window_open_on(
                None,
                utc_at_ist_secs(day, T_1600_IST)
            ));
        }

        // 5. tick_spill_replay hold windows (driving hold_window::trading_day_replay_hold_end_secs_ist).
        for day in [summer_wed, winter_wed] {
            assert!(depth_replay_held_on(Some(&cal), day, T_1545_IST - 1));
            assert!(!depth_replay_held_on(Some(&cal), day, T_1545_IST));
            assert!(!depth_replay_held_on(Some(&cal), day, T_1600_IST));
            assert!(!depth_replay_held_on(None, day, T_1600_IST));

            assert!(tick_replay_window_on(Some(&cal), day, T_1545_IST - 1));
            assert!(!tick_replay_window_on(Some(&cal), day, T_1545_IST));
            assert!(!tick_replay_window_on(Some(&cal), day, T_1600_IST));
            assert!(!tick_replay_window_on(None, day, T_1600_IST));
        }
    }

    // --- MCX enabled (`true`) ---
    {
        let _guard = McxFlagGuard::set(true);

        // 1. disk_pressure::regular_session_gate_on (weekdays use 23:34/23:59; Saturday stays 15:45).
        assert_eq!(
            regular_session_gate_on(summer_wed),
            (PRESSURE_SESSION_GATE_START_SECS_IST, SUMMER_MCX_PERSIST_END)
        );
        assert_eq!(
            regular_session_gate_on(winter_wed),
            (PRESSURE_SESSION_GATE_START_SECS_IST, WINTER_MCX_PERSIST_END)
        );
        assert_eq!(
            regular_session_gate_on(sat),
            (PRESSURE_SESSION_GATE_START_SECS_IST, T_1545_IST)
        );

        // 2. disk_health_watcher::hours_until_session_end.
        for (day, end) in [
            (summer_wed, SUMMER_MCX_PERSIST_END),
            (winter_wed, WINTER_MCX_PERSIST_END),
        ] {
            let t1600_u64 = u64::try_from(utc_at_ist_secs(day, T_1600_IST)).expect("pos");
            let expected_hours = f64::from(end - T_1600_IST) / 3_600.0;
            assert!((hours_until_session_end(t1600_u64) - expected_hours).abs() < 1e-9);
        }

        // 3. hot_path_telemetry::is_in_session_secs_of_day_on.
        for (day, end) in [
            (summer_wed, SUMMER_MCX_PERSIST_END),
            (winter_wed, WINTER_MCX_PERSIST_END),
        ] {
            assert!(is_in_session_secs_of_day_on(day, T_1545_IST));
            assert!(is_in_session_secs_of_day_on(day, T_1600_IST));
            assert!(is_in_session_secs_of_day_on(day, end - 1));
            assert!(!is_in_session_secs_of_day_on(day, end));
        }

        // 4. raw_frame_upload::upload_window_open_on (closed through 23:34/23:59, open at end).
        for (day, end) in [
            (summer_wed, SUMMER_MCX_PERSIST_END),
            (winter_wed, WINTER_MCX_PERSIST_END),
        ] {
            assert!(!upload_window_open_on(
                Some(&cal),
                utc_at_ist_secs(day, T_1600_IST)
            ));
            assert!(!upload_window_open_on(
                None,
                utc_at_ist_secs(day, T_1600_IST)
            ));
            assert!(!upload_window_open_on(
                Some(&cal),
                utc_at_ist_secs(day, end - 1)
            ));
            assert!(upload_window_open_on(Some(&cal), utc_at_ist_secs(day, end)));
        }

        // 5. tick_spill_replay hold windows (held through 23:34/23:59, released at end).
        for (day, end) in [
            (summer_wed, SUMMER_MCX_PERSIST_END),
            (winter_wed, WINTER_MCX_PERSIST_END),
        ] {
            assert!(depth_replay_held_on(Some(&cal), day, T_1600_IST));
            assert!(depth_replay_held_on(None, day, T_1600_IST));
            assert!(depth_replay_held_on(Some(&cal), day, end - 1));
            assert!(!depth_replay_held_on(Some(&cal), day, end));

            assert!(tick_replay_window_on(Some(&cal), day, T_1600_IST));
            assert!(tick_replay_window_on(None, day, T_1600_IST));
            assert!(tick_replay_window_on(Some(&cal), day, end - 1));
            assert!(!tick_replay_window_on(Some(&cal), day, end));
        }
    }
}
