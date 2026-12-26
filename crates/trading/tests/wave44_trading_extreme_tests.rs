//! Wave 44 Lane W44-3 extreme integration & property tests covering:
//! - P0 #1: `safety_state::validate_state_semantics` 2x position cap parity on halted snapshots
//! - P0 #2: OMS fill price-cap parity (`<= RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`) across all ingestion paths
//! - P1 #5: `brutex_host::live_candles` stale-only bars never emit `i64::MIN`
//! - P1 #6: WS terminal sub-lot remainder flags `needs_reconciliation`
//! - D4: `RiskEngine::check_entry_price_freshness` & `RiskEngine::unpriced_open_position_count`

use std::time::{Duration, Instant};

use proptest::prelude::*;
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::live_candles::{
    ClosedBars, LiveCandleBook, TickVerdict, TradeVolume,
};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::rate_limiter::{
    OrderBudgetSnapshot, OrderRateLimiter, TierWindowSnapshot,
};
use tickvault_trading::oms::types::{OmsError, PlaceOrderRequest};
use tickvault_trading::risk::types::{RiskBreach, RiskCheck};
use tickvault_trading::risk::{PositionInfo, RiskEngine};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, PositionSnapshotEntry, SAFETY_STATE_SCHEMA_VERSION, SafetyLoadOutcome,
    SafetyStateWriter, TradingSafetyState, load_safety_state,
};

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("wave44-dummy-token".to_owned()))
    }
}

fn make_dry_oms() -> OrderManagementSystem {
    let http = reqwest::Client::new();
    let api_client = OrderApiClient::new(http, "http://127.0.0.1:9".to_owned(), "100".to_owned());
    OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(100),
        Box::new(DummyTokenProvider),
        "100".to_owned(),
    )
}

fn empty_budget_snap() -> OrderBudgetSnapshot {
    OrderBudgetSnapshot {
        minute: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
        hour: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
        day: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
    }
}

fn write_framed_state(path: &std::path::Path, state: &TradingSafetyState) {
    let payload = serde_json::to_string(state).expect("json");
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    let framed = format!("TVSAFETY1 {hex}\n{payload}\n");
    std::fs::write(path, framed.as_bytes()).expect("write framed state");
}

fn make_ws_update(order_no: &str, status: &str, traded_qty: i64, avg_price: f64) -> OrderUpdate {
    let mut u: OrderUpdate = serde_json::from_str("{}").expect("serde default OrderUpdate");
    u.order_no = order_no.to_owned();
    u.status = status.to_owned();
    u.traded_qty = traded_qty;
    u.avg_traded_price = avg_price;
    u.traded_price = avg_price;
    u.exchange = "NSE".to_owned();
    u.segment = "D".to_owned();
    u
}

fn sample_place_req(qty: i64, lot_size: u32) -> PlaceOrderRequest {
    PlaceOrderRequest {
        security_id: 49_081,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: qty,
        price: 120.0,
        trigger_price: 0.0,
        lot_size,
        expiry_date: None,
    }
}

// =========================================================================
// P0 #1 — safety_state::validate_state_semantics 2x halted position cap
// =========================================================================

