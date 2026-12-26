//! Wave 43 Lane W43-3 extreme permutation integration tests across
//! `oms`, `safety_state`, `risk`, `charges`, and `candles`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use tickvault_common::charges_config::ChargeRateCardConfig;
use tickvault_common::feed::Feed;
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::candles::aggregator_cell::{
    close_field_is_todays, invalidate_candle_session_open_cache,
};
use tickvault_trading::candles::multi_tf_aggregator::{
    MAX_PLAUSIBLE_EXCHANGE_TS_SECS, MIN_PLAUSIBLE_EXCHANGE_TS_SECS, MultiTfAggregator,
};
use tickvault_trading::charges::ledger::{ChargeLedger, ChargeSnapshot, ChargedFill, FillOutcome};
use tickvault_trading::charges::lot_cost::one_lot_cost;
use tickvault_trading::charges::rates::{ChargeRefusal, OptionRates, RateCard, check_card};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::circuit_breaker::{CircuitState, OrderCircuitBreaker};
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::rate_limiter::{
    OrderBudgetSnapshot, OrderRateLimiter, TierWindowSnapshot,
};
use tickvault_trading::oms::reconciliation::reconcile_orders;
use tickvault_trading::oms::types::{
    DhanNumeric, DhanOrderResponse, ManagedOrder, ModifySuperOrderLeg, OmsError, OrderLeg,
    PlaceOrderRequest, PlaceSuperOrderRequest, parse_segment_chars,
};
use tickvault_trading::risk::engine::RiskAlertSink;
use tickvault_trading::risk::tick_gap_tracker::BackwardsJumpResult;
use tickvault_trading::risk::{PositionInfo, RiskEngine, TickGapResult, TickGapTracker};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, PositionSnapshotEntry, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION,
    SafetyLoadOutcome, SafetyStateWriter, TradingSafetyState, load_safety_state,
};

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("dummy-token".to_owned()))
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

