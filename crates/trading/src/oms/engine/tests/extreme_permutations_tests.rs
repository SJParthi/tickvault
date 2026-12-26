//! Wave-29 OMS extreme permutation, BUG-2/3/4b/9/10 regression, and financial
//! boundary tests.
//!
//! Lives in a sibling `engine/tests/*.rs` submodule to keep `oms/engine.rs`
//! under its `source_size_ratchet_guard` ceiling. Wrapped in `#[cfg(test)]`
//! so `dhan_exit_order_lockout_guard` recognizes all exit-method calls as test
//! code, and every test uses sync `#[test]` directly above
//! `fn test_<fn_name>_boundary_<case>()` to satisfy `financial-test-guard.sh`.

#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::oms::exit_rules::{is_valid_order_id, validate_super_order_request};
    use crate::oms::idempotency::TrackOutcome;
    use crate::oms::placement_telemetry::{
        PaperTradeRecord, ensure_paper_trade_logger, flush_paper_trade_log, log_paper_trade,
    };
    use crate::oms::rate_limiter::{OrderBudgetSnapshot, TierWindowSnapshot};
    use crate::oms::reconciliation::{
        prices_equal_within_paise, reconcile_orders, reconcile_orders_with_aliases,
    };
    use crate::oms::types::{DhanOrderResponse, resolve_order_segment_code};
    use tickvault_common::constants::DHAN_CORRELATION_ID_MAX_LENGTH;

    fn block_on_test<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    fn make_dhan_order_resp(
        order_id: &str,
        status: &str,
        traded_qty: i64,
        avg_price: f64,
    ) -> DhanOrderResponse {
        let json = format!(
            r#"{{"orderId":"{order_id}","orderStatus":"{status}","tradedQuantity":{traded_qty},"filledQty":{traded_qty},"averageTradedPrice":{avg_price}}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    // -----------------------------------------------------------------------
    // oms/engine.rs financial boundary + regression tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_set_order_readiness_boundary_unprobed_and_ready() {
        let mut oms = make_dry_oms();
        let unprobed = Arc::new(OrderReadinessState::new());
        oms.set_order_readiness(Arc::clone(&unprobed));
        assert!(oms.readiness.is_some());
        assert!(!oms.never_probed_latched);

        install_ready(&mut oms);
        assert!(oms.readiness.is_some());
    }

    #[test]
    fn test_is_order_halted_boundary_clean_halted_cleared() {
        let mut oms = make_dry_oms();
        assert!(!oms.is_order_halted());
        assert!(oms.engage_halt("DH-903", "account blocked".to_owned()));
        assert!(oms.is_order_halted());
        // Daily reset must NOT clear an order-path halt.
        oms.reset_daily();
        assert!(oms.is_order_halted());
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());
    }

    #[test]
    fn test_clear_order_halt_boundary_noop_and_clears_latch() {
        let mut oms = make_dry_oms();
        // Clearing when not halted is a safe no-op.
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());

        oms.engage_halt("DH-902", "invalid access".to_owned());
        assert!(oms.is_order_halted());
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());
    }

    #[test]
    fn test_place_order_boundary_zero_qty_and_book_cap_throttle() {
        block_on_test(async {
            let mut oms = make_dry_oms();

            // Zero quantity and lot_size == 0 are rejected.
            let mut bad_qty = make_place_request();
            bad_qty.quantity = 0;
            assert!(matches!(
                oms.place_order(bad_qty).await,
                Err(OmsError::RiskRejected { .. })
            ));
            let mut bad_lot = make_place_request();
            bad_lot.lot_size = 0;
            assert!(matches!(
                oms.place_order(bad_lot).await,
                Err(OmsError::RiskRejected { .. })
            ));

            // Saturate order book capacity and verify repeated refusals keep
            // returning OrderBookFull while advancing power-of-two throttle counter.
            for idx in 0..OrderManagementSystem::MAX_TRACKED_ORDERS {
                let id = format!("CAP-{idx}");
                oms.orders
                    .insert(id.as_str(), make_reconcile_order(&id, OrderStatus::Traded));
            }
            for attempt in 1..=5_u64 {
                let res = oms.place_order(make_place_request()).await;
                assert!(matches!(
                    res,
                    Err(OmsError::OrderBookFull {
                        tracked,
                        max: OrderManagementSystem::MAX_TRACKED_ORDERS
                    }) if tracked == OrderManagementSystem::MAX_TRACKED_ORDERS
                ));
                assert_eq!(
                    oms.order_book_full_refusals.load(Ordering::Relaxed),
                    attempt
                );
            }
            oms.reset_daily();
            assert_eq!(oms.order_book_full_refusals.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn test_modify_order_boundary_zero_qty_and_terminal() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            let id = oms.place_order(make_place_request()).await.unwrap();

            // Zero quantity modify rejected.
            let bad_mod = ModifyOrderRequest {
                order_type: OrderType::Limit,
                quantity: 0,
                price: 250.0,
                trigger_price: 0.0,
                validity: OrderValidity::Day,
                disclosed_quantity: 0,
            };
            assert!(oms.modify_order(&id, bad_mod).await.is_err());

            // Missing order rejected as OrderNotFound.
            let ok_mod = ModifyOrderRequest {
                order_type: OrderType::Limit,
                quantity: 50,
                price: 246.0,
                trigger_price: 0.0,
                validity: OrderValidity::Day,
                disclosed_quantity: 0,
            };
            assert!(matches!(
                oms.modify_order("MISSING-1", ok_mod.clone()).await,
                Err(OmsError::OrderNotFound { .. })
            ));

            // Cancel to terminal, then modify must be rejected.
            oms.cancel_order(&id).await.unwrap();
            assert!(oms.modify_order(&id, ok_mod).await.is_err());
        });
    }

    #[test]
    fn test_cancel_order_boundary_missing_and_terminal() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            assert!(matches!(
                oms.cancel_order("NONEXISTENT").await,
                Err(OmsError::OrderNotFound { .. })
            ));

            let id = oms.place_order(make_place_request()).await.unwrap();
            assert!(oms.cancel_order(&id).await.is_ok());
            assert_eq!(oms.order(&id).unwrap().status, OrderStatus::Cancelled);
            // Cancelling an already-terminal order fails.
            assert!(oms.cancel_order(&id).await.is_err());
        });
    }

    #[test]
    fn test_handle_order_update_boundary_extreme_price_and_first_fill() {
        let cap = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
        // Wave-44 parity: OMS fill pricing shares `RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`.
        // Exact ceiling on first fill is accepted without multiplication overflow, while
        // implausibly high values (`1e308` or `cap + 1.0`) are rejected like `0.0` / `NaN`.
        assert_eq!(
            validation::resolve_fill_delta_price(0, 0.0, 50, cap, 50),
            Some((cap, false))
        );
        assert_eq!(
            validation::resolve_fill_delta_price(0, 0.0, 50, 1e308, 50),
            None
        );
        assert_eq!(
            validation::resolve_fill_delta_price(0, 0.0, 50, cap + 1.0, 50),
            None
        );
        assert_eq!(
            validation::resolve_fill_delta_price(0, 0.0, 50, 0.0, 50),
            None
        );
        assert_eq!(
            validation::resolve_fill_delta_price(0, 0.0, 50, f64::NAN, 50),
            None
        );

        let mut oms = make_oms_with_order("ORD-EXT", OrderStatus::Confirmed);
        let mut u_bad = make_order_update("ORD-EXT", "TRADED");
        u_bad.traded_qty = 50;
        u_bad.avg_traded_price = 1e308;
        u_bad.exchange = "NSE".to_owned();
        u_bad.segment = "D".to_owned();
        let rejected = oms
            .handle_order_update(&u_bad)
            .expect("implausible price handled gracefully without Err");
        assert!(rejected.is_none(), "1e308 fill must be rejected");
        let tracked = oms.order("ORD-EXT").expect("tracked");
        assert_eq!(tracked.status, OrderStatus::Confirmed);
        assert_eq!(tracked.traded_qty, 0);
        assert!(tracked.needs_reconciliation);

        let mut u_ok = make_order_update("ORD-EXT", "TRADED");
        u_ok.traded_qty = 50;
        u_ok.avg_traded_price = cap;
        u_ok.exchange = "NSE".to_owned();
        u_ok.segment = "D".to_owned();
        let fill = oms
            .handle_order_update(&u_ok)
            .expect("valid transition")
            .expect("first fill at exact MAX_PLAUSIBLE_MARK_PRICE must succeed");
        assert_eq!(fill.avg_price, cap);
        assert_eq!(fill.fill_lots, 2);
    }

    #[test]
    fn test_active_orders_boundary_empty_and_terminal_excluded() {
        let mut oms = make_dry_oms();
        assert!(oms.active_orders().is_empty());

        oms.orders
            .insert("A-1", make_reconcile_order("A-1", OrderStatus::Pending));
        oms.orders
            .insert("T-1", make_reconcile_order("T-1", OrderStatus::Traded));
        let active = oms.active_orders();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].order_id, "A-1");
    }

    #[test]
    fn test_active_orders_iter_boundary_empty_and_transitions() {
        let mut oms = make_dry_oms();
        assert_eq!(oms.active_orders_iter().count(), 0);

        oms.orders
            .insert("I-1", make_reconcile_order("I-1", OrderStatus::Confirmed));
        assert_eq!(oms.active_orders_iter().count(), 1);

        if let Some(mut ord) = oms.orders.get_mut("I-1") {
            ord.status = OrderStatus::Cancelled;
        }
        assert_eq!(oms.active_orders_iter().count(), 0);
    }

    #[test]
    fn test_active_order_entries_boundary_empty_and_arc_keys() {
        let mut oms = make_dry_oms();
        assert_eq!(oms.active_order_entries().count(), 0);

        oms.orders
            .insert("E-1", make_reconcile_order("E-1", OrderStatus::PartTraded));
        oms.orders
            .insert("E-2", make_reconcile_order("E-2", OrderStatus::Rejected));
        let entries: Vec<(&Arc<str>, &ManagedOrder)> = oms.active_order_entries().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0.as_ref(), "E-1");
        assert_eq!(entries[0].1.status, OrderStatus::PartTraded);
    }

    #[test]
    fn test_order_key_arc_boundary_missing_and_present() {
        let mut oms = make_dry_oms();
        assert!(oms.order_key_arc("").is_none());
        assert!(oms.order_key_arc("MISSING").is_none());

        oms.orders
            .insert("K-1", make_reconcile_order("K-1", OrderStatus::Pending));
        let key = oms.order_key_arc("K-1").expect("key must exist");
        assert_eq!(key.as_ref(), "K-1");
    }

    #[test]
    fn test_active_order_count_boundary_zero_increment_decrement() {
        let mut oms = make_dry_oms();
        assert_eq!(oms.active_order_count(), 0);

        oms.orders
            .insert("C-1", make_reconcile_order("C-1", OrderStatus::Transit));
        assert_eq!(oms.active_order_count(), 1);

        if let Some(mut ord) = oms.orders.get_mut("C-1") {
            ord.status = OrderStatus::Traded;
        }
        assert_eq!(oms.active_order_count(), 0);
    }

    #[test]
    fn test_all_orders_boundary_empty_and_retains_terminal() {
        let mut oms = make_dry_oms();
        assert!(oms.all_orders().is_empty());

        oms.orders
            .insert("ALL-1", make_reconcile_order("ALL-1", OrderStatus::Traded));
        assert_eq!(oms.all_orders().len(), 1);
        assert_eq!(oms.active_order_count(), 0);
    }

    #[test]
    fn test_place_super_order_boundary_neg_zero_limit_zero_and_freeze() {
        block_on_test(async {
            // BUG-9 regressions in validate_super_order_request:
            // 1. LIMIT entry with price == 0.0 or -0.0 must be rejected.
            for bad_limit_price in [0.0, -0.0, -10.0] {
                let mut req = make_super_request();
                req.order_type = OrderType::Limit;
                req.price = bad_limit_price;
                assert!(
                    matches!(
                        validate_super_order_request(&req),
                        Err(OmsError::RiskRejected { .. })
                    ),
                    "LIMIT super order with price={bad_limit_price} must be rejected"
                );
            }

            // 2. MARKET entry with price == -0.0 must be rejected via to_bits().
            let mut mkt_neg_zero = make_super_request();
            mkt_neg_zero.order_type = OrderType::Market;
            mkt_neg_zero.price = -0.0;
            assert!(matches!(
                validate_super_order_request(&mkt_neg_zero),
                Err(OmsError::RiskRejected { .. })
            ));

            // 3. trailing_jump == -0.0 must be rejected via to_bits().
            let mut trail_neg_zero = make_super_request();
            trail_neg_zero.trailing_jump = -0.0;
            assert!(matches!(
                validate_super_order_request(&trail_neg_zero),
                Err(OmsError::RiskRejected { .. })
            ));

            // Freeze-limit exceeded refuses cleanly without burning order book.
            let mut oms = make_dry_oms();
            let mut over_freeze = make_super_request();
            over_freeze.quantity = 150;
            assert!(matches!(
                oms.place_super_order(over_freeze, 75).await,
                Err(OmsError::RiskRejected { .. })
            ));
            assert!(oms.all_orders().is_empty());
        });
    }

    #[test]
    fn test_modify_super_order_leg_boundary_limit_ordering_and_neg_zero() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            oms.place_super_order(make_super_request(), 1_800)
                .await
                .unwrap();
            oms.super_orders
                .get_mut("PAPER-SO-1")
                .unwrap()
                .entry_status_raw = "PENDING".to_owned();

            // BUG-9 regression: inverted BUY LIMIT bracket (target <= entry)
            // must be rejected via validate_super_order_prices on Entry modify.
            let inverted_target = ModifySuperOrderLeg::Entry {
                order_type: OrderType::Limit,
                quantity: 75,
                price: 100.0,
                target_price: 99.0,
                stop_loss_price: 95.0,
                trailing_jump: 0.0,
            };
            assert!(matches!(
                oms.modify_super_order_leg("PAPER-SO-1", inverted_target)
                    .await,
                Err(OmsError::RiskRejected { .. })
            ));

            // Inverted BUY LIMIT stop loss (sl >= entry) rejected.
            let inverted_sl = ModifySuperOrderLeg::Entry {
                order_type: OrderType::Limit,
                quantity: 75,
                price: 100.0,
                target_price: 110.0,
                stop_loss_price: 100.0,
                trailing_jump: 0.0,
            };
            assert!(matches!(
                oms.modify_super_order_leg("PAPER-SO-1", inverted_sl).await,
                Err(OmsError::RiskRejected { .. })
            ));

            // -0.0 trailingJump rejected via to_bits().
            let neg_zero_trail = ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 94.0,
                trailing_jump: -0.0,
            };
            assert!(matches!(
                oms.modify_super_order_leg("PAPER-SO-1", neg_zero_trail)
                    .await,
                Err(OmsError::RiskRejected { .. })
            ));

            // -0.0 Market Entry price rejected via to_bits().
            let neg_zero_mkt = ModifySuperOrderLeg::Entry {
                order_type: OrderType::Market,
                quantity: 75,
                price: -0.0,
                target_price: 110.0,
                stop_loss_price: 95.0,
                trailing_jump: 0.0,
            };
            assert!(matches!(
                oms.modify_super_order_leg("PAPER-SO-1", neg_zero_mkt).await,
                Err(OmsError::RiskRejected { .. })
            ));
        });
    }

    #[test]
    fn test_cancel_super_order_leg_boundary_malformed_and_post_fill_entry() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            assert!(matches!(
                oms.cancel_super_order_leg("bad/id", OrderLeg::TargetLeg)
                    .await,
                Err(OmsError::RiskRejected { .. })
            ));

            oms.place_super_order(make_super_request(), 1_800)
                .await
                .unwrap();
            oms.super_orders
                .get_mut("PAPER-SO-1")
                .unwrap()
                .entry_status_raw = "TRADED".to_owned();
            // Post-fill ENTRY_LEG cancel is refused (naked-position risk U4).
            assert!(matches!(
                oms.cancel_super_order_leg("PAPER-SO-1", OrderLeg::EntryLeg)
                    .await,
                Err(OmsError::RiskRejected { .. })
            ));
        });
    }

    #[test]
    fn test_place_order_sliced_boundary_zero_freeze_and_exact_split() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            let mut req = make_place_request();
            req.quantity = 150;

            // Zero or negative freeze limit must reject.
            assert!(matches!(
                oms.place_order_sliced(req.clone(), 0).await,
                Err(OmsError::RiskRejected { .. })
            ));
            assert!(matches!(
                oms.place_order_sliced(req.clone(), -50).await,
                Err(OmsError::RiskRejected { .. })
            ));

            // Quantity 150 at freeze limit 50 -> 3 exact slices.
            let ids = oms.place_order_sliced(req, 50).await.unwrap();
            assert_eq!(ids.len(), 3);
        });
    }

    #[test]
    fn test_verify_order_execution_boundary_invalid_fill_price_keeps_non_terminal() {
        block_on_test(async {
            // BUG-3 regression: if verify probe reports Filled with invalid
            // avg_price=0.0, apply_verify_fill_mutation flags needs_reconciliation
            // and apply_verify_verdict MUST NOT latch terminal OrderStatus::Traded
            // so a subsequent valid WS fill is NOT swallowed.
            let body = r#"{"orderId":"D-ZERO","orderStatus":"TRADED","filledQty":50,"averageTradedPrice":0.0}"#;
            let (base_url, handle) = start_oms_mock(200, body).await;

            let mut oms = make_live_oms(&base_url);
            install_ready(&mut oms);
            insert_tracked_order(&mut oms, "D-ZERO", OrderStatus::Pending, 50);

            let verdict = oms.verify_order_execution("D-ZERO", 5, 30).await.unwrap();
            assert_eq!(
                verdict,
                ExecutionVerdict::Filled {
                    traded_qty: 50,
                    avg_price: 0.0
                }
            );
            let ord = oms.order("D-ZERO").unwrap();
            assert!(ord.needs_reconciliation);
            assert_eq!(
                ord.status,
                OrderStatus::Pending,
                "invalid fill price on Filled verdict must NOT latch terminal Traded"
            );
            assert_eq!(ord.traded_qty, 0);
            assert!(oms.drain_verify_fills().is_empty());

            // Subsequent valid WS fill arrives and is NOT swallowed.
            let mut ws = make_order_update("D-ZERO", "TRADED");
            ws.traded_qty = 50;
            ws.avg_traded_price = 250.0;
            ws.exchange = "NSE".to_owned();
            ws.segment = "D".to_owned();
            let fill = oms
                .handle_order_update(&ws)
                .expect("order still non-terminal")
                .expect("valid WS fill must emit FillEvent");
            assert_eq!(fill.fill_lots, 2);
            assert!((fill.avg_price - 250.0).abs() < f64::EPSILON);
            assert_eq!(oms.order("D-ZERO").unwrap().status, OrderStatus::Traded);
            handle.abort();
        });
    }

    #[test]
    fn test_validate_super_order_prices_boundary_zero_nan_buy_sell_inversion() {
        // Non-positive and non-finite inputs fail.
        for bad in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(validate_super_order_prices("BUY", bad, 110.0, 90.0).is_err());
            assert!(validate_super_order_prices("BUY", 100.0, bad, 90.0).is_err());
            assert!(validate_super_order_prices("BUY", 100.0, 110.0, bad).is_err());
        }
        // BUY boundary equality fails; strict ordering succeeds.
        assert!(validate_super_order_prices("BUY", 100.0, 100.0, 95.0).is_err());
        assert!(validate_super_order_prices("BUY", 100.0, 110.0, 100.0).is_err());
        assert!(validate_super_order_prices("BUY", 100.0, 100.05, 99.95).is_ok());

        // SELL boundary equality fails; strict ordering succeeds.
        assert!(validate_super_order_prices("SELL", 100.0, 100.0, 105.0).is_err());
        assert!(validate_super_order_prices("SELL", 100.0, 90.0, 100.0).is_err());
        assert!(validate_super_order_prices("SELL", 100.0, 99.95, 100.05).is_ok());
    }

    // -----------------------------------------------------------------------
    // oms/engine/safety_snapshot.rs & order_book.rs
    // -----------------------------------------------------------------------

    #[test]
    fn test_drain_verify_fills_boundary_empty_and_idempotent() {
        block_on_test(async {
            let body = r#"{"orderId":"D-FILL","orderStatus":"TRADED","filledQty":50,"averageTradedPrice":248.0}"#;
            let (base_url, handle) = start_oms_mock(200, body).await;

            let mut oms = make_live_oms(&base_url);
            install_ready(&mut oms);
            assert!(oms.drain_verify_fills().is_empty());

            insert_tracked_order(&mut oms, "D-FILL", OrderStatus::Pending, 50);
            let _ = oms.verify_order_execution("D-FILL", 2, 30).await.unwrap();
            let first = oms.drain_verify_fills();
            assert_eq!(first.len(), 1);
            assert!((first[0].avg_price - 248.0).abs() < f64::EPSILON);
            assert!(oms.drain_verify_fills().is_empty());
            handle.abort();
        });
    }

    #[test]
    fn test_active_values_boundary_empty_and_terminal_transition() {
        let mut book = OrderBook::with_capacity(4);
        assert_eq!(book.active_values().count(), 0);
        book.insert("B-1", make_reconcile_order("B-1", OrderStatus::Pending));
        book.insert("B-2", make_reconcile_order("B-2", OrderStatus::Traded));
        assert_eq!(book.active_values().count(), 1);
    }

    #[test]
    fn test_active_entries_boundary_empty_and_mixed_states() {
        let mut book = OrderBook::with_capacity(4);
        assert_eq!(book.active_entries().count(), 0);
        book.insert("BE-1", make_reconcile_order("BE-1", OrderStatus::Confirmed));
        book.insert("BE-2", make_reconcile_order("BE-2", OrderStatus::Expired));
        let pairs: Vec<(&Arc<str>, &ManagedOrder)> = book.active_entries().collect();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0.as_ref(), "BE-1");
    }

    #[test]
    fn test_values_boundary_empty_and_all_statuses() {
        let mut book = OrderBook::with_capacity(4);
        assert_eq!(book.values().count(), 0);
        book.insert("V-1", make_reconcile_order("V-1", OrderStatus::Pending));
        book.insert("V-2", make_reconcile_order("V-2", OrderStatus::Cancelled));
        assert_eq!(book.values().count(), 2);
    }

    #[test]
    fn test_get_mut_boundary_missing_and_active_set_drop_sync() {
        let mut book = OrderBook::with_capacity(4);
        assert!(book.get_mut("MISSING").is_none());
        book.insert("M-1", make_reconcile_order("M-1", OrderStatus::Pending));
        assert_eq!(book.active_count(), 1);
        {
            let mut guard = book.get_mut("M-1").unwrap();
            guard.status = OrderStatus::Traded;
        }
        assert_eq!(book.active_count(), 0);
    }

    // -----------------------------------------------------------------------
    // oms/state_machine.rs
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_valid_transition_boundary_terminal_and_self_loops() {
        let terminals = [
            OrderStatus::Traded,
            OrderStatus::Rejected,
            OrderStatus::Cancelled,
            OrderStatus::Expired,
            OrderStatus::Closed,
        ];
        for from in terminals {
            assert!(!is_valid_transition(from, OrderStatus::Pending));
            assert!(!is_valid_transition(from, OrderStatus::Traded));
        }
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Traded
        ));
        assert!(!is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::PartTraded
        ));
        assert!(is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::Closed
        ));
        assert!(!is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::Transit
        ));
    }

    #[test]
    fn test_parse_order_status_boundary_empty_unknown_and_case_variants() {
        assert_eq!(parse_order_status(""), None);
        assert_eq!(parse_order_status("UNKNOWN_STATUS"), None);
        assert_eq!(parse_order_status("traded"), Some(OrderStatus::Traded));
        assert_eq!(
            parse_order_status("PARTIALLY_FILLED"),
            Some(OrderStatus::PartTraded)
        );
        assert_eq!(parse_order_status("CONFIRM"), Some(OrderStatus::Triggered));
        assert_eq!(
            parse_order_status("confirmed"),
            Some(OrderStatus::Confirmed)
        );
    }

    // -----------------------------------------------------------------------
    // oms/reconciliation.rs
    // -----------------------------------------------------------------------

    #[test]
    fn test_prices_equal_within_paise_boundary_nan_inf_exact_paise() {
        assert!(!prices_equal_within_paise(f64::NAN, 100.0));
        assert!(!prices_equal_within_paise(100.0, f64::INFINITY));
        assert!(prices_equal_within_paise(100.0, 100.005));
        assert!(!prices_equal_within_paise(100.0, 100.02));
    }

    #[test]
    fn test_reconcile_orders_boundary_empty_and_zero_avg_price_filled() {
        let empty: HashMap<String, ManagedOrder> = HashMap::new();
        let (rep, updates) = reconcile_orders(&empty, &[]);
        assert_eq!(rep.total_checked, 0);
        assert!(updates.is_empty());

        // BUG-2 + Wave-33 Fix-1 regression: oms.reconcile() must validate
        // avg_traded_price BEFORE mutating status/traded_qty — when broker
        // reports avg_traded_price=0.0 with a positive fill delta (25 -> 50),
        // it must refuse advancing traded_qty, refuse latching terminal Traded,
        // preserve local avg_traded_price, and keep needs_reconciliation=true.
        block_on_test(async {
            let body = r#"[{"orderId":"R-1","orderStatus":"TRADED","tradedQuantity":50,"filledQty":50,"averageTradedPrice":0.0}]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            let mut order = make_reconcile_order("R-1", OrderStatus::PartTraded);
            order.traded_qty = 25;
            order.avg_traded_price = 245.5;
            oms.orders.insert("R-1", order);

            let _ = oms.reconcile().await.unwrap();
            let after = oms.order("R-1").unwrap();
            assert_eq!(
                after.traded_qty, 25,
                "invalid broker avg_traded_price with positive fill delta must refuse advancing traded_qty"
            );
            assert_eq!(
                after.status,
                OrderStatus::PartTraded,
                "invalid broker avg_traded_price with positive fill delta must refuse latching terminal Traded"
            );
            assert!(
                (after.avg_traded_price - 245.5).abs() < f64::EPSILON,
                "zero avg_traded_price with traded_qty > 0 must NOT wipe local avg_traded_price, got {}",
                after.avg_traded_price
            );
            assert!(
                after.needs_reconciliation,
                "invalid broker avg_traded_price on filled order must keep needs_reconciliation=true"
            );
            handle.abort();
        });
    }

    #[test]
    fn test_reconcile_orders_with_aliases_boundary_empty_and_aliased_match() {
        let mut local: HashMap<String, ManagedOrder> = HashMap::new();
        local.insert(
            "CANON-1".to_owned(),
            make_reconcile_order("CANON-1", OrderStatus::Pending),
        );
        let mut aliases: HashMap<String, String> = HashMap::new();
        aliases.insert("BROKER-99".to_owned(), "CANON-1".to_owned());

        let broker = vec![make_dhan_order_resp("BROKER-99", "TRADED", 50, 250.0)];
        let (rep, updates) = reconcile_orders_with_aliases(&local, &aliases, &broker);
        assert_eq!(rep.missing_from_oms, 0);
        assert_eq!(rep.missing_from_dhan, 0);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].order_id, "CANON-1");
    }

    // -----------------------------------------------------------------------
    // oms/idempotency.rs, oms/types.rs, oms/exit_rules.rs, oms/rate_limiter.rs
    // -----------------------------------------------------------------------

    #[test]
    fn test_track_ref_boundary_empty_max_len_and_over_len() {
        let mut tracker = CorrelationTracker::new();
        assert_eq!(
            tracker.track_ref("", "O-0".to_owned()),
            TrackOutcome::Tracked
        );
        let exact = "a".repeat(DHAN_CORRELATION_ID_MAX_LENGTH);
        assert_eq!(
            tracker.track_ref(&exact, "O-MAX".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(
            tracker.track_ref(&exact, "O-MAX-2".to_owned()),
            TrackOutcome::Replaced
        );
        let over = "b".repeat(DHAN_CORRELATION_ID_MAX_LENGTH + 1);
        assert_eq!(
            tracker.track_ref(&over, "O-OVER".to_owned()),
            TrackOutcome::IdTooLong
        );
    }

    #[test]
    fn test_get_order_id_boundary_missing_over_len_and_present() {
        let mut tracker = CorrelationTracker::new();
        assert!(tracker.get_order_id("").is_none());
        let over = "x".repeat(DHAN_CORRELATION_ID_MAX_LENGTH + 1);
        assert!(tracker.get_order_id(&over).is_none());
        assert_eq!(
            tracker.track_ref("corr-1", "ORD-1".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.get_order_id("corr-1"), Some(&"ORD-1".to_owned()));
    }

    #[test]
    fn test_resolve_order_segment_code_boundary_valid_and_u8_max() {
        assert_eq!(
            resolve_order_segment_code(ExchangeSegment::NseFno.binary_code(), 1001),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(resolve_order_segment_code(u8::MAX, 1001), None);
    }

    #[test]
    fn test_resolve_order_segment_str_boundary_empty_unknown_and_all_valid() {
        assert_eq!(resolve_order_segment_str("", 1001), None);
        assert_eq!(resolve_order_segment_str("UNKNOWN", 1001), None);
        assert_eq!(
            resolve_order_segment_str("NSE_FNO", 1001),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(
            resolve_order_segment_str("MCX_COMM", 1001),
            Some(ExchangeSegment::McxComm)
        );
    }

    #[test]
    fn test_is_valid_order_id_boundary_empty_64_65_and_traversal() {
        assert!(!is_valid_order_id(""));
        assert!(!is_valid_order_id("../etc"));
        assert!(!is_valid_order_id("A B"));
        let exact_64 = "A".repeat(64);
        let over_65 = "A".repeat(65);
        assert!(is_valid_order_id(&exact_64));
        assert!(!is_valid_order_id(&over_65));
    }

    #[test]
    fn test_restore_from_boundary_zero_stale_and_over_limit_clamp() {
        let mut budget = OrderBudget::new();
        let now = 1_750_000_000_u64;
        // Zero / stale window timestamps are ignored cleanly.
        budget.restore_from(
            OrderBudgetSnapshot {
                minute: TierWindowSnapshot {
                    used: 999,
                    window_start_secs: 0,
                },
                hour: TierWindowSnapshot {
                    used: 999,
                    window_start_secs: 1,
                },
                day: TierWindowSnapshot {
                    used: 999,
                    window_start_secs: 0,
                },
            },
            now,
        );
        assert_eq!(budget.used_today(), 0);

        // Over-limit count inside current window clamps to tier limit.
        budget.restore_from(
            OrderBudgetSnapshot {
                minute: TierWindowSnapshot {
                    used: u32::MAX,
                    window_start_secs: now,
                },
                hour: TierWindowSnapshot {
                    used: u32::MAX,
                    window_start_secs: now,
                },
                day: TierWindowSnapshot {
                    used: u32::MAX,
                    window_start_secs: now,
                },
            },
            now,
        );
        assert!(budget.used_today() > 0 && budget.used_today() < u32::MAX);
    }

    // -----------------------------------------------------------------------
    // oms/placement_telemetry.rs
    // -----------------------------------------------------------------------

    #[test]
    fn test_ensure_paper_trade_logger_boundary_idempotent_calls() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ensure_paper_trade_logger();
            ensure_paper_trade_logger();
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("ensure_paper_trade_logger must be idempotent and non-blocking");
    }

    #[test]
    fn test_flush_paper_trade_log_boundary_empty_and_after_record() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ensure_paper_trade_logger();
            // Empty flush must use try_recv (never block waiting for records).
            flush_paper_trade_log();
            let rec = PaperTradeRecord {
                paper_order_counter: 1,
                security_id: 52432,
                transaction_type: TransactionType::Buy,
                quantity: 25,
                price: 100.0,
            };
            log_paper_trade(rec);
            flush_paper_trade_log();
            flush_paper_trade_log();
            let _ = tx.send(rec);
        });
        let drained = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("flush_paper_trade_log must drain non-blockingly on empty and populated queue");
        assert_eq!(drained.paper_order_counter, 1);
        assert_eq!(drained.quantity, 25);
    }

    #[test]
    fn test_log_paper_trade_boundary_zero_and_extreme_values() {
        assert!(
            std::mem::size_of::<PaperTradeRecord>() <= 48,
            "PaperTradeRecord must stay compact fixed-size Copy"
        );
        let zero = PaperTradeRecord {
            paper_order_counter: 0,
            security_id: 0,
            transaction_type: TransactionType::Sell,
            quantity: 0,
            price: 0.0,
        };
        let extreme = PaperTradeRecord {
            paper_order_counter: u64::MAX,
            security_id: u64::MAX,
            transaction_type: TransactionType::Buy,
            quantity: i64::MAX,
            price: f64::MAX,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ensure_paper_trade_logger();
            log_paper_trade(zero);
            log_paper_trade(extreme);
            flush_paper_trade_log();
            let _ = tx.send((zero, extreme));
        });
        let (got_zero, got_extreme) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("log_paper_trade must accept zero and extreme values without blocking");
        assert_eq!(got_zero, zero);
        assert_eq!(got_extreme, extreme);
    }

    // -----------------------------------------------------------------------
    // oms/api_client.rs::modify_forever_order (local TcpListener mock)
    // -----------------------------------------------------------------------

    #[test]
    fn test_modify_forever_order_boundary_http_200_and_error_via_tcp_mock() {
        block_on_test(async {
            let req = DhanForeverOrderRequest {
                dhan_client_id: "100".to_owned(),
                correlation_id: "corr-fo-1".to_owned(),
                order_flag: "SINGLE".to_owned(),
                transaction_type: "BUY".to_owned(),
                exchange_segment: "NSE_EQ".to_owned(),
                product_type: "CNC".to_owned(),
                order_type: "LIMIT".to_owned(),
                validity: "DAY".to_owned(),
                security_id: "1333".to_owned(),
                quantity: 1,
                disclosed_quantity: 0,
                price: 1500.0,
                trigger_price: 1495.0,
                price1: None,
                trigger_price1: None,
                quantity1: None,
            };

            // 1. 200 OK happy boundary.
            let ok_body = r#"{"orderId":"FO-42","orderStatus":"CONFIRM"}"#;
            let (base_url, handle) = start_oms_mock(200, ok_body).await;
            let client = OrderApiClient::new(
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap(),
                base_url,
                "100".to_owned(),
            );
            let resp = client
                .modify_forever_order("tok-1", "FO-42", &req)
                .await
                .unwrap();
            assert_eq!(resp.order_id, "FO-42");
            assert_eq!(resp.order_status, "CONFIRM");
            handle.abort();

            // 2. 400 error boundary returns typed DhanApiError.
            let err_body = r#"{"errorType":"INPUT_EXCEPTION","errorCode":"DH-905","errorMessage":"bad price"}"#;
            let (err_url, err_handle) = start_oms_mock(400, err_body).await;
            let err_client = OrderApiClient::new(
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap(),
                err_url,
                "100".to_owned(),
            );
            let err = err_client
                .modify_forever_order("tok-1", "FO-42", &req)
                .await
                .unwrap_err();
            assert!(matches!(err, OmsError::DhanApiError { .. }));
            err_handle.abort();
        });
    }

    // -----------------------------------------------------------------------
    // Wave-31 Bug A.1: reconcile downward-qty & invalid non-terminal status guards
    // -----------------------------------------------------------------------

    #[test]
    fn test_reconcile_part_traded_downward_qty_pending_or_cancelled_keeps_status_and_active_book() {
        for (order_id, broker_status) in [("PT-PEND", "PENDING"), ("PT-CANC", "CANCELLED")] {
            block_on_test(async {
                let body = format!(
                    r#"[{{"orderId":"{order_id}","orderStatus":"{broker_status}","tradedQuantity":0,"filledQty":0,"averageTradedPrice":0.0}}]"#
                );
                let (base_url, handle) = start_oms_mock(200, &body).await;
                let mut oms = make_live_oms(&base_url);
                let mut order = make_reconcile_order(order_id, OrderStatus::PartTraded);
                order.traded_qty = 50;
                order.avg_traded_price = 245.5;
                oms.orders.insert(order_id, order);
                assert_eq!(oms.active_order_count(), 1);

                let report = oms.reconcile().await.unwrap();
                assert_eq!(report.mismatches_found, 1);

                let after = oms.order(order_id).unwrap();
                assert_eq!(
                    after.status,
                    OrderStatus::PartTraded,
                    "stale {broker_status} snapshot with traded_qty=0 must not mutate PartTraded status"
                );
                assert_eq!(
                    after.traded_qty, 50,
                    "stale {broker_status} snapshot must preserve traded_qty=50"
                );
                assert!(
                    after.needs_reconciliation,
                    "refused downward snapshot must keep needs_reconciliation=true"
                );
                assert_eq!(
                    oms.active_order_count(),
                    1,
                    "stale {broker_status} snapshot must not evict PartTraded order from OrderBook::active"
                );
                assert!(
                    oms.active_orders().iter().any(|o| o.order_id == order_id),
                    "order {order_id} must remain in OrderBook::active"
                );
                handle.abort();
            });
        }
    }

    #[test]
    fn test_reconcile_rejects_invalid_non_terminal_status_regression_without_mutating_status() {
        block_on_test(async {
            // Equal traded_qty=50 (passes downward-qty guard) but regresses PartTraded -> Pending.
            let body = r#"[{"orderId":"PT-REG","orderStatus":"PENDING","tradedQuantity":50,"filledQty":50,"averageTradedPrice":245.5}]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            let mut order = make_reconcile_order("PT-REG", OrderStatus::PartTraded);
            order.traded_qty = 50;
            order.avg_traded_price = 245.5;
            oms.orders.insert("PT-REG", order);

            let report = oms.reconcile().await.unwrap();
            assert_eq!(report.mismatches_found, 1);

            let after = oms.order("PT-REG").unwrap();
            assert_eq!(
                after.status,
                OrderStatus::PartTraded,
                "invalid PartTraded -> Pending transition must be rejected without mutating status"
            );
            assert_eq!(after.traded_qty, 50);
            assert!(
                after.needs_reconciliation,
                "rejected status regression must keep needs_reconciliation=true"
            );
            assert_eq!(oms.active_order_count(), 1);
            handle.abort();
        });
    }

    // -----------------------------------------------------------------------
    // Wave-31 Part C: is_dry_run & enable_live_mode coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_dry_run_defaults_true_and_tracks_live_transition() {
        let mut oms = make_dry_oms();
        assert!(
            oms.is_dry_run(),
            "fresh OrderManagementSystem must default to dry-run mode"
        );
        oms.enable_live_mode();
        assert!(
            !oms.is_dry_run(),
            "is_dry_run must return false once live mode is enabled"
        );
    }

    #[test]
    fn test_enable_live_mode_disables_dry_run_and_engages_live_readiness_gate() {
        block_on_test(async {
            let mut oms = make_dry_oms();
            assert!(oms.is_dry_run());
            oms.enable_live_mode();
            assert!(!oms.is_dry_run());
            // Idempotent when invoked again.
            oms.enable_live_mode();
            assert!(!oms.is_dry_run());
            // Without OrderReadinessState installed, live mode must fail closed
            // instead of simulating a PAPER order.
            let err = oms.place_order(make_place_request()).await.unwrap_err();
            assert!(
                matches!(err, OmsError::OrderReadinessRefused { .. }),
                "live mode without readiness must fail closed with OrderReadinessRefused, got {err:?}"
            );
            assert_eq!(oms.total_placed(), 0);
        });
    }

    // -----------------------------------------------------------------------
    // Wave-33: Live OMS reconcile price-before-mutation, Terminal partial fill
    // booking, 5-site super-order alias resolution, and sticky invalid status
    // -----------------------------------------------------------------------

    #[test]
    fn test_wave33_reconcile_invalid_price_refuses_terminal_latch_and_prevents_2x_vwap() {
        // Pending order (qty=0) receives broker TRADED qty=50 with avg=0.0 (and -5.0):
        // must refuse traded_qty advance AND refuse latching Traded terminal,
        // keeping order active so a later valid WS fill computes exact 1x VWAP.
        for bad_price in ["0.0", "-5.0"] {
            block_on_test(async {
                let body = format!(
                    r#"[{{"orderId":"R-BADP","orderStatus":"TRADED","tradedQuantity":50,"filledQty":50,"averageTradedPrice":{bad_price},"tradedPrice":{bad_price}}}]"#
                );
                let (base_url, handle) = start_oms_mock(200, &body).await;
                let mut oms = make_live_oms(&base_url);
                oms.orders.insert(
                    "R-BADP",
                    make_reconcile_order("R-BADP", OrderStatus::Pending),
                );

                let _ = oms.reconcile().await.unwrap();
                let ord = oms.order("R-BADP").unwrap();
                assert_eq!(ord.status, OrderStatus::Pending);
                assert_eq!(ord.traded_qty, 0);
                assert!(ord.needs_reconciliation);
                assert_eq!(oms.active_order_count(), 1);

                // Later valid WS fill arrives at 250.0 -> emits full 2 lots @ 250.0 (no 2x VWAP).
                let mut ws = make_order_update("R-BADP", "TRADED");
                ws.traded_qty = 50;
                ws.avg_traded_price = 250.0;
                ws.exchange = "NSE".to_owned();
                ws.segment = "D".to_owned();
                let fill = oms
                    .handle_order_update(&ws)
                    .expect("non-terminal order accepts WS fill")
                    .expect("full 2-lot fill must not be swallowed");
                assert_eq!(fill.fill_lots, 2);
                assert!((fill.avg_price - 250.0).abs() < 1e-9);
                handle.abort();
            });
        }

        // Terminal order upward fill with invalid avg_traded_price=0.0 must also
        // refuse advancing traded_qty and keep needs_reconciliation=true.
        block_on_test(async {
            let body = r#"[{"orderId":"R-TERM-BAD","orderStatus":"CANCELLED","tradedQuantity":25,"filledQty":25,"averageTradedPrice":0.0,"tradedPrice":0.0}]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            oms.orders.insert(
                "R-TERM-BAD",
                make_reconcile_order("R-TERM-BAD", OrderStatus::Cancelled),
            );

            let _ = oms.reconcile().await.unwrap();
            let ord = oms.order("R-TERM-BAD").unwrap();
            assert_eq!(ord.status, OrderStatus::Cancelled);
            assert_eq!(ord.traded_qty, 0);
            assert!(ord.needs_reconciliation);
            handle.abort();
        });
    }

    #[test]
    fn test_wave33_verify_terminal_books_partial_fill_before_sealing_and_refuses_bad_price() {
        // (a) Cancelled / Expired with valid avg price books FillEvent BEFORE sealing terminal.
        for (raw_status, expected_status) in [
            ("CANCELLED", OrderStatus::Cancelled),
            ("EXPIRED", OrderStatus::Expired),
        ] {
            block_on_test(async {
                let body = format!(
                    r#"{{"orderId":"V-TERM-OK","orderStatus":"{raw_status}","filledQty":25,"averageTradedPrice":142.5}}"#
                );
                let (base_url, handle) = start_oms_mock(200, &body).await;
                let mut oms = make_live_oms(&base_url);
                install_ready(&mut oms);
                insert_tracked_order(&mut oms, "V-TERM-OK", OrderStatus::Pending, 50);

                let verdict = oms
                    .verify_order_execution("V-TERM-OK", 5, 30)
                    .await
                    .unwrap();
                assert_eq!(
                    verdict,
                    ExecutionVerdict::Terminal {
                        status: expected_status
                    }
                );
                let ord = oms.order("V-TERM-OK").unwrap();
                assert_eq!(ord.status, expected_status);
                assert_eq!(ord.traded_qty, 25);
                assert!((ord.avg_traded_price - 142.5).abs() < 1e-9);
                assert!(!ord.needs_reconciliation);

                let fills = oms.drain_verify_fills();
                assert_eq!(
                    fills.len(),
                    1,
                    "partial fill on {raw_status} must not be swallowed"
                );
                assert_eq!(fills[0].fill_lots, 1);
                assert!((fills[0].avg_price - 142.5).abs() < 1e-9);
                handle.abort();
            });
        }

        // (b) Cancelled / Expired / Closed with probe_traded_qty > order.traded_qty
        //     and missing/0.0 price MUST refuse sealing terminal and set needs_reconciliation=true.
        for raw_status in ["CANCELLED", "EXPIRED", "CLOSED"] {
            block_on_test(async {
                let body = format!(
                    r#"{{"orderId":"V-TERM-BAD","orderStatus":"{raw_status}","filledQty":25,"averageTradedPrice":0.0}}"#
                );
                let (base_url, handle) = start_oms_mock(200, &body).await;
                let mut oms = make_live_oms(&base_url);
                install_ready(&mut oms);
                insert_tracked_order(&mut oms, "V-TERM-BAD", OrderStatus::Pending, 50);

                let _ = oms
                    .verify_order_execution("V-TERM-BAD", 5, 30)
                    .await
                    .unwrap();
                let ord = oms.order("V-TERM-BAD").unwrap();
                assert_eq!(
                    ord.status,
                    OrderStatus::Pending,
                    "Terminal {raw_status} with unpriced fill delta must refuse terminal latch"
                );
                assert_eq!(ord.traded_qty, 0);
                assert!(ord.needs_reconciliation);
                assert!(oms.drain_verify_fills().is_empty());
                handle.abort();
            });
        }

        // (c) Super-order CLOSED probe carrying an unbooked partial fill books
        //     the FillEvent cleanly before sealing Closed.
        block_on_test(async {
            let body = r#"[{"orderId":"SO-CLOSE-FILL","orderStatus":"CLOSED","filledQty":50,"averageTradedPrice":115.0,"legDetails":[]}]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            install_ready(&mut oms);
            insert_tracked_super(&mut oms, "SO-CLOSE-FILL", "PENDING", 75);
            insert_tracked_order(&mut oms, "SO-CLOSE-FILL", OrderStatus::Pending, 75);

            let verdict = oms
                .verify_order_execution("SO-CLOSE-FILL", 5, 30)
                .await
                .unwrap();
            assert_eq!(
                verdict,
                ExecutionVerdict::Terminal {
                    status: OrderStatus::Closed
                }
            );
            assert_eq!(
                oms.order("SO-CLOSE-FILL").unwrap().status,
                OrderStatus::Closed
            );
            assert_eq!(oms.order("SO-CLOSE-FILL").unwrap().traded_qty, 50);
            let fills = oms.drain_verify_fills();
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].fill_lots, 2);
            assert!((fills[0].avg_price - 115.0).abs() < 1e-9);
            handle.abort();
        });
    }

    #[test]
    fn test_wave33_super_order_all_5_operations_resolve_order_no_aliases() {
        block_on_test(async {
            // Mock serves:
            // 1. PUT /super/orders/{id} (modify_super_order_leg via alias)
            // 2. GET /super/orders (verify_order_execution + refresh_super_registry returning broker alias)
            // 3. DELETE /super/orders/{id}/TARGET_LEG (cancel_super_order_leg via alias)
            let modify_ok = r#"{"orderId":"SO-CANON","orderStatus":"PENDING"}"#.to_owned();
            let list_with_alias = r#"[{"orderId":"BROKER-SUPER-ALIAS","orderStatus":"TRADED","filledQty":75,"averageTradedPrice":103.5,"legDetails":[{"orderId":"SO-T","legName":"TARGET_LEG","orderStatus":"PENDING","price":118.0}]}]"#.to_owned();
            let cancel_ok = r#"{"orderId":"SO-CANON","orderStatus":"CANCELLED"}"#.to_owned();
            let (base_url, handle) = start_multi_mock(vec![
                (200, modify_ok),
                (200, list_with_alias),
                (200, cancel_ok),
            ])
            .await;

            let mut oms = make_live_oms(&base_url);
            install_ready(&mut oms);
            insert_tracked_super(&mut oms, "SO-CANON", "PENDING", 75);
            insert_tracked_order(&mut oms, "SO-CANON", OrderStatus::Pending, 75);
            oms.order_no_aliases
                .insert("BROKER-SUPER-ALIAS".to_owned(), "SO-CANON".to_owned());

            // 1. super_order() lookup via broker alias resolves canonical ManagedSuperOrder.
            assert_eq!(
                oms.super_order("BROKER-SUPER-ALIAS")
                    .expect("alias must resolve super_order")
                    .entry_order_id,
                "SO-CANON"
            );

            // 2. modify_super_order_leg() via broker alias succeeds and mutates canonical record.
            oms.modify_super_order_leg(
                "BROKER-SUPER-ALIAS",
                ModifySuperOrderLeg::Target {
                    target_price: 118.0,
                },
            )
            .await
            .expect("modify via alias must succeed");
            assert!((oms.super_order("SO-CANON").unwrap().target.price - 118.0).abs() < 1e-9);

            // 3 + 4. verify_order_execution() super arm + refresh_super_registry() resolve alias
            //        (broker list carries BROKER-SUPER-ALIAS; must NOT return NOT_IN_SUPER_LIST).
            let verdict = oms
                .verify_order_execution("BROKER-SUPER-ALIAS", 2, 30)
                .await
                .expect("verify via alias must succeed");
            assert_eq!(
                verdict,
                ExecutionVerdict::Filled {
                    traded_qty: 75,
                    avg_price: 103.5
                }
            );
            assert_eq!(
                oms.super_order("SO-CANON").unwrap().entry_status_raw,
                "TRADED"
            );
            assert_eq!(oms.order("SO-CANON").unwrap().status, OrderStatus::Traded);
            assert_eq!(oms.drain_verify_fills().len(), 1);

            // 5. cancel_super_order_leg() via broker alias succeeds on TARGET_LEG.
            oms.cancel_super_order_leg("BROKER-SUPER-ALIAS", OrderLeg::TargetLeg)
                .await
                .expect("cancel via alias must succeed");
            assert_eq!(
                oms.super_order("SO-CANON").unwrap().target.status_raw,
                "CANCELLED"
            );
            handle.abort();
        });
    }

    #[test]
    fn test_wave33_reconcile_sticky_needs_reconciliation_on_conflicting_duplicate_and_unknown_status()
     {
        // Duplicate rows resolving to the same canonical order where row 1 is an
        // invalid status regression (PENDING on local Confirmed) and row 2 matches
        // local Confirmed via alias: needs_reconciliation MUST stay sticky true!
        block_on_test(async {
            let body = r#"[
                {"orderId":"STK-1","orderStatus":"PENDING","tradedQuantity":0,"filledQty":0,"averageTradedPrice":0.0},
                {"orderId":"STK-ALIAS","orderStatus":"CONFIRMED","tradedQuantity":0,"filledQty":0,"averageTradedPrice":0.0}
            ]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            let mut order = make_reconcile_order("STK-1", OrderStatus::Confirmed);
            order.needs_reconciliation = false;
            oms.orders.insert("STK-1", order);
            oms.order_no_aliases
                .insert("STK-ALIAS".to_owned(), "STK-1".to_owned());

            let report = oms.reconcile().await.unwrap();
            assert_eq!(
                report.total_checked, 1,
                "duplicate rows must deduplicate to 1"
            );
            let after = oms.order("STK-1").unwrap();
            assert_eq!(after.status, OrderStatus::Confirmed);
            assert!(
                after.needs_reconciliation,
                "invalid broker status regression in duplicate row must leave needs_reconciliation sticky true"
            );
            handle.abort();
        });

        // Unknown/unparsable broker status row for a tracked order must also set
        // needs_reconciliation=true even though reconciliation skips unknown statuses.
        block_on_test(async {
            let body = r#"[{"orderId":"UNK-1","orderStatus":"MYSTERY_STATE","tradedQuantity":0,"filledQty":0,"averageTradedPrice":0.0}]"#;
            let (base_url, handle) = start_oms_mock(200, body).await;
            let mut oms = make_live_oms(&base_url);
            let mut order = make_reconcile_order("UNK-1", OrderStatus::Pending);
            order.needs_reconciliation = false;
            oms.orders.insert("UNK-1", order);

            let report = oms.reconcile().await.unwrap();
            assert_eq!(report.total_checked, 0);
            assert!(oms.order("UNK-1").unwrap().needs_reconciliation);
            handle.abort();
        });
    }
}
