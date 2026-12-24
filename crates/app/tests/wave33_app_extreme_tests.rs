//! Wave-33 Lane 5 comprehensive extreme & property tests for `tickvault-app`.
//!
//! Covers:
//! - Item 1 (Attacker 6 C1, H5, H6, H7 + Attacker 3 M8): boot/catch-up quiesce
//!   shutdown responsiveness, clean-boot `mark_depth_tracked`, `dialed == 0`
//!   drain join, concurrent shutdown join, timed-out lane abort, and deferred
//!   `AUDIT-04` log-appender initialization reporting.
//! - Item 2 (Attacker 6 C2): CAS mid-command `send`/`ack` + `probe_db_rows` +
//!   `write_row` shutdown-notify racing and 2s bounded write + spill fallback.
//! - Item 3 (Attacker 6 H3, H4 + Attacker 2 H1): `deferred_depth_pass`
//!   empty-work overflow clearing via `clear_overflow_through_gen`, Muhurat
//!   evening suppression, 1s cancel-checked pause slices, and bounded
//!   `tv-deferred-depth` OS thread join.
//! - Item 4 (Attacker 8 H3): `drain_hold` `proptest!` suite for backward NTP
//!   jumps (`HoldState`, `ProgressTracker`) and `hold_until_unix` clamping.
//! - Item 5 (Attacker 4 M5): `spot_price_store` extreme `f32` bounds and
//!   Release/Acquire day-rollover ordering under concurrent writers.
//! - Item 6 (Attacker 3 H5): `clock_offset_page` `TradingCalendar`-aware
//!   session gating (Muhurat evenings, weekends, NSE holidays).
//! - Item 7 (Attacker 8 H6): `boot_helpers` clean `create_log_file_writer_result_at`
//!   and `log_deferred_log_appender_init_failures`.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use proptest::prelude::*;
use tickvault_app::boot_helpers::{
    create_log_file_writer_at, create_log_file_writer_result_at,
    log_deferred_log_appender_init_failures,
};
use tickvault_app::clock_offset_page::{
    ClockOffsetEpisode, ClockOffsetSample, ClockOffsetVerdict,
    feed_clock_offset_episode_with_calendar, is_clock_offset_session_at,
};
use tickvault_app::dhan_feed_stack::DepthIngest;
use tickvault_app::dhan_feed_stack::cas::{
    CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS, CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS, CasWaitOutcome,
    await_cas_op_or_shutdown, notify_cas_shutdown, persist_cas_audit_with_shutdown_notify,
};
use tickvault_app::dhan_feed_stack::deferred_depth_pass::{
    AFTER_CLOSE_DEPTH_START_SECS_IST, AFTER_CLOSE_DEPTH_STOP_SECS_IST,
    MUHURAT_AFTER_CLOSE_GRACE_SECS, PassSignals, PassStep, PassStop, after_close_step_on,
    in_after_close_window_for_muhurat, in_after_close_window_installed, in_after_close_window_on,
    join_os_thread_bounded, run_after_close_pass, secs_until_window_for_muhurat,
    secs_until_window_installed,
};
use tickvault_app::drain_hold::{
    DRAIN_HOLD_REFRESH_SECS, DRAIN_HOLD_STALL_SECS, DRAIN_HOLD_TTL_SECS, DayWork, HoldAction,
    HoldState, ProgressTracker, hold_until_unix,
};
use tickvault_app::spot_price_store::{RecordOutcome, SpotPriceStore, ist_day_of};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::cas_session_audit_persistence::{
    CasSessionAuditRow, CasSessionAuditWriteOutcome, encode_cas_session_audit_ilp,
};
use tickvault_storage::wal_deferred_depth::{
    DEFERRED_BUCKET_SHIFT, DeferredDepth, DeferredDepthSnapshot, ShedDepth,
};