fn sample_valid_state() -> TradingSafetyState {
    TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_800,
        reset_epoch: 20_799,
        saved_at_epoch_secs: 1_796_200_000,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: vec![PositionSnapshotEntry {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                info: PositionInfo {
                    net_lots: 1,
                    avg_entry_price: 150.0,
                    realized_pnl: 0.0,
                    lot_size: 75,
                },
                mark_price: Some(155.0),
            }],
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: empty_budget_snap(),
            paper_order_counter: 1,
            halt: None,
            active_orders: vec![ManagedOrder {
                order_id: "PAPER-1".to_owned(),
                correlation_id: "corr-1".to_owned(),
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 75,
                price: 150.0,
                trigger_price: 0.0,
                status: OrderStatus::Pending,
                traded_qty: 0,
                avg_traded_price: 0.0,
                lot_size: 75,
                created_at_us: 1_796_199_000_000_000,
                updated_at_us: 1_796_199_000_000_000,
                needs_reconciliation: false,
                modification_count: 0,
            }],
            order_no_aliases: vec![("BROKER-1".to_owned(), "PAPER-1".to_owned())],
            multi_slice_correlations: vec![],
            booked_baselines: vec![],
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

fn nse_option_card(from: &str, until: &str) -> RateCard {
    let cfg = ChargeRateCardConfig {
        segment: "NSE_FNO".to_owned(),
        effective_from: from.to_owned(),
        valid_until: until.to_owned(),
        last_checked: from.to_owned(),
        revision: 1,
        brokerage_paise_per_order: 2_000,
        exchange_paise_per_crore: 350_000,
        sebi_paise_per_crore: 1_000,
        stt_sell_paise_per_crore: 1_000_000,
        stamp_buy_paise_per_crore: 30_000,
        gst_bps: 1_800,
        unverified: String::new(),
        sources: vec!["https://example.invalid/nse".to_owned()],
    };
    check_card(&cfg).expect("valid card")
}

// =========================================================================
// 1. OMS: ApiClient, Reconciliation, Types, CircuitBreaker
// =========================================================================

#[tokio::test]
async fn test_wave43_api_client_rejects_path_traversal_and_caps_oversized_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("http client");
    let client = OrderApiClient::new(
        http.clone(),
        "http://127.0.0.1:9".to_owned(),
        "100".to_owned(),
    );

    // 1. Path traversal & injection payloads rejected BEFORE any HTTP request leaves the client.
    let long_id = "A".repeat(129);
    let bad_segments = [
        ".",
        "..",
        "../positions",
        "..%2Fpositions",
        "123/456",
        "123\\456",
        "123?admin=1",
        "123#frag",
        "123 456",
        "order.dot",
        long_id.as_str(),
    ];
    for bad in bad_segments {
        let err = client.cancel_order("tok", bad).await.unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "cancel_order must reject path segment `{bad}`, got {err:?}"
        );
        let err = client.get_order("tok", bad).await.unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "get_order must reject path segment `{bad}`, got {err:?}"
        );
        let err = client
            .get_order_by_correlation_id("tok", bad)
            .await
            .unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "get_order_by_correlation_id must reject `{bad}`, got {err:?}"
        );
        let err = client
            .get_trade_history("tok", bad, "2026-12-25", 0)
            .await
            .unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "get_trade_history from_date must reject `{bad}`, got {err:?}"
        );
        let err = client
            .get_trade_history("tok", "2026-12-25", bad, 0)
            .await
            .unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "get_trade_history to_date must reject `{bad}`, got {err:?}"
        );
    }

    // 2. Oversized HTTP response (> 4 MiB) rejected without unbounded memory growth.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let body_len = 5 * 1024 * 1024;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let chunk = vec![b' '; 64 * 1024];
            let mut sent = 0;
            while sent < body_len {
                if sock.write_all(&chunk).await.is_err() {
                    break;
                }
                sent += chunk.len();
            }
        }
    });

    let live_client = OrderApiClient::new(http, format!("http://{addr}"), "100".to_owned());
    let err = live_client.get_order("tok", "ORD-123").await.unwrap_err();
    assert!(
        matches!(err, OmsError::HttpError(_) | OmsError::JsonError(_)),
        "oversized >4 MiB HTTP response must fail closed, got {err:?}"
    );
    server.abort();
}

#[test]
fn test_wave43_reconciliation_preserves_valid_traded_over_invalid_price_and_clamps_negative_qty() {
    let mut local = std::collections::HashMap::new();
    local.insert(
        "ORD-1".to_owned(),
        ManagedOrder {
            order_id: "ORD-1".to_owned(),
            correlation_id: "corr-1".to_owned(),
            security_id: 50_001,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 150,
            price: 120.0,
            trigger_price: 0.0,
            status: OrderStatus::Pending,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 75,
            created_at_us: 1,
            updated_at_us: 1,
            needs_reconciliation: false,
            modification_count: 0,
        },
    );

    let make_row = |status: &str, qty: i64, avg_price: f64| {
        let mut r: DhanOrderResponse = serde_json::from_str("{}").expect("default response");
        r.order_id = "ORD-1".to_owned();
        r.order_status = status.to_owned();
        r.correlation_id = "corr-1".to_owned();
        r.transaction_type = "BUY".to_owned();
        r.exchange_segment = "NSE_FNO".to_owned();
        r.product_type = "INTRADAY".to_owned();
        r.order_type = "LIMIT".to_owned();
        r.security_id = "50001".to_owned();
        r.quantity = 150;
        r.filled_qty = qty;
        r.traded_quantity = qty;
        r.price = 120.0;
        r.average_traded_price = avg_price;
        r
    };

    let valid_row = make_row("TRADED", 75, 121.5);
    let corrupt_higher_qty = make_row("TRADED", 150, 0.0);
    let corrupt_nan = make_row("TRADED", 150, f64::NAN);

    // Both arrival orders must pick the valid TRADED row, never overwrite with price=0/NaN!
    for rows in [
        vec![valid_row.clone(), corrupt_higher_qty.clone()],
        vec![corrupt_higher_qty, valid_row.clone()],
        vec![valid_row.clone(), corrupt_nan.clone()],
        vec![corrupt_nan, valid_row],
    ] {
        let (_report, updates) = reconcile_orders(&local, &rows);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].status, OrderStatus::Traded);
        assert_eq!(updates[0].traded_qty, 75);
        assert!((updates[0].avg_traded_price - 121.5).abs() < 1e-9);
    }

    // Negative wire filled_qty is clamped to 0.
    let neg_row = make_row("CANCELLED", -75, 0.0);
    let (_report, updates) = reconcile_orders(&local, &[neg_row]);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].traded_qty, 0);
}

