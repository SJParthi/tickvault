//! Wave-12 hardening integration tests for `tickvault-app`.
//!
//! Covers every new Wave-12 public API and edge-case invariant across:
//! - Bounded log `WorkerGuard` registration & shutdown flush (`observability`)
//! - Bounded order runtime graceful shutdown & ENOSPC safety-writer halt (`order_runtime`)
//! - Diwali Muhurat daily-reset deferral & evening-drain restart guard (`order_runtime`, `evening_drain`)
//! - Depth-200 ATM contract-ID rotation detection across deadband margin (`depth200_atm`)
//! - Contract failure reason metrics taxonomy (`dhan_contract_universe`)

use std::time::Duration;

use chrono::NaiveDate;
use secrecy::SecretString;
use tickvault_app::depth200_atm::{
    ChainMinute, Depth200AtmConfig, Depth200AtmTracker, StrikePair, SwitchReason,
};
use tickvault_app::dhan_contract_universe::CONTRACT_FAILURE_REASONS;
use tickvault_app::evening_drain::{
    MUHURAT_RESTART_SETTLE_MARGIN_SECS, evening_restart_blocked_by_muhurat,
    restart_blocked_by_muhurat_info,
};
use tickvault_app::observability::{
    LOG_GUARD_FLUSH_BUDGET, flush_log_worker_guards, register_log_worker_guard,
};
use tickvault_app::order_runtime::{
    ORDER_RUNTIME_SHUTDOWN_BUDGET, daily_reset_secs_for_date, enforce_safety_writer_halt,
    register_order_runtime_handle, reset_epoch_at, shutdown_order_runtime,
    shutdown_order_runtime_with,
};
use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS, SECONDS_PER_DAY};
use tickvault_common::order_types::{OrderType, OrderValidity, ProductType, TransactionType};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::{
    OmsError, OrderApiClient, OrderManagementSystem, OrderRateLimiter, PlaceOrderRequest,
    TokenProvider,
};
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::RiskBreach;
use tickvault_trading::safety_state::{
    SAFETY_STATE_SCHEMA_VERSION, SafetyStateWriter, TradingSafetyState,
};

struct StubToken;
impl TokenProvider for StubToken {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("wave12-test-token"))
    }
}

fn ist_unix(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, m, d)
        .expect("date")
        .and_hms_opt(h, min, s)
        .expect("hms")
        .and_utc()
        .timestamp()
        - i64::from(IST_UTC_OFFSET_SECONDS)
}

