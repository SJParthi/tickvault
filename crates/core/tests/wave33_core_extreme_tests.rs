//! Wave-33 Lane 2 comprehensive extreme + property tests covering all 9 core fixes:
//!
//! 1. `pool_supervisor.rs`: biased `select!` polls `ticker.tick()` BEFORE `socket.recv()`
//!    and `FrameSilenceGate::in_window` wires Muhurat evening sessions.
//! 2. `audit_drop_latch.rs`: static literal `metrics::counter!` arms + edge-latch transitions.
//! 3. `silent_swap.rs`: generation-tagged ABA protection, `PHASE_CLEARING` `holds() == false`,
//!    bounded contention handling, and multi-threaded stress.
//! 4. `silence_calendar.rs` + watchdogs: single-`AtomicU64` packed Muhurat window + holiday/
//!    weekend suppression + IST midnight rollover + calendar-aware `is_trading_session_now()`.
//! 5. `subscription_builder.rs`: depth-200 JSON builder without `.expect(`.
//! 6. `instance_lock.rs`: pre-Put `acquired_mono` TTL fence accuracy & `INSTANCE_LOCK_FAST_RETRY_SECS`.
//! 7. `truedata_json.rs` + `truedata.rs`: strict `JsonArrayIter` comma state + `decode_touchline_row`
//!    completeness check + `check_seq` negative `SeqCheck::Invalid` and `i64` cross-zero deltas.
//! 8. `dhan_token_publisher.rs` + `auth/types.rs`: serialized SSM publishes with superseded-skip
//!    + `Zeroizing<String>` payload + `(now_ist, now_ist + 48h]` `expiryTime` validation.
//! 9. `summary_writer.rs` + `service.rs`: O(48) direct IST-hour discovery, 64 KiB Telegram response
//!    body cap, `without_url()` token-safe reqwest error sanitization, and lazy coalescer formatting.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{FixedOffset, TimeZone, Utc};
use proptest::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use zeroize::Zeroizing;

use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;

use tickvault_core::auth::dhan_token_publisher::publish_serialized_with;
use tickvault_core::auth::types::{DhanGenerateTokenResponse, TokenState};
use tickvault_core::instance_lock::{
    HeartbeatExit, INSTANCE_LOCK_FAST_RETRY_SECS, INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS,
    INSTANCE_LOCK_TTL_SECS, spawn_instance_lock_heartbeat_from,
};
use tickvault_core::notification::coalescer::{
    CoalesceDecision, CoalescerConfig, MAX_SAMPLES_PER_BUCKET, TelegramCoalescer,
};
use tickvault_core::notification::events::Severity;
use tickvault_core::notification::service::{
    MAX_TELEGRAM_RESPONSE_BYTES, read_telegram_response_bounded, sanitize_telegram_reqwest_error,
};
use tickvault_core::notification::summary_writer::{
    DISCOVER_PROBE_HOURS, SUMMARY_FILENAME, SummaryWriterConfig, discover_jsonl_files_at,
    is_valid_errors_jsonl_filename, regenerate_summary,
};
use tickvault_core::parser::truedata::{SeqCheck, TD_SEQ_RESEED_CEILING, check_seq};
use tickvault_core::parser::truedata_json::{JsonArrayIter, decode_touchline_row};
use tickvault_core::websocket::audit_drop_latch::{DropLatch, increment_audit_dropped_counter};
use tickvault_core::websocket::pool_supervisor::{
    CONFIRMED_SILENCE_CLOSE_SECS_OF_DAY_IST, CONTINUOUS_SESSION_CLOSE_SECS_OF_DAY_IST,
    CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST, FrameSilenceGate,
};
use tickvault_core::websocket::silence_calendar::{
    NON_TRADING_DAY_SECS_OF_DAY_IST, SessionClock, in_session_or_muhurat, session_clock_at,
    session_clock_now,
};
use tickvault_core::websocket::silent_swap::{SilentSwapRegister, pack};
use tickvault_core::websocket::subscription_builder::{
    build_two_hundred_depth_subscription_message, build_two_hundred_depth_unsubscription_message,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonicalize repo root")
}

fn read_prod_source(rel: &str) -> String {
    let raw = fs::read_to_string(repo_root().join(rel)).expect("read source file");
    let marker = concat!("#[cfg(", "test)]");
    raw.split(marker).next().unwrap_or(&raw).to_string()
}