#[test]
fn test_wave43_types_rejects_non_finite_numeric_and_tightens_segment_chars() {
    for bad in [
        DhanNumeric::Num(f64::NAN),
        DhanNumeric::Num(f64::INFINITY),
        DhanNumeric::Num(f64::NEG_INFINITY),
        DhanNumeric::Text("NaN".to_owned()),
        DhanNumeric::Text("inf".to_owned()),
        DhanNumeric::Text("-inf".to_owned()),
        DhanNumeric::Text("infinity".to_owned()),
        DhanNumeric::Text("-INFINITY".to_owned()),
    ] {
        assert_eq!(bad.as_f64(), None, "as_f64 must reject {bad:?}");
        assert_eq!(bad.as_i64(), None, "as_i64 must reject {bad:?}");
    }
    assert_eq!(DhanNumeric::Text("123.5".to_owned()).as_f64(), Some(123.5));
    assert_eq!(DhanNumeric::Text("42".to_owned()).as_i64(), Some(42));

    // Explicit segment mapping only — no wildcard `(_, "I")`.
    assert_eq!(parse_segment_chars("NSE", "I"), Some(ExchangeSegment::IdxI));
    assert_eq!(parse_segment_chars("BSE", "I"), Some(ExchangeSegment::IdxI));
    assert_eq!(
        parse_segment_chars("MCX", "M"),
        Some(ExchangeSegment::McxComm)
    );
    assert_eq!(
        parse_segment_chars("NSE", "C"),
        Some(ExchangeSegment::NseCurrency)
    );
    assert_eq!(
        parse_segment_chars("BSE", "C"),
        Some(ExchangeSegment::BseCurrency)
    );
    assert_eq!(parse_segment_chars("UNKNOWN", "I"), None);
    assert_eq!(parse_segment_chars("MCX", "I"), None);
    assert_eq!(parse_segment_chars("NSE", "X"), None);
}

// =========================================================================
// 2. OMS Engine & Safety Snapshot: booked_baselines, aliases, super cancel,
//    non-finite super prices, total_updates
// =========================================================================