fn ist_to_utc_secs(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    let date = NaiveDate::from_ymd_opt(y, m, d).expect("valid date");
    let time = NaiveTime::from_hms_opt(hh, mm, ss).expect("valid time");
    NaiveDateTime::new(date, time).and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn calendar_with_holiday_and_muhurat() -> TradingCalendar {
    let config = TradingConfig {
        market_open_time: "09:15:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "16:00:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-11-11".to_string(), // Wednesday holiday
            name: "Test NSE Holiday".to_string(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(), // Sunday Muhurat with published times
                name: "Diwali Muhurat 2026".to_string(),
                session_start_ist: "18:15".to_string(),
                session_end_ist: "19:15".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-11-09".to_string(), // Monday Muhurat without published times
                name: "Unscheduled Muhurat".to_string(),
                session_start_ist: String::new(),
                session_end_ist: String::new(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    TradingCalendar::from_config(&config).expect("valid trading calendar")
}

fn sample_cas_audit_row(db_cas_rows: i64) -> CasSessionAuditRow {
    CasSessionAuditRow {
        checked_at_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
        day_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
        feed: Feed::Dhan,
        verdict: "socket_closed",
        reason: "planned_shutdown_mid_window",
        cohort_universe_len: 869,
        cohort_fno_count: 224,
        cohort_truncated_count: 469,
        subscribed: 400,
        aborted_today: false,
        abort_code: 0,
        stock_packets: 120,
        index_id_packets: 10,
        index_name_packets: 5,
        ato_packets: 4,
        rows_staged: 135,
        rows_encoded: 135,
        rows_spilled: 0,
        rows_wal_deferred: 0,
        rows_dropped: 0,
        rows_encode_failed: 0,
        dlq_rescued: 0,
        dlq_replayed: 0,
        db_cas_rows,
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-wave33-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---------------------------------------------------------------------------
// Item 4: drain_hold — backward NTP immunity & hold_until_unix clamp (proptest)
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn proptest_hold_state_backward_ntp_jump_always_refreshes_immediately(
        t0 in 1_600_000_000_i64..2_000_000_000_i64,
        backward_jump in 1_i64..86_400_i64,
        forward_small in 0_i64..(DRAIN_HOLD_REFRESH_SECS - 1),
    ) {
        let mut state = HoldState::default();
        // Initial hold write at t0.
        prop_assert_eq!(state.step(false, t0), HoldAction::Hold);
        prop_assert_eq!(state.last_hold_write, Some(t0));

        // Forward step smaller than refresh cadence does not re-write.
        prop_assert_eq!(state.step(false, t0 + forward_small), HoldAction::None);

        // Backward NTP step (< t0) MUST refresh immediately so the previous TTL
        // never silently expires while waiting for the wall clock to catch up.
        let jumped = t0 - backward_jump;
        prop_assert_eq!(state.step(false, jumped), HoldAction::Hold);
        prop_assert_eq!(state.last_hold_write, Some(jumped));

        // After rebasing to `jumped`, normal cadence resumes cleanly.
        prop_assert_eq!(state.step(false, jumped + DRAIN_HOLD_REFRESH_SECS - 1), HoldAction::None);
        prop_assert_eq!(state.step(false, jumped + DRAIN_HOLD_REFRESH_SECS), HoldAction::Hold);
    }

    #[test]
    fn proptest_progress_tracker_backward_ntp_never_stalls_prematurely(
        t0 in 1_600_000_000_i64..2_000_000_000_i64,
        steps in proptest::collection::vec(-7_200_i64..1_800_i64, 1..64),
    ) {
        let stuck = DayWork {
            spill_files: 3,
            apply_lag: Some(40),
            ..DayWork::default()
        };
        let mut tracker = ProgressTracker::default();
        prop_assert!(!tracker.observe(&stuck, 0, t0));
        // Extreme backward timestamps including i64::MIN must never overflow,
        // panic, or move the anchor backward.
        prop_assert!(!tracker.observe(&stuck, 0, i64::MIN));
        let mut now = t0;
        for delta in steps {
            now = now.saturating_add(delta);
            let stalled = tracker.observe(&stuck, 0, now);
            if now < t0 {
                prop_assert!(
                    !stalled,
                    "backward NTP jump (now={now} < t0={t0}) must never stall prematurely"
                );
            } else {
                prop_assert_eq!(
                    stalled,
                    now.saturating_sub(t0) >= DRAIN_HOLD_STALL_SECS
                );
            }
        }
    }

    #[test]
    fn proptest_hold_until_unix_clamps_out_of_range_secs_and_saturates(
        now_unix in prop_oneof![
            1_700_000_000_i64..2_000_000_000_i64,
            (i64::MAX - 10_000)..=i64::MAX,
        ],
        now_secs_ist in prop_oneof![
            0_u64..86_400_u64,
            86_400_u64..=1_000_000_u64,
            Just(u64::MAX),
        ],
    ) {
        let until = hold_until_unix(now_unix, now_secs_ist);
        prop_assert!(until >= now_unix);
        prop_assert!(until <= now_unix.saturating_add(DRAIN_HOLD_TTL_SECS));
        // Any out-of-range secs > 86_400 must clamp identically to 86_400.
        if now_secs_ist > 86_400 {
            prop_assert_eq!(until, hold_until_unix(now_unix, 86_400));
        }
    }
}

// ---------------------------------------------------------------------------
// Item 5: spot_price_store — f32 bounds + Release/Acquire day rollover
// ---------------------------------------------------------------------------

#[test]
fn test_spot_price_store_rejects_extreme_f32_without_clobbering_valid_slot() {
    const T0: u32 = 1_755_165_600;
    const DAY: i64 = ist_day_of(T0);
    let store = SpotPriceStore::for_trading_day(DAY);

    // Seed a valid spot price first.
    assert_eq!(
        store.record(2885, ExchangeSegment::NseEquity, 1234.55, T0, 0),
        RecordOutcome::Stored
    );
    assert_eq!(
        store.latest_paise(2885, ExchangeSegment::NseEquity),
        Some(123_455)
    );

    // Every non-finite, sub-half-paisa (< 0.005), or oversized (> 90_071_992_547_409.0)
    // price MUST be rejected BEFORE overwriting the valid slot, even with a
    // newer timestamp (`T0 + 10`).
    let bad_prices = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -100.0_f32,
        -0.0_f32,
        0.0_f32,
        f32::MIN_POSITIVE,
        0.001_f32,
        0.004_99_f32,
        90_071_998_922_752.0_f32, // next f32 ULP above MAX_RECORDABLE_PRICE_RUPEES
        1.0e20_f32,
        f32::MAX,
    ];
    for (i, &bad) in bad_prices.iter().enumerate() {
        assert_eq!(
            store.record(2885, ExchangeSegment::NseEquity, bad, T0 + 10 + i as u32, 0),
            RecordOutcome::RejectedValue,
            "price {bad:?} must be rejected"
        );
        assert_eq!(
            store.latest_paise(2885, ExchangeSegment::NseEquity),
            Some(123_455),
            "rejected price {bad:?} must never degrade existing latest_paise() to None"
        );
    }

    // Exact lower & upper valid boundaries MUST store and return Some(paise).
    assert_eq!(
        store.record(
            1001,
            ExchangeSegment::NseEquity,
            SpotPriceStore::MIN_RECORDABLE_PRICE_RUPEES,
            T0,
            0
        ),
        RecordOutcome::Stored
    );
    assert_eq!(
        store.latest_paise(1001, ExchangeSegment::NseEquity),
        Some(1)
    );

    assert_eq!(
        store.record(
            1002,
            ExchangeSegment::NseEquity,
            SpotPriceStore::MAX_RECORDABLE_PRICE_RUPEES,
            T0,
            0
        ),
        RecordOutcome::Stored
    );
    assert!(
        store
            .latest_paise(1002, ExchangeSegment::NseEquity)
            .is_some(),
        "MAX_RECORDABLE_PRICE_RUPEES must convert cleanly to Some(paise)"
    );
}

#[test]
fn test_spot_price_store_day_rollover_release_acquire_concurrent_writers() {
    const T0: u32 = 1_755_165_600;
    const DAY: i64 = ist_day_of(T0);
    let store = Arc::new(SpotPriceStore::for_trading_day(DAY));
    let stop = Arc::new(AtomicBool::new(false));

    // Seed initial Day N spots.
    for sid in 1..=64_u64 {
        assert_eq!(
            store.record(sid, ExchangeSegment::NseEquity, 500.0, T0, 0),
            RecordOutcome::Stored
        );
    }

    let mut handles = Vec::new();
    for tid in 0..4_u64 {
        let s = Arc::clone(&store);
        let st = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut seq = 1_u32;
            while !st.load(Ordering::Acquire) {
                let sid = 1 + ((tid * 16 + u64::from(seq % 16)) % 64);
                let _ = s.record(sid, ExchangeSegment::NseEquity, 500.5, T0 + (seq % 100), 0);
                seq = seq.wrapping_add(1);
            }
        }));
    }

    // Roll trading day forward while writers hammer stale Day N ticks.
    std::thread::sleep(Duration::from_millis(10));
    store.reset_for_trading_day(DAY + 1);
    assert_eq!(store.trading_day(), DAY + 1);

    // Stop writers and run one post-stop barrier check: any tick accepted AFTER
    // `reset_for_trading_day` MUST see `DAY + 1` and reject Day N as stale.
    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().expect("writer thread join");
    }
    assert_eq!(
        store.record(1, ExchangeSegment::NseEquity, 501.0, T0 + 200, 0),
        RecordOutcome::StaleTradingDay
    );
}

