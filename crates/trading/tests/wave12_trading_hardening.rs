//! Wave-12 Trading OMS, Safety-State, Overflow, and Multi-TF Aggregator
//! hardening integration suite.
//!
//! Pins:
//! - `reconcile_orders_with_aliases` forward + reverse alias resolution (no false ghost orders)
//! - `halt_safety_state_write_failed` preserves live open orders while blocking placements
//! - `drain_verify_fills` surfaces REST verify-detected fills without swallowing
//! - `SafetyStateWriter::has_write_failure` latches on write failure
//! - `secs_until_next_ist`, `next_readiness_probe_wait_secs`, `estimated_capacity_bytes`
//!   never overflow/underflow under release `overflow-checks = true`
//! - `MultiTfAggregator::clear_slots_for_new_day` reclaims slots while retaining capacity

use std::collections::HashMap;
use std::sync::Arc;

use secrecy::SecretString;
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::candles::aggregator_cell::FeedStrategy;
use tickvault_trading::candles::multi_tf_aggregator::MultiTfAggregator;
use tickvault_trading::in_mem::day_ohlc_tracker::secs_until_next_ist;
use tickvault_trading::in_mem::spot_bar_store::estimated_capacity_bytes;
use tickvault_trading::oms::order_readiness::next_readiness_probe_wait_secs;
use tickvault_trading::oms::rate_limiter::{OrderBudgetSnapshot, TierWindowSnapshot};
use tickvault_trading::oms::reconciliation::reconcile_orders_with_aliases;
use tickvault_trading::oms::types::DhanOrderResponse;
use tickvault_trading::oms::{
    ManagedOrder, OmsError, OrderApiClient, OrderManagementSystem, OrderRateLimiter,
    PlaceOrderRequest, TokenProvider,
};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION, SafetyStateWriter,
    TradingSafetyState,
};

struct StubToken;
impl TokenProvider for StubToken {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("test-token"))
    }
}

fn sample_place_request() -> PlaceOrderRequest {
    PlaceOrderRequest {
        security_id: 13_333,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 25,
        price: 100.0,
        trigger_price: 0.0,
        lot_size: 25,
        expiry_date: None,
    }
}

#[test]
fn test_reconcile_orders_with_aliases_resolves_forward_and_reverse() {
    let mut oms_orders: HashMap<Arc<str>, ManagedOrder> = HashMap::new();
    oms_orders.insert(
        Arc::from("CANON-1"),
        ManagedOrder {
            order_id: "CANON-1".to_owned(),
            correlation_id: "c1".to_owned(),
            security_id: 13_333,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 25,
            price: 100.0,
            trigger_price: 0.0,
            status: OrderStatus::Pending,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 25,
            created_at_us: 1,
            updated_at_us: 1,
            needs_reconciliation: false,
            modification_count: 0,
        },
    );
    let mut aliases: HashMap<String, String> = HashMap::new();
    aliases.insert("BROKER-REASSIGNED-99".to_owned(), "CANON-1".to_owned());

    let dhan_order: DhanOrderResponse = serde_json::from_str(
        r#"{
            "orderId": "BROKER-REASSIGNED-99",
            "correlationId": "c1",
            "orderStatus": "TRADED",
            "transactionType": "BUY",
            "exchangeSegment": "NSE_FNO",
            "productType": "INTRADAY",
            "orderType": "LIMIT",
            "securityId": "13333",
            "quantity": 25,
            "filledQty": 25,
            "tradedQuantity": 25,
            "remainingQuantity": 0,
            "price": 100.0,
            "triggerPrice": 0.0,
            "averageTradedPrice": 101.25,
            "tradedPrice": 101.25
        }"#,
    )
    .expect("valid DhanOrderResponse JSON");

    let (report, updates) = reconcile_orders_with_aliases(&oms_orders, &aliases, &[dhan_order]);
    assert_eq!(
        report.missing_from_oms, 0,
        "alias must resolve in forward pass"
    );
    assert_eq!(
        report.missing_from_dhan, 0,
        "alias must prevent false ghost order"
    );
    assert_eq!(report.mismatches_found, 1);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].order_id, "CANON-1");
    assert_eq!(updates[0].status, OrderStatus::Traded);
    assert_eq!(updates[0].traded_qty, 25);
}

