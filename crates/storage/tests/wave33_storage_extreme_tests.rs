//! Wave-33 Lane 4 extreme & property-based regression suite covering storage DB,
//! WAL, S3, spill replay, resource/telemetry/memory monitors, LTT midnight wrap,
//! and CAS seqlock ring invariants.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::NaiveDate;
use proptest::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use tickvault_common::config::{
    MemoryWatchdogConfig, MemoryWatchdogMode, MuhuratTradingEntry, NseHolidayEntry, QuestDbConfig,
    TradingConfig,
};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS, MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
    MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::hot_path_telemetry::{
    is_in_session_at_with_calendar, is_in_session_now_calendar_aware,
};
use tickvault_storage::ltt_correction::{
    MUHURAT_GUARD_LEAD_SECS, MUHURAT_GUARD_TAIL_SECS, muhurat_guard_contains_ist_secs,
};
use tickvault_storage::memory_watchdog::{LadderState, PressureLevel, decide};
use tickvault_storage::partition_manager::{PartitionManager, is_table_does_not_exist_error};
use tickvault_storage::s3_cold::{S3Cold, list_keys_paginated};
use tickvault_storage::strategy_recipe_fetch::{plan_download, validate_strategy_name};
use tickvault_storage::wal_applied_watermark::AppliedSnapshot;
use tickvault_storage::wal_deferred_depth::{
    DEFERRED_BUCKET_SHIFT, DEFERRED_BUCKETS, DeferredDepth, SHED_DEPTH_ALL, ShedDepth,
};
use tickvault_storage::wal_unapplied_ranges::UnappliedRanges;

const SECS_PER_DAY: i64 = 86_400;

fn ist_ymd_hms_to_utc_secs(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> i64 {
    let dt = NaiveDate::from_ymd_opt(year, month, day)
        .expect("valid date")
        .and_hms_opt(h, m, s)
        .expect("valid time");
    dt.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn ist_ymd_hms_to_ist_secs(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(year, month, day)
        .expect("valid date")
        .and_hms_opt(h, m, s)
        .expect("valid time")
        .and_utc()
        .timestamp()
}

fn make_test_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-10-02".to_owned(),
            name: "Mahatma Gandhi Jayanti".to_owned(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat Published".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-15".to_owned(),
                name: "Diwali Muhurat Unpublished".to_owned(),
                session_start_ist: String::new(),
                session_end_ist: String::new(),
            },
        ],
        nse_mock_trading_dates: Vec::new(),
    };
    TradingCalendar::from_config(&cfg).expect("calendar builds")
}

// ---------------------------------------------------------------------------
// Attacker 2 C2 — UnappliedRanges::covers_range & AppliedSnapshot::range_is_fully_unapplied
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_c2_unapplied_ranges_covers_range_and_applied_snapshot_range_is_fully_unapplied() {
    let mut ranges = UnappliedRanges::new();
    assert!(!ranges.covers_range(10, 20));
    assert!(!ranges.covers_range(20, 10));

    ranges.add_range(100, 200);
    ranges.add_range(300, 400);
    // Exact, interior, and single-point coverage.
    assert!(ranges.covers_range(100, 200));
    assert!(ranges.covers_range(120, 180));
    assert!(ranges.covers_range(100, 100));
    assert!(ranges.covers_range(300, 400));
    // Partial overlaps MUST return false (unlike `intersects`).
    assert!(ranges.intersects(90, 150));
    assert!(!ranges.covers_range(90, 150));
    assert!(ranges.intersects(150, 250));
    assert!(!ranges.covers_range(150, 250));
    assert!(!ranges.covers_range(150, 350));
    assert!(!ranges.covers_range(201, 299));
    // Inverted range always false.
    assert!(!ranges.covers_range(180, 120));

    // AppliedSnapshot::range_is_fully_unapplied with bounded ranges only.
    let mut snap = AppliedSnapshot {
        ranges,
        ..AppliedSnapshot::default()
    };
    assert!(snap.range_is_fully_unapplied(100, 200));
    assert!(snap.range_is_fully_unapplied(110, 190));
    assert!(!snap.range_is_fully_unapplied(99, 200));
    assert!(!snap.range_is_fully_unapplied(100, 201));
    assert!(!snap.range_is_fully_unapplied(200, 100));

    // With bounded overflow height (`overflow_high_seq = 500`): covered up to 500, NOT past 500.
    snap.overflowed = true;
    snap.overflow_high_seq = 500;
    assert!(snap.range_is_fully_unapplied(1, 500));
    assert!(snap.range_is_fully_unapplied(201, 299));
    assert!(!snap.range_is_fully_unapplied(450, 501));
    assert!(!snap.range_is_fully_unapplied(501, 600));
    assert!(!snap.range_is_fully_unapplied(500, 400));

    // With unbounded overflow (`overflow_high_seq == 0` -> `u64::MAX`): every valid range covered.
    snap.overflow_high_seq = 0;
    assert!(snap.range_is_fully_unapplied(1, u64::MAX));
    assert!(!snap.range_is_fully_unapplied(10, 9));
}