// ---------------------------------------------------------------------------
// Item 6: clock_offset_page — calendar-aware Muhurat / holiday / weekend gating
// ---------------------------------------------------------------------------

#[test]
fn test_clock_offset_page_calendar_covers_muhurat_and_suppresses_weekends_and_holidays() {
    let cal = calendar_with_holiday_and_muhurat();
    let high = ClockOffsetSample::Offset(2_000_000); // 2 ms (> 1 ms threshold)

    // 1. Regular weekday (Thu 2026-11-12 10:00 IST): active -> 5 minutes page once.
    let regular_t0 = ist_to_utc_secs(2026, 11, 12, 10, 0, 0);
    assert!(is_clock_offset_session_at(Some(&cal), regular_t0));
    let mut ep = ClockOffsetEpisode::new();
    let mut pages = 0;
    for m in 0..6_i64 {
        if matches!(
            feed_clock_offset_episode_with_calendar(&mut ep, Some(&cal), regular_t0 + m * 60, high),
            ClockOffsetVerdict::Page { .. }
        ) {
            pages += 1;
        }
    }
    assert_eq!(pages, 1, "regular weekday in-session must page once");

    // 2. Weekend Saturday (2026-11-14 10:00 IST): closed -> never pages.
    let sat_t0 = ist_to_utc_secs(2026, 11, 14, 10, 0, 0);
    assert!(!is_clock_offset_session_at(Some(&cal), sat_t0));
    assert!(!is_clock_offset_session_at(None, sat_t0));
    let mut ep_sat = ClockOffsetEpisode::new();
    for m in 0..8_i64 {
        assert_eq!(
            feed_clock_offset_episode_with_calendar(&mut ep_sat, Some(&cal), sat_t0 + m * 60, high),
            ClockOffsetVerdict::Quiet
        );
    }

    // 3. NSE weekday holiday (Wed 2026-11-11 10:00 IST): closed -> never pages.
    let hol_t0 = ist_to_utc_secs(2026, 11, 11, 10, 0, 0);
    assert!(!is_clock_offset_session_at(Some(&cal), hol_t0));
    let mut ep_hol = ClockOffsetEpisode::new();
    for m in 0..8_i64 {
        assert_eq!(
            feed_clock_offset_episode_with_calendar(&mut ep_hol, Some(&cal), hol_t0 + m * 60, high),
            ClockOffsetVerdict::Quiet
        );
    }

    // 4. Muhurat evening on Sunday 2026-11-08 (18:15-19:15 IST):
    //    - 10:00 IST (regular morning on Sunday) is closed.
    //    - 18:20 IST (inside Muhurat) is OPEN -> 5 consecutive minutes page once!
    //    - 19:15 IST (Muhurat close) closes & resets latch.
    let muhurat_morning = ist_to_utc_secs(2026, 11, 8, 10, 0, 0);
    let muhurat_live = ist_to_utc_secs(2026, 11, 8, 18, 20, 0);
    let muhurat_after = ist_to_utc_secs(2026, 11, 8, 19, 15, 0);
    assert!(!is_clock_offset_session_at(Some(&cal), muhurat_morning));
    assert!(is_clock_offset_session_at(Some(&cal), muhurat_live));
    assert!(!is_clock_offset_session_at(Some(&cal), muhurat_after));

    let mut ep_muhurat = ClockOffsetEpisode::new();
    let mut muhurat_pages = 0;
    for m in 0..5_i64 {
        if matches!(
            feed_clock_offset_episode_with_calendar(
                &mut ep_muhurat,
                Some(&cal),
                muhurat_live + m * 60,
                high
            ),
            ClockOffsetVerdict::Page { .. }
        ) {
            muhurat_pages += 1;
        }
    }
    assert_eq!(
        muhurat_pages, 1,
        "live Muhurat evening must page on 5 min skew"
    );
    assert!(ep_muhurat.is_latched());
    assert_eq!(
        feed_clock_offset_episode_with_calendar(&mut ep_muhurat, Some(&cal), muhurat_after, high),
        ClockOffsetVerdict::Quiet
    );
    assert!(!ep_muhurat.is_latched(), "Muhurat close must clear latch");

    // 5. Out-of-range timestamps fail closed.
    assert!(!is_clock_offset_session_at(Some(&cal), i64::MAX));
    assert!(!is_clock_offset_session_at(Some(&cal), i64::MIN));
}

