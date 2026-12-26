//! Wave-33 extreme boundary, concurrency, HTTP-429, and property-based tests
//! for `tickvault-trading`.
//!
//! Covers all Wave-33 Lane-3 fixes through public APIs:
//! 1. Post-restore `resolve_fill_delta_price` fallback via `restore_safety_state`
//!    + WS fill (zero 20× price fabrication when prior `avg_traded_price == 0.0`).
//! 2. Super-order `order_no_aliases` resolution across `super_order`,
//!    `modify_super_order_leg`, `cancel_super_order_leg`, and `verify_order_execution`.
//! 3. `reconcile_orders_with_active_aliases` canonical-ID deduplication across
//!    aliased, duplicate, conflicting, and unknown-status broker rows (+ proptest).
//! 4. `OrderApiClient` uniform HTTP 429 rate-limit classification across all 5
//!    EDIS and statements endpoints (`generate_tpin`, `generate_edis_form`,
//!    `inquire_edis_approval`, `get_ledger`, `get_trade_history`).
//! 5. `TickGapTracker` `tv_stale_ltp_instruments` gauge reset/active count and
//!    4-bucket static-literal `tv_tick_backwards_jump_total` counter labels.
//! 6. `MarginGate` static-literal `tv_margin_gate_verdicts_total` emission.
//! 7. `SafetyStateWriter` concurrent symlink/relative-path epoch race fencing.
//! 8. `brutex_host::replay::replay` `compare_signal` verification of
//!    `g.key == s.key`, `g.timeframe == tf`, and `g.at_ist_secs == open_ist_secs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use proptest::prelude::*;
use secrecy::SecretString;
use tickvault_common::config::DhanMarginGateConfig;
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::types::ExchangeSegment;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use tickvault_trading::brutex_host::check_files::{
    CheckBar, CheckValues, SignalKind, SignalRow, ValueRowExpected,
};
use tickvault_trading::brutex_host::engine::{
    BarInput, IntentSink, ReferenceDouble, StrategyEngine, TickInput,
};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};
use tickvault_trading::brutex_host::replay::replay;
use tickvault_trading::brutex_host::{InstrumentKey, Refusal};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::margin_gate::{MarginGate, MarginVerdict};
use tickvault_trading::oms::rate_limiter::{
    OrderBudgetSnapshot, OrderRateLimiter, TierWindowSnapshot,
};
use tickvault_trading::oms::reconciliation::{
    reconcile_orders, reconcile_orders_with_active_aliases, reconcile_orders_with_aliases,
};
use tickvault_trading::oms::types::{
    DhanOrderResponse, EdisFormRequest, ExecutionVerdict, ManagedOrder, MarginCalculatorRequest,
    ModifySuperOrderLeg, OmsError, OrderLeg, PlaceSuperOrderRequest,
};
use tickvault_trading::risk::tick_gap_tracker::{BackwardsJumpResult, TickGapTracker};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION, SafetyLoadOutcome,
    SafetyStateWriter, TradingSafetyState, load_safety_state,
};

// ---------------------------------------------------------------------------
// Shared capturing metrics recorder for gauge + static-literal counter checks
// ---------------------------------------------------------------------------

struct AtomicGaugeHandle(Arc<AtomicU64>);

impl metrics::GaugeFn for AtomicGaugeHandle {
    fn increment(&self, value: f64) {
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(cur) + value).to_bits();
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
    }
    fn decrement(&self, value: f64) {
        self.increment(-value);
    }
    fn set(&self, value: f64) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }
}

struct AtomicCounterHandle(Arc<AtomicU64>);