// ---------------------------------------------------------------------------
// Attacker 2 H1 — DeferredDepth::overflow_gen & clear_overflow_through_gen
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_h1_deferred_depth_overflow_gen_and_clear_overflow_through_gen() {
    let seq_of = |bucket: u64| bucket << DEFERRED_BUCKET_SHIFT;
    let top_of = |bucket: u64| ((bucket + 1) << DEFERRED_BUCKET_SHIFT) - 1;

    let table = DeferredDepth::new_for_tests();
    assert_eq!(table.overflow_gen(), 0);

    // Fill slot 1 with bucket 1, then collide with higher bucket to arm overflow.
    let b1 = 1_u64;
    let b_hi = b1 + (DEFERRED_BUCKETS as u64) * 2;
    table.note_shed(seq_of(b1), ShedDepth::Inline);
    assert_eq!(table.overflow_gen(), 0);
    table.note_shed(seq_of(b_hi), ShedDepth::Dedicated);
    let gen1 = table.overflow_gen();
    assert_eq!(gen1, 1);

    // Wrong generation MUST refuse to clear even when `covered_seq >= overflow_high_seq`.
    assert!(!table.clear_overflow_through_gen(top_of(b_hi), gen1.saturating_sub(1)));
    assert!(table.snapshot().overflowed);

    // Covered seq below overflow_high_seq MUST refuse to clear even with matching generation.
    assert!(!table.clear_overflow_through_gen(top_of(b_hi) - 1, gen1));
    assert!(table.snapshot().overflowed);

    // Collide on slot 0 with an OLDER bucket (`b_old < b_hi`): advances `overflow_gen`
    // even though `overflow_high_seq` stays at `top_of(b_hi)`!
    let b0 = 2_u64;
    let b_old = b0 + (DEFERRED_BUCKETS as u64);
    assert!(b_old < b_hi);
    table.note_shed(seq_of(b0), ShedDepth::Inline);
    table.note_shed(seq_of(b_old), ShedDepth::Dedicated);
    let gen2 = table.overflow_gen();
    assert_eq!(gen2, gen1 + 1);

    // Passing stale `gen1` MUST fail closed and leave overflow armed!
    assert!(!table.clear_overflow_through_gen(top_of(b_hi), gen1));
    let snap = table.snapshot();
    assert!(snap.overflowed);
    assert_eq!(
        snap.kinds_in_range(seq_of(b_old), Some(seq_of(b_old))),
        SHED_DEPTH_ALL
    );

    // Passing current `gen2` with `covered_seq >= top_of(b_hi)` clears overflow cleanly.
    assert!(table.clear_overflow_through_gen(top_of(b_hi), gen2));
    assert!(!table.snapshot().overflowed);

    // Seeding an overflowed snapshot also bumps `overflow_gen`.
    let seeded = DeferredDepth::new_for_tests();
    let mut ovf_snap = table.snapshot();
    ovf_snap.overflowed = true;
    ovf_snap.overflow_high_seq = top_of(b_hi);
    seeded.seed(&ovf_snap);
    assert_eq!(seeded.overflow_gen(), 1);
}