#[tokio::test]
async fn test_register_log_worker_guard_and_flush_log_worker_guards() {
    use std::io::Write;

    let tmp = std::env::temp_dir().join(format!(
        "tv-wave12-log-guard-flush-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);

    let file = std::fs::File::create(&tmp).expect("create temp log file");
    let (mut non_blocking, guard) = tracing_appender::non_blocking(file);
    non_blocking
        .write_all(b"wave12-graceful-flush-line\n")
        .expect("write buffered line");
    drop(non_blocking);

    register_log_worker_guard(guard);
    assert!(
        flush_log_worker_guards(LOG_GUARD_FLUSH_BUDGET).await,
        "registered log guard must flush cleanly within budget"
    );
    // Second flush with empty registry is an O(1) no-op returning true.
    assert!(flush_log_worker_guards(LOG_GUARD_FLUSH_BUDGET).await);

    let content = std::fs::read_to_string(&tmp).expect("read flushed file");
    assert!(
        content.contains("wave12-graceful-flush-line"),
        "buffered log line must reach disk before shutdown returns"
    );
    let _ = std::fs::remove_file(&tmp);
}

#[tokio::test]
async fn test_register_order_runtime_handle_shutdown_order_runtime_with_and_global() {
    // 1. Cooperative task honors shutdown watch and exits within budget.
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(async move {
        let _ = rx.changed().await;
    });
    assert!(
        shutdown_order_runtime_with(tx, handle, ORDER_RUNTIME_SHUTDOWN_BUDGET).await,
        "cooperative runtime must exit within shutdown budget"
    );

    // 2. Stalled task hits timeout without hanging caller.
    let (tx_stall, _rx_stall) = tokio::sync::watch::channel(false);
    let handle_stall = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    assert!(
        !shutdown_order_runtime_with(tx_stall, handle_stall, Duration::from_millis(20)).await,
        "stalled runtime must time out cleanly"
    );

    // 3. Global registry shutdown path handles registered handle cleanly.
    let dummy_handle = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    register_order_runtime_handle(dummy_handle);
    assert!(
        shutdown_order_runtime(ORDER_RUNTIME_SHUTDOWN_BUDGET).await,
        "global shutdown must abort/join registered handle cleanly"
    );
    // Subsequent call with no runtime registered is an O(1) no-op returning true.
    assert!(shutdown_order_runtime(ORDER_RUNTIME_SHUTDOWN_BUDGET).await);
}

#[tokio::test]
async fn test_enforce_safety_writer_halt_on_disk_failure_preserves_open_orders() {
    let mut risk = RiskEngine::new(2.0, 10, 100_000.0);
    let mut oms = OrderManagementSystem::new(
        OrderApiClient::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1".to_owned(),
            "CID".to_owned(),
        ),
        OrderRateLimiter::new(10),
        Box::new(StubToken),
        "CID".to_owned(),
    );

    // Place a live paper order so we can prove ENOSPC halt keeps it in RAM.
    let req = PlaceOrderRequest {
        security_id: 50_001,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 75,
        price: 100.0,
        trigger_price: 0.0,
        lot_size: 25,
        expiry_date: None,
    };
    let placed_id = oms
        .place_order(req.clone())
        .await
        .expect("paper order placed");
    assert!(oms.order(&placed_id).is_some());

    // None writer -> no halt.
    assert!(!enforce_safety_writer_halt(None, &mut risk, &mut oms));
    assert!(!risk.is_halted());
    assert!(!oms.is_order_halted());

    // Spawn writer aimed at an impossible path (a regular file used as parent dir)
    // so the background writer immediately fails on publish and latches write failure.
    let blocker =
        std::env::temp_dir().join(format!("tv-wave12-enospc-blocker-{}", std::process::id()));
    std::fs::write(&blocker, b"not-a-directory").expect("write blocker file");
    let bad_state_path = blocker.join("nested").join("safety.state.json");
    let writer = SafetyStateWriter::spawn(bad_state_path).expect("spawn writer");

    // Healthy before any failed write.
    assert!(!enforce_safety_writer_halt(
        Some(&writer),
        &mut risk,
        &mut oms
    ));

    // Trigger a failing write on the background thread.
    writer.publish(TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_765,
        reset_epoch: 20_765,
        saved_at_epoch_secs: 1_794_130_000,
        risk: risk.snapshot_safety_state(),
        oms: oms.snapshot_safety_state(),
    });

    // Wait briefly (bounded) for the background thread to latch failure.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !writer.has_write_failure() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        writer.has_write_failure(),
        "writer must latch write failure"
    );

    // Now enforce_safety_writer_halt MUST halt both Risk and OMS while keeping live order!
    assert!(enforce_safety_writer_halt(
        Some(&writer),
        &mut risk,
        &mut oms
    ));
    assert!(risk.is_halted());
    assert_eq!(risk.halt_reason(), Some(RiskBreach::CorruptSafetyState));
    assert!(oms.is_order_halted());
    assert!(
        oms.order(&placed_id).is_some(),
        "SAFETY_STATE_WRITE_FAILED halt must preserve live open orders in RAM"
    );

    // 2026-12-24: repeating the check every second must not look like new
    // state, or the runtime writes the file every second for good.
    let revision = (risk.state_revision(), oms.safety_state_revision_tuple());
    for _ in 0..5 {
        assert!(enforce_safety_writer_halt(
            Some(&writer),
            &mut risk,
            &mut oms
        ));
    }
    assert_eq!(
        (risk.state_revision(), oms.safety_state_revision_tuple()),
        revision
    );
    assert!(
        oms.place_order(req.clone()).await.is_err(),
        "nothing is placed while the file is not safe"
    );

    // The disk recovers: the writer's own retry (first one after 5 s) lands,
    // and the next check lets paper trading go on.
    std::fs::remove_file(&blocker).expect("remove blocker");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while enforce_safety_writer_halt(Some(&writer), &mut risk, &mut oms) {
        assert!(
            std::time::Instant::now() < deadline,
            "a successful write must end the halt"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!risk.is_halted());
    assert!(!oms.is_order_halted());
    oms.place_order(req).await.expect("placed after recovery");

    drop(writer);
    let _ = std::fs::remove_dir_all(&blocker);
}

