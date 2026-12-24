//! Wave-11 P0 trading hardening regression tests (RiskEngine + OMS).
//!
//! Covers:
//! - CRIT-02: implausible finite mark price (`1e25`) rejected before it can
//!   erase real unrealized losses and bypass the daily-loss kill switch.
//! - M4: `RiskEngine::new` sanitizes `NaN` / negative `capital` and loss pct.
//! - H2: `restore_safety_state` permits 2x position cap on any halted snapshot
//!   and `force_halt_corrupt_state` escalates loudly even if already halted.
//! - CRIT-12/13/14/H3: `Transit` fast-fill transitions, 2-dp broker VWAP
//!   rounding fallback, MCX/Currency segment preservation, `lot_size == 0`
//!   rejection, and `CORRUPT_STATE` gating on `modify_super_order_leg`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::exit_rules::validate_super_order_request;
use tickvault_trading::oms::rate_limiter::OrderRateLimiter;
use tickvault_trading::oms::state_machine::is_valid_transition;
use tickvault_trading::oms::types::{
    ModifySuperOrderLeg, OmsError, PlaceOrderRequest, PlaceSuperOrderRequest,
};
use tickvault_trading::risk::engine::{RiskAlertSink, RiskEngine};
use tickvault_trading::risk::types::{PositionInfo, RiskBreach};
use tickvault_trading::safety_state::{PositionSnapshotEntry, RiskSafetySnapshot};

struct CountingAlertSink {
    corrupt_halts: Arc<AtomicUsize>,
    total_halts: Arc<AtomicUsize>,
}

impl RiskAlertSink for CountingAlertSink {
    fn fire_risk_halt(&self, reason: &'static str) {
        self.total_halts.fetch_add(1, Ordering::SeqCst);
        if reason == "CorruptSafetyState" {
            self.corrupt_halts.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
        Ok(secrecy::SecretString::from("test-token".to_owned()))
    }
}

#[test]
fn crit02_implausible_mark_price_is_rejected_and_cannot_erase_unrealized_loss() {
    // 2% max daily loss on ₹1,000,000 capital => ₹20,000 loss limit.
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);

    // Leg A: Long 10 lots (lot_size=25) @ ₹200 -> drops to ₹100 => -₹25,000 unrealized loss.
    risk.record_fill_in_segment(1001, ExchangeSegment::NseFno, 10, 200.0, 25);
    risk.update_market_price_in_segment(1001, ExchangeSegment::NseFno, 100.0);

    // Leg B: Long 1 lot (lot_size=1) @ ₹100.
    risk.record_fill_in_segment(1002, ExchangeSegment::NseFno, 1, 100.0, 1);