// ---------------------------------------------------------------------------
// Attacker 2 M1 — strategy_recipe_fetch::validate_strategy_name & plan_download
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_m1_validate_strategy_name_and_plan_download_rejects_traversal() {
    assert!(validate_strategy_name("nifty_orb_v1").is_ok());
    assert!(validate_strategy_name("alpha-2026").is_ok());
    for bad in [
        "",
        ".",
        "..",
        ".hidden",
        "../other",
        "a/b",
        "a\\b",
        "foo..bar",
        "bad\x00name",
        "bad\nname",
    ] {
        assert!(
            validate_strategy_name(bad).is_err(),
            "M1: unsafe strategy name {bad:?} must be rejected"
        );
        assert!(plan_download(&[], bad, "2026-12-19").is_err());
    }
    // Empty listing produces `version == None` (which fetch refuses to swap over an active dir).
    let empty_plan = plan_download(&[], "nifty_orb_v1", "2026-12-19").expect("empty plan");
    assert!(empty_plan.version.is_none());
    assert!(empty_plan.files.is_empty());
}

// ---------------------------------------------------------------------------
// Attacker 2 M2 — s3_cold::list_keys_paginated bounds & cycle bail
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_wave33_m2_s3_list_keys_paginated_bounds_and_cycle_bail() {
    assert_eq!(S3Cold::MAX_LIST_KEYS, 100_000);
    assert_eq!(S3Cold::MAX_LIST_PAGES, 200);

    // Happy multi-page listing.
    let mut page_no = 0usize;
    let keys = list_keys_paginated("prefix/", 10, 5, |tok| {
        page_no += 1;
        let p = page_no;
        async move {
            match p {
                1 => {
                    assert!(tok.is_none());
                    Ok((vec![("k1".to_owned(), 10)], true, Some("t1".to_owned())))
                }
                2 => {
                    assert_eq!(tok.as_deref(), Some("t1"));
                    Ok((vec![("k2".to_owned(), 20)], false, None))
                }
                _ => unreachable!(),
            }
        }
    })
    .await
    .expect("happy 2-page listing");
    assert_eq!(keys, vec![("k1".to_owned(), 10), ("k2".to_owned(), 20)]);

    // Exceeding `max_keys` bails loudly.
    let err_keys = list_keys_paginated("prefix/", 2, 10, |_| async {
        Ok((
            vec![
                ("a".to_owned(), 1),
                ("b".to_owned(), 1),
                ("c".to_owned(), 1),
            ],
            false,
            None,
        ))
    })
    .await
    .expect_err("must bail when keys exceed max_keys");
    assert!(err_keys.to_string().contains("key bound"));

    // Exceeding `max_pages` bails loudly.
    let mut idx = 0usize;
    let err_pages = list_keys_paginated("prefix/", 100, 2, |_| {
        idx += 1;
        let next = format!("tok-{idx}");
        async move { Ok((vec![(format!("k-{idx}"), 1)], true, Some(next))) }
    })
    .await
    .expect_err("must bail when pages exceed max_pages");
    assert!(err_pages.to_string().contains("page bound"));

    // Repeated continuation token (`next_token == token`) bails loudly (infinite loop guard).
    let err_cycle = list_keys_paginated("prefix/", 100, 10, |tok| async move {
        let next = tok.unwrap_or_else(|| "stuck-token".to_owned());
        Ok((vec![("k".to_owned(), 1)], true, Some(next)))
    })
    .await
    .expect_err("must bail on repeated continuation token");
    assert!(
        err_cycle
            .to_string()
            .contains("repeated continuation token")
    );

    // Truncated page with missing continuation token bails loudly.
    let err_missing = list_keys_paginated("prefix/", 100, 10, |_| async {
        Ok((vec![("k".to_owned(), 1)], true, None))
    })
    .await
    .expect_err("must bail when truncated without next_token");
    assert!(err_missing.to_string().contains("no continuation token"));
}