impl metrics::CounterFn for AtomicCounterHandle {
    fn increment(&self, value: u64) {
        self.0.fetch_add(value, Ordering::Relaxed);
    }
    fn absolute(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct CapturingRecorder {
    counters: Mutex<HashMap<String, Arc<AtomicU64>>>,
    gauges: Mutex<HashMap<String, Arc<AtomicU64>>>,
}

impl CapturingRecorder {
    fn key_string(key: &metrics::Key) -> String {
        let mut labels: Vec<String> = key
            .labels()
            .map(|l| format!("{}={}", l.key(), l.value()))
            .collect();
        labels.sort();
        if labels.is_empty() {
            key.name().to_owned()
        } else {
            format!("{}{{{}}}", key.name(), labels.join(","))
        }
    }

    fn counter_value(&self, full_key: &str) -> u64 {
        self.counters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(full_key)
            .map_or(0, |a| a.load(Ordering::Relaxed))
    }

    fn gauge_value(&self, full_key: &str) -> Option<f64> {
        self.gauges
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(full_key)
            .map(|a| f64::from_bits(a.load(Ordering::Relaxed)))
    }
}

impl metrics::Recorder for &'static CapturingRecorder {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        let k = CapturingRecorder::key_string(key);
        let cell = Arc::clone(
            self.counters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(k)
                .or_default(),
        );
        metrics::Counter::from_arc(Arc::new(AtomicCounterHandle(cell)))
    }
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        let k = CapturingRecorder::key_string(key);
        let cell = Arc::clone(
            self.gauges
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(k)
                .or_default(),
        );
        metrics::Gauge::from_arc(Arc::new(AtomicGaugeHandle(cell)))
    }
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

static TEST_RECORDER: OnceLock<&'static CapturingRecorder> = OnceLock::new();

fn test_recorder() -> &'static CapturingRecorder {
    TEST_RECORDER.get_or_init(|| {
        let rec: &'static CapturingRecorder = Box::leak(Box::new(CapturingRecorder::default()));
        let _ = metrics::set_global_recorder(rec);
        rec
    })
}

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("wave33-jwt"))
    }
}

fn make_dry_oms() -> OrderManagementSystem {
    let api_client = OrderApiClient::new(
        reqwest::Client::new(),
        "https://api.dhan.co/v2".to_owned(),
        "100".to_owned(),
    );
    OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(100),
        Box::new(DummyTokenProvider),
        "100".to_owned(),
    )
}

fn make_managed_order(order_id: &str, status: OrderStatus) -> ManagedOrder {
    ManagedOrder {
        order_id: order_id.to_owned(),
        correlation_id: format!("corr-{order_id}"),
        security_id: 49_081,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 1_000,
        price: 100.0,
        trigger_price: 0.0,
        status,
        traded_qty: 0,
        avg_traded_price: 0.0,
        lot_size: 25,
        created_at_us: 0,
        updated_at_us: 0,
        needs_reconciliation: false,
        modification_count: 0,
    }
}

fn make_dhan_row(
    order_id: &str,
    status: &str,
    filled_qty: i64,
    avg_price: f64,
) -> DhanOrderResponse {
    let mut row: DhanOrderResponse = serde_json::from_str("{}").expect("default DhanOrderResponse");
    row.order_id = order_id.to_owned();
    row.order_status = status.to_owned();
    row.filled_qty = filled_qty;
    row.traded_quantity = filled_qty;
    row.average_traded_price = avg_price;
    row.traded_price = avg_price;
    row
}

async fn start_fixed_status_mock(
    status: u16,
    body: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock tcp listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://{addr}"), handle)
}

// ===========================================================================
// 1. Post-restore resolve_fill_delta_price (zero 20x price fabrication)
// ===========================================================================

#[test]
fn test_wave33_post_restore_missing_old_avg_never_fabricates_20x_fill_price() {
    let mut oms = make_dry_oms();
    let mut partial = make_managed_order("RESTORED-1", OrderStatus::PartTraded);
    partial.traded_qty = 950;
    partial.avg_traded_price = 0.0; // Missing prior avg after snapshot restore

    let snap = OmsSafetySnapshot {
        order_budget: OrderBudgetSnapshot {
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
        },
        paper_order_counter: 1,
        halt: None,
        active_orders: vec![partial],
        order_no_aliases: vec![],
        multi_slice_correlations: vec![],
        booked_baselines: Vec::new(),
    };
    oms.restore_safety_state(&snap, 1_750_000_010, true)
        .expect("restore active partial order");

    // Subsequent 50-qty fill arrives at wire VWAP 100.0 (cum 1000 @ 100.0).
    // Pre-fix bug substituted 0.0 for old_avg => (1000*100 - 950*0)/50 = 2000.0 (20x)!
    let mut ws: OrderUpdate = serde_json::from_str("{}").expect("default OrderUpdate");
    ws.order_no = "RESTORED-1".to_owned();
    ws.status = "TRADED".to_owned();
    ws.traded_qty = 1_000;
    ws.avg_traded_price = 100.0;
    ws.exchange = "NSE".to_owned();
    ws.segment = "D".to_owned();

    let fill = oms
        .handle_order_update(&ws)
        .expect("handle_order_update ok")
        .expect("must emit 2-lot FillEvent");
    assert_eq!(fill.fill_lots, 2);
    assert!(
        (fill.avg_price - 100.0).abs() < 1e-9,
        "must fall back to wire_avg_price=100.0 instead of fabricating 2000.0, got {}",
        fill.avg_price
    );
}