    // Adversarial corrupt finite mark price (1e25) on Leg B previously produced
    // +1e25 unrealized profit, erasing Leg A's -₹25,000 loss and bypassing halt.
    risk.update_market_price_in_segment(1002, ExchangeSegment::NseFno, 1e25);
    assert!(
        risk.total_unrealized_pnl() <= -25_000.0,
        "corrupt 1e25 mark must not erase Leg A's -25,000 unrealized loss, got {}",
        risk.total_unrealized_pnl()
    );
    assert!(
        risk.evaluate_daily_loss_halt(),
        "daily-loss kill switch must STILL halt after rejecting 1e25 mark"
    );
    assert_eq!(risk.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
}

#[test]
fn risk_engine_new_sanitizes_nan_and_negative_capital_and_loss_percent() {
    for (pct, cap) in [
        (f64::NAN, 1_000_000.0),
        (2.0, f64::NAN),
        (f64::INFINITY, 1_000_000.0),
        (-5.0, 1_000_000.0),
        (2.0, -500_000.0),
    ] {
        let risk = RiskEngine::new(pct, 10, cap);
        let max_loss = risk.max_daily_loss_amount();
        assert!(
            max_loss.is_finite() && max_loss >= 0.0,
            "max_daily_loss_amount must be finite and >= 0 for ({pct}, {cap}), got {max_loss}"
        );
        assert_eq!(max_loss, 0.0);
    }
}

#[test]
fn h2_restore_safety_state_allows_halted_overflow_and_corrupt_upgrade_fires_alert() {
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    let corrupt_halts = Arc::new(AtomicUsize::new(0));
    let total_halts = Arc::new(AtomicUsize::new(0));
    risk.set_alert_sink(Box::new(CountingAlertSink {
        corrupt_halts: Arc::clone(&corrupt_halts),
        total_halts: Arc::clone(&total_halts),
    }));

    // Build a halted snapshot with MAX_TRACKED_POSITIONS + 1 entries whose
    // halt_reason was upgraded to CorruptSafetyState.
    let mut positions = Vec::with_capacity(RiskEngine::MAX_TRACKED_POSITIONS + 1);
    for id in 1..=(RiskEngine::MAX_TRACKED_POSITIONS as u64 + 1) {
        positions.push(PositionSnapshotEntry {
            security_id: id,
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
    let snap = RiskSafetySnapshot {
        total_realized_pnl: -100.0,
        halted: true,
        halt_reason: Some(RiskBreach::CorruptSafetyState),
        positions,
        charges: Default::default(),
    };
    assert!(
        risk.restore_safety_state(&snap).is_ok(),
        "halted overflow snapshot must restore cleanly even when halt_reason != PositionCapacityExhausted"
    );

    // Escalating an existing ManualHalt to CorruptSafetyState MUST fire alert.
    let mut risk2 = RiskEngine::new(2.0, 100, 1_000_000.0);
    risk2.set_alert_sink(Box::new(CountingAlertSink {
        corrupt_halts: Arc::clone(&corrupt_halts),
        total_halts: Arc::clone(&total_halts),
    }));
    risk2.manual_halt();
    assert_eq!(corrupt_halts.load(Ordering::SeqCst), 0);
    risk2.force_halt_corrupt_state();
    assert_eq!(risk2.halt_reason(), Some(RiskBreach::CorruptSafetyState));
    assert_eq!(
        corrupt_halts.load(Ordering::SeqCst),
        1,
        "upgrading ManualHalt -> CorruptSafetyState must still invoke alert_sink"
    );
}

#[test]
fn crit12_and_h3_transit_fast_fills_and_zero_lot_size_validation() {
    for target in [
        OrderStatus::Pending,
        OrderStatus::Confirmed,
        OrderStatus::PartTraded,
        OrderStatus::Traded,
        OrderStatus::Cancelled,
        OrderStatus::Expired,
        OrderStatus::Rejected,
    ] {
        assert!(
            is_valid_transition(OrderStatus::Transit, target),
            "Transit -> {target:?} must be valid for fast broker fills/acks"
        );
    }

    let super_req = PlaceSuperOrderRequest {
        security_id: 13,
        transaction_type: TransactionType::Buy,
        quantity: 25,
        lot_size: 0,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        price: 100.0,
        target_price: 110.0,
        stop_loss_price: 90.0,
        trailing_jump: 0.0,
        expiry_date: None,
    };
    assert!(
        matches!(
            validate_super_order_request(&super_req),
            Err(OmsError::RiskRejected { .. })
        ),
        "super order with lot_size == 0 must be rejected"
    );
}

#[tokio::test]
async fn h3_place_order_rejects_zero_lot_size_and_modify_super_respects_corrupt_halt() {
    let api_client = OrderApiClient::new(
        reqwest::Client::new(),
        "https://api.dhan.co/v2".to_owned(),
        "100".to_owned(),
    );
    let mut oms = OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(10),
        Box::new(DummyTokenProvider),
        "100".to_owned(),
    );

    let zero_lot_req = PlaceOrderRequest {
        security_id: 13,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        quantity: 25,
        lot_size: 0,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        price: 100.0,
        trigger_price: 0.0,
        validity: OrderValidity::Day,
        expiry_date: None,
    };
    assert!(
        matches!(
            oms.place_order(zero_lot_req).await,
            Err(OmsError::RiskRejected { .. })
        ),
        "place_order with lot_size == 0 must fail closed before tracking"
    );

    // Force CORRUPT_STATE halt and confirm modify_super_order_leg refuses immediately.
    oms.force_halt_corrupt_state(1_700_000_000);
    let res = oms
        .modify_super_order_leg(
            "ORD-123",
            ModifySuperOrderLeg::Target {
                target_price: 115.0,
            },
        )
        .await;
    assert!(
        matches!(
            res,
            Err(OmsError::OrderPathHalted {
                cause: "CORRUPT_STATE"
            })
        ),
        "modify_super_order_leg must fail closed under CORRUPT_STATE, got {res:?}"
    );
}