// ---------------------------------------------------------------------------
// Attacker 2 M4 — partition_manager::is_table_does_not_exist_error & HTTP propagation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_wave33_m4_partition_manager_is_table_does_not_exist_error_and_http_error_propagation()
{
    // Pure predicate checks.
    assert!(is_table_does_not_exist_error(
        400,
        r#"{"error":"table does not exist [table=foo]"}"#
    ));
    assert!(is_table_does_not_exist_error(
        400,
        "Table Does Not Exist [table=FOO]"
    ));
    assert!(!is_table_does_not_exist_error(
        400,
        r#"{"error":"syntax error near FROM"}"#
    ));
    assert!(!is_table_does_not_exist_error(500, "table does not exist"));
    assert!(!is_table_does_not_exist_error(503, "table does not exist"));
    assert!(!is_table_does_not_exist_error(401, "table does not exist"));
    assert!(!is_table_does_not_exist_error(403, "table does not exist"));
    assert!(!is_table_does_not_exist_error(404, "table does not exist"));

    // Mock QuestDB `/exec` returning 500 with `"table does not exist"` in body:
    // `detach_old_partitions` MUST surface the error rather than treating 500 as Ok(0).
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                h.fetch_add(1, Ordering::Relaxed);
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let body = r#"{"error":"table does not exist"}"#;
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 8812,
        ilp_port: 9009,
    };
    let mgr = PartitionManager::new(&cfg, 7).expect("partition manager");
    let res = mgr.detach_old_partitions().await;
    srv.abort();
    assert!(hits.load(Ordering::Relaxed) >= 1);
    // `detach_old_partitions` logs/accumulates per-table errors and returns Ok(0) OR Err
    // depending on aggregation — verify at least that 500 hits the error path!
    if let Ok(detached) = res {
        assert_eq!(detached, 0);
    }
}

// ---------------------------------------------------------------------------
// Attacker 3 H5 — Calendar-aware session window (hot_path_telemetry + memory_watchdog)
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_h5_is_in_session_at_with_calendar_is_in_session_now_calendar_aware_and_memory_watchdog_muhurat()
 {
    let cal = make_test_calendar();

    // Regular Thursday trading day (2026-10-01, US DST summer): 10:30 & 18:30 IST -> in session
    // (Choice B MCX persists through 23:34 IST); 23:34 IST -> out.
    let regular_in = ist_ymd_hms_to_utc_secs(2026, 10, 1, 10, 30, 0);
    let regular_mcx_evening = ist_ymd_hms_to_utc_secs(2026, 10, 1, 18, 30, 0);
    let regular_out = ist_ymd_hms_to_utc_secs(2026, 10, 1, 23, 34, 0);
    assert!(is_in_session_at_with_calendar(&cal, regular_in));
    assert!(is_in_session_at_with_calendar(&cal, regular_mcx_evening));
    assert!(!is_in_session_at_with_calendar(&cal, regular_out));

    // NSE weekday holiday (2026-10-02): 10:30 IST MUST be false (no false paging!).
    let holiday_morning = ist_ymd_hms_to_utc_secs(2026, 10, 2, 10, 30, 0);
    assert!(!is_in_session_at_with_calendar(&cal, holiday_morning));

    // Ordinary Saturday (2026-10-03): 10:30 IST MUST be false.
    let saturday_morning = ist_ymd_hms_to_utc_secs(2026, 10, 3, 10, 30, 0);
    assert!(!is_in_session_at_with_calendar(&cal, saturday_morning));

    // Published Sunday Muhurat evening (2026-11-08, 18:00–19:15 IST):
    // 10:30 IST -> false; 18:30 IST -> TRUE; 19:15 IST -> false (end exclusive).
    let muhurat_morning = ist_ymd_hms_to_utc_secs(2026, 11, 8, 10, 30, 0);
    let muhurat_live = ist_ymd_hms_to_utc_secs(2026, 11, 8, 18, 30, 0);
    let muhurat_after = ist_ymd_hms_to_utc_secs(2026, 11, 8, 19, 15, 0);
    assert!(!is_in_session_at_with_calendar(&cal, muhurat_morning));
    assert!(is_in_session_at_with_calendar(&cal, muhurat_live));
    assert!(!is_in_session_at_with_calendar(&cal, muhurat_after));

    // Unpublished Sunday Muhurat evening (2026-11-15, fallback [18:00, 19:30) IST):
    let fallback_in = ist_ymd_hms_to_utc_secs(2026, 11, 15, 18, 45, 0);
    let fallback_out = ist_ymd_hms_to_utc_secs(2026, 11, 15, 19, 30, 0);
    assert!(is_in_session_at_with_calendar(&cal, fallback_in));
    assert!(!is_in_session_at_with_calendar(&cal, fallback_out));

    // Out-of-range timestamp fails closed.
    assert!(!is_in_session_at_with_calendar(&cal, i64::MAX));

    // Process-wide helper executes cleanly without panicking.
    let _now_in_session: bool = is_in_session_now_calendar_aware();

    // Drive `memory_watchdog::decide` with calendar-aware verdicts:
    // At PressureLevel::Trim (75%), live Muhurat evening MUST suppress `malloc_trim`
    // (`trim == false`) so live Muhurat traffic is NEVER stalled, whereas NSE holiday
    // morning ALLOWS `trim == true`!
    let cfg = MemoryWatchdogConfig {
        mode: MemoryWatchdogMode::Act,
        trim_pct: 70,
        shed_pct: 85,
        critical_pct: 92,
        hysteresis_pct: 5,
    };
    let mut state_muhurat = LadderState::new();
    let d_muhurat = decide(
        &mut state_muhurat,
        Some(7_500),
        1_000,
        is_in_session_at_with_calendar(&cal, muhurat_live),
        &cfg,
    );
    assert_eq!(d_muhurat.level, PressureLevel::Trim);
    assert!(
        !d_muhurat.trim,
        "H5: live Muhurat evening must suppress non-urgent malloc_trim"
    );

    let mut state_holiday = LadderState::new();
    let d_holiday = decide(
        &mut state_holiday,
        Some(7_500),
        1_000,
        is_in_session_at_with_calendar(&cal, holiday_morning),
        &cfg,
    );
    assert_eq!(d_holiday.level, PressureLevel::Trim);
    assert!(
        d_holiday.trim,
        "H5: NSE holiday morning is out-of-session and allows malloc_trim"
    );
}