// ===========================================================================
// 2. Super-order alias resolution across public OMS operations
// ===========================================================================

#[tokio::test]
async fn test_wave33_super_order_operations_resolve_broker_order_no_alias() {
    let mut oms = make_dry_oms();
    let req = PlaceSuperOrderRequest {
        security_id: 49_081,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        quantity: 75,
        price: 100.0,
        target_price: 112.0,
        stop_loss_price: 94.0,
        trailing_jump: 1.0,
        lot_size: 25,
        expiry_date: None,
    };
    let placement = oms
        .place_super_order(req, 1_800)
        .await
        .expect("place paper super order");

    // Simulate WS update carrying a broker-reassigned order_no matched by correlation_id.
    let mut ws: OrderUpdate = serde_json::from_str("{}").expect("default OrderUpdate");
    ws.order_no = "DHAN-SUPER-ALIAS-42".to_owned();
    ws.correlation_id = oms
        .order(&placement.entry_order_id)
        .expect("tracked super entry order")
        .correlation_id
        .clone();
    ws.status = "CONFIRMED".to_owned();
    ws.exchange = "NSE".to_owned();
    ws.segment = "D".to_owned();
    let _ = oms.handle_order_update(&ws).expect("alias registered");

    // 1. super_order() resolves via broker alias
    let found = oms
        .super_order("DHAN-SUPER-ALIAS-42")
        .expect("super_order must resolve alias");
    assert_eq!(found.entry_order_id, placement.entry_order_id);

    // 2. modify_super_order_leg() resolves via broker alias
    oms.modify_super_order_leg(
        "DHAN-SUPER-ALIAS-42",
        ModifySuperOrderLeg::Target {
            target_price: 115.0,
        },
    )
    .await
    .expect("modify_super_order_leg via alias");
    assert!(
        (oms.super_order(&placement.entry_order_id)
            .expect("canonical super")
            .target
            .price
            - 115.0)
            .abs()
            < 1e-9
    );

    // 3. verify_order_execution() resolves via broker alias
    let verdict = oms
        .verify_order_execution("DHAN-SUPER-ALIAS-42", 1, 30)
        .await
        .expect("verify via alias");
    assert_eq!(verdict, ExecutionVerdict::SimulatedFilled);

    // 4. cancel_super_order_leg() resolves via broker alias
    oms.cancel_super_order_leg("DHAN-SUPER-ALIAS-42", OrderLeg::TargetLeg)
        .await
        .expect("cancel_super_order_leg via alias");
    assert_eq!(
        oms.super_order(&placement.entry_order_id)
            .expect("canonical super")
            .target
            .status_raw,
        "CANCELLED"
    );
}

// ===========================================================================
// 3. Reconciliation canonical-ID deduplication + proptest
// ===========================================================================