#[test]
fn test_wave44_safety_state_allows_2x_positions_when_halted_capacity_exhausted() {
    let dir = std::env::temp_dir().join(format!(
        "tv-wave44-safety-cap-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    // Trigger real `PositionCapacityExhausted` in RiskEngine with MAX + 1 instruments.
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    for sid in 1..=(RiskEngine::MAX_TRACKED_POSITIONS as u64 + 1) {
        risk.record_fill_in_segment(sid, ExchangeSegment::NseFno, 1, 100.0, 25);
    }
    assert!(risk.is_halted());
    assert_eq!(
        risk.halt_reason(),
        Some(RiskBreach::PositionCapacityExhausted)
    );

    let halted_state = TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_800,
        reset_epoch: 20_799,
        saved_at_epoch_secs: 1_796_200_000,
        risk: risk.snapshot_safety_state(),
        oms: OmsSafetySnapshot {
            order_budget: empty_budget_snap(),
            paper_order_counter: 1,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: vec![],
        },
    };
    assert_eq!(
        halted_state.risk.positions.len(),
        RiskEngine::MAX_TRACKED_POSITIONS + 1
    );

    // 1. SafetyStateWriter must persist the halted MAX+1 snapshot cleanly (no write failure storm).
    let path = dir.join("halted-cap.state.json");
    let writer = SafetyStateWriter::spawn(path.clone()).expect("spawn safety writer");
    writer.publish(halted_state.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        path.exists(),
        "halted MAX+1 snapshot must be written to disk"
    );
    assert!(
        !writer.has_write_failure(),
        "halted MAX+1 snapshot must NOT trip SAFETY_STATE_WRITE_FAILED"
    );
    drop(writer);

    // 2. load_safety_state must reload it cleanly (no corrupt-on-boot deadlock)
    // and RiskEngine::restore_safety_state must accept it.
    let loaded = load_safety_state(&path);
    match loaded {
        SafetyLoadOutcome::Loaded(restored) => {
            assert_eq!(
                restored.risk.positions.len(),
                RiskEngine::MAX_TRACKED_POSITIONS + 1
            );
            let mut risk2 = RiskEngine::new(2.0, 100, 1_000_000.0);
            assert!(risk2.restore_safety_state(&restored.risk).is_ok());
            assert!(risk2.is_halted());
            assert_eq!(
                risk2.halt_reason(),
                Some(RiskBreach::PositionCapacityExhausted)
            );
        }
        other => panic!("expected Loaded for halted MAX+1 snapshot, got {other:?}"),
    }

    // 3. Unhalted MAX+1 snapshot MUST STILL BE REJECTED as corrupt.
    let mut unhalted_over = halted_state.clone();
    unhalted_over.risk.halted = false;
    unhalted_over.risk.halt_reason = None;
    let bad_unhalted_path = dir.join("unhalted-over.state.json");
    write_framed_state(&bad_unhalted_path, &unhalted_over);
    assert!(
        matches!(
            load_safety_state(&bad_unhalted_path),
            SafetyLoadOutcome::Corrupt { .. }
        ),
        "unhalted MAX+1 positions must remain rejected"
    );

    // 4. Even when halted, exceeding 2 * MAX_TRACKED_POSITIONS MUST BE REJECTED.
    let mut halted_2x_plus_1 = halted_state;
    let start_id = RiskEngine::MAX_TRACKED_POSITIONS as u64 + 2;
    let end_id = (RiskEngine::MAX_TRACKED_POSITIONS * 2) as u64 + 1;
    for sid in start_id..=end_id {
        halted_2x_plus_1.risk.positions.push(PositionSnapshotEntry {
            security_id: sid,
            exchange_segment: ExchangeSegment::NseFno,
            info: PositionInfo {
                net_lots: 1,
                avg_entry_price: 100.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        });
    }
    assert_eq!(
        halted_2x_plus_1.risk.positions.len(),
        RiskEngine::MAX_TRACKED_POSITIONS * 2 + 1
    );
    let bad_2x_path = dir.join("halted-2x-plus-1.state.json");
    write_framed_state(&bad_2x_path, &halted_2x_plus_1);
    assert!(
        matches!(
            load_safety_state(&bad_2x_path),
            SafetyLoadOutcome::Corrupt { .. }
        ),
        "halted 2*MAX + 1 positions must fail closed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// P0 #2 — OMS Fill Price-Cap Parity across WS + REST Reconcile + Verify
// =========================================================================

#[tokio::test]
async fn test_wave44_oms_all_fill_paths_reject_above_max_plausible_mark_price() {
    let cap = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;

    // 1. WebSocket path (handle_order_update): wire_avg_price > MAX rejected
    // without advancing traded_qty, latching terminal Traded, or poisoning booked_baselines.
    let mut oms = make_dry_oms();
    let id = oms.place_order(sample_place_req(100, 25)).await.unwrap();

    // First legitimate sub-lot partial fill (10 units @ 100.0) -> carried remainder.
    let sub_ok = make_ws_update(&id, "PART_TRADED", 10, 100.0);
    assert!(oms.handle_order_update(&sub_ok).unwrap().is_none());
    assert_eq!(oms.order(&id).unwrap().traded_qty, 10);

    // Same-status PART_TRADED with implausible price (> cap) -> MUST reject.
    let sub_bad = make_ws_update(&id, "PART_TRADED", 35, cap + 1.0);
    assert!(oms.handle_order_update(&sub_bad).unwrap().is_none());
    {
        let o = oms.order(&id).unwrap();
        assert_eq!(o.status, OrderStatus::PartTraded);
        assert_eq!(
            o.traded_qty, 10,
            "same-status implausible fill must not advance traded_qty"
        );
        assert!((o.avg_traded_price - 100.0).abs() < 1e-9);
        assert!(o.needs_reconciliation);
    }

    // Transition to terminal TRADED with implausible price (> cap) -> MUST NOT latch Traded.
    let term_bad = make_ws_update(&id, "TRADED", 100, cap * 2.0);
    assert!(oms.handle_order_update(&term_bad).unwrap().is_none());
    {
        let o = oms.order(&id).unwrap();
        assert_eq!(
            o.status,
            OrderStatus::PartTraded,
            "implausible price must refuse latching terminal Traded"
        );
        assert_eq!(o.traded_qty, 10);
        assert!(o.needs_reconciliation);
    }

    // Safety snapshot booked_baselines must stay completely clean (every booked_avg <= cap).
    let snap = oms.snapshot_safety_state();
    for (_oid, _qty, booked_avg) in &snap.booked_baselines {
        assert!(*booked_avg <= cap);
    }

    // 2. WebSocket path: plausible wire_avg_price (0.9 * cap) whose computed incremental
    // delta_price exceeds MAX_PLAUSIBLE_MARK_PRICE -> MUST also reject without advancing
    // traded_qty or latching terminal!
    let id2 = oms.place_order(sample_place_req(1_025, 25)).await.unwrap();
    let first_1000 = make_ws_update(&id2, "PART_TRADED", 1_000, 100.0);
    let fill1 = oms
        .handle_order_update(&first_1000)
        .unwrap()
        .expect("1000 @ 100.0 succeeds");
    assert_eq!(fill1.fill_lots, 40);

    // Next 25 units raise cumulative VWAP to 0.9 * cap -> implied slice delta_price >> cap!
    let bad_delta = make_ws_update(&id2, "TRADED", 1_025, cap * 0.9);
    assert!(oms.handle_order_update(&bad_delta).unwrap().is_none());
    {
        let o = oms.order(&id2).unwrap();
        assert_eq!(
            o.status,
            OrderStatus::PartTraded,
            "computed delta_price > MAX must refuse terminal Traded latch"
        );
        assert_eq!(o.traded_qty, 1_000);
        assert!((o.avg_traded_price - 100.0).abs() < 1e-9);
        assert!(o.needs_reconciliation);
    }

    // 3. Exact inclusive ceiling `MAX_PLAUSIBLE_MARK_PRICE` on a fresh order succeeds
    // AND RiskEngine accepts the resulting FillEvent with zero book divergence!
    let id3 = oms.place_order(sample_place_req(25, 25)).await.unwrap();
    let exact_cap = make_ws_update(&id3, "TRADED", 25, cap);
    let fill_cap = oms
        .handle_order_update(&exact_cap)
        .unwrap()
        .expect("exact MAX_PLAUSIBLE_MARK_PRICE must succeed");
    assert!((fill_cap.avg_price - cap).abs() < 1e-6);

    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    risk.record_fill_in_segment(
        fill_cap.security_id,
        ExchangeSegment::NseFno,
        fill_cap.fill_lots,
        fill_cap.avg_price,
        fill_cap.lot_size,
    );
    assert_eq!(
        risk.net_lots_for_in_segment(fill_cap.security_id, ExchangeSegment::NseFno),
        1
    );
}

// =========================================================================
// P1 #5 — brutex_host::live_candles Stale-Only Bars Never Emit i64::MIN
// =========================================================================

#[test]
fn test_wave44_live_candles_stale_only_bar_never_emits_i64_min() {
    let key = InstrumentKey {
        security_id: 49_081,
        exchange_segment: 2,
    };
    let open_secs: u32 = 1_794_528_000 + 33_300; // 09:15:00 IST
    let ns = |s: u32| i64::from(s) * 1_000_000_000;
    let stale_vol = TradeVolume {
        delta: 0,
        first_session_delta: 0,
        stale: true,
        restart: false,
    };
    let fresh_vol = TradeVolume {
        delta: 10,
        first_session_delta: 10,
        stale: false,
        restart: false,
    };

    // Case 1: Bar opened and closed containing ONLY stale ticks -> real max exchange sec, NEVER i64::MIN!
    let mut book = LiveCandleBook::configure(&[key], &[5]).expect("configure");
    let mut out = ClosedBars::with_capacity(16);
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 1,
            ns(open_secs + 1),
            100.0,
            stale_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 4,
            ns(open_secs + 4),
            105.0,
            stale_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 2,
            ns(open_secs + 2),
            95.0,
            stale_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    book.on_clock(ns(open_secs + 5), &mut out);
    assert_eq!(out.bars().len(), 1);
    let bar = out.bars()[0];
    assert_ne!(bar.last_tick_exchange_secs, i64::MIN);
    assert_eq!(bar.last_tick_exchange_secs, i64::from(open_secs + 4));
    assert_eq!(
        (bar.open, bar.high, bar.low, bar.close),
        (100.0, 105.0, 95.0, 105.0)
    );

    // Case 2: Bar opens on stale tick at sec+4, THEN non-stale trade arrives at earlier sec+2 ->
    // non-stale trade MUST supersede close and reset close_is_stale = false.
    out.clear();
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 9,
            ns(open_secs + 9),
            200.0,
            stale_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 6,
            ns(open_secs + 6),
            180.0,
            fresh_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    // Subsequent stale tick at sec+9 widens high but MUST NOT overwrite the non-stale close.
    assert_eq!(
        book.on_trade(
            key,
            open_secs + 9,
            ns(open_secs + 9) + 50,
            220.0,
            stale_vol,
            &mut out
        ),
        TickVerdict::Accepted { late_frames: 0 }
    );
    book.on_clock(ns(open_secs + 10), &mut out);
    assert_eq!(out.bars().len(), 1);
    let bar2 = out.bars()[0];
    assert_eq!(bar2.close, 180.0);
    assert_eq!(bar2.last_tick_exchange_secs, i64::from(open_secs + 6));
    assert_eq!((bar2.open, bar2.high, bar2.low), (200.0, 220.0, 180.0));
}

// =========================================================================
// P1 #6 — WS Terminal Sub-Lot Remainder Flags needs_reconciliation
// =========================================================================

#[tokio::test]
async fn test_wave44_ws_terminal_sublot_remainder_flags_reconciliation() {
    let mut oms = make_dry_oms();

    // Case 1: Confirmed -> Cancelled with sub-lot traded_qty = 35 (lot_size = 25)
    let id1 = oms.place_order(sample_place_req(50, 25)).await.unwrap();
    let cancel_sub = make_ws_update(&id1, "CANCELLED", 35, 110.0);
    let fill = oms
        .handle_order_update(&cancel_sub)
        .unwrap()
        .expect("1 whole lot booked");
    assert_eq!(fill.fill_lots, 1);
    let o1 = oms.order(&id1).unwrap();
    assert_eq!(o1.status, OrderStatus::Cancelled);
    assert_eq!(o1.traded_qty, 35);
    assert!(
        o1.needs_reconciliation,
        "WS terminal order with sub-lot remainder (35 % 25 != 0) must flag needs_reconciliation"
    );

    // Case 2: Carried sub-lot 10 -> terminal EXPIRED with same qty 10
    let id2 = oms.place_order(sample_place_req(50, 25)).await.unwrap();
    assert!(
        oms.handle_order_update(&make_ws_update(&id2, "PART_TRADED", 10, 110.0))
            .unwrap()
            .is_none()
    );
    assert!(!oms.order(&id2).unwrap().needs_reconciliation);
    assert!(
        oms.handle_order_update(&make_ws_update(&id2, "EXPIRED", 10, 110.0))
            .unwrap()
            .is_none()
    );
    assert!(
        oms.order(&id2).unwrap().needs_reconciliation,
        "carried sub-lot remainder sealed terminal via WS must flag needs_reconciliation"
    );

    // Case 3: Negative control — exact lot multiple (50 % 25 == 0) stays clean
    let id3 = oms.place_order(sample_place_req(50, 25)).await.unwrap();
    let fill3 = oms
        .handle_order_update(&make_ws_update(&id3, "TRADED", 50, 110.0))
        .unwrap()
        .expect("2 whole lots booked");
    assert_eq!(fill3.fill_lots, 2);
    assert!(!oms.order(&id3).unwrap().needs_reconciliation);
}

// =========================================================================
// D4 — RiskEngine::check_entry_price_freshness & unpriced_open_position_count
// =========================================================================

#[test]
fn test_wave44_check_entry_price_freshness_gates_entries_never_exits() {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    let seg = ExchangeSegment::NseFno;
    let sid = 49_081;

    // Flat book: no price (None) or stale (> 5s) refuses entry; fresh (<= 5s) approves.
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 1, None, 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(6), 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(5), 5),
        RiskCheck::Approved
    );
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(0), 5),
        RiskCheck::Approved
    );

    // Open long +2 lots: partial exit (-1) and full exit (-2) are NEVER gated even with None / 999s!
    risk.record_fill_in_segment(sid, seg, 2, 100.0, 75);
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, -1, None, 5),
        RiskCheck::Approved
    );
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, -2, Some(999), 5),
        RiskCheck::Approved
    );

    // Reversal through flat (-3 against +2 -> net -1) opens new risk -> MUST be gated!
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, -3, None, 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    // Adding to existing long (+1 against +2 -> net +3) -> MUST be gated!
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(10), 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    // Different segment (BseFno) with same security_id is flat -> entry gated!
    assert!(matches!(
        risk.check_entry_price_freshness(sid, ExchangeSegment::BseFno, -1, None, 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
}

#[test]
fn test_wave44_unpriced_open_position_count_tracks_missing_marks() {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    let seg = ExchangeSegment::NseFno;
    assert_eq!(risk.unpriced_open_position_count(), 0);

    // Open 2 positions with no marks yet.
    risk.record_fill_in_segment(101, seg, 1, 100.0, 75);
    risk.record_fill_in_segment(102, seg, -2, 200.0, 75);
    assert_eq!(risk.unpriced_open_position_count(), 2);

    // Invalid marks (NaN, <= 0, > MAX) do NOT clear unpriced count.
    risk.update_market_price_in_segment(101, seg, f64::NAN);
    risk.update_market_price_in_segment(101, seg, -5.0);
    risk.update_market_price_in_segment(101, seg, RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0);
    assert_eq!(risk.unpriced_open_position_count(), 2);

    // Valid mark on 101 lowers count to 1.
    risk.update_market_price_in_segment(101, seg, 105.0);
    assert_eq!(risk.unpriced_open_position_count(), 1);

    // Closing 102 drops unpriced count to 0 (flat positions are not counted).
    risk.record_fill_in_segment(102, seg, 2, 195.0, 75);
    assert_eq!(risk.unpriced_open_position_count(), 0);

    // Daily reset clears count cleanly.
    risk.record_fill_in_segment(103, seg, 1, 50.0, 75);
    assert_eq!(risk.unpriced_open_position_count(), 1);
    risk.reset_daily();
    assert_eq!(risk.unpriced_open_position_count(), 0);
}

// =========================================================================
// Property Tests
// =========================================================================

proptest! {
    /// Any arbitrary sequence of stale and non-stale ticks in `LiveCandleBook`
    /// must NEVER emit `ClosedBar::last_tick_exchange_secs == i64::MIN`, and
    /// every emitted bar's `last_tick_exchange_secs` must lie inside its bucket.
    #[test]
    fn proptest_wave44_live_candles_never_emits_i64_min_exchange_secs(
        ticks in prop::collection::vec(
            (0u32..15u32, 10u32..5000u32, any::<bool>()),
            1..40,
        )
    ) {
        let key = InstrumentKey { security_id: 77, exchange_segment: 2 };
        let base: u32 = 1_794_528_000 + 33_300;
        let mut book = LiveCandleBook::configure(&[key], &[5]).expect("configure");
        let mut out = ClosedBars::with_capacity(64);
        let mut max_secs: u32 = base;

        for (offset, px_paise, is_stale) in ticks {
            let secs = base + offset;
            if secs > max_secs {
                max_secs = secs;
            }
            let receipt_ns = i64::from(max_secs) * 1_000_000_000;
            let vol = TradeVolume {
                delta: if is_stale { 0 } else { 1 },
                first_session_delta: if is_stale { 0 } else { 1 },
                stale: is_stale,
                restart: false,
            };
            let _ = book.on_trade(key, secs, receipt_ns, f64::from(px_paise) / 100.0, vol, &mut out);
        }
        book.on_clock(i64::from(max_secs + 10) * 1_000_000_000, &mut out);

        for bar in out.bars() {
            prop_assert_ne!(bar.last_tick_exchange_secs, i64::MIN);
            prop_assert!(bar.last_tick_exchange_secs >= bar.bucket_open_secs);
            prop_assert!(bar.last_tick_exchange_secs < bar.bucket_end_secs);
        }
    }

    /// Any WS fill carrying `avg_traded_price > RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`
    /// must be rejected without advancing `traded_qty` or sealing terminal status.
    #[test]
    fn proptest_wave44_oms_fill_price_cap_parity(
        excess in 0.01f64..1e12f64,
        lots in 1i64..10i64,
        terminal in any::<bool>(),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let cap = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
        rt.block_on(async {
            let mut oms = make_dry_oms();
            let id = oms.place_order(sample_place_req(lots * 25, 25)).await.unwrap();
            let status = if terminal { "TRADED" } else { "PART_TRADED" };
            let upd = make_ws_update(&id, status, lots * 25, cap + excess);
            let fill = oms.handle_order_update(&upd).unwrap();
            prop_assert!(fill.is_none());
            let o = oms.order(&id).unwrap();
            prop_assert_eq!(o.traded_qty, 0);
            prop_assert!(!o.is_terminal());
            prop_assert!(o.needs_reconciliation);
            Ok(())
        })?;
    }
}

// =========================================================================
// Fix-3 Regression Tests — Findings #1, #6, #8
// =========================================================================

#[test]
fn test_wave44_fix3_reconciliation_price_cap_fallback_and_dedup() {
    use std::collections::HashMap;
    use tickvault_trading::oms::reconciliation::reconcile_orders;
    use tickvault_trading::oms::types::{DhanOrderResponse, ManagedOrder};

    let cap = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
    let mut oms_orders: HashMap<String, ManagedOrder> = HashMap::new();
    oms_orders.insert(
        "ORD-1".to_owned(),
        ManagedOrder {
            order_id: "ORD-1".to_owned(),
            correlation_id: "corr-1".to_owned(),
            security_id: 49_081,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 50,
            price: 150.0,
            trigger_price: 0.0,
            status: OrderStatus::Pending,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 25,
            created_at_us: 0,
            updated_at_us: 0,
            needs_reconciliation: false,
            modification_count: 0,
        },
    );

    let make_row =
        |status: &str, filled_qty: i64, avg_px: f64, traded_px: f64| -> DhanOrderResponse {
            let mut r: DhanOrderResponse =
                serde_json::from_str("{}").expect("default DhanOrderResponse");
            r.order_id = "ORD-1".to_owned();
            r.order_status = status.to_owned();
            r.filled_qty = filled_qty;
            r.traded_quantity = filled_qty;
            r.average_traded_price = avg_px;
            r.traded_price = traded_px;
            r
        };

    // 1. Corrupt average_traded_price (1e9 > MAX_PLAUSIBLE_MARK_PRICE) falls back
    // to valid traded_price (150.0).
    let rows_fallback = vec![make_row("TRADED", 50, 1e9, 150.0)];
    let (_rep, updates) = reconcile_orders(&oms_orders, &rows_fallback);
    assert_eq!(updates.len(), 1);
    assert!((updates[0].avg_traded_price - 150.0).abs() < 1e-9);

    // 2. Duplicate-row dedup: corrupt higher-qty row (1e9, traded_price=0.0) MUST NOT
    // overwrite a valid existing filled row (25 @ 150.0).
    let rows_valid_first = vec![
        make_row("PART_TRADED", 25, 150.0, 150.0),
        make_row("TRADED", 50, cap + 1.0, 0.0),
    ];
    let (_rep2, updates2) = reconcile_orders(&oms_orders, &rows_valid_first);
    assert_eq!(updates2.len(), 1);
    assert_eq!(updates2[0].traded_qty, 25);
    assert!((updates2[0].avg_traded_price - 150.0).abs() < 1e-9);

    // 3. Duplicate-row dedup: valid incoming row DOES overwrite corrupt existing row.
    let rows_corrupt_first = vec![
        make_row("TRADED", 50, cap + 1.0, 0.0),
        make_row("PART_TRADED", 25, 150.0, 150.0),
    ];
    let (_rep3, updates3) = reconcile_orders(&oms_orders, &rows_corrupt_first);
    assert_eq!(updates3.len(), 1);
    assert_eq!(updates3[0].traded_qty, 25);
    assert!((updates3[0].avg_traded_price - 150.0).abs() < 1e-9);
}

#[test]
fn test_wave44_fix3_2x_position_cap_rejects_manual_halt_and_none_reason() {
    let dir = std::env::temp_dir().join(format!(
        "tv-wave44-fix3-cap-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    let mut positions = Vec::with_capacity(RiskEngine::MAX_TRACKED_POSITIONS + 1);
    for sid in 1..=(RiskEngine::MAX_TRACKED_POSITIONS as u64 + 1) {
        positions.push(PositionSnapshotEntry {
            security_id: sid,
            exchange_segment: ExchangeSegment::NseFno,
            info: PositionInfo {
                net_lots: 1,
                avg_entry_price: 100.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        });
    }

    let make_state = |halted: bool, halt_reason: Option<RiskBreach>| TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_800,
        reset_epoch: 20_799,
        saved_at_epoch_secs: 1_796_200_000,
        risk: tickvault_trading::safety_state::RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted,
            halt_reason,
            positions: positions.clone(),
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: empty_budget_snap(),
            paper_order_counter: 1,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: vec![],
        },
    };

    // Resumable ManualHalt and None reason MUST be rejected by BOTH safety_state and RiskEngine!
    for (tag, halted, reason) in [
        ("manual-halt", true, Some(RiskBreach::ManualHalt)),
        ("halted-none", true, None),
        ("unhalted-none", false, None),
    ] {
        let state = make_state(halted, reason);
        let path = dir.join(format!("{tag}.state.json"));
        write_framed_state(&path, &state);
        assert!(
            matches!(load_safety_state(&path), SafetyLoadOutcome::Corrupt { .. }),
            "load_safety_state must reject > MAX positions for {tag}"
        );
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        assert_eq!(
            risk.restore_safety_state(&state.risk),
            Err("risk_positions_exceed_cap"),
            "RiskEngine::restore_safety_state must reject > MAX positions for {tag}"
        );
    }

    // Non-resumable halts (PositionCapacityExhausted / MaxDailyLossExceeded) remain accepted.
    for (tag, reason) in [
        ("cap-exhausted", RiskBreach::PositionCapacityExhausted),
        ("daily-loss", RiskBreach::MaxDailyLossExceeded),
    ] {
        let state = make_state(true, Some(reason));
        let path = dir.join(format!("{tag}.state.json"));
        write_framed_state(&path, &state);
        assert!(
            matches!(load_safety_state(&path), SafetyLoadOutcome::Loaded(_)),
            "load_safety_state must accept > MAX positions for {tag}"
        );
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        assert!(
            risk.restore_safety_state(&state.risk).is_ok(),
            "RiskEngine::restore_safety_state must accept > MAX positions for {tag}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave44_fix3_live_candles_stale_only_close_is_order_independent() {
    let key = InstrumentKey {
        security_id: 49_081,
        exchange_segment: 2,
    };
    let open_secs: u32 = 1_794_528_000 + 33_300;
    let ns = |s: u32| i64::from(s) * 1_000_000_000;
    let stale_vol = TradeVolume {
        delta: 0,
        first_session_delta: 0,
        stale: true,
        restart: false,
    };

    // Same set of stale ticks in two different arrival orders MUST emit the
    // exact same close (latest exchange sec's price = 105.0) and timestamp.
    for order in [
        [(1u32, 100.0f64), (4, 105.0), (2, 95.0)],
        [(4u32, 105.0f64), (1, 100.0), (2, 95.0)],
        [(2u32, 95.0f64), (1, 100.0), (4, 105.0)],
    ] {
        let mut book = LiveCandleBook::configure(&[key], &[5]).expect("configure");
        let mut out = ClosedBars::with_capacity(8);
        for (i, (off, px)) in order.into_iter().enumerate() {
            let _ = book.on_trade(
                key,
                open_secs + off,
                ns(open_secs + 4) + i as i64,
                px,
                stale_vol,
                &mut out,
            );
        }
        book.on_clock(ns(open_secs + 5), &mut out);
        assert_eq!(out.bars().len(), 1);
        let bar = out.bars()[0];
        assert_eq!(bar.close, 105.0, "order={order:?}");
        assert_eq!(bar.last_tick_exchange_secs, i64::from(open_secs + 4));
        assert_eq!((bar.high, bar.low), (105.0, 95.0));
    }
}

#[test]
fn test_wave44_check_entry_price_freshness_boundary_limits_and_zero() {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    let sid = 77_001;
    let seg = ExchangeSegment::NseFno;

    // Boundary: zero max_age_secs accepts age == 0 and rejects age == 1 and None.
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(0), 0),
        RiskCheck::Approved
    );
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(1), 0),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 0, None, 0),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));

    // Boundary: u64::MAX age and max_age_secs exact equality vs u64::MAX - 1.
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(u64::MAX), u64::MAX),
        RiskCheck::Approved
    );
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, 1, Some(u64::MAX), u64::MAX - 1),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));

    // Boundary: extreme i32::MIN / i32::MAX lots never overflow saturating_add.
    risk.record_fill_in_segment(sid, seg, 5, 100.0, 25);
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, i32::MIN, None, 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    assert!(matches!(
        risk.check_entry_price_freshness(sid, seg, i32::MAX, None, 5),
        RiskCheck::Rejected {
            breach: RiskBreach::HeldPriceStale,
            ..
        }
    ));
    // Exact full exit (-5) is always approved even with max_age_secs = 0 and None price.
    assert_eq!(
        risk.check_entry_price_freshness(sid, seg, -5, None, 0),
        RiskCheck::Approved
    );
}