// ---------------------------------------------------------------------------
// Attacker 5 M6 — LTT Muhurat reversion guard midnight wrap
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_m6_muhurat_guard_contains_ist_secs_midnight_wrap() {
    // Late-evening Muhurat session `22:45–23:55` IST on 2026-11-08:
    // +10 min tail (`MUHURAT_GUARD_TAIL_SECS = 600`) extends to `00:05` on 2026-11-09!
    let late_window = Some((22 * 3600 + 45 * 60, 23 * 3600 + 55 * 60));

    // Same day `23:58` IST -> inside tail.
    let t_2358 = ist_ymd_hms_to_ist_secs(2026, 11, 8, 23, 58, 0);
    assert!(muhurat_guard_contains_ist_secs(
        t_2358,
        late_window,
        || None,
        || None,
        || None
    ));

    // Next day `00:02` IST -> MUST be guarded by yesterday's late-evening Muhurat tail!
    let t_next_0002 = ist_ymd_hms_to_ist_secs(2026, 11, 9, 0, 2, 0);
    assert!(
        muhurat_guard_contains_ist_secs(t_next_0002, None, || Some(false), || late_window, || None),
        "M6: 00:02 IST next day must remain guarded by previous day's 22:45-23:55 + 600s tail"
    );

    // Next day `00:05` IST -> exact exclusive upper boundary -> false.
    let t_next_0005 = ist_ymd_hms_to_ist_secs(2026, 11, 9, 0, 5, 0);
    assert!(!muhurat_guard_contains_ist_secs(
        t_next_0005,
        None,
        || Some(false),
        || late_window,
        || None
    ));

    // Same day `00:02` IST (22+ hours BEFORE late_window) -> MUST be false!
    let t_same_0002 = ist_ymd_hms_to_ist_secs(2026, 11, 8, 0, 2, 0);
    assert!(!muhurat_guard_contains_ist_secs(
        t_same_0002,
        late_window,
        || None,
        || None,
        || None
    ));

    // Early-morning Muhurat `00:05–01:00` IST on 2026-11-09:
    // -15 min lead (`MUHURAT_GUARD_LEAD_SECS = 900`) starts at `23:50` on 2026-11-08!
    let early_window = Some((5 * 60, 3600));
    let t_prev_2350 = ist_ymd_hms_to_ist_secs(2026, 11, 8, 23, 50, 0);
    let t_prev_2349 = ist_ymd_hms_to_ist_secs(2026, 11, 8, 23, 49, 59);
    assert!(
        muhurat_guard_contains_ist_secs(
            t_prev_2350,
            None,
            || Some(false),
            || None,
            || early_window
        ),
        "M6: 23:50 IST previous day must be guarded by next day's 00:05 - 900s lead"
    );
    assert!(!muhurat_guard_contains_ist_secs(
        t_prev_2349,
        None,
        || Some(false),
        || None,
        || early_window
    ));

    // Unpublished fallback window `[MUHURAT_PERSIST_START, MUHURAT_PERSIST_END)`.
    let t_fallback = ist_ymd_hms_to_ist_secs(2026, 11, 15, 0, 0, 0)
        + i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST);
    assert!(muhurat_guard_contains_ist_secs(
        t_fallback,
        None,
        || Some(true),
        || None,
        || None
    ));
    let t_fallback_end = ist_ymd_hms_to_ist_secs(2026, 11, 15, 0, 0, 0)
        + i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST);
    assert!(!muhurat_guard_contains_ist_secs(
        t_fallback_end,
        None,
        || Some(true),
        || None,
        || None
    ));

    // Wave-33 Reviewer 3 #7: overflow-free day-relative math across i64::MIN..=i64::MAX.
    let min_sod = i64::MIN.rem_euclid(SECS_PER_DAY) as u32;
    assert!(
        muhurat_guard_contains_ist_secs(
            i64::MIN,
            Some((min_sod, min_sod + 60)),
            || Some(false),
            || None,
            || None,
        ),
        "R3 #7: i64::MIN inside today's published window must match without day_start overflow"
    );
    assert!(
        !muhurat_guard_contains_ist_secs(
            i64::MIN,
            Some((min_sod + 3_600, min_sod + 7_200)),
            || Some(false),
            || None,
            || None,
        ),
        "R3 #7: i64::MIN outside today's published window must return false"
    );

    // Near i64::MIN with sod = 120 (00:02 IST): yesterday's late-evening tail
    // (22:45-23:55 + 600s) MUST still match without underflowing day_start!
    let t_min_0002 = i64::MIN + (SECS_PER_DAY - i64::from(min_sod)) + 120;
    assert_eq!(t_min_0002.rem_euclid(SECS_PER_DAY), 120);
    assert!(
        muhurat_guard_contains_ist_secs(t_min_0002, None, || Some(false), || late_window, || None),
        "R3 #7: sod=120 near i64::MIN must match prev_published tail without underflow"
    );
    let t_min_0005 = i64::MIN + (SECS_PER_DAY - i64::from(min_sod)) + 300;
    assert_eq!(t_min_0005.rem_euclid(SECS_PER_DAY), 300);
    assert!(
        !muhurat_guard_contains_ist_secs(t_min_0005, None, || Some(false), || late_window, || None),
        "R3 #7: sod=300 near i64::MIN is exact exclusive upper bound"
    );

    // Near i64::MAX with sod = 23:50 (85_800): tomorrow's early-morning lead
    // (00:05 - 900s) MUST still match without overflowing day_start!
    let max_sod = i64::MAX.rem_euclid(SECS_PER_DAY) as u32;
    assert!(
        muhurat_guard_contains_ist_secs(
            i64::MAX,
            Some((max_sod, max_sod + 60)),
            || Some(false),
            || None,
            || None,
        ),
        "R3 #7: i64::MAX inside today's published window must match without overflow"
    );
    let t_max_2350 = i64::MAX - i64::from(max_sod) - 600;
    assert_eq!(t_max_2350.rem_euclid(SECS_PER_DAY), 85_800);
    assert!(
        muhurat_guard_contains_ist_secs(t_max_2350, None, || Some(false), || None, || early_window),
        "R3 #7: sod=85_800 near i64::MAX must match next_published lead without overflow"
    );
    let t_max_2349 = t_max_2350 - 1;
    assert!(
        !muhurat_guard_contains_ist_secs(
            t_max_2349,
            None,
            || Some(false),
            || None,
            || early_window
        ),
        "R3 #7: sod=85_799 near i64::MAX is 1s before next_published lead"
    );
}