fn ist_offset() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("IST offset")
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("tv-wave33-{tag}-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---------------------------------------------------------------------------
// Fix 1 — pool_supervisor.rs: biased ticker priority & Muhurat FrameSilenceGate
// ---------------------------------------------------------------------------

#[test]
fn fix1_drain_biased_select_polls_ticker_before_socket_recv() {
    let prod = read_prod_source("crates/core/src/websocket/pool_supervisor.rs");
    let drain = prod
        .split("async fn drain<S, K>")
        .nth(1)
        .expect("drain function must exist");
    assert!(
        drain.contains("MissedTickBehavior::Delay"),
        "drain ticker must stay MissedTickBehavior::Delay so prioritizing ticker cannot burst"
    );
    let select_pos = drain
        .find("tokio::select! {\n            biased;")
        .expect("drain must use biased tokio::select!");
    let select_body = &drain[select_pos..];
    let ping_pos = select_body
        .find("if pending_ping.is_some() =>")
        .expect("pending_ping arm must exist");
    let ticker_pos = select_body
        .find("_ = ticker.tick() =>")
        .expect("ticker.tick() arm must exist");
    let recv_pos = select_body
        .find("event = socket.recv() =>")
        .expect("socket.recv() arm must exist");

    assert!(
        ping_pos < ticker_pos && ticker_pos < recv_pos,
        "drain biased select! MUST poll pending_ping < ticker.tick() < socket.recv() \
         so 09:15 bursts never starve keepalives/watchdogs/ghost-unsub/805 probes \
         (ping={ping_pos}, ticker={ticker_pos}, recv={recv_pos})"
    );
}

#[test]
fn fix1_frame_silence_gate_in_window_handles_muhurat_and_regular_bounds() {
    let open = CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST;
    let close = CONTINUOUS_SESSION_CLOSE_SECS_OF_DAY_IST;
    let confirmed_close = CONFIRMED_SILENCE_CLOSE_SECS_OF_DAY_IST;
    let muhurat = Some((18 * 3600, 19 * 3600 + 15 * 60));

    assert_eq!(
        SessionClock::ZERO.secs_of_day,
        NON_TRADING_DAY_SECS_OF_DAY_IST
    );
    assert_eq!(SessionClock::ZERO.muhurat_window, None);

    // AlwaysOn / Off ignore clock and Muhurat windows.
    assert!(FrameSilenceGate::AlwaysOn.in_window(0, close, None));
    assert!(!FrameSilenceGate::Off.in_window(open, close, muhurat));

    // Regular continuous session boundaries.
    assert!(!FrameSilenceGate::ContinuousSessionIst.is_open_at(open - 1));
    assert!(FrameSilenceGate::ContinuousSessionIst.is_open_at(open));
    assert!(FrameSilenceGate::ContinuousSessionIst.is_open_at(close - 1));
    assert!(!FrameSilenceGate::ContinuousSessionIst.is_open_at(close));

    // Confirmed window boundaries.
    assert!(FrameSilenceGate::ContinuousSessionIst.confirmed_window_open_at(confirmed_close - 1));
    assert!(!FrameSilenceGate::ContinuousSessionIst.confirmed_window_open_at(confirmed_close));

    // Muhurat evening session boundaries (end-exclusive) on BOTH continuous & confirmed checks.
    assert!(!FrameSilenceGate::ContinuousSessionIst.in_window(18 * 3600 - 1, close, muhurat));
    assert!(FrameSilenceGate::ContinuousSessionIst.in_window(18 * 3600, close, muhurat));
    assert!(FrameSilenceGate::ContinuousSessionIst.in_window(
        18 * 3600 + 30 * 60,
        confirmed_close,
        muhurat
    ));
    assert!(FrameSilenceGate::ContinuousSessionIst.in_window(
        19 * 3600 + 15 * 60 - 1,
        close,
        muhurat
    ));
    assert!(!FrameSilenceGate::ContinuousSessionIst.in_window(19 * 3600 + 15 * 60, close, muhurat));

    // Inverted/empty Muhurat window stays closed.
    assert!(!in_session_or_muhurat(
        18 * 3600 + 60,
        open,
        close,
        Some((19 * 3600, 18 * 3600))
    ));
    assert!(!in_session_or_muhurat(
        18 * 3600,
        open,
        close,
        Some((18 * 3600, 18 * 3600))
    ));
}

// ---------------------------------------------------------------------------
// Fix 2 — audit_drop_latch.rs: static literal counter arms & latch transitions
// ---------------------------------------------------------------------------

#[test]
fn fix2_audit_drop_latch_static_arms_and_multi_episode_edges() {
    let prod = read_prod_source("crates/core/src/websocket/audit_drop_latch.rs");
    assert!(
        !prod.contains("\"reason\" => metric_reason"),
        "production audit_drop_latch must never pass runtime variable to metrics::counter! label"
    );

    for reason in [
        "live_feed_lifecycle",
        "subscription_change",
        "live_feed_forward",
        "full",
        "closed",
        "unexpected_reason_bucket",
    ] {
        increment_audit_dropped_counter(reason);
    }

    let latch = DropLatch::new();
    assert!(!latch.is_dropping());
    assert!(!latch.on_ok());
    for _ in 0..3 {
        assert!(latch.on_drop());
        assert!(latch.is_dropping());
        assert!(!latch.on_drop());
        assert!(latch.on_ok());
        assert!(!latch.is_dropping());
        assert!(!latch.on_ok());
    }
}

// ---------------------------------------------------------------------------
// Fix 3 — silent_swap.rs: ABA + PHASE_CLEARING holds() + concurrent stress
// ---------------------------------------------------------------------------

#[test]
fn test_take_elapsed_silent_swap_register_aba_sentinel_and_multithreaded_stress() {
    let reg = Arc::new(SilentSwapRegister::new());
    let w1 = pack(50_001, 2).expect("packable");
    let w2 = pack(50_001, 1).expect("packable");
    assert_ne!(w1, w2, "segment must distinguish identical security_id");
    assert!(
        pack(1_u64 << 55, 2).is_none(),
        "56-bit id must refuse to pack"
    );

    // Word 0 and out-of-range slots are never held or cleared.
    assert!(!reg.holds(0, 0));
    assert!(!reg.holds(255, w1));
    assert_eq!(reg.note_packet(255, 50_001, 2, 1_000), None);
    assert_eq!(reg.take_elapsed(255), None);

    // Sequential ABA re-arm of the exact same contract with newer timestamp.
    reg.store(0, w1, 1_000);
    assert!(reg.holds(0, w1));
    assert!(!reg.holds(0, w2));
    reg.store(0, w1, 5_000);
    assert_eq!(reg.note_packet(0, 50_001, 2, 5_250), Some(250));
    assert!(!reg.holds(0, w1));
    assert_eq!(reg.take_elapsed(0), Some(250));
    assert_eq!(reg.take_elapsed(0), None);

    // Multi-threaded ABA stress: writer re-arms same contract with rising
    // timestamps while reader delivers packets and polls holds()/take_elapsed().
    let done = Arc::new(AtomicBool::new(false));
    let reg_w = Arc::clone(&reg);
    let done_w = Arc::clone(&done);
    let writer = std::thread::spawn(move || {
        for iter in 1_i64..=4_000 {
            let arm_ts = iter * 10_000;
            reg_w.store(1, w1, arm_ts);
            if iter % 17 == 0 {
                reg_w.store(1, 0, 0);
            }
        }
        done_w.store(true, Ordering::Release);
    });

    let mut clears = 0_usize;
    let mut seq = 1_i64;
    while !done.load(Ordering::Acquire) {
        let rx_ts = seq * 10_000 + 500;
        if let Some(elapsed) = reg.note_packet(1, 50_001, 2, rx_ts) {
            assert!(elapsed >= 0, "elapsed must never be negative: {elapsed}");
            clears += 1;
            let _ = reg.take_elapsed(1);
        }
        assert!(!reg.holds(1, 0));
        assert!(!reg.holds(1, w2));
        seq = (seq % 4_000) + 1;
    }
    writer.join().expect("writer finished cleanly");
    // Final deterministic clear after writer stops.
    reg.store(1, w1, 90_000_000);
    assert!(reg.holds(1, w1));
    assert_eq!(reg.note_packet(1, 50_001, 2, 90_000_321), Some(321));
    assert!(!reg.holds(1, w1));
    assert_eq!(reg.take_elapsed(1), Some(321));
    let _ = clears;
}

// ---------------------------------------------------------------------------
// Fix 4 — silence_calendar.rs packed Muhurat + calendar-aware watchdogs
// ---------------------------------------------------------------------------

fn build_muhurat_test_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![
            NseHolidayEntry {
                date: "2026-10-20".to_string(),
                name: "Dussehra".to_string(),
            },
            NseHolidayEntry {
                date: "2025-10-21".to_string(),
                name: "Diwali Laxmi Pujan".to_string(),
            },
        ],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali Muhurat 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
            MuhuratTradingEntry {
                date: "2025-10-21".to_string(),
                name: "Diwali Muhurat 2025".to_string(),
                session_start_ist: "13:45".to_string(),
                session_end_ist: "14:45".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    TradingCalendar::from_config(&cfg).expect("valid test calendar")
}

#[test]
fn test_session_clock_at_packed_muhurat_holiday_weekend_and_midnight_rollover() {
    let cal = build_muhurat_test_calendar();
    let cache = AtomicU64::new(0);
    let ist = ist_offset();

    let ts = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> (i64, u32) {
        let dt = ist
            .with_ymd_and_hms(y, m, d, hh, mm, ss)
            .single()
            .expect("valid IST timestamp");
        (dt.timestamp(), hh * 3600 + mm * 60 + ss)
    };

    // 1. Sunday Diwali Muhurat 2026-11-08: quiet at 10:00 IST, active in [18:00, 19:15).
    let (u10, s10) = ts(2026, 11, 8, 10, 0, 0);
    let c10 = session_clock_at(u10, s10, Some(&cal), &cache);
    assert_eq!(c10.secs_of_day, NON_TRADING_DAY_SECS_OF_DAY_IST);
    assert_eq!(c10.muhurat_window, None);
    let packed_diwali = cache.load(Ordering::Acquire);
    assert_ne!(
        packed_diwali, 0,
        "verdict + Muhurat window must be packed into single AtomicU64"
    );

    // Inside Muhurat window: O(1) cache hit without mutating the AtomicU64.
    let (u1800, s1800) = ts(2026, 11, 8, 18, 0, 0);
    let c1800 = session_clock_at(u1800, s1800, Some(&cal), &cache);
    assert_eq!(c1800.secs_of_day, 18 * 3600);
    assert_eq!(c1800.muhurat_window, Some((18 * 3600, 19 * 3600 + 15 * 60)));
    assert_eq!(
        cache.load(Ordering::Acquire),
        packed_diwali,
        "same IST day must hit single-AtomicU64 cache"
    );
    assert!(FrameSilenceGate::ContinuousSessionIst.in_window(
        c1800.secs_of_day,
        CONTINUOUS_SESSION_CLOSE_SECS_OF_DAY_IST,
        c1800.muhurat_window,
    ));

    // Last second of Muhurat (19:14:59) -> active; exact end (19:15:00) -> quiet.
    let (u1914, s1914) = ts(2026, 11, 8, 19, 14, 59);
    assert_eq!(
        session_clock_at(u1914, s1914, Some(&cal), &cache).secs_of_day,
        s1914
    );
    let (u1915, s1915) = ts(2026, 11, 8, 19, 15, 0);
    assert_eq!(
        session_clock_at(u1915, s1915, Some(&cal), &cache),
        SessionClock::ZERO
    );

    // 2. IST midnight rollover: 2026-11-08 23:59:59 -> 2026-11-09 00:00:00 (Monday trading day).
    let (u2359, s2359) = ts(2026, 11, 8, 23, 59, 59);
    assert_eq!(
        session_clock_at(u2359, s2359, Some(&cal), &cache),
        SessionClock::ZERO
    );
    let (u_mon, s_mon) = ts(2026, 11, 9, 10, 0, 0);
    let c_mon = session_clock_at(u_mon, s_mon, Some(&cal), &cache);
    assert_eq!(c_mon.secs_of_day, s_mon);
    assert_eq!(c_mon.muhurat_window, None);
    assert_ne!(cache.load(Ordering::Acquire), packed_diwali);

    // 3. Weekday holiday + Muhurat (2025-10-21): quiet at 10:00, active at 14:00, quiet at 14:45.
    let (w10, ws10) = ts(2025, 10, 21, 10, 0, 0);
    assert_eq!(
        session_clock_at(w10, ws10, Some(&cal), &cache),
        SessionClock::ZERO
    );
    let (w14, ws14) = ts(2025, 10, 21, 14, 0, 0);
    let cw14 = session_clock_at(w14, ws14, Some(&cal), &cache);
    assert_eq!(cw14.secs_of_day, ws14);
    assert_eq!(
        cw14.muhurat_window,
        Some((13 * 3600 + 45 * 60, 14 * 3600 + 45 * 60))
    );

    // 4. Plain NSE holiday (Dussehra 2026-10-20) and Saturday (2026-10-24) stay quiet all day.
    let (uhol, shol) = ts(2026, 10, 20, 11, 0, 0);
    assert_eq!(
        session_clock_at(uhol, shol, Some(&cal), &cache),
        SessionClock::ZERO
    );
    let (usat, ssat) = ts(2026, 10, 24, 11, 0, 0);
    assert_eq!(
        session_clock_at(usat, ssat, Some(&cal), &cache),
        SessionClock::ZERO
    );

    // 5. Fail-open when no calendar installed.
    let c_open = session_clock_at(uhol, shol, None, &cache);
    assert_eq!(c_open.secs_of_day, shol);
    assert_eq!(c_open.muhurat_window, None);
}

#[test]
fn test_session_clock_now_and_watchdogs_use_calendar_aware_is_trading_session_now() {
    let before = tickvault_common::market_hours::now_ist_secs_of_day();
    let live = session_clock_now();
    let after = tickvault_common::market_hours::now_ist_secs_of_day();
    assert!(live.secs_of_day < tickvault_common::constants::SECONDS_PER_DAY);
    assert_eq!(live.muhurat_window, None);
    let in_bracket = if before <= after {
        (before..=after).contains(&live.secs_of_day)
    } else {
        live.secs_of_day >= before || live.secs_of_day <= after
    };
    assert!(
        in_bracket,
        "session_clock_now()={} outside [{before}..={after}]",
        live.secs_of_day
    );

    let activity = read_prod_source("crates/core/src/websocket/activity_watchdog.rs");
    assert!(
        activity.contains("is_trading_session_now()"),
        "activity_watchdog must call calendar-aware is_trading_session_now()"
    );
    assert!(
        !activity.contains("is_within_trading_session_ist()"),
        "activity_watchdog must not use raw wall-clock is_within_trading_session_ist()"
    );

    let mid_session = read_prod_source("crates/core/src/auth/mid_session_watchdog.rs");
    assert!(
        mid_session.contains("is_trading_session_now()"),
        "mid_session_watchdog must call calendar-aware is_trading_session_now()"
    );
}

// ---------------------------------------------------------------------------
// Fix 5 — subscription_builder.rs: depth-200 JSON without .expect(
// ---------------------------------------------------------------------------

#[test]
fn fix5_depth200_subscription_builder_clean_and_no_expect_in_prod() {
    let prod = read_prod_source("crates/core/src/websocket/subscription_builder.rs");
    let depth200_fn = prod
        .split("fn build_two_hundred_depth_message(")
        .nth(1)
        .and_then(|s| s.split("\n}\n").next())
        .expect("build_two_hundred_depth_message must exist");
    assert!(
        !depth200_fn.contains(".expect("),
        "build_two_hundred_depth_message must have zero .expect("
    );
    assert!(
        !depth200_fn.contains(".unwrap("),
        "build_two_hundred_depth_message must have zero .unwrap("
    );
    assert!(
        !depth200_fn.contains("clippy::expect_used"),
        "build_two_hundred_depth_message must not need #[allow(clippy::expect_used)]"
    );

    let sub_eq = build_two_hundred_depth_subscription_message(ExchangeSegment::NseEquity, 1333)
        .expect("NSE_EQ depth-200 subscribe");
    let v_sub: serde_json::Value = serde_json::from_str(&sub_eq).expect("valid JSON");
    assert_eq!(v_sub["RequestCode"], 23);
    assert_eq!(v_sub["ExchangeSegment"], "NSE_EQ");
    assert_eq!(v_sub["SecurityId"], "1333");

    let unsub_fno = build_two_hundred_depth_unsubscription_message(ExchangeSegment::NseFno, 52175)
        .expect("NSE_FNO depth-200 unsubscribe");
    let v_unsub: serde_json::Value = serde_json::from_str(&unsub_fno).expect("valid JSON");
    assert_eq!(v_unsub["RequestCode"], 25);
    assert_eq!(v_unsub["ExchangeSegment"], "NSE_FNO");
    assert_eq!(v_unsub["SecurityId"], "52175");

    for rejected in [
        ExchangeSegment::IdxI,
        ExchangeSegment::BseEquity,
        ExchangeSegment::McxComm,
        ExchangeSegment::NseCurrency,
        ExchangeSegment::BseCurrency,
        ExchangeSegment::BseFno,
    ] {
        assert!(
            build_two_hundred_depth_subscription_message(rejected, 100).is_err(),
            "{rejected:?} must be refused for depth-200"
        );
        assert!(
            build_two_hundred_depth_unsubscription_message(rejected, 100).is_err(),
            "{rejected:?} must be refused for depth-200 unsubscribe"
        );
    }
}

// ---------------------------------------------------------------------------
// Fix 6 — instance_lock.rs: fast-retry cadence & explicit acquired_mono fence
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn test_spawn_instance_lock_heartbeat_from_fast_retry_and_acquired_mono_fence() {
    const _: () = {
        assert!(INSTANCE_LOCK_FAST_RETRY_SECS > 0);
        assert!(INSTANCE_LOCK_FAST_RETRY_SECS < INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
    };

    // Reserve a loopback port and immediately close it so renewals fail fast.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let cfg = aws_sdk_ssm::Config::builder()
        .endpoint_url(format!("http://127.0.0.1:{closed_port}"))
        .region(aws_sdk_ssm::config::Region::new("ap-south-1"))
        .behavior_version_latest()
        .retry_config(aws_sdk_ssm::config::retry::RetryConfig::disabled())
        .credentials_provider(aws_sdk_ssm::config::Credentials::new(
            "fake-access-key",
            "fake-secret-key",
            None,
            None,
            "test",
        ))
        .build();
    let ssm = Arc::new(aws_sdk_ssm::Client::from_conf(cfg));

    // Simulate a 15-second acquire (Put + 10s Fischer settle + Get) before the
    // heartbeat spawns: acquired_mono was captured at t0, heartbeat starts at t0 + 15s.
    let acquired_mono = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(15)).await;
    let hb_start = tokio::time::Instant::now();

    let shutdown = Arc::new(Notify::new());
    let held = Arc::new(AtomicBool::new(true));
    let handle = spawn_instance_lock_heartbeat_from(
        ssm,
        "w33-ext".to_string(),
        "host-w33-ext".to_string(),
        Arc::clone(&shutdown),
        Arc::clone(&held),
        acquired_mono,
    );
    let exit = tokio::time::timeout(Duration::from_secs(300), handle)
        .await
        .expect("heartbeat must exit at pre-put TTL")
        .expect("no panic");
    assert_eq!(exit, HeartbeatExit::LostOwnership);
    assert!(!held.load(Ordering::Acquire));
    assert_eq!(
        acquired_mono.elapsed(),
        Duration::from_secs(INSTANCE_LOCK_TTL_SECS),
        "fence must land strictly at acquired_mono + 90s"
    );
    assert_eq!(
        hb_start.elapsed(),
        Duration::from_secs(INSTANCE_LOCK_TTL_SECS - 15),
        "15s pre-heartbeat acquire cost must be deducted from TTL headroom"
    );
}

// ---------------------------------------------------------------------------
// Fix 7 — truedata_json.rs comma state + decode_touchline_row & truedata.rs seq
// ---------------------------------------------------------------------------

#[test]
fn fix7_json_array_iter_rejects_consecutive_leading_trailing_and_missing_commas() {
    for malformed in [
        b"[,,,,]".as_slice(),
        b"[,1]".as_slice(),
        b"[,\"a\"]".as_slice(),
        b"[1,,2]".as_slice(),
        b"[\"a\",,\"b\"]".as_slice(),
        b"[1,]".as_slice(),
        b"[\"a\",]".as_slice(),
        b"[1,".as_slice(),
        b"[\"a\"\"b\"]".as_slice(),
        b"[\"a\" \"b\"]".as_slice(),
        b"[\"a\",\"b\"".as_slice(),
        b"[".as_slice(),
    ] {
        let mut it = JsonArrayIter::new(malformed).expect("contains opening bracket");
        for _ in it.by_ref() {}
        assert!(
            it.is_malformed(),
            "input {:?} must set is_malformed()",
            String::from_utf8_lossy(malformed)
        );
        assert!(
            !it.is_finished(),
            "malformed input {:?} must NOT set is_finished()",
            String::from_utf8_lossy(malformed)
        );
    }

    for (valid, expected) in [
        (b"[]".as_slice(), vec![]),
        (b"[ \t\n\r ]".as_slice(), vec![]),
        (b"[\"a\"]".as_slice(), vec!["a"]),
        (
            b"[\"a\", \"b\", 123, null]".as_slice(),
            vec!["a", "b", "123", "null"],
        ),
        (b"[\"A\\\"B\",\"C\"]".as_slice(), vec![r#"A\"B"#, "C"]),
    ] {
        let mut it = JsonArrayIter::new(valid).expect("valid array");
        let got: Vec<&str> = it.by_ref().collect();
        assert_eq!(got, expected);
        assert!(!it.is_malformed());
        assert!(it.is_finished());
    }
}

#[test]
fn fix7_decode_touchline_row_rejects_malformed_and_unterminated_rows() {
    let valid_17 = br#"["NIFTY-I","900000596","2020-12-17T09:17:52","13701.8","300","13695.74","206850","13710.15","13715.2","13686.9","13699.45","12538050","2832963189","13701.25","450","13701.9","375"]"#;
    let valid_18 = br#"["X","1","2020-12-17T09:17:52","100","1","100","10","100","101","99","100","11","22","33","1.5","7","2.5","9"]"#;
    assert!(decode_touchline_row(valid_17).is_ok());
    assert!(decode_touchline_row(valid_18).is_ok());

    // Unterminated 17- and 18-field rows (missing closing `]`).
    assert!(decode_touchline_row(&valid_17[..valid_17.len() - 1]).is_err());
    assert!(decode_touchline_row(&valid_18[..valid_18.len() - 1]).is_err());

    // Trailing comma before `]`.
    let mut trailing = valid_17[..valid_17.len() - 1].to_vec();
    trailing.extend_from_slice(b",]");
    assert!(decode_touchline_row(&trailing).is_err());

    // Consecutive commas shifting columns left.
    let double_comma = br#"["NIFTY-I",,"900000596","2020-12-17T09:17:52","13701.8","300","13695.74","206850","13710.15","13715.2","13686.9","13699.45","12538050","2832963189","13701.25","450","13701.9","375"]"#;
    assert!(decode_touchline_row(double_comma).is_err());

    // Leading comma.
    let mut leading = b"[,".to_vec();
    leading.extend_from_slice(&valid_17[1..]);
    assert!(decode_touchline_row(&leading).is_err());
}

proptest! {
    #[test]
    fn fix7_proptest_json_array_iter_never_panics_and_roundtrips(
        raw in prop::collection::vec(any::<u8>(), 0..128),
        fields in prop::collection::vec("[A-Za-z0-9._-]{0,12}", 0..20),
    ) {
        if let Some(mut it) = JsonArrayIter::new(&raw) {
            for _ in it.by_ref() {}
            prop_assert!(!(it.is_finished() && it.is_malformed()));
        }

        // Valid JSON string array roundtrips cleanly.
        let mut encoded = String::from("[");
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                encoded.push(',');
            }
            encoded.push('"');
            encoded.push_str(field);
            encoded.push('"');
        }
        encoded.push(']');

        let mut it = JsonArrayIter::new(encoded.as_bytes()).expect("starts with [");
        let decoded: Vec<&str> = it.by_ref().collect();
        prop_assert_eq!(decoded.len(), fields.len());
        for (got, want) in decoded.iter().zip(fields.iter()) {
            prop_assert_eq!(*got, want.as_str());
        }
        prop_assert!(it.is_finished());
        prop_assert!(!it.is_malformed());

        // Trailing comma or missing closing bracket always marks malformed.
        if !fields.is_empty() {
            let mut trailing = encoded[..encoded.len() - 1].to_string();
            trailing.push_str(",]");
            let mut it_bad = JsonArrayIter::new(trailing.as_bytes()).expect("starts with [");
            for _ in it_bad.by_ref() {}
            prop_assert!(it_bad.is_malformed());
            prop_assert!(!it_bad.is_finished());

            let mut it_unterm =
                JsonArrayIter::new(&encoded.as_bytes()[..encoded.len() - 1]).expect("[");
            for _ in it_unterm.by_ref() {}
            prop_assert!(it_unterm.is_malformed());
            prop_assert!(!it_unterm.is_finished());
        }
    }

    #[test]
    fn fix7_proptest_truedata_check_seq_negative_invalid_and_i64_delta(
        prev in prop::option::of(any::<i32>()),
        cur in any::<i32>(),
    ) {
        let verdict = check_seq(prev, cur);
        if cur < 0 {
            prop_assert_eq!(verdict, SeqCheck::Invalid);
        } else {
            match prev {
                None => prop_assert_eq!(verdict, SeqCheck::FirstSeen),
                Some(p) if cur == p => prop_assert_eq!(verdict, SeqCheck::Duplicate),
                Some(p) if cur < p => {
                    if cur <= TD_SEQ_RESEED_CEILING {
                        prop_assert_eq!(verdict, SeqCheck::Reseed);
                    } else {
                        prop_assert_eq!(verdict, SeqCheck::Duplicate);
                    }
                }
                Some(p) => {
                    let delta = i64::from(cur) - i64::from(p);
                    if delta == 1 {
                        prop_assert_eq!(verdict, SeqCheck::Contiguous);
                    } else {
                        let expected_missing = u32::try_from(delta - 1).expect("fits u32");
                        prop_assert_eq!(verdict, SeqCheck::Gap { missing: expected_missing });
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Fix 8 — dhan_token_publisher.rs serialization & auth/types.rs expiry bounds
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_publish_serialized_with_serializes_in_flight_and_skips_superseded() {
    let lock = Arc::new(Mutex::new(()));
    let latest_seq = Arc::new(AtomicU64::new(1));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let published = Arc::new(Mutex::new(Vec::<String>::new()));

    let first_entered = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());

    // Task 1 acquires the lock and blocks in flight while tasks 2..=6 queue up.
    let t1 = {
        let lock = Arc::clone(&lock);
        let latest = Arc::clone(&latest_seq);
        let in_flight = Arc::clone(&in_flight);
        let max_in_flight = Arc::clone(&max_in_flight);
        let published = Arc::clone(&published);
        let first_entered = Arc::clone(&first_entered);
        let release_first = Arc::clone(&release_first);
        tokio::spawn(async move {
            publish_serialized_with(
                &lock,
                &latest,
                1,
                Zeroizing::new("tok-1".into()),
                |tok| async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(cur, Ordering::SeqCst);
                    first_entered.notify_one();
                    release_first.notified().await;
                    published.lock().await.push(tok.as_str().to_owned());
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                },
            )
            .await
        })
    };

    first_entered.notified().await;

    // Bump latest_seq synchronously as mints 2..=6 occur while task 1 is in flight.
    let mut queued = Vec::new();
    for seq in 2_u64..=6 {
        latest_seq.store(seq, Ordering::Release);
        let lock = Arc::clone(&lock);
        let latest = Arc::clone(&latest_seq);
        let in_flight = Arc::clone(&in_flight);
        let max_in_flight = Arc::clone(&max_in_flight);
        let published = Arc::clone(&published);
        queued.push((
            seq,
            tokio::spawn(async move {
                publish_serialized_with(
                    &lock,
                    &latest,
                    seq,
                    Zeroizing::new(format!("tok-{seq}")),
                    |tok| async move {
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        published.lock().await.push(tok.as_str().to_owned());
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    },
                )
                .await
            }),
        ));
    }

    // Let queued tasks reach lock.lock().await, then release task 1.
    tokio::task::yield_now().await;
    release_first.notify_one();

    assert!(t1.await.expect("t1 join"), "task 1 must run");
    for (seq, handle) in queued {
        let ran = handle.await.expect("queued join");
        if seq < 6 {
            assert!(!ran, "superseded token seq={seq} must be skipped");
        } else {
            assert!(ran, "newest token seq=6 must publish");
        }
    }

    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "at most one SSM PutParameter may run in flight at any instant"
    );
    let order = published.lock().await;
    assert_eq!(
        *order,
        vec!["tok-1".to_string(), "tok-6".to_string()],
        "older superseded tokens must never overwrite the newest JWT"
    );
}

#[test]
fn fix8_token_state_validate_expiry_time_and_from_generate_response_bounds() {
    let ist = ist_offset();
    let now_ist = ist
        .with_ymd_and_hms(2026, 12, 20, 10, 0, 0)
        .single()
        .expect("now_ist");
    let max_h = TokenState::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS;
    let default_h = TokenState::DEFAULT_TOKEN_VALIDITY_HOURS;
    assert_eq!(max_h, 48);
    assert_eq!(default_h, 24);

    // Exact boundary tests on validate_expiry_time: (now_ist, now_ist + 48h].
    assert_eq!(
        TokenState::validate_expiry_time(now_ist - chrono::Duration::seconds(1), now_ist),
        None
    );
    assert_eq!(TokenState::validate_expiry_time(now_ist, now_ist), None);
    let plus_1s = now_ist + chrono::Duration::seconds(1);
    assert_eq!(
        TokenState::validate_expiry_time(plus_1s, now_ist),
        Some(plus_1s)
    );
    let plus_48h = now_ist + chrono::Duration::hours(max_h);
    assert_eq!(
        TokenState::validate_expiry_time(plus_48h, now_ist),
        Some(plus_48h)
    );
    assert_eq!(
        TokenState::validate_expiry_time(plus_48h + chrono::Duration::seconds(1), now_ist),
        None
    );

    // End-to-end from_generate_response checks.
    let now_ms = Utc::now().timestamp_millis();

    let valid_12h = TokenState::from_generate_response(&DhanGenerateTokenResponse {
        dhan_client_id: "c1".to_string(),
        access_token: "jwt-12h".to_string(),
        expiry_time: serde_json::json!(now_ms + 12 * 3600 * 1000),
    });
    let diff_12h = (valid_12h.expires_at() - valid_12h.issued_at()).num_seconds();
    assert!(
        (diff_12h - 12 * 3600).abs() <= 5,
        "expected ~12h, got {diff_12h}s"
    );

    let expired = TokenState::from_generate_response(&DhanGenerateTokenResponse {
        dhan_client_id: "c1".to_string(),
        access_token: "jwt-expired".to_string(),
        expiry_time: serde_json::json!(now_ms - 60_000),
    });
    let diff_exp = (expired.expires_at() - expired.issued_at()).num_seconds();
    assert!(
        (diff_exp - default_h * 3600).abs() <= 5,
        "expired must fall back to 24h, got {diff_exp}s"
    );

    let distant = TokenState::from_generate_response(&DhanGenerateTokenResponse {
        dhan_client_id: "c1".to_string(),
        access_token: "jwt-distant".to_string(),
        expiry_time: serde_json::json!(now_ms + 72 * 3600 * 1000),
    });
    let diff_dist = (distant.expires_at() - distant.issued_at()).num_seconds();
    assert!(
        (diff_dist - default_h * 3600).abs() <= 5,
        "+72h must fall back to 24h, got {diff_dist}s"
    );
}

// ---------------------------------------------------------------------------
// Fix 9 — summary_writer.rs O(48) probe & service.rs 64 KiB cap + without_url
// ---------------------------------------------------------------------------

#[test]
fn test_discover_jsonl_files_at_o48_probe_and_regenerate_summary() {
    assert_eq!(DISCOVER_PROBE_HOURS, 48);
    assert!(is_valid_errors_jsonl_filename("errors.jsonl"));
    assert!(is_valid_errors_jsonl_filename("errors.jsonl.2026-12-20-12"));
    assert!(!is_valid_errors_jsonl_filename(
        "errors.jsonl.2026-12-20-99"
    ));

    let dir = make_temp_dir("o48-probe");
    let ist = ist_offset();
    let now_dt = ist
        .with_ymd_and_hms(2026, 12, 20, 12, 0, 0)
        .single()
        .expect("fixed IST");
    let now_epoch = now_dt.timestamp();

    let h0 = dir.join("errors.jsonl.2026-12-20-12");
    let h47 = dir.join("errors.jsonl.2026-12-18-13");
    let h48_too_old = dir.join("errors.jsonl.2026-12-18-12");
    let bare = dir.join("errors.jsonl");
    let bad = dir.join("errors.jsonl.tmp");
    for f in [&h0, &h47, &h48_too_old, &bare, &bad] {
        fs::write(f, "{}\n").expect("write probe fixture");
    }

    let found = discover_jsonl_files_at(&dir, now_epoch).expect("discover");
    assert!(found.contains(&h0), "hour 0 must be probed");
    assert!(found.contains(&h47), "hour 47 must be probed");
    assert!(
        found.contains(&bare),
        "bare errors.jsonl fallback must be probed"
    );
    assert!(
        !found.contains(&h48_too_old),
        "hour 48 must be outside O(48) window"
    );
    assert!(
        !found.contains(&bad),
        "invalid suffix must never be discovered"
    );
    let _ = fs::remove_dir_all(&dir);

    // End-to-end regenerate_summary using current real IST hour.
    let live_dir = make_temp_dir("regen");
    let now_ist = Utc::now().with_timezone(&ist);
    let active_file = live_dir.join(format!("errors.jsonl.{}", now_ist.format("%Y-%m-%d-%H")));
    let line = serde_json::json!({
        "timestamp": now_ist.to_rfc3339(),
        "target": "tickvault_core::wave33",
        "code": "W33-TEST",
        "severity": "high",
        "message": "direct probe works",
    })
    .to_string();
    fs::write(&active_file, format!("{line}\n")).expect("write event");

    let cfg = SummaryWriterConfig::new(&live_dir);
    let groups = regenerate_summary(&cfg).expect("regenerate_summary");
    assert_eq!(groups, 1);
    let summary = fs::read_to_string(live_dir.join(SUMMARY_FILENAME)).expect("read summary");
    assert!(summary.contains("W33-TEST"));
    assert!(summary.contains("direct probe works"));
    let _ = fs::remove_dir_all(&live_dir);
}

#[tokio::test]
async fn test_read_telegram_response_bounded_caps_at_64_kib() {
    assert_eq!(MAX_TELEGRAM_RESPONSE_BYTES, 64 * 1024);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let server = tokio::spawn(async move {
        // Request 1: oversized 256 KiB response body.
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req = [0_u8; 1024];
            let _ = stream.read(&mut req).await;
            let big = "A".repeat(256 * 1024);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big}",
                big.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
        // Request 2: normal small JSON body.
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req = [0_u8; 1024];
            let _ = stream.read(&mut req).await;
            let small = r#"{"ok":true,"result":{"message_id":42}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{small}",
                small.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build client");

    let resp_big = client
        .get(format!("http://127.0.0.1:{port}/big"))
        .send()
        .await
        .expect("send big");
    let capped = read_telegram_response_bounded(resp_big)
        .await
        .expect("read bounded big");
    assert_eq!(
        capped.len(),
        MAX_TELEGRAM_RESPONSE_BYTES,
        "oversized Telegram response MUST be capped strictly at 64 KiB"
    );

    let resp_small = client
        .get(format!("http://127.0.0.1:{port}/small"))
        .send()
        .await
        .expect("send small");
    let full_small = read_telegram_response_bounded(resp_small)
        .await
        .expect("read bounded small");
    assert_eq!(full_small, r#"{"ok":true,"result":{"message_id":42}}"#);

    let _ = server.await;
}

#[tokio::test]
async fn test_sanitize_telegram_reqwest_error_strips_raw_and_encoded_bot_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build client");
    let secret_url = format!(
        "http://127.0.0.1:{closed_port}/bot123456:SECRET_TOK%2FEN/sendMessage?token=SECRET_QS"
    );
    let err = client
        .post(&secret_url)
        .send()
        .await
        .expect_err("closed loopback port must error");

    // Anti-vacuity: the unsanitized reqwest error DID carry the secret URL.
    let raw_display = err.to_string();
    assert!(
        raw_display.contains("SECRET_TOK"),
        "expected raw reqwest error to contain URL before sanitization: {raw_display}"
    );

    let sanitized = sanitize_telegram_reqwest_error(err);
    assert!(
        !sanitized.contains("SECRET_TOK"),
        "bot token leaked: {sanitized}"
    );
    assert!(
        !sanitized.contains("SECRET_QS"),
        "query secret leaked: {sanitized}"
    );
    assert!(!sanitized.contains("123456:"), "bot id leaked: {sanitized}");
    assert!(!sanitized.contains("/bot"), "bot path leaked: {sanitized}");
}

#[test]
fn fix9_service_coalesced_message_formatting_is_lazy() {
    let coalescer = TelegramCoalescer::new(CoalescerConfig::default());
    let rendered = AtomicUsize::new(0);
    for _ in 0..50 {
        let decision = coalescer.observe("wave33_lazy_topic", Severity::Low, || {
            rendered.fetch_add(1, Ordering::Relaxed);
            "expensive formatted message".to_string()
        });
        assert_eq!(decision, CoalesceDecision::Coalesced);
    }
    assert_eq!(
        rendered.load(Ordering::Relaxed),
        MAX_SAMPLES_PER_BUCKET,
        "lazy payload closure must only run for retained samples, not dropped/merged duplicates"
    );

    let prod = read_prod_source("crates/core/src/notification/service.rs");
    assert!(
        prod.contains("coalescer.observe(topic, severity, || event.to_message())"),
        "service.rs must keep coalesced event.to_message() lazy"
    );
    let prod_code: String = prod
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !prod_code.contains("response.text().await"),
        "service.rs production code must use read_telegram_response_bounded instead of response.text().await"
    );
}