#[test]
fn test_wave44_unpriced_open_position_count_boundary_zero_and_extreme() {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(risk.unpriced_open_position_count(), 0);

    // Same security_id across two distinct segments must track independently.
    risk.record_fill_in_segment(55_001, ExchangeSegment::NseFno, 1, 100.0, 25);
    risk.record_fill_in_segment(55_001, ExchangeSegment::BseFno, -1, 100.0, 25);
    assert_eq!(risk.unpriced_open_position_count(), 2);

    // Boundary invalid marks: 0.0, -0.0, -MIN_POSITIVE, +Inf, -Inf, NaN, MAX + 1.0.
    for bad in [
        0.0,
        -0.0,
        -f64::MIN_POSITIVE,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
    ] {
        risk.update_market_price_in_segment(55_001, ExchangeSegment::NseFno, bad);
    }
    assert_eq!(risk.unpriced_open_position_count(), 2);

    // Exact upper boundary MAX_PLAUSIBLE_MARK_PRICE is valid; clears NseFno only.
    risk.update_market_price_in_segment(
        55_001,
        ExchangeSegment::NseFno,
        RiskEngine::MAX_PLAUSIBLE_MARK_PRICE,
    );
    assert_eq!(risk.unpriced_open_position_count(), 1);

    // Exact smallest positive finite price clears BseFno.
    risk.update_market_price_in_segment(55_001, ExchangeSegment::BseFno, f64::MIN_POSITIVE);
    assert_eq!(risk.unpriced_open_position_count(), 0);
}