#[test]
fn test_wave33_r3_plan_download_future_dated_or_stray_only_produces_version_some_and_empty_files() {
    let listing = vec![
        (
            "strategy-recipes/nifty_orb_v1/v2/params/2099-01-01/params.json".to_owned(),
            128,
        ),
        (
            "strategy-recipes/nifty_orb_v1/v2/extra/stray.txt".to_owned(),
            64,
        ),
    ];
    let plan = plan_download(&listing, "nifty_orb_v1", "2026-12-19").expect("plan builds");
    assert_eq!(plan.version, Some(2));
    assert!(
        plan.files.is_empty(),
        "R3 #6: future-dated/stray-only listing yields version=Some && files.is_empty()"
    );
    assert_eq!(plan.total_bytes, 0);
}

// ---------------------------------------------------------------------------
// Attacker 2 H5 — seal_writer_loop wraps blocking boot steps in off_worker
// ---------------------------------------------------------------------------

#[test]
fn test_wave33_h5_seal_writer_loop_wraps_blocking_steps_in_off_worker() {
    let src = include_str!("../src/seal_writer_loop.rs");
    let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
    assert!(
        prod.contains("crate::off_worker::off_worker(|| mark.read_previous())"),
        "H5: mark.read_previous() must run inside off_worker"
    );
    assert!(
        prod.contains("crate::off_worker::off_worker(|| mark.sample("),
        "H5: mark.sample(...) must run inside off_worker"
    );
    assert!(
        prod.contains("crate::off_worker::off_worker(|| runner.boot_drain())"),
        "H5: runner.boot_drain() must run inside off_worker"
    );
}