#[test]
fn test_daily_reset_secs_for_date_reset_epoch_at_and_evening_restart_blocked_by_muhurat() {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(), // Sunday Diwali Muhurat
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
            MuhuratTradingEntry {
                date: "2027-10-31".to_string(), // Unpublished session hours
                name: "Diwali 2027 (unscheduled hours)".to_string(),
                ..Default::default()
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let regular_winter = NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
    let regular_summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("date");
    let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
    let unpublished = NaiveDate::from_ymd_opt(2027, 10, 31).expect("date");

    // Regular trading days defer daily reset past MCX persist end (+60s):
    // summer 23:35 IST, winter 00:00 (SECONDS_PER_DAY) so 16:00 never wipes live MCX.
    assert_eq!(
        daily_reset_secs_for_date(&cal, regular_summer),
        23 * 3_600 + 35 * 60
    );
    assert_eq!(
        daily_reset_secs_for_date(&cal, regular_winter),
        SECONDS_PER_DAY
    );
    // Muhurat Sunday (ends 19:15) defers reset to 19:45 IST (19:15 + 30m).
    assert_eq!(
        daily_reset_secs_for_date(&cal, muhurat),
        19 * 3_600 + 45 * 60
    );
    // Unpublished Muhurat day fails safe to SECONDS_PER_DAY (86,400).
    assert_eq!(
        daily_reset_secs_for_date(&cal, unpublished),
        SECONDS_PER_DAY
    );

    // reset_epoch_at must NOT advance across 16:00 IST on Muhurat day,
    // and MUST advance at 19:45 IST after Muhurat finishes.
    let ep_1559 = reset_epoch_at(&cal, ist_unix(2026, 11, 8, 15, 59, 0));
    let ep_1830 = reset_epoch_at(&cal, ist_unix(2026, 11, 8, 18, 30, 0));
    let ep_1944 = reset_epoch_at(&cal, ist_unix(2026, 11, 8, 19, 44, 59));
    let ep_1945 = reset_epoch_at(&cal, ist_unix(2026, 11, 8, 19, 45, 0));
    assert_eq!(
        ep_1559, ep_1830,
        "16:00 must not wipe active Muhurat session"
    );
    assert_eq!(ep_1830, ep_1944, "epoch stays constant until Muhurat + 30m");
    assert_eq!(
        ep_1945,
        ep_1944 + 1,
        "epoch advances at Muhurat close + 30m"
    );

    // Evening drain restart guard truth table.
    let muhurat_window = Some((18 * 3_600_u32, 19 * 3_600 + 15 * 60));
    assert!(!restart_blocked_by_muhurat_info(false, None, 16 * 3_600));
    assert!(restart_blocked_by_muhurat_info(
        true,
        muhurat_window,
        16 * 3_600
    ));
    assert!(restart_blocked_by_muhurat_info(
        true,
        muhurat_window,
        19 * 3_600 + 15 * 60 + MUHURAT_RESTART_SETTLE_MARGIN_SECS - 1
    ));
    assert!(!restart_blocked_by_muhurat_info(
        true,
        muhurat_window,
        19 * 3_600 + 15 * 60 + MUHURAT_RESTART_SETTLE_MARGIN_SECS
    ));
    // After midnight (< 05:00 IST), previous evening's Muhurat is over.
    assert!(!restart_blocked_by_muhurat_info(
        true,
        muhurat_window,
        2 * 3_600
    ));
    // Unpublished Muhurat hours fail closed during the evening.
    assert!(restart_blocked_by_muhurat_info(true, None, 18 * 3_600));
    // Process-calendar wrapper is callable and O(1).
    let _ = evening_restart_blocked_by_muhurat(regular_winter, 16 * 3_600);
}

#[test]
fn test_depth200_atm_detects_contract_id_rotation_within_deadband_margin() {
    let mut tracker = Depth200AtmTracker::new(Depth200AtmConfig::default());
    let day1_chain = vec![
        StrikePair {
            strike_paise: 2_425_000,
            ce_security_id: 102,
            pe_security_id: 202,
        },
        StrikePair {
            strike_paise: 2_430_000,
            ce_security_id: 103,
            pe_security_id: 203,
        },
        StrikePair {
            strike_paise: 2_435_000,
            ce_security_id: 104,
            pe_security_id: 204,
        },
    ];
    let adopted = tracker
        .observe(&ChainMinute {
            underlying: "NIFTY",
            spot: 24_300.0,
            pairs: &day1_chain,
        })
        .expect("initial adoption");
    assert_eq!(adopted.reason, SwitchReason::FirstAdoption);
    assert_eq!(adopted.to.strike_paise, 2_430_000);

    // Day-2 expiry roll: strike 24,300 still exists with NEW CE/PE security IDs (9103/9203),
    // AND spot drifted to 24,327 (challenger = 24,350, which is inside the default 60% margin
    // deadband of 30 pts -> would previously return Err(NoSwitch::WithinMargin) while holding
    // dead security_ids 103/203!).
    let day2_rolled_chain = vec![
        StrikePair {
            strike_paise: 2_425_000,
            ce_security_id: 9102,
            pe_security_id: 9202,
        },
        StrikePair {
            strike_paise: 2_430_000,
            ce_security_id: 9103,
            pe_security_id: 9203,
        },
        StrikePair {
            strike_paise: 2_435_000,
            ce_security_id: 9104,
            pe_security_id: 9204,
        },
    ];
    let sw = tracker
        .observe(&ChainMinute {
            underlying: "NIFTY",
            spot: 24_327.0,
            pairs: &day2_rolled_chain,
        })
        .expect("rotated contract ID must switch immediately even within deadband margin");
    assert_eq!(sw.reason, SwitchReason::ContractIdChanged);
    assert_eq!(sw.to.strike_paise, 2_435_000);
    assert_eq!(sw.to.ce_security_id, 9104);
    assert_eq!(sw.to.pe_security_id, 9204);
}

#[test]
fn test_contract_failure_reasons_includes_dropped_for_capacity() {
    assert!(
        CONTRACT_FAILURE_REASONS.contains(&"dropped_for_capacity"),
        "CONTRACT_FAILURE_REASONS must include dropped_for_capacity so Prometheus label cardinality matches runtime"
    );
}