// ---------------------------------------------------------------------------
// Item 3: deferred_depth_pass — empty-work overflow clear, Muhurat, 1s slices, OS join
// ---------------------------------------------------------------------------

#[test]
fn test_deferred_depth_empty_work_overflow_clears_and_respects_overflow_gen() {
    let dir = temp_dir("empty-overflow");
    let marks = DeferredDepth::new_for_tests();
    marks.seed(&DeferredDepthSnapshot {
        overflowed: true,
        overflow_high_seq: 500_000,
        ..Default::default()
    });
    assert!(marks.snapshot().overflowed);

    let signals = PassSignals {
        now_secs_ist: &|| AFTER_CLOSE_DEPTH_START_SECS_IST + 60,
        lag_growing_tables: &|| 0,
        apply_lag: &|| Some(0),
        sink_suspect: &|| false,
        disk_free_fraction: &|_| Some(0.5),
        disk_free_bytes: &|_| Some(u64::MAX),
        request_space: &|| {},
        sleep: &|_| {},
        copy_decisions: &|_, _| tickvault_storage::copy_decisions::DayDecisions::default(),
    };
    let summary = run_after_close_pass(
        &mut DepthIngest::for_test(),
        &marks,
        &dir,
        &AtomicBool::new(false),
        &signals,
    );
    assert!(summary.stop.is_none());
    assert!(
        !marks.snapshot().overflowed,
        "empty-work pass with overflow_complete must clear latched overflow instead of spinning all night"
    );

    // Cross-lane contract verification: a newer overflow_gen prevents a stale clear.
    marks.seed(&DeferredDepthSnapshot {
        overflowed: true,
        overflow_high_seq: 600_000,
        ..Default::default()
    });
    let gen_before = marks.overflow_gen();
    let wrong_gen = gen_before.wrapping_add(1);
    assert!(
        !marks.clear_overflow_through_gen(600_000, wrong_gen),
        "mismatched overflow_gen must not clear overflow"
    );
    assert!(marks.snapshot().overflowed);
    assert!(
        marks.clear_overflow_through_gen(600_000, gen_before),
        "matching overflow_gen must clear overflow"
    );
    assert!(!marks.snapshot().overflowed);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_deferred_depth_muhurat_evening_is_blocked_until_after_muhurat_close() {
    let cal = calendar_with_holiday_and_muhurat();
    let muhurat_date = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
    let unscheduled_muhurat = NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
    let regular_date = NaiveDate::from_ymd_opt(2026, 11, 12).expect("date");

    // Pre-07:15 overnight tail still runs on all dates.
    assert!(in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        6 * 3_600
    ));
    assert!(in_after_close_window_on(
        Some(&cal),
        unscheduled_muhurat,
        AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1
    ));

    // Regular day: 15:50 IST is inside the after-close window.
    assert!(in_after_close_window_on(
        Some(&cal),
        regular_date,
        AFTER_CLOSE_DEPTH_START_SECS_IST
    ));

    // Muhurat day (18:15-19:15, grace 5m => 19:20):
    // 15:50 and 18:30 and 19:19 MUST be blocked; 19:20 MUST open!
    let muhurat_end: u64 = 19 * 3_600 + 15 * 60;
    let muhurat_open = muhurat_end + MUHURAT_AFTER_CLOSE_GRACE_SECS;
    assert!(!in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        AFTER_CLOSE_DEPTH_START_SECS_IST
    ));
    assert!(!in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        18 * 3_600 + 30 * 60
    ));
    assert!(!in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        muhurat_open - 1
    ));
    assert!(in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        muhurat_open
    ));

    // `after_close_step_on` stops with BeforeWindow during live Muhurat and Runs after.
    assert_eq!(
        after_close_step_on(
            Some(&cal),
            muhurat_date,
            18 * 3_600 + 30 * 60,
            0,
            Some(0),
            false,
            false,
            false
        ),
        PassStep::Stop(PassStop::BeforeWindow)
    );
    assert_eq!(
        after_close_step_on(
            Some(&cal),
            muhurat_date,
            muhurat_open,
            0,
            Some(0),
            false,
            false,
            false
        ),
        PassStep::Run
    );
    assert_eq!(
        after_close_step_on(
            Some(&cal),
            muhurat_date,
            muhurat_open,
            0,
            Some(0),
            false,
            false,
            true
        ),
        PassStep::Stop(PassStop::Cancelled)
    );

    // Unscheduled Muhurat day blocks entire evening fail-safe.
    assert!(!in_after_close_window_on(
        Some(&cal),
        unscheduled_muhurat,
        22 * 3_600
    ));
    assert_eq!(
        secs_until_window_for_muhurat(22 * 3_600, Some(None)),
        2 * 3_600
    );
    assert_eq!(
        secs_until_window_for_muhurat(
            18 * 3_600 + 30 * 60,
            Some(Some((18 * 3_600 + 15 * 60, 19 * 3_600 + 15 * 60)))
        ),
        50 * 60
    );
    assert_eq!(
        secs_until_window_for_muhurat(
            muhurat_open,
            Some(Some((18 * 3_600 + 15 * 60, 19 * 3_600 + 15 * 60)))
        ),
        0
    );
    assert!(!in_after_close_window_for_muhurat(18 * 3_600, Some(None)));

    // Installed-calendar wrappers work cleanly with or without installed calendar.
    let _ = in_after_close_window_installed(regular_date, AFTER_CLOSE_DEPTH_START_SECS_IST);
    let _ = secs_until_window_installed(regular_date, 12 * 3_600);
}