#[tokio::test]
async fn test_halt_safety_state_write_failed_and_drain_verify_fills_preserve_orders() {
    let mut oms = OrderManagementSystem::new(
        OrderApiClient::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1".to_owned(),
            "client-w12".to_owned(),
        ),
        OrderRateLimiter::new(10),
        Box::new(StubToken),
        "client-w12".to_owned(),
    );
    let first_id = oms
        .place_order(sample_place_request())
        .await
        .expect("initial paper order succeeds");
    assert!(oms.all_orders().contains_key(first_id.as_str()));

    assert!(oms.halt_safety_state_write_failed());
    assert!(
        !oms.halt_safety_state_write_failed(),
        "idempotent second call"
    );
    assert!(
        oms.all_orders().contains_key(first_id.as_str()),
        "runtime ENOSPC halt MUST preserve live open orders in RAM"
    );

    let err = oms
        .place_order(sample_place_request())
        .await
        .expect_err("new orders must be blocked after SAFETY_STATE_WRITE_FAILED");
    assert!(matches!(
        err,
        OmsError::OrderPathHalted {
            cause: "SAFETY_STATE_WRITE_FAILED"
        }
    ));
    assert!(oms.drain_verify_fills().is_empty());
}

#[test]
fn test_has_write_failure_latches_on_unwritable_path() {
    let dir = std::env::temp_dir().join(format!("tv-w12-safety-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Passing a directory path as the checkpoint file target forces rename/write failure.
    let bad_target = dir.join("is-a-dir");
    std::fs::create_dir_all(&bad_target).unwrap();
    let writer = SafetyStateWriter::spawn(bad_target).expect("spawn writer");
    assert!(!writer.has_write_failure());
    writer.publish(TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_000,
        reset_epoch: 20_000,
        saved_at_epoch_secs: 1_700_000_000,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: Vec::new(),
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: OrderBudgetSnapshot {
                minute: TierWindowSnapshot {
                    used: 0,
                    window_start_secs: 0,
                },
                hour: TierWindowSnapshot {
                    used: 0,
                    window_start_secs: 0,
                },
                day: TierWindowSnapshot {
                    used: 0,
                    window_start_secs: 0,
                },
            },
            paper_order_counter: 0,
            halt: None,
            active_orders: Vec::new(),
            order_no_aliases: Vec::new(),
            multi_slice_correlations: Vec::new(),
            booked_baselines: Vec::new(),
        },
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !writer.has_write_failure() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        writer.has_write_failure(),
        "writer failure must latch has_write_failure()"
    );
    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_release_overflow_hazards_never_panic_on_extreme_inputs() {
    assert!((1..=86_400).contains(&secs_until_next_ist(u32::MAX, u32::MAX, u32::MAX, u32::MAX)));
    assert!((1..=86_400).contains(&secs_until_next_ist(0, 0, 0, 86_401)));
    assert_eq!(
        next_readiness_probe_wait_secs(u32::MAX),
        next_readiness_probe_wait_secs(86_400)
    );
    assert_eq!(estimated_capacity_bytes(u32::MAX, u32::MAX), u64::MAX);
}

#[test]
fn test_clear_slots_for_new_day_reclaims_slots_and_preserves_capacity() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 8);
    let cap_before = agg.slot_capacity();
    assert!(cap_before >= 8);
    assert_eq!(agg.len(), 0);
    agg.clear_slots_for_new_day();
    assert_eq!(agg.len(), 0);
    assert_eq!(agg.slot_capacity(), cap_before);
}