#[test]
fn test_wave33_reconcile_deduplicates_canonical_and_aliased_rows_boundary() {
    let mut oms: HashMap<String, ManagedOrder> = HashMap::new();
    oms.insert(
        "CANON-1".to_owned(),
        make_managed_order("CANON-1", OrderStatus::Pending),
    );
    let mut aliases: HashMap<String, String> = HashMap::new();
    aliases.insert("ALIAS-1".to_owned(), "CANON-1".to_owned());
    aliases.insert("ALIAS-2".to_owned(), "ALIAS-1".to_owned());

    // Duplicate + chained-aliased rows in BOTH orders (stale after fresh & fresh after stale)
    // plus duplicate missing-from-OMS rows.
    let broker = vec![
        make_dhan_row("CANON-1", "TRADED", 50, 245.5),
        make_dhan_row("ALIAS-1", "PART_TRADED", 25, 240.0), // stale duplicate must NOT overwrite
        make_dhan_row("ALIAS-2", "PENDING", 0, 0.0),        // chained alias stale duplicate
        make_dhan_row("EXT-UNKNOWN", "PENDING", 0, 0.0),
        make_dhan_row("EXT-UNKNOWN", "PENDING", 0, 0.0), // duplicate missing-from-OMS
    ];
    let (report, updates) = reconcile_orders_with_aliases(&oms, &aliases, &broker);
    assert_eq!(
        report.total_checked, 2,
        "must deduplicate to 2 unique canonical IDs (CANON-1 + EXT-UNKNOWN)"
    );
    assert_eq!(report.mismatches_found, 1);
    assert_eq!(report.mismatched_order_ids, vec!["CANON-1"]);
    assert_eq!(report.missing_from_oms, 1);
    assert_eq!(report.missing_from_dhan, 0);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].order_id, "CANON-1");
    assert_eq!(updates[0].status, OrderStatus::Traded);
    assert_eq!(updates[0].traded_qty, 50);
    assert!((updates[0].avg_traded_price - 245.5).abs() < 1e-9);

    // Reverse check also deduplicates active_orders iterator containing aliases.
    let active_iter = [
        ("CANON-1", oms.get("CANON-1").expect("tracked")),
        ("ALIAS-1", oms.get("CANON-1").expect("tracked")),
    ];
    let (rep2, _) = reconcile_orders_with_active_aliases(&oms, active_iter, &aliases, &[]);
    assert_eq!(
        rep2.missing_from_dhan, 1,
        "duplicate active/alias entries must count as 1 ghost order, not 2"
    );
}

proptest! {
    #[test]
    fn prop_wave33_reconcile_orders_dedup_never_emits_duplicate_canonical_ids(
        qty_a in 0_i64..500,
        qty_b in 0_i64..500,
        repeats in 1_usize..5,
    ) {
        let mut oms: HashMap<String, ManagedOrder> = HashMap::new();
        oms.insert("ORD-P".to_owned(), make_managed_order("ORD-P", OrderStatus::Pending));
        let mut aliases: HashMap<String, String> = HashMap::new();
        aliases.insert("BRK-P".to_owned(), "ORD-P".to_owned());

        let mut broker = Vec::new();
        for _ in 0..repeats {
            broker.push(make_dhan_row("ORD-P", "PART_TRADED", qty_a, 100.0));
            broker.push(make_dhan_row("BRK-P", "TRADED", qty_b, 105.0));
        }
        let (report, updates) = reconcile_orders_with_aliases(&oms, &aliases, &broker);
        prop_assert_eq!(report.total_checked, 1);
        prop_assert!(report.mismatched_order_ids.len() <= 1);
        prop_assert!(updates.len() <= 1);
        if let Some(u) = updates.first() {
            prop_assert_eq!(u.order_id.as_str(), "ORD-P");
            prop_assert_eq!(u.traded_qty, qty_a.max(qty_b));
        }

        // Plain reconcile_orders with duplicate raw IDs also emits <= 1 update.
        let dup_raw = vec![
            make_dhan_row("ORD-P", "PART_TRADED", qty_a, 100.0),
            make_dhan_row("ORD-P", "TRADED", qty_b, 105.0),
        ];
        let (rep_plain, upd_plain) = reconcile_orders(&oms, &dup_raw);
        prop_assert_eq!(rep_plain.total_checked, 1);
        prop_assert!(upd_plain.len() <= 1);
    }
}

// ===========================================================================
// 4. OrderApiClient: uniform HTTP 429 across all 5 EDIS / statements endpoints
// ===========================================================================