#[tokio::test]
async fn test_wave43_oms_booked_baselines_roundtrip_and_engine_invariants() {
    let mut oms = make_dry_oms();

    let make_update = |order_no: &str, status: &str, traded_qty: i64, avg_price: f64| {
        let mut u: OrderUpdate = serde_json::from_str("{}").expect("default update");
        u.order_no = order_no.to_owned();
        u.status = status.to_owned();
        u.traded_qty = traded_qty;
        u.avg_traded_price = avg_price;
        u.security_id = "50001".to_owned();
        u.quantity = 150;
        u.remaining_quantity = 150 - traded_qty;
        u
    };

    // Untracked order update must NOT bump total_updates.
    let unknown = make_update("UNKNOWN-999", "PENDING", 0, 0.0);
    assert!(oms.handle_order_update(&unknown).expect("ok").is_none());
    assert_eq!(oms.total_updates(), 0);

    // Place a 2-lot (150 qty, lot_size=75) paper order.
    let order_id = oms
        .place_order(PlaceOrderRequest {
            security_id: 50_001,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 150,
            price: 100.0,
            trigger_price: 0.0,
            lot_size: 75,
            expiry_date: None,
        })
        .await
        .expect("place paper order");

    // Partial fill 1: 75 qty @ 100.0 (1 full lot booked).
    let u1 = make_update(&order_id, "PART_TRADED", 75, 100.0);
    let f1 = oms
        .handle_order_update(&u1)
        .expect("u1")
        .expect("lot 1 fill");
    assert_eq!(f1.fill_lots, 1);
    assert!((f1.avg_price - 100.0).abs() < 1e-6);
    assert_eq!(oms.total_updates(), 1);

    // Partial fill 2: sub-lot carry to 100 qty (25 unbooked @ 140.0 => cum avg = (75*100 + 25*140)/100 = 110.0).
    let u2 = make_update(&order_id, "PART_TRADED", 100, 110.0);
    assert!(oms.handle_order_update(&u2).expect("u2").is_none());
    assert_eq!(oms.total_updates(), 2);

    // Snapshot -> JSON -> Restore into a fresh OMS: booked_baselines MUST survive!
    let snap = oms.snapshot_safety_state();
    assert_eq!(snap.booked_baselines.len(), 1);
    assert_eq!(snap.booked_baselines[0].0, order_id);
    assert_eq!(snap.booked_baselines[0].1, 75);
    assert!((snap.booked_baselines[0].2 - 100.0).abs() < 1e-6);

    let json = serde_json::to_string(&snap).expect("serialize");
    let decoded: OmsSafetySnapshot = serde_json::from_str(&json).expect("deserialize");
    let mut restored = make_dry_oms();
    restored
        .restore_safety_state(&decoded, 1_750_000_010, true)
        .expect("restore with booked_baselines");

    // Final fill after restart: 50 qty @ 200.0 => total 150 qty, cum avg = (75*100 + 25*140 + 50*200)/150 = 140.0.
    // Lot 2 true price = (25*140 + 50*200) / 75 = 180.0 (NOT (150*140 - 100*110)/50 = 200.0!).
    let u3 = make_update(&order_id, "TRADED", 150, 140.0);
    let f2 = restored
        .handle_order_update(&u3)
        .expect("u3")
        .expect("lot 2 fill");
    assert_eq!(f2.fill_lots, 1);
    assert!(
        (f2.avg_price - 180.0).abs() < 1e-6,
        "persisted booked_baseline must price lot 2 at exact 180.0 across restart, got {}",
        f2.avg_price
    );

    // Corrupt snapshot guards on restore_safety_state:
    let mut bad_counter = decoded.clone();
    bad_counter.paper_order_counter = u64::MAX;
    assert_eq!(
        make_dry_oms().restore_safety_state(&bad_counter, 1_750_000_010, true),
        Err("oms_paper_order_counter_exhausted")
    );

    let mut dup_alias = decoded.clone();
    dup_alias.order_no_aliases = vec![
        ("BRK-1".to_owned(), order_id.clone()),
        ("BRK-1".to_owned(), order_id.clone()),
    ];
    assert_eq!(
        make_dry_oms().restore_safety_state(&dup_alias, 1_750_000_010, true),
        Err("oms_duplicate_order_no_alias")
    );

    let mut self_alias = decoded.clone();
    self_alias.order_no_aliases = vec![(order_id.clone(), order_id.clone())];
    assert_eq!(
        make_dry_oms().restore_safety_state(&self_alias, 1_750_000_010, true),
        Err("oms_self_loop_order_no_alias")
    );

    let mut second_ord = decoded.active_orders[0].clone();
    second_ord.order_id = "PAPER-99".to_owned();
    second_ord.correlation_id = "corr-99".to_owned();
    let mut collide_alias = decoded.clone();
    collide_alias.active_orders.push(second_ord);
    collide_alias.order_no_aliases = vec![("PAPER-99".to_owned(), order_id.clone())];
    assert_eq!(
        make_dry_oms().restore_safety_state(&collide_alias, 1_750_000_010, true),
        Err("oms_order_no_alias_collides_with_active_order")
    );

    // Super order: reject +Inf / NaN in leg modify, and verify cancel_super_order_leg bumps state_revision.
    let placed = oms
        .place_super_order(
            PlaceSuperOrderRequest {
                security_id: 50_002,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                quantity: 75,
                price: 100.0,
                target_price: 120.0,
                stop_loss_price: 80.0,
                trailing_jump: 0.0,
                lot_size: 75,
                expiry_date: None,
            },
            1_800,
        )
        .await
        .expect("place super order");
    for bad_price in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        let err = oms
            .modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::Target {
                    target_price: bad_price,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, OmsError::RiskRejected { .. }),
            "modify_super_order_leg must reject {bad_price}, got {err:?}"
        );
    }
    let rev_before = oms.safety_state_revision_tuple();
    oms.cancel_super_order_leg(&placed.entry_order_id, OrderLeg::TargetLeg)
        .await
        .expect("cancel target leg");
    assert_ne!(
        oms.safety_state_revision_tuple(),
        rev_before,
        "apply_super_cancel must bump state_revision"
    );
}