#[test]
fn test_deferred_depth_pause_slices_cancel_within_one_slice() {
    let dir = temp_dir("pause-slice");
    let marks = DeferredDepth::new_for_tests();
    let seq = 42_u64 << DEFERRED_BUCKET_SHIFT;
    marks.note_shed(seq, ShedDepth::Inline);

    let cancel = AtomicBool::new(false);
    let slept_secs = Cell::new(0_u64);
    let sleep = |d: Duration| {
        assert_eq!(
            d,
            Duration::from_secs(1),
            "AFTER_CLOSE_PAUSE must be sliced into 1s cancel-checked slices"
        );
        slept_secs.set(slept_secs.get() + d.as_secs());
        if slept_secs.get() >= 2 {
            cancel.store(true, Ordering::Release);
        }
    };
    let signals = PassSignals {
        now_secs_ist: &|| AFTER_CLOSE_DEPTH_START_SECS_IST + 60,
        // Lagging QuestDB forces wait_for_run into PassStep::Pause.
        lag_growing_tables: &|| 1,
        apply_lag: &|| Some(0),
        sink_suspect: &|| false,
        disk_free_fraction: &|_| Some(0.5),
        disk_free_bytes: &|_| Some(u64::MAX),
        request_space: &|| {},
        sleep: &sleep,
        copy_decisions: &|_, _| tickvault_storage::copy_decisions::DayDecisions::default(),
    };

    let summary = run_after_close_pass(
        &mut DepthIngest::for_test(),
        &marks,
        &dir,
        &cancel,
        &signals,
    );
    assert_eq!(summary.stop, Some(PassStop::Cancelled));
    assert_eq!(
        slept_secs.get(),
        2,
        "cancel must abort a 10s pause after 2x 1s slices, not sleep all 10s"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_join_os_thread_bounded_joins_cleanly_and_bounds_stuck_thread() {
    // 1. Fast thread exits and joins cleanly -> true.
    let fast = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(15));
    });
    assert!(
        join_os_thread_bounded(fast, Duration::from_secs(2)).await,
        "fast OS thread must join cleanly within timeout"
    );

    // 2. Slow thread exceeds bounded timeout -> false promptly without hanging.
    let release = Arc::new(AtomicBool::new(false));
    let r = Arc::clone(&release);
    let slow = std::thread::spawn(move || {
        while !r.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let joined = join_os_thread_bounded(slow, Duration::from_millis(60)).await;
    release.store(true, Ordering::Release);
    assert!(
        !joined,
        "stuck OS thread must return false once bounded timeout expires"
    );
}

// ---------------------------------------------------------------------------
// Item 2: CAS mid-command & mid-audit shutdown-notify racing
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn test_await_cas_op_or_shutdown_and_notify_cas_shutdown() {
    assert_eq!(CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS, 2);
    assert_eq!(CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS, 2);
    // Calling notify_cas_shutdown with no waiters is a safe O(1) no-op.
    notify_cas_shutdown();

    // 1. Shutdown fires at 25ms while a 20s Socket 0 ack is pending -> Shutdown at 25ms.
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let s = Arc::clone(&shutdown);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        s.notify_one();
    });
    let started = tokio::time::Instant::now();
    let out = await_cas_op_or_shutdown(
        Duration::from_secs(20),
        std::future::pending::<i32>(),
        shutdown.notified(),
    )
    .await;
    assert_eq!(out, CasWaitOutcome::Shutdown);
    assert_eq!(started.elapsed(), Duration::from_millis(25));

    // 2. Fast op completes before timeout/shutdown -> Completed.
    let out_ok = await_cas_op_or_shutdown(
        Duration::from_secs(5),
        async { 7_u32 },
        std::future::pending::<()>(),
    )
    .await;
    assert_eq!(out_ok, CasWaitOutcome::Completed(7));

    // 3. Slow op without shutdown -> TimedOut at timeout.
    let started = tokio::time::Instant::now();
    let out_to = await_cas_op_or_shutdown(
        Duration::from_millis(100),
        std::future::pending::<u32>(),
        std::future::pending::<()>(),
    )
    .await;
    assert_eq!(out_to, CasWaitOutcome::TimedOut);
    assert_eq!(started.elapsed(), Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn test_persist_cas_audit_with_shutdown_notify_races_probe_and_in_flight_write() {
    let shutdown_timeout = Duration::from_secs(CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS);

    // Case A: Shutdown fires MID-probe (at 50ms of a 10s QuestDB count query).
    // Probe is cancelled immediately (db_cas_rows = -1), write gets bounded 2s,
    // times out, and spills durably at 2.05s total (well inside 5s CAS abort!).
    let sig_a = Arc::new(tokio::sync::Notify::new());
    let sa = Arc::clone(&sig_a);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        sa.notify_one();
    });
    let spill_count_a = Arc::new(AtomicUsize::new(0));
    let sca = Arc::clone(&spill_count_a);
    let started = tokio::time::Instant::now();
    let (db_rows_a, outcome_a) = persist_cas_audit_with_shutdown_notify(
        false,
        shutdown_timeout,
        sig_a.notified(),
        || async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Some(999)
        },
        sample_cas_audit_row,
        |_row| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            CasSessionAuditWriteOutcome::Persisted
        },
        move |row| {
            let sca = Arc::clone(&sca);
            async move {
                assert!(
                    !encode_cas_session_audit_ilp(&row)
                        .expect("valid ILP")
                        .is_empty()
                );
                sca.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(db_rows_a, -1);
    assert_eq!(outcome_a, CasSessionAuditWriteOutcome::Spilled);
    assert_eq!(spill_count_a.load(Ordering::SeqCst), 1);
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(50) + shutdown_timeout
    );

    // Case B: Probe succeeds (42 rows), THEN shutdown fires MID-write (at 100ms
    // of a hung 10s QuestDB ILP write). The SAME in-flight write future is
    // bounded to 2s and falls through to spill at 2.1s total (never duplicated!).
    let sig_b = Arc::new(tokio::sync::Notify::new());
    let sb = Arc::clone(&sig_b);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sb.notify_one();
    });
    let write_calls_b = Arc::new(AtomicUsize::new(0));
    let wcb = Arc::clone(&write_calls_b);
    let spill_count_b = Arc::new(AtomicUsize::new(0));
    let scb = Arc::clone(&spill_count_b);
    let started = tokio::time::Instant::now();
    let (db_rows_b, outcome_b) = persist_cas_audit_with_shutdown_notify(
        false,
        shutdown_timeout,
        sig_b.notified(),
        || async { Some(42) },
        sample_cas_audit_row,
        move |_row| {
            wcb.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                CasSessionAuditWriteOutcome::Persisted
            }
        },
        move |_row| {
            let scb = Arc::clone(&scb);
            async move {
                scb.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(db_rows_b, 42);
    assert_eq!(outcome_b, CasSessionAuditWriteOutcome::Spilled);
    assert_eq!(
        write_calls_b.load(Ordering::SeqCst),
        1,
        "must reuse the same in-flight write"
    );
    assert_eq!(spill_count_b.load(Ordering::SeqCst), 1);
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(100) + shutdown_timeout
    );

    // Case C: Shutdown fires mid-write, but the in-flight write finishes within 2s -> Persisted!
    let sig_c = Arc::new(tokio::sync::Notify::new());
    let sc = Arc::clone(&sig_c);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        sc.notify_one();
    });
    let spill_count_c = Arc::new(AtomicUsize::new(0));
    let scc = Arc::clone(&spill_count_c);
    let (db_rows_c, outcome_c) = persist_cas_audit_with_shutdown_notify(
        false,
        shutdown_timeout,
        sig_c.notified(),
        || async { Some(77) },
        sample_cas_audit_row,
        |_row| async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            CasSessionAuditWriteOutcome::Persisted
        },
        move |_row| {
            let scc = Arc::clone(&scc);
            async move {
                scc.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(db_rows_c, 77);
    assert_eq!(outcome_c, CasSessionAuditWriteOutcome::Persisted);
    assert_eq!(spill_count_c.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Item 7 + Item 1E: boot_helpers log file Result + deferred AUDIT-04 reporting
// ---------------------------------------------------------------------------

#[test]
fn test_boot_helpers_log_writer_result_and_deferred_audit04_failures() {
    let dir = temp_dir("boot-log");
    let writable = dir.join("nested").join("errors.log");
    let writable_str = writable.to_str().expect("utf8 path");
    assert!(create_log_file_writer_result_at(writable_str).is_ok());
    assert!(create_log_file_writer_at(writable_str).is_some());

    // Parent path is a regular file -> directory creation fails with Err(String).
    let blocker = dir.join("blocker_file");
    std::fs::write(&blocker, "not-a-dir").expect("write blocker");
    let impossible = blocker.join("errors.log");
    let impossible_str = impossible.to_str().expect("utf8 path");
    let err = create_log_file_writer_result_at(impossible_str).expect_err("must fail");
    assert!(
        err.contains("cannot create log directory"),
        "unexpected err: {err}"
    );
    assert!(create_log_file_writer_at(impossible_str).is_none());

    // Deferred AUDIT-04 reporting returns exact count without panicking.
    assert_eq!(log_deferred_log_appender_init_failures(&[]), 0);
    assert_eq!(
        log_deferred_log_appender_init_failures(&[
            "app_log: permission denied".to_string(),
            "errors_log: read-only fs".to_string(),
        ]),
        2
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Item 1: C1, H5, H6, H7, M8 structural regression invariants
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_lane5_structural_invariants() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let feed_stack = std::fs::read_to_string(manifest_dir.join("src/dhan_feed_stack.rs"))
        .expect("read dhan_feed_stack.rs");
    let main_rs = std::fs::read_to_string(manifest_dir.join("src/main.rs")).expect("read main.rs");
    let boot_helpers = std::fs::read_to_string(manifest_dir.join("src/boot_helpers.rs"))
        .expect("read boot_helpers.rs");

    // Source-pin preservation: exact catchup loop line untouched.
    assert!(feed_stack.contains("while rounds < WAL_CATCHUP_MAX_ROUNDS"));

    // H5: mark_depth_tracked hoisted BEFORE should_enter_wal_replay_or_catchup.
    let mark_at = feed_stack
        .find("wm.mark_depth_tracked();")
        .expect("mark_depth_tracked present");
    let replay_gate_at = feed_stack
        .find("if should_enter_wal_replay_or_catchup(")
        .expect("replay gate present");
    assert!(
        mark_at < replay_gate_at,
        "H5: mark_depth_tracked must run unconditionally before should_enter_wal_replay_or_catchup"
    );

    // H6: dialed == 0 joins drain before returning.
    let dialed_zero = feed_stack
        .split_once("if dialed == 0 {")
        .expect("dialed == 0 branch")
        .1;
    let dialed_zero_block = &dialed_zero[..dialed_zero.find("\n    }\n").expect("block end")];
    assert!(
        dialed_zero_block.contains("drain.join().await"),
        "H6: dialed == 0 must join drain before returning"
    );

    // H7: concurrent drain + CAS + deferred-depth shutdown via tokio::join!.
    assert!(feed_stack.contains("cas::shutdown_cas_scheduler_on_stop("));
    assert!(feed_stack.contains("deferred_depth_pass::shutdown_after_close_supervisor_on_stop("));

    // C1: main.rs aborts timed-out lane task instead of detaching.
    assert!(main_rs.contains("let abort_handle = handle.abort_handle();"));
    assert!(main_rs.contains("abort_handle.abort();"));

    // M8: main.rs reports deferred log appender init failures via AUDIT-04.
    assert!(main_rs.contains("log_deferred_log_appender_init_failures(&deferred_log_init_errs)"));

    // H6 (Attacker 8): boot_helpers.rs no longer carries eprintln! or O(1) EXEMPT around log file writer.
    let bh_prod = boot_helpers
        .split("#[cfg(test)]")
        .next()
        .unwrap_or(&boot_helpers);
    assert!(
        !bh_prod.contains("eprintln!("),
        "boot_helpers.rs production code must not use eprintln!"
    );
}

#[test]
fn test_observe_in_session_pages_once_and_clears_latch_out_of_session() {
    let mut ep = ClockOffsetEpisode::new();
    let high = ClockOffsetSample::Offset(2_000_000);
    // Out-of-session samples stay quiet and never latch.
    assert_eq!(
        ep.observe_in_session(100, false, high),
        ClockOffsetVerdict::Quiet
    );
    assert!(!ep.is_latched());
    // Same minute deduplicates cleanly.
    assert_eq!(
        ep.observe_in_session(100, true, high),
        ClockOffsetVerdict::SameMinute
    );
    // 5 consecutive in-session minutes above threshold trigger exactly one Page.
    let mut pages = 0usize;
    for minute in 101..=106 {
        if matches!(
            ep.observe_in_session(minute, true, high),
            ClockOffsetVerdict::Page { .. }
        ) {
            pages += 1;
        }
    }
    assert_eq!(pages, 1);
    assert!(ep.is_latched());
    // Leaving session resets latch cleanly.
    assert_eq!(
        ep.observe_in_session(107, false, high),
        ClockOffsetVerdict::Quiet
    );
    assert!(!ep.is_latched());
}

#[test]
fn test_is_clock_offset_session_at_boundaries() {
    let cal = calendar_with_holiday_and_muhurat();
    assert!(is_clock_offset_session_at(
        Some(&cal),
        ist_to_utc_secs(2026, 11, 12, 9, 0, 0)
    ));
    assert!(!is_clock_offset_session_at(
        Some(&cal),
        ist_to_utc_secs(2026, 11, 11, 10, 0, 0)
    ));
    assert!(is_clock_offset_session_at(
        Some(&cal),
        ist_to_utc_secs(2026, 11, 8, 18, 30, 0)
    ));
    assert!(!is_clock_offset_session_at(Some(&cal), i64::MAX));
}

#[test]
fn test_feed_clock_offset_episode_with_calendar_holiday_quiet() {
    let cal = calendar_with_holiday_and_muhurat();
    let mut ep = ClockOffsetEpisode::new();
    let hol = ist_to_utc_secs(2026, 11, 11, 11, 0, 0);
    for m in 0..6_i64 {
        assert_eq!(
            feed_clock_offset_episode_with_calendar(
                &mut ep,
                Some(&cal),
                hol + m * 60,
                ClockOffsetSample::Offset(3_000_000)
            ),
            ClockOffsetVerdict::Quiet
        );
    }
    assert!(!ep.is_latched());
}

#[test]
fn test_in_after_close_window_on_and_in_after_close_window_installed_boundaries() {
    let cal = calendar_with_holiday_and_muhurat();
    let muhurat_date = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
    let regular_date = NaiveDate::from_ymd_opt(2026, 11, 12).expect("date");
    assert!(!in_after_close_window_on(
        Some(&cal),
        muhurat_date,
        18 * 3_600 + 30 * 60
    ));
    assert!(in_after_close_window_on(
        Some(&cal),
        regular_date,
        AFTER_CLOSE_DEPTH_START_SECS_IST
    ));
    assert!(in_after_close_window_installed(
        regular_date,
        AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1
    ));
    assert!(!in_after_close_window_installed(regular_date, 12 * 3_600));
}

#[test]
fn test_secs_until_window_installed_and_after_close_step_on_boundaries() {
    let cal = calendar_with_holiday_and_muhurat();
    let regular_date = NaiveDate::from_ymd_opt(2026, 11, 12).expect("date");
    let wait = secs_until_window_installed(regular_date, 12 * 3_600);
    assert!(wait > 0 && wait <= 86_400);
    assert_eq!(
        secs_until_window_installed(regular_date, AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1),
        0
    );
    assert_eq!(
        after_close_step_on(
            Some(&cal),
            regular_date,
            12 * 3_600,
            0,
            Some(0),
            false,
            false,
            false
        ),
        PassStep::Stop(PassStop::BeforeWindow)
    );
}

#[test]
fn test_create_log_file_writer_result_at_and_log_deferred_log_appender_init_failures() {
    let dir = temp_dir("pubfn-boot-log");
    let path = dir.join("app.log");
    assert!(create_log_file_writer_result_at(path.to_str().expect("utf8")).is_ok());
    assert_eq!(
        log_deferred_log_appender_init_failures(&["errors_log: eperm".to_string()]),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}