#[tokio::test]
async fn test_wave33_api_client_edis_and_statements_classify_http_429_uniformly() {
    let dh904_body =
        r#"{"errorType":"Rate_Limit","errorCode":"DH-904","errorMessage":"Too many requests"}"#;
    let (base_url, handle) = start_fixed_status_mock(429, dh904_body).await;
    let client = OrderApiClient::new(reqwest::Client::new(), base_url, "100".to_owned());

    let form_req = EdisFormRequest {
        isin: "INE002A01018".to_owned(),
        qty: 10,
        exchange: "NSE".to_owned(),
        segment: "EQ".to_owned(),
        bulk: false,
    };

    assert!(matches!(
        client.generate_tpin("jwt").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client.generate_edis_form("jwt", &form_req).await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client.inquire_edis_approval("jwt", "ALL").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client.get_ledger("jwt", "2026-01-01", "2026-01-31").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client
            .get_trade_history("jwt", "2026-01-01", "2026-01-31", 0)
            .await,
        Err(OmsError::DhanRateLimited)
    ));
    handle.abort();

    // Empty-body HTTP 429 also classifies uniformly as DhanRateLimited across all 5.
    let (base_url2, handle2) = start_fixed_status_mock(429, "").await;
    let client2 = OrderApiClient::new(reqwest::Client::new(), base_url2, "100".to_owned());
    assert!(matches!(
        client2.generate_tpin("jwt").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client2.generate_edis_form("jwt", &form_req).await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client2.inquire_edis_approval("jwt", "ALL").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client2.get_ledger("jwt", "2026-01-01", "2026-01-31").await,
        Err(OmsError::DhanRateLimited)
    ));
    assert!(matches!(
        client2
            .get_trade_history("jwt", "2026-01-01", "2026-01-31", 0)
            .await,
        Err(OmsError::DhanRateLimited)
    ));
    handle2.abort();
}

// ===========================================================================
// 5 & 6. TickGapTracker gauge/bucketed counter & MarginGate static counters
// ===========================================================================

#[tokio::test]
async fn test_wave33_tick_gap_tracker_and_margin_gate_static_metrics_and_gauge_reset() {
    let rec = test_recorder();

    // TickGapTracker: detect_stale_instruments() and reset() publish 0.0 on tv_stale_ltp_instruments.
    let mut tracker = TickGapTracker::new(16);
    assert_eq!(tracker.active_stale_instruments(), 0);
    assert_eq!(tracker.detect_stale_instruments(), 0);
    assert_eq!(rec.gauge_value("tv_stale_ltp_instruments"), Some(0.0));
    tracker.reset();
    assert_eq!(rec.gauge_value("tv_stale_ltp_instruments"), Some(0.0));

    // All 4 security_id_bucket static-literal counter arms emit exact expected labels.
    let cases = [
        (
            500_u64,
            "tv_tick_backwards_jump_total{security_id_bucket=0-9999}",
        ),
        (
            25_000,
            "tv_tick_backwards_jump_total{security_id_bucket=10000-99999}",
        ),
        (
            250_000,
            "tv_tick_backwards_jump_total{security_id_bucket=100000-999999}",
        ),
        (
            2_500_000,
            "tv_tick_backwards_jump_total{security_id_bucket=1000000+}",
        ),
    ];
    for (sid, metric_key) in cases {
        let before = rec.counter_value(metric_key);
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(sid, 0, 1_750_000_100),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(sid, 0, 1_750_000_090),
            BackwardsJumpResult::Backwards {
                delta_secs: 10,
                last_seen: 1_750_000_100,
            }
        );
        assert_eq!(
            rec.counter_value(metric_key),
            before + 1,
            "bucket counter {metric_key} must increment"
        );
    }

    // MarginGate static-literal counters for exit_allowed and skipped_disabled.
    let api = Arc::new(OrderApiClient::new(
        reqwest::Client::new(),
        "https://api.dhan.co/v2".to_owned(),
        "100".to_owned(),
    ));
    let gate = MarginGate::new(
        api,
        Arc::new(DummyTokenProvider),
        "100".to_owned(),
        DhanMarginGateConfig::default(),
    );
    let exit_key = "tv_margin_gate_verdicts_total{verdict=exit_allowed}";
    let skip_key = "tv_margin_gate_verdicts_total{verdict=skipped_disabled}";
    let exit_before = rec.counter_value(exit_key);
    let skip_before = rec.counter_value(skip_key);

    assert_eq!(gate.check_exit(), MarginVerdict::ExitAlwaysAllowed);
    assert_eq!(rec.counter_value(exit_key), exit_before + 1);

    let req = MarginCalculatorRequest {
        dhan_client_id: "100".to_owned(),
        exchange_segment: "NSE_FNO".to_owned(),
        transaction_type: "BUY".to_owned(),
        quantity: 25,
        product_type: "INTRADAY".to_owned(),
        security_id: "49081".to_owned(),
        price: 100.0,
        trigger_price: 0.0,
    };
    assert_eq!(gate.check_entry(&req).await, MarginVerdict::SkippedDisabled);
    assert_eq!(rec.counter_value(skip_key), skip_before + 1);
}