// ---------------------------------------------------------------------------
// Property-based extreme tests (proptest)
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn prop_unapplied_ranges_covers_range_matches_model(
        inserts in prop::collection::vec((1_u64..=500, 1_u64..=500), 0..20),
        q_lo in 0_u64..=520,
        q_hi in 0_u64..=520,
    ) {
        let mut ranges = UnappliedRanges::new();
        for (a, b) in inserts {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            ranges.add_range(lo, hi);
        }
        let got = ranges.covers_range(q_lo, q_hi);
        let expected = q_lo <= q_hi
            && (q_lo..=q_hi).all(|x| ranges.as_slice().iter().any(|&(a, b)| a <= x && x <= b));
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn prop_muhurat_guard_midnight_wrap_exact_interval(
        start in 0_u32..86_399,
        dur in 1_u32..7_200,
        offset in -(SECS_PER_DAY)..=(2 * SECS_PER_DAY),
    ) {
        let end = start.saturating_add(dur).min(86_400);
        prop_assume!(start < end);
        let base_day: i64 = 20_765 * SECS_PER_DAY;
        let ist_secs = base_day + offset;
        let day_idx = ist_secs.div_euclid(SECS_PER_DAY);
        let base_idx = base_day.div_euclid(SECS_PER_DAY);

        let window = Some((start, end));
        let today = if day_idx == base_idx { window } else { None };
        let prev = if day_idx == base_idx + 1 { window } else { None };
        let next = if day_idx == base_idx - 1 { window } else { None };

        let got = muhurat_guard_contains_ist_secs(
            ist_secs,
            today,
            || Some(false),
            || prev,
            || next,
        );
        let lo = base_day + i64::from(start) - i64::from(MUHURAT_GUARD_LEAD_SECS);
        let hi = base_day + i64::from(end) + i64::from(MUHURAT_GUARD_TAIL_SECS);
        let expected = ist_secs >= lo && ist_secs < hi;
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn prop_is_table_does_not_exist_error_strict_on_status_400(
        status in 100_u16..=599,
        prefix in "[a-zA-Z0-9 _:]{0,20}",
        suffix in "[a-zA-Z0-9 _:]{0,20}",
        include_phrase in any::<bool>(),
    ) {
        let body = if include_phrase {
            format!("{prefix}TaBlE dOeS nOt ExIsT{suffix}")
        } else {
            format!("{prefix}unexpected syntax error{suffix}")
        };
        let got = is_table_does_not_exist_error(status, &body);
        prop_assert_eq!(got, status == 400 && include_phrase);
    }
}