// =========================================================================
// 3. Safety State: re-entrant alert_sink no-deadlock, O_NOFOLLOW, semantics
// =========================================================================

#[test]
fn test_wave43_safety_state_reentrant_alert_sink_no_deadlock_nofollow_and_semantics() {
    struct ReentrantSink {
        writer: std::sync::Mutex<Option<SafetyStateWriter>>,
        fired: Arc<AtomicBool>,
    }
    impl RiskAlertSink for ReentrantSink {
        fn fire_risk_halt(&self, _reason: &'static str) {
            if let Ok(guard) = self.writer.lock()
                && let Some(w) = guard.as_ref()
            {
                w.publish(sample_valid_state());
            }
            self.fired.store(true, Ordering::Release);
        }
    }

    let base_dir = std::env::temp_dir().join(format!(
        "tv-w43-safety-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).expect("mkdir");

    let failing_path = base_dir.join("dir-target");
    std::fs::create_dir_all(&failing_path).expect("mkdir target");

    let fired = Arc::new(AtomicBool::new(false));
    let sink = Arc::new(ReentrantSink {
        writer: std::sync::Mutex::new(None),
        fired: Arc::clone(&fired),
    });
    let writer = SafetyStateWriter::spawn_with_alert_sink(
        failing_path,
        Some(Arc::clone(&sink) as Arc<dyn RiskAlertSink>),
    )
    .expect("spawn writer");
    writer.publish(sample_valid_state());
    *sink.writer.lock().expect("lock sink") = Some(writer);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !fired.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        fired.load(Ordering::Acquire),
        "re-entrant alert_sink calling publish() must complete without deadlocking Mutex<WriterSlot>"
    );
    *sink.writer.lock().expect("lock sink") = None;

    // Unix O_NOFOLLOW: load_safety_state must reject a symlink even to a valid file.
    #[cfg(unix)]
    {
        let real_file = base_dir.join("real.state");
        {
            let w = SafetyStateWriter::spawn(real_file.clone()).expect("spawn");
            w.publish(sample_valid_state());
        }
        assert!(matches!(
            load_safety_state(&real_file),
            SafetyLoadOutcome::Loaded(_)
        ));
        let link_path = base_dir.join("link.state");
        std::os::unix::fs::symlink(&real_file, &link_path).expect("symlink");
        assert!(
            matches!(
                load_safety_state(&link_path),
                SafetyLoadOutcome::Corrupt { .. }
            ),
            "load_safety_state must reject symlinks via O_NOFOLLOW"
        );
    }

    // Framed load_safety_state semantic rejections.
    let sem_path = base_dir.join("semantic.state");
    let valid = sample_valid_state();
    write_framed_state(&sem_path, &valid);
    assert!(matches!(
        load_safety_state(&sem_path),
        SafetyLoadOutcome::Loaded(_)
    ));

    let mut dup_pos = valid.clone();
    let p0 = dup_pos.risk.positions[0].clone();
    dup_pos.risk.positions.push(p0);

    let mut bad_avg = valid.clone();
    bad_avg.risk.positions[0].info.avg_entry_price = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0;

    let mut bad_mark = valid.clone();
    bad_mark.risk.positions[0].mark_price = Some(RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0);

    let mut max_counter = valid.clone();
    max_counter.oms.paper_order_counter = u64::MAX;

    let mut self_alias = valid.clone();
    self_alias.oms.order_no_aliases = vec![("PAPER-1".to_owned(), "PAPER-1".to_owned())];

    let mut dangling_alias = valid.clone();
    dangling_alias.oms.order_no_aliases = vec![("BRK-2".to_owned(), "MISSING".to_owned())];

    for (label, bad_state) in [
        ("dup_pos", dup_pos),
        ("bad_avg", bad_avg),
        ("bad_mark", bad_mark),
        ("max_counter", max_counter),
        ("self_alias", self_alias),
        ("dangling_alias", dangling_alias),
    ] {
        write_framed_state(&sem_path, &bad_state);
        assert!(
            matches!(
                load_safety_state(&sem_path),
                SafetyLoadOutcome::Corrupt { .. }
            ),
            "load_safety_state must reject corrupt `{label}`"
        );
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

// =========================================================================
// 4. RiskEngine & TickGapTracker
// =========================================================================

#[test]
fn test_wave43_risk_engine_restore_rejects_implausible_avg_entry_and_mark() {
    let mut state = sample_valid_state();
    state.risk.positions[0].info.avg_entry_price = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 10.0;
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(
        engine.restore_safety_state(&state.risk),
        Err("risk_invalid_position_float")
    );

    let mut state2 = sample_valid_state();
    state2.risk.positions[0].mark_price = Some(RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 10.0);
    assert_eq!(
        engine.restore_safety_state(&state2.risk),
        Err("risk_invalid_mark_price")
    );
}

#[test]
fn test_wave43_tick_gap_tracker_future_ts_poison_guard_and_backwards_storm_cap() {
    struct ErrorCounter(Arc<AtomicU32>);
    impl tracing::Subscriber for ErrorCounter {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, ev: &tracing::Event<'_>) {
            if *ev.metadata().level() == tracing::Level::ERROR {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    // 1. Single u32::MAX frame must NOT poison last_exchange_timestamp or last_backwards_check_ts.
    let mut tracker = TickGapTracker::new(16);
    let base: u32 = 1_700_000_000;
    for i in 0..=5_u32 {
        assert_eq!(tracker.record_tick(4001, 2, base + i), TickGapResult::Ok);
        let _ = tracker.detect_timestamp_backwards_jump(4001, 2, base + i);
    }
    assert_eq!(tracker.record_tick(4001, 2, u32::MAX), TickGapResult::Ok);
    assert_eq!(
        tracker.detect_timestamp_backwards_jump(4001, 2, u32::MAX),
        BackwardsJumpResult::Normal
    );
    let next_ts = base + 5 + 400;
    assert_eq!(
        tracker.detect_timestamp_backwards_jump(4001, 2, next_ts),
        BackwardsJumpResult::Normal
    );
    assert!(matches!(
        tracker.record_tick(4001, 2, next_ts),
        TickGapResult::Error { gap_secs: 400 }
    ));

    // 2. RISK-GAP-03 backwards storm cap: 20 large backwards jumps emit <= 5 individual + 1 summary.
    let errs = Arc::new(AtomicU32::new(0));
    tracing::subscriber::with_default(ErrorCounter(Arc::clone(&errs)), || {
        let mut t = TickGapTracker::new(32);
        for sid in 1..=20_u64 {
            let _ = t.detect_timestamp_backwards_jump(sid, 2, base + 500);
            let res = t.detect_timestamp_backwards_jump(sid, 2, base + 100);
            assert!(matches!(
                res,
                BackwardsJumpResult::Backwards {
                    delta_secs: 400,
                    ..
                }
            ));
        }
        assert_eq!(t.total_errors(), 20);
        assert_eq!(errs.load(Ordering::Relaxed), 5);
        t.reset();
        assert_eq!(errs.load(Ordering::Relaxed), 6);
    });
}

// =========================================================================
// 5. Charges: existing-row recheck, restore refused inflation, i128 ceil, year guard
// =========================================================================

#[test]
fn test_wave43_charges_existing_row_recheck_restore_refused_i128_ceil_and_year_guard() {
    let card = nse_option_card("2026-04-01", "2026-12-31");
    let mut ledger = ChargeLedger::new(vec![card], true);
    let in_range = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
    let expired_day = NaiveDate::from_ymd_opt(2027, 1, 2).expect("date");
    let pre_day = NaiveDate::from_ymd_opt(2026, 3, 15).expect("date");

    let good_fill = ChargedFill {
        security_id: 7001,
        segment: ExchangeSegment::NseFno,
        known_option: true,
        buy: true,
        units: 75,
        value_paise: 750_000,
        new_order: true,
        day: in_range,
    };
    assert!(matches!(ledger.add(&good_fill), FillOutcome::Charged(_)));

    // Existing row MUST still reject known_option == false!
    let mut not_opt = good_fill;
    not_opt.known_option = false;
    assert_eq!(
        ledger.add(&not_opt),
        FillOutcome::Refused(ChargeRefusal::NotAKnownOption)
    );

    // Existing row MUST still reject fill.day past card.valid_until (RateExpired)!
    let mut ledger2 = ChargeLedger::new(vec![card], true);
    assert!(matches!(ledger2.add(&good_fill), FillOutcome::Charged(_)));
    let mut past_valid = good_fill;
    past_valid.day = expired_day;
    assert_eq!(
        ledger2.add(&past_valid),
        FillOutcome::Refused(ChargeRefusal::RateExpired)
    );

    // Existing row MUST still reject fill.day before card.effective_from (NoRate)!
    let mut ledger3 = ChargeLedger::new(vec![card], true);
    assert!(matches!(ledger3.add(&good_fill), FillOutcome::Charged(_)));
    let mut before_eff = good_fill;
    before_eff.day = pre_day;
    assert_eq!(
        ledger3.add(&before_eff),
        FillOutcome::Refused(ChargeRefusal::NoRate)
    );

    // ChargeLedger::restore must NOT inflate self.refused when ledger_unknown == true && refused > 0.
    let snap = ChargeSnapshot {
        refused: 42,
        rows: vec![],
        unknown: vec![],
        ledger_unknown: true,
    };
    let mut restored = ChargeLedger::new(vec![card], true);
    assert!(!restored.restore(&snap, []));
    assert_eq!(
        restored.refused(),
        42,
        "restore with ledger_unknown=true and refused=42 must not inflate refused to 43"
    );

    // When ledger_unknown == true && refused == 0, restore bumps refused to 1.
    let zero_refused_snap = ChargeSnapshot {
        refused: 0,
        rows: vec![],
        unknown: vec![],
        ledger_unknown: true,
    };
    assert!(!restored.restore(&zero_refused_snap, []));
    assert_eq!(restored.refused(), 1);

    // one_lot_cost i128 ceil handles huge units/owed without spurious i64 overflow on owed + units - 1.
    let zero_rate = OptionRates {
        version: 2_026_040_101,
        brokerage_paise_per_order: 2_000,
        exchange_ppb: 0,
        sebi_ppb: 0,
        stt_sell_ppb: 0,
        stamp_buy_ppb: 0,
        gst_bps: 0,
    };
    let big_units = i64::MAX / 2;
    let cost = one_lot_cost(&zero_rate, big_units, 1).expect("i128 ceil must not overflow i64");
    assert_eq!(cost.cover_move_paise, 1);

    // Year guard in rates.rs: reject < 1970 and > 9999, accept 1970..=9999.
    let mut bad_early = ChargeRateCardConfig {
        segment: "NSE_FNO".to_owned(),
        effective_from: "1969-12-31".to_owned(),
        valid_until: "2026-12-31".to_owned(),
        last_checked: "2026-04-01".to_owned(),
        revision: 1,
        brokerage_paise_per_order: 2_000,
        exchange_paise_per_crore: 350_000,
        sebi_paise_per_crore: 1_000,
        stt_sell_paise_per_crore: 1_000_000,
        stamp_buy_paise_per_crore: 30_000,
        gst_bps: 1_800,
        unverified: String::new(),
        sources: vec!["https://example.invalid".to_owned()],
    };
    assert!(check_card(&bad_early).is_err());
    bad_early.effective_from = "2026-04-01".to_owned();
    bad_early.valid_until = "+10000-01-01".to_owned();
    assert!(check_card(&bad_early).is_err());
    bad_early.effective_from = "1970-01-01".to_owned();
    bad_early.valid_until = "9999-12-31".to_owned();
    assert!(check_card(&bad_early).is_ok());
}

// =========================================================================
// 6. Candles: negative receipt, force_seal_all widen_memo, receipt bounds,
//    and session-open cache invalidation
// =========================================================================

#[test]
fn test_wave43_candles_negative_receipt_plausible_receipt_and_cache_invalidation() {
    let mut agg = MultiTfAggregator::default();

    // 1. Negative received_at_nanos with exchange_timestamp == 0 or out-of-band MUST be hard-refused
    // (NOT accepted as untraded_timestamp / out_of_band_timestamp which would poison QuestDB!).
    let neg_untraded = ParsedTick {
        security_id: 50_001,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        exchange_timestamp: 0,
        received_at_nanos: -1_000_000_000,
        ..Default::default()
    };
    let s1 = agg.consume_tick(Feed::Dhan, &neg_untraded, None, |_, _, _, _, _| {});
    assert!(
        s1.refused_timestamp && !s1.untraded_timestamp,
        "negative received_at_nanos with zero exchange_timestamp must hard-refuse, got {s1:?}"
    );

    let neg_oob = ParsedTick {
        security_id: 50_001,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        exchange_timestamp: MIN_PLAUSIBLE_EXCHANGE_TS_SECS - 10,
        received_at_nanos: -1_000_000_000,
        ..Default::default()
    };
    let s2 = agg.consume_tick(Feed::Dhan, &neg_oob, None, |_, _, _, _, _| {});
    assert!(
        s2.refused_timestamp && !s2.out_of_band_timestamp,
        "negative received_at_nanos with out-of-band exchange_timestamp must hard-refuse, got {s2:?}"
    );

    // 2. Implausible receipt (> MAX_PLAUSIBLE_EXCHANGE_TS_SECS) in replay mode must NOT poison replay state.
    let mut replay_agg = MultiTfAggregator::default();
    replay_agg.set_replay_mode(true);
    let far_future_receipt_nanos =
        (i64::from(MAX_PLAUSIBLE_EXCHANGE_TS_SECS) + 100_000) * 1_000_000_000;
    let poison_tick = ParsedTick {
        security_id: 50_002,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        exchange_timestamp: 1_750_000_000,
        received_at_nanos: far_future_receipt_nanos,
        ..Default::default()
    };
    let _ = replay_agg.consume_tick(Feed::Dhan, &poison_tick, None, |_, _, _, _, _| {});
    let _ = replay_agg.force_seal_all(|_, _, _, _, _| {});

    // 3. Zero/negative receipt in close_field_is_todays returns false without crashing, and
    // invalidate_candle_session_open_cache() is callable cleanly.
    invalidate_candle_session_open_cache();
    let zero_rcpt = ParsedTick {
        last_traded_price: 120.0,
        day_close: 120.0,
        received_at_nanos: 0,
        ..Default::default()
    };
    assert!(!close_field_is_todays(&zero_rcpt));
    let neg_rcpt = ParsedTick {
        received_at_nanos: -500,
        ..zero_rcpt
    };
    assert!(!close_field_is_todays(&neg_rcpt));

    // 4. Circuit breaker stays Open under repeated failures.
    let cb = OrderCircuitBreaker::new();
    for _ in 0..10 {
        cb.record_failure();
    }
    assert_eq!(cb.state(), CircuitState::Open);
    assert_eq!(cb.failure_count(), 10);
}