// ===========================================================================
// 7. SafetyStateWriter symlink/relative-path epoch fencing end-to-end
// ===========================================================================

fn make_safety_state(counter: u64) -> TradingSafetyState {
    TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_400,
        reset_epoch: 20_400,
        saved_at_epoch_secs: 1_750_000_000 + counter,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: vec![],
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: OrderBudgetSnapshot {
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
            },
            paper_order_counter: counter,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: Vec::new(),
        },
    }
}

#[test]
fn test_wave33_safety_state_writer_symlink_and_dot_path_epoch_fencing() {
    let base = std::env::temp_dir().join(format!("tickvault-wave33-safety-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let real_dir = base.join("real");
    std::fs::create_dir_all(&real_dir).expect("create real_dir");

    let real_path: PathBuf = real_dir.join("trading-safety.state.json");
    let dot_path: PathBuf = real_dir.join(".").join("trading-safety.state.json");

    // Spawn writer 1 via real_path, then writer 2 via dot_path (equivalent canonical key).
    let w1 = SafetyStateWriter::spawn(real_path.clone()).expect("spawn w1");
    let w2 = SafetyStateWriter::spawn(dot_path.clone()).expect("spawn w2");

    let fresh = make_safety_state(222);
    w2.publish(fresh.clone());
    drop(w2);

    // Writer 1 is superseded: publishing stale state and dropping must NOT overwrite fresh.
    w1.publish(make_safety_state(111));
    drop(w1);

    assert_eq!(
        load_safety_state(&real_path),
        SafetyLoadOutcome::Loaded(Box::new(fresh))
    );

    #[cfg(unix)]
    {
        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("symlink parent dir");
        let link_path = link_dir.join("trading-safety.state.json");

        let w3 = SafetyStateWriter::spawn(real_path.clone()).expect("spawn w3");
        let w4 = SafetyStateWriter::spawn(link_path.clone()).expect("spawn w4");
        let newest = make_safety_state(444);
        w4.publish(newest.clone());
        drop(w4);

        w3.publish(make_safety_state(333));
        drop(w3);

        assert_eq!(
            load_safety_state(&real_path),
            SafetyLoadOutcome::Loaded(Box::new(newest)),
            "stale writer on real_dir must be fenced by newer writer spawned on symlinked parent dir"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ===========================================================================
// 8. BruteX replay compare_signal checks g.key, g.timeframe, and g.at_ist_secs
// ===========================================================================

#[derive(Clone, Copy)]
enum IntentTamper {
    None,
    WrongKey,
    WrongTimeframe,
    WrongTimestamp,
}

struct TamperingEngine {
    inner: ReferenceDouble,
    tamper: IntentTamper,
}

impl StrategyEngine for TamperingEngine {
    fn configure(
        &mut self,
        recipe: &Recipe,
        params: Option<&ParamSnapshot>,
        universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        self.inner.configure(recipe, params, universe)
    }
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
        self.inner.on_tick(tick, out);
    }
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        let mut tmp = IntentSink::with_capacity(8);
        self.inner.on_bar(bar, &mut tmp);
        for &intent in tmp.intents() {
            let mut mutated = intent;
            match self.tamper {
                IntentTamper::None => {}
                IntentTamper::WrongKey => {
                    mutated.key = InstrumentKey {
                        security_id: intent.key.security_id.wrapping_add(1),
                        exchange_segment: intent.key.exchange_segment,
                    };
                }
                IntentTamper::WrongTimeframe => {
                    mutated.timeframe = intent.timeframe.wrapping_add(1);
                }
                IntentTamper::WrongTimestamp => {
                    mutated.at_ist_secs = intent.at_ist_secs.wrapping_add(60);
                }
            }
            let _ = out.push(mutated);
        }
    }
    fn value_columns(&self) -> &[String] {
        self.inner.value_columns()
    }
    fn bar_values(&self, key: InstrumentKey, timeframe: u8, out: &mut [f64]) -> bool {
        self.inner.bar_values(key, timeframe, out)
    }
    fn reset(&mut self) {
        self.inner.reset();
    }
}

#[test]
fn test_wave33_brutex_replay_compare_signal_rejects_key_timeframe_and_timestamp_mismatch() {
    let key = InstrumentKey {
        security_id: 13,
        exchange_segment: 0,
    };
    let timeframes = vec!["1m".to_owned(), "5m".to_owned()];
    let candles = vec![
        CheckBar {
            row: 2,
            ts_ist: "2026-10-30T09:15:00".to_owned(),
            key,
            timeframe: "1m".to_owned(),
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.0,
            volume: 100,
        },
        CheckBar {
            row: 3,
            ts_ist: "2026-10-30T09:16:00".to_owned(),
            key,
            timeframe: "1m".to_owned(),
            open: 100.0,
            high: 105.0,
            low: 100.0,
            close: 104.0,
            volume: 200,
        },
    ];
    let values = CheckValues {
        columns: vec!["close".to_owned(), "prev_close".to_owned()],
        rows: vec![
            ValueRowExpected {
                row: 2,
                ts_ist: "2026-10-30T09:15:00".to_owned(),
                key,
                timeframe: "1m".to_owned(),
                values: vec![100.0, 0.0],
            },
            ValueRowExpected {
                row: 3,
                ts_ist: "2026-10-30T09:16:00".to_owned(),
                key,
                timeframe: "1m".to_owned(),
                values: vec![104.0, 100.0],
            },
        ],
    };
    let signals = vec![
        SignalRow {
            row: 2,
            ts_ist: "2026-10-30T09:15:00".to_owned(),
            key,
            timeframe: "1m".to_owned(),
            signal: SignalKind::None,
            side: String::new(),
            qty_lots: 0,
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            contract_rule: None,
        },
        SignalRow {
            row: 3,
            ts_ist: "2026-10-30T09:16:00".to_owned(),
            key,
            timeframe: "1m".to_owned(),
            signal: SignalKind::Entry,
            side: "buy".to_owned(),
            qty_lots: 1,
            entry_price: 0.0,
            stop_loss: 103.0,
            target: 106.0,
            contract_rule: None,
        },
    ];

    // Baseline untampered engine passes cleanly.
    let mut clean = TamperingEngine {
        inner: ReferenceDouble::new(),
        tamper: IntentTamper::None,
    };
    let report = replay(&mut clean, &timeframes, &candles, &values, &signals)
        .expect("untampered replay passes");
    assert_eq!(report.bars, 2);
    assert_eq!(report.signals_checked, 2);

    // Each tampered field must produce a typed Refusal::Replay naming the exact field.
    for (tamper, expected_field) in [
        (IntentTamper::WrongKey, "key"),
        (IntentTamper::WrongTimeframe, "timeframe"),
        (IntentTamper::WrongTimestamp, "at_ist_secs"),
    ] {
        let mut bad = TamperingEngine {
            inner: ReferenceDouble::new(),
            tamper,
        };
        let err = replay(&mut bad, &timeframes, &candles, &values, &signals)
            .expect_err("tampered OrderIntent metadata must be refused");
        match err {
            Refusal::Replay(mm) => {
                assert_eq!(
                    mm.field, expected_field,
                    "expected mismatch on field `{expected_field}`, got `{}` ({mm})",
                    mm.field
                );
                assert_eq!(mm.row, 3);
            }
            other => panic!("expected Refusal::Replay for {expected_field}, got {other:?}"),
        }
    }
}

// ===========================================================================
// 9. Reconciliation contradictory terminal ranks & 0-qty valid-price tie-breaker
// ===========================================================================

#[test]
fn test_wave33_reconcile_contradictory_terminal_rank_and_zero_qty_price_tiebreaker() {
    let mut oms: HashMap<String, ManagedOrder> = HashMap::new();
    oms.insert(
        "CANON-TERM".to_owned(),
        make_managed_order("CANON-TERM", OrderStatus::Pending),
    );
    let mut aliases: HashMap<String, String> = HashMap::new();
    aliases.insert("ALIAS-TERM".to_owned(), "CANON-TERM".to_owned());

    // Filled terminal (`Traded`) must always outrank Cancelled / Rejected / Expired
    // regardless of duplicate row order (for both non-zero and equal 0 qty).
    for loser in ["CANCELLED", "REJECTED", "EXPIRED"] {
        for (qty, price) in [(50_i64, 142.5_f64), (0_i64, 0.0_f64)] {
            let orderings = [
                vec![
                    make_dhan_row("CANON-TERM", "TRADED", qty, price),
                    make_dhan_row("ALIAS-TERM", loser, qty, price),
                ],
                vec![
                    make_dhan_row("ALIAS-TERM", loser, qty, price),
                    make_dhan_row("CANON-TERM", "TRADED", qty, price),
                ],
            ];
            for broker in orderings {
                let (report, updates) = reconcile_orders_with_aliases(&oms, &aliases, &broker);
                assert_eq!(report.total_checked, 1);
                assert_eq!(updates.len(), 1);
                assert_eq!(updates[0].order_id, "CANON-TERM");
                assert_eq!(
                    updates[0].status,
                    OrderStatus::Traded,
                    "TRADED must outrank {loser} at qty={qty}"
                );
            }
        }
    }

    // `Closed` outranks `Traded` at equal qty regardless of duplicate row order.
    for broker in [
        vec![
            make_dhan_row("CANON-TERM", "CLOSED", 50, 142.5),
            make_dhan_row("ALIAS-TERM", "TRADED", 50, 142.5),
        ],
        vec![
            make_dhan_row("ALIAS-TERM", "TRADED", 50, 142.5),
            make_dhan_row("CANON-TERM", "CLOSED", 50, 142.5),
        ],
    ] {
        let (report, updates) = reconcile_orders_with_aliases(&oms, &aliases, &broker);
        assert_eq!(report.total_checked, 1);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].status, OrderStatus::Closed);
    }

    // 0-qty Cancelled rows with valid 0.0 vs corrupt -5.0 / NaN must ALWAYS
    // retain 0.0 regardless of row order.
    for corrupt_price in [-5.0_f64, f64::NAN] {
        let orderings = [
            vec![
                make_dhan_row("CANON-TERM", "CANCELLED", 0, 0.0),
                make_dhan_row("ALIAS-TERM", "CANCELLED", 0, corrupt_price),
            ],
            vec![
                make_dhan_row("ALIAS-TERM", "CANCELLED", 0, corrupt_price),
                make_dhan_row("CANON-TERM", "CANCELLED", 0, 0.0),
            ],
        ];
        for broker in orderings {
            let (report, updates) = reconcile_orders_with_aliases(&oms, &aliases, &broker);
            assert_eq!(report.total_checked, 1);
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].status, OrderStatus::Cancelled);
            assert_eq!(updates[0].traded_qty, 0);
            assert!(
                updates[0].avg_traded_price.is_finite()
                    && updates[0].avg_traded_price.abs() < f64::EPSILON,
                "valid 0-qty avg_price=0.0 must never be overwritten by corrupt {corrupt_price}, got {}",
                updates[0].avg_traded_price
            );
        }
    }

    // When OMS already holds Cancelled (0 qty @ 0.0), a duplicate corrupt row
    // must not emit a spurious mismatch update in either row order.
    let mut cancelled_oms: HashMap<String, ManagedOrder> = HashMap::new();
    cancelled_oms.insert(
        "CANON-TERM".to_owned(),
        make_managed_order("CANON-TERM", OrderStatus::Cancelled),
    );
    for corrupt_price in [-5.0_f64, f64::NAN] {
        for broker in [
            vec![
                make_dhan_row("CANON-TERM", "CANCELLED", 0, 0.0),
                make_dhan_row("CANON-TERM", "CANCELLED", 0, corrupt_price),
            ],
            vec![
                make_dhan_row("CANON-TERM", "CANCELLED", 0, corrupt_price),
                make_dhan_row("CANON-TERM", "CANCELLED", 0, 0.0),
            ],
        ] {
            let (report, updates) = reconcile_orders(&cancelled_oms, &broker);
            assert_eq!(report.total_checked, 1);
            assert_eq!(report.mismatches_found, 0);
            assert!(
                updates.is_empty(),
                "0.0 must beat corrupt {corrupt_price} so no spurious update is emitted"
            );
        }
    }
}
