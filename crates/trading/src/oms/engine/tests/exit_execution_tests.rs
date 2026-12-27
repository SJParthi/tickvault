//! Cluster B exit-execution engine-method tests (super orders, Forever/OCO,
//! sliced orders, and verify ladder), moved out of `engine.rs` so the file
//! stays well beneath its size ceiling (`source_size_ratchet_guard`). A child
//! of `engine.rs`'s `mod tests`, so its helpers are in scope.
//!
//! Wrapped in a `#[cfg(test)]` block so `dhan_exit_order_lockout_guard`
//! (check 12) classifies every test call inside this file as test code.

#[cfg(test)]
mod cases {
    use super::super::*;

    // --- place_super_order ---

    #[tokio::test]
    async fn test_place_super_order_dry_run_three_leg_registry() {
        let mut oms = make_dry_oms();

        let placement = oms
            .place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        assert_eq!(placement.entry_order_id, "PAPER-SO-1");
        assert_eq!(placement.legs.len(), 3);

        // Entry leg tracked as a normal ManagedOrder (Confirmed).
        let entry = oms.order("PAPER-SO-1").unwrap();
        assert_eq!(entry.status, OrderStatus::Confirmed);
        assert_eq!(entry.quantity, 75);

        // Registry carries the 3-leg shape with PENDING exit legs.
        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert_eq!(so.entry_status_raw, "CONFIRMED");
        assert_eq!(so.target.order_id, "PAPER-SO-1-TGT");
        assert_eq!(so.target.status_raw, "PENDING");
        assert!((so.target.price - 110.0).abs() < f64::EPSILON);
        assert_eq!(so.stop_loss.order_id, "PAPER-SO-1-SL");
        assert_eq!(so.stop_loss.status_raw, "PENDING");
        assert!((so.stop_loss.price - 95.0).abs() < f64::EPSILON);
        assert_eq!(oms.total_placed(), 1);
    }

    #[tokio::test]
    async fn test_place_super_order_wires_price_ordering_validation() {
        // BUY with target BELOW entry — must be refused by the wired
        // validate_super_order_prices (Step 0b), pre-HTTP, zero placed.
        let mut oms = make_dry_oms();
        let mut request = make_super_request();
        request.target_price = 90.0;

        let result = oms.place_super_order(request, 1_800).await;
        assert!(matches!(result, Err(OmsError::RiskRejected { .. })));
        assert_eq!(oms.total_placed(), 0);
    }

    #[tokio::test]
    async fn test_place_super_order_boundary_oversize_freeze_refused() {
        // quantity > freeze_limit ⇒ typed refusal (no sliced-super endpoint).
        let mut oms = make_dry_oms();
        let mut request = make_super_request();
        request.quantity = 150;

        let result = oms.place_super_order(request, 100).await;
        let err = result.unwrap_err();
        assert!(matches!(err, OmsError::RiskRejected { .. }));
        assert!(err.to_string().contains("freeze"));
        assert_eq!(oms.total_placed(), 0);
        // Boundary: exactly AT the freeze limit is accepted.
        let mut at_freeze = make_super_request();
        at_freeze.quantity = 150;
        at_freeze.lot_size = 75;
        assert!(oms.place_super_order(at_freeze, 150).await.is_ok());
    }

    #[tokio::test]
    async fn test_place_super_order_rate_limited_zero_placed() {
        let api_client = OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        );
        let mut oms = OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(1),
            Box::new(TestTokenProvider),
            "100".to_owned(),
        );

        assert!(
            oms.place_super_order(make_super_request(), 1_800)
                .await
                .is_ok()
        );
        let second = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(second, Err(OmsError::RateLimited)));
        assert_eq!(oms.total_placed(), 1);
    }

    #[tokio::test]
    async fn test_place_super_order_circuit_breaker_open_rejected() {
        let mut oms = make_dry_oms();
        // Trip the breaker (bounded walk to open).
        for _ in 0..100 {
            oms.circuit_breaker.record_failure();
            if oms.circuit_breaker.check().is_err() {
                break;
            }
        }
        let result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(result, Err(OmsError::CircuitBreakerOpen)));
    }

    #[tokio::test]
    async fn test_place_super_order_live_mock_parses_leg_details() {
        let body = r#"{"orderId":"SO-100","orderStatus":"PENDING","legDetails":[{"orderId":"SO-100-T","legName":"TARGET_LEG","orderStatus":"PENDING","price":110.0},{"orderId":"SO-100-S","legName":"STOP_LOSS_LEG","orderStatus":"PENDING","price":95.0}]}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let placement = oms
            .place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        assert_eq!(placement.entry_order_id, "SO-100");
        // Entry synthesized from the top level + the 2 response legs.
        assert_eq!(placement.legs.len(), 3);

        let so = oms.super_order("SO-100").unwrap();
        assert_eq!(so.target.order_id, "SO-100-T");
        assert_eq!(so.stop_loss.order_id, "SO-100-S");
        assert_eq!(so.entry_status_raw, "PENDING");

        let entry = oms.order("SO-100").unwrap();
        assert_eq!(entry.status, OrderStatus::Pending);
        assert_eq!(oms.total_placed(), 1);
        handle.abort();
    }

    #[tokio::test]
    async fn test_place_super_order_live_400_records_cb_failure() {
        let body = r#"{"errorType":"INPUT_EXCEPTION","errorCode":"DH-905","errorMessage":"bad"}"#;
        let (base_url, handle) = start_oms_mock(400, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(result.is_err());
        assert_eq!(oms.circuit_breaker.failure_count(), 1);
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn test_place_super_order_live_429_no_cb_trip() {
        let body = r#"{"errorType":"RATE_LIMIT","errorCode":"DH-904","errorMessage":"throttled"}"#;
        let responses = vec![(429u16, body.to_owned()); 5];
        let (base_url, handle) = start_multi_mock(responses).await;

        let mut oms = make_live_oms_no_timeout(&base_url);
        install_ready(&mut oms);
        let result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(result.unwrap_err(), OmsError::DhanRateLimited));
        assert_eq!(oms.circuit_breaker.failure_count(), 0);
        handle.abort();
    }

    // --- modify_super_order_leg ---

    #[tokio::test]
    async fn test_modify_super_order_leg_dry_run_target_price() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::Target {
                    target_price: 112.5,
                },
            )
            .await;
        assert!(result.is_ok());

        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert!((so.target.price - 112.5).abs() < f64::EPSILON);
        assert_eq!(so.modification_count, 1);
    }

    #[tokio::test]
    async fn test_modify_super_order_leg_dry_run_stop_loss_trailing() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::StopLoss {
                    stop_loss_price: 96.0,
                    trailing_jump: 0.5,
                },
            )
            .await;
        assert!(result.is_ok());

        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert!((so.stop_loss.price - 96.0).abs() < f64::EPSILON);
        assert!((so.trailing_jump - 0.5).abs() < f64::EPSILON);
        assert_eq!(so.modification_count, 1);
    }

    #[tokio::test]
    async fn test_modify_super_order_leg_unknown_id_not_found() {
        let mut oms = make_dry_oms();
        let result = oms
            .modify_super_order_leg(
                "SO-NOPE",
                ModifySuperOrderLeg::Target {
                    target_price: 112.5,
                },
            )
            .await;
        assert!(matches!(result, Err(OmsError::OrderNotFound { .. })));
    }

    #[tokio::test]
    async fn test_modify_super_order_leg_boundary_25_mod_cap() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();
        oms.super_orders
            .get_mut("PAPER-SO-1")
            .unwrap()
            .modification_count = MAX_MODIFICATIONS_PER_ORDER;

        let result = oms
            .modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::Target {
                    target_price: 112.5,
                },
            )
            .await;
        let err = result.unwrap_err();
        assert!(matches!(err, OmsError::RiskRejected { .. }));
        assert!(err.to_string().contains("modifications"));
    }

    #[tokio::test]
    async fn test_modify_super_order_leg_entry_gate_confirmed_refused_pending_allowed() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let entry_modify = ModifySuperOrderLeg::Entry {
            order_type: OrderType::Limit,
            quantity: 75,
            price: 101.0,
            target_price: 111.0,
            stop_loss_price: 96.0,
            trailing_jump: 0.0,
        };

        // Paper entry is CONFIRMED — not in the 07a §3 modifiable set.
        let refused = oms
            .modify_super_order_leg("PAPER-SO-1", entry_modify.clone())
            .await;
        assert!(matches!(refused, Err(OmsError::RiskRejected { .. })));

        // Flip the raw entry status to PENDING — now allowed, and both the
        // registry AND the tracked entry ManagedOrder update.
        oms.super_orders
            .get_mut("PAPER-SO-1")
            .unwrap()
            .entry_status_raw = "PENDING".to_owned();
        assert!(
            oms.modify_super_order_leg("PAPER-SO-1", entry_modify)
                .await
                .is_ok()
        );
        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert!((so.entry_price - 101.0).abs() < f64::EPSILON);
        assert_eq!(so.modification_count, 1);
        let entry = oms.order("PAPER-SO-1").unwrap();
        assert!((entry.price - 101.0).abs() < f64::EPSILON);
        assert_eq!(entry.modification_count, 1);
    }

    #[tokio::test]
    async fn test_modify_super_order_leg_live_mock_success() {
        let place_body =
            r#"{"orderId":"SO-100","orderStatus":"PENDING","legDetails":[]}"#.to_owned();
        let modify_body = r#"{"orderId":"SO-100","orderStatus":"PENDING"}"#.to_owned();
        let (base_url, handle) =
            start_multi_mock(vec![(200, place_body), (200, modify_body)]).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .modify_super_order_leg(
                "SO-100",
                ModifySuperOrderLeg::Target {
                    target_price: 112.5,
                },
            )
            .await;
        assert!(result.is_ok());

        let so = oms.super_order("SO-100").unwrap();
        assert!((so.target.price - 112.5).abs() < f64::EPSILON);
        assert_eq!(so.modification_count, 1);
        handle.abort();
    }

    #[test]
    fn test_build_super_modify_request_wire_body_order_id_and_trailing() {
        // The modify BODY always carries orderId (Ruling 2 fix 1); StopLoss
        // + Entry arms ALWAYS serialize trailingJump (fix 2 — omission
        // cancels the trail); TARGET_LEG bodies stay minimal (U8).
        let stop_loss = build_super_modify_request(
            "100",
            "SO-1",
            &ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 96.0,
                trailing_jump: 0.0,
            },
        );
        let json = serde_json::to_value(&stop_loss).unwrap();
        assert_eq!(json["orderId"], "SO-1");
        assert_eq!(json["legName"], "STOP_LOSS_LEG");
        assert!(
            json.get("trailingJump").is_some(),
            "trailingJump must ALWAYS be sent on STOP_LOSS_LEG (even 0.0)"
        );

        let entry = build_super_modify_request(
            "100",
            "SO-1",
            &ModifySuperOrderLeg::Entry {
                order_type: OrderType::Limit,
                quantity: 75,
                price: 101.0,
                target_price: 111.0,
                stop_loss_price: 96.0,
                trailing_jump: 0.25,
            },
        );
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["orderId"], "SO-1");
        assert_eq!(json["legName"], "ENTRY_LEG");
        assert!(json.get("trailingJump").is_some());
        assert!(json.get("quantity").is_some());

        let target = build_super_modify_request(
            "100",
            "SO-1",
            &ModifySuperOrderLeg::Target {
                target_price: 111.0,
            },
        );
        let json = serde_json::to_value(&target).unwrap();
        assert_eq!(json["orderId"], "SO-1");
        assert_eq!(json["legName"], "TARGET_LEG");
        assert!(
            json.get("trailingJump").is_none(),
            "TARGET_LEG modify body must stay minimal (no trailingJump — U8)"
        );
        assert!(json.get("quantity").is_none());
    }

    // --- cancel_super_order_leg ---

    #[tokio::test]
    async fn test_cancel_super_order_leg_dry_run_entry_cancels_bracket() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .cancel_super_order_leg("PAPER-SO-1", OrderLeg::EntryLeg)
            .await;
        assert!(result.is_ok());

        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert_eq!(so.entry_status_raw, "CANCELLED");
        assert_eq!(so.target.status_raw, "CANCELLED");
        assert_eq!(so.stop_loss.status_raw, "CANCELLED");
        assert_eq!(so.status, OrderStatus::Cancelled);
        assert_eq!(
            oms.order("PAPER-SO-1").unwrap().status,
            OrderStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn test_cancel_super_order_leg_dry_run_target_keeps_entry() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .cancel_super_order_leg("PAPER-SO-1", OrderLeg::TargetLeg)
            .await;
        assert!(result.is_ok());

        let so = oms.super_order("PAPER-SO-1").unwrap();
        assert_eq!(so.target.status_raw, "CANCELLED");
        assert_eq!(so.entry_status_raw, "CONFIRMED");
        assert_eq!(so.stop_loss.status_raw, "PENDING");
        assert_eq!(
            oms.order("PAPER-SO-1").unwrap().status,
            OrderStatus::Confirmed
        );
    }

    #[tokio::test]
    async fn test_cancel_super_order_leg_refused_on_part_traded_and_traded_entry() {
        // The naked-position race (U4): post-fill ENTRY_LEG cancel is NEVER
        // exercised; leg-level cancels stay allowed.
        let mut oms = make_dry_oms();
        for (id, raw) in [("SO-PT", "PART_TRADED"), ("SO-TR", "TRADED")] {
            insert_tracked_super(&mut oms, id, raw, 75);
            let refused = oms.cancel_super_order_leg(id, OrderLeg::EntryLeg).await;
            let err = refused.unwrap_err();
            assert!(matches!(err, OmsError::RiskRejected { .. }), "{raw}");
            assert!(err.to_string().contains("ENTRY_LEG cancel refused"));
            // TARGET_LEG cancel on the same order is still allowed.
            assert!(
                oms.cancel_super_order_leg(id, OrderLeg::TargetLeg)
                    .await
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    async fn test_cancel_super_order_leg_unknown_id_not_found() {
        let mut oms = make_dry_oms();
        let result = oms
            .cancel_super_order_leg("SO-NOPE", OrderLeg::TargetLeg)
            .await;
        assert!(matches!(result, Err(OmsError::OrderNotFound { .. })));
    }

    #[tokio::test]
    async fn test_cancel_super_order_leg_live_mock_success() {
        let place_body =
            r#"{"orderId":"SO-100","orderStatus":"PENDING","legDetails":[]}"#.to_owned();
        let cancel_body = r#"{"orderId":"SO-100","orderStatus":"CANCELLED"}"#.to_owned();
        let (base_url, handle) =
            start_multi_mock(vec![(200, place_body), (200, cancel_body)]).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        let result = oms
            .cancel_super_order_leg("SO-100", OrderLeg::EntryLeg)
            .await;
        assert!(result.is_ok());
        // Cancel is async server-side — the tracked entry is flagged for
        // reconciliation, never optimistically terminal.
        assert!(oms.order("SO-100").unwrap().needs_reconciliation);
        handle.abort();
    }

    // --- place_forever_oco ---

    #[tokio::test]
    async fn test_place_forever_oco_dry_run_starts_triggered() {
        let mut oms = make_dry_oms();
        let order_id = oms.place_forever_oco(make_forever_request()).await.unwrap();

        assert_eq!(order_id, "PAPER-FO-1");
        let order = oms.order("PAPER-FO-1").unwrap();
        assert_eq!(order.status, OrderStatus::Triggered);
        assert_eq!(order.quantity, 5);
        assert_eq!(oms.total_placed(), 1);
    }

    #[tokio::test]
    async fn test_place_forever_oco_rejects_intraday_product() {
        // 07b §1 hard gate: CNC/MTF only — the reason Forever/OCO is NOT
        // the intraday F&O exit vehicle. Refused pre-HTTP, zero placed.
        let mut oms = make_dry_oms();
        let mut request = make_forever_request();
        request.product_type = ProductType::Intraday;

        let result = oms.place_forever_oco(request).await;
        assert!(matches!(result, Err(OmsError::RiskRejected { .. })));
        assert_eq!(oms.total_placed(), 0);
    }

    #[tokio::test]
    async fn test_place_forever_oco_live_confirm_maps_triggered() {
        let body = r#"{"orderId":"FO-1","orderStatus":"CONFIRM"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let order_id = oms.place_forever_oco(make_forever_request()).await.unwrap();

        assert_eq!(order_id, "FO-1");
        // Forever-specific CONFIRM parses to Triggered (state_machine.rs).
        assert_eq!(oms.order("FO-1").unwrap().status, OrderStatus::Triggered);
        handle.abort();
    }

    #[test]
    fn test_build_forever_request_single_omits_second_leg_oco_includes() {
        let single = build_forever_request("100", "corr-1", &make_forever_request());
        let json = serde_json::to_value(&single).unwrap();
        assert_eq!(json["orderFlag"], "SINGLE");
        assert!(json.get("price1").is_none());
        assert!(json.get("triggerPrice1").is_none());
        assert!(json.get("quantity1").is_none());

        let mut oco_request = make_forever_request();
        oco_request.oco_leg = Some(OcoSecondLeg {
            price: 1_420.0,
            trigger_price: 1_419.0,
            quantity: 5,
        });
        let oco = build_forever_request("100", "corr-2", &oco_request);
        let json = serde_json::to_value(&oco).unwrap();
        assert_eq!(json["orderFlag"], "OCO");
        assert!(json.get("price1").is_some());
        assert!(json.get("triggerPrice1").is_some());
        assert!(json.get("quantity1").is_some());
    }

    // --- place_order_sliced ---

    #[tokio::test]
    async fn test_place_order_sliced_below_freeze_delegates_to_single_place() {
        // qty <= freeze ⇒ the plain place flow — /orders/slicing is NEVER
        // called under-freeze (U5); paper id proves the delegation.
        let mut oms = make_dry_oms();
        let ids = oms
            .place_order_sliced(make_place_request(), 100)
            .await
            .unwrap();
        assert_eq!(ids, vec!["PAPER-1".to_owned()]);
        assert_eq!(oms.order("PAPER-1").unwrap().quantity, 50);
        assert_eq!(oms.total_placed(), 1);
    }

    #[tokio::test]
    async fn test_place_order_sliced_dry_run_creates_n_paper_slices() {
        let mut oms = make_dry_oms();
        let mut request = make_place_request();
        request.quantity = 250;

        let ids = oms.place_order_sliced(request, 100).await.unwrap();
        assert_eq!(ids.len(), 3);
        let quantities: Vec<i64> = ids
            .iter()
            .map(|id| oms.order(id).unwrap().quantity)
            .collect();
        assert_eq!(quantities, vec![100, 100, 50]);
        // One correlation id shared by every slice.
        let correlations: std::collections::HashSet<String> = ids
            .iter()
            .map(|id| oms.order(id).unwrap().correlation_id.clone())
            .collect();
        assert_eq!(correlations.len(), 1);
        assert_eq!(oms.total_placed(), 3);
    }

    #[tokio::test]
    async fn test_place_order_sliced_boundary_nonpositive_freeze_refused() {
        let mut oms = make_dry_oms();
        for freeze in [0_i64, -1] {
            let mut request = make_place_request();
            request.quantity = 250;
            let result = oms.place_order_sliced(request, freeze).await;
            assert!(
                matches!(result, Err(OmsError::RiskRejected { .. })),
                "freeze {freeze} must be refused"
            );
        }
        assert_eq!(oms.total_placed(), 0);
    }

    #[tokio::test]
    async fn test_place_order_sliced_live_array_response_tracks_all_ids() {
        let body = r#"[{"orderId":"S-1","orderStatus":"TRANSIT"},{"orderId":"S-2","orderStatus":"TRANSIT"},{"orderId":"S-3","orderStatus":"TRANSIT"}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let mut request = make_place_request();
        request.quantity = 250;

        let ids = oms.place_order_sliced(request, 100).await.unwrap();
        assert_eq!(
            ids,
            vec!["S-1".to_owned(), "S-2".to_owned(), "S-3".to_owned()]
        );
        // Per-slice quantities attributed from the computed plan.
        assert_eq!(oms.order("S-1").unwrap().quantity, 100);
        assert_eq!(oms.order("S-3").unwrap().quantity, 50);
        // Every slice shares ONE correlation id.
        assert_eq!(
            oms.order("S-1").unwrap().correlation_id,
            oms.order("S-3").unwrap().correlation_id
        );
        // M3: the server split is never echoed — every live sliced order
        // is reconciliation-flagged, even on a count match.
        for id in ["S-1", "S-2", "S-3"] {
            assert!(oms.order(id).unwrap().needs_reconciliation, "{id}");
        }
        assert_eq!(oms.total_placed(), 3);
        handle.abort();
    }

    #[tokio::test]
    async fn test_place_order_sliced_live_single_object_response_tracked() {
        // The portal-documented single-object shape: one tracked order
        // carrying the TOTAL quantity.
        let body = r#"{"orderId":"S-9","orderStatus":"TRANSIT"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let mut request = make_place_request();
        request.quantity = 250;

        let ids = oms.place_order_sliced(request, 100).await.unwrap();
        assert_eq!(ids, vec!["S-9".to_owned()]);
        let order = oms.order("S-9").unwrap();
        assert_eq!(order.quantity, 250);
        // M3: single-object arm is reconciliation-flagged too — the true
        // server-side split is only knowable from the REST order book.
        assert!(order.needs_reconciliation);
        handle.abort();
    }

    // --- verify_order_execution ---

    #[tokio::test]
    async fn test_verify_order_execution_dry_run_simulated_filled() {
        let mut oms = make_dry_oms();
        let order_id = oms.place_order(make_place_request()).await.unwrap();

        let verdict = oms.verify_order_execution(&order_id, 1, 30).await.unwrap();
        assert_eq!(verdict, ExecutionVerdict::SimulatedFilled);

        let state = oms.verify_states.get(&order_id).unwrap();
        assert_eq!(state.attempts, 1);
        assert_eq!(state.last_verdict_label, "simulated_filled");
    }

    #[tokio::test]
    async fn test_verify_order_execution_unknown_order_not_found() {
        let mut oms = make_dry_oms();
        let result = oms.verify_order_execution("NOPE", 1, 30).await;
        assert!(matches!(result, Err(OmsError::OrderNotFound { .. })));
    }

    #[tokio::test]
    async fn test_verify_order_execution_consumes_gcra_in_dry_run() {
        // Ruling 5: probes consume the SHARED order GCRA — dry-run included.
        let api_client = OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        );
        let mut oms = OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(2),
            Box::new(TestTokenProvider),
            "100".to_owned(),
        );
        let order_id = oms.place_order(make_place_request()).await.unwrap(); // cell 1
        assert!(oms.verify_order_execution(&order_id, 1, 30).await.is_ok()); // cell 2
        let third = oms.verify_order_execution(&order_id, 2, 30).await;
        assert!(matches!(third, Err(OmsError::RateLimited)));
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_pending_then_traded_multi_mock() {
        let pending = r#"{"orderId":"D-1","orderStatus":"PENDING"}"#.to_owned();
        let traded =
            r#"{"orderId":"D-1","orderStatus":"TRADED","filledQty":50,"averageTradedPrice":246.0}"#
                .to_owned();
        let (base_url, handle) = start_multi_mock(vec![(200, pending), (200, traded)]).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let first = oms.verify_order_execution("D-1", 1, 30).await.unwrap();
        assert_eq!(first, ExecutionVerdict::Pending { elapsed_secs: 1 });

        let second = oms.verify_order_execution("D-1", 3, 30).await.unwrap();
        assert_eq!(
            second,
            ExecutionVerdict::Filled {
                traded_qty: 50,
                avg_price: 246.0
            }
        );
        let order = oms.order("D-1").unwrap();
        assert_eq!(order.status, OrderStatus::Traded);
        assert_eq!(order.traded_qty, 50);
        assert_eq!(oms.verify_states.get("D-1").unwrap().attempts, 2);
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_pending_at_budget_limit() {
        // The MPP never-fills case: MARKET→LIMIT resting past the deadline
        // is NEVER assumed filled.
        let body = r#"{"orderId":"D-1","orderStatus":"PENDING"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 30, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::PendingAtLimit { elapsed_secs: 30 }
        );
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_rejected_terminal() {
        let body = r#"{"orderId":"D-1","orderStatus":"REJECTED","omsErrorCode":"DH-905","omsErrorDescription":"input exception"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 5, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Terminal {
                status: OrderStatus::Rejected
            }
        );
        assert_eq!(oms.order("D-1").unwrap().status, OrderStatus::Rejected);
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_partial_fill_at_budget_flags_reconciliation() {
        let body = r#"{"orderId":"D-1","orderStatus":"PART_TRADED","filledQty":25,"averageTradedPrice":246.0}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 30, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::PartiallyFilled {
                traded_qty: 25,
                remaining: 25
            }
        );
        // Partial at budget: the remainder is never silently forgotten.
        let order = oms.order("D-1").unwrap();
        assert!(order.needs_reconciliation);
        assert_eq!(order.status, OrderStatus::PartTraded);
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_garbage_body_unknown_fail_closed() {
        // A 2xx with an unparsable body is NEVER treated as filled.
        let body = "definitely not json";
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 5, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Unknown {
                raw_status: "UNPARSABLE_RESPONSE_BODY".to_owned()
            }
        );
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_429_no_cb_trip() {
        let body = r#"{"errorType":"RATE_LIMIT","errorCode":"DH-904","errorMessage":"throttled"}"#;
        let (base_url, handle) = start_oms_mock(429, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let result = oms.verify_order_execution("D-1", 5, 30).await;
        assert!(matches!(result.unwrap_err(), OmsError::DhanRateLimited));
        // Probe failures never touch the breaker (inconclusive — retry).
        assert_eq!(oms.circuit_breaker.failure_count(), 0);
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_super_batched_list_filled() {
        let body = r#"[{"orderId":"SO-9","orderStatus":"TRADED","filledQty":75,"averageTradedPrice":101.5,"legDetails":[]}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_super(&mut oms, "SO-9", "PENDING", 75);
        insert_tracked_order(&mut oms, "SO-9", OrderStatus::Pending, 75);

        let verdict = oms.verify_order_execution("SO-9", 5, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Filled {
                traded_qty: 75,
                avg_price: 101.5
            }
        );
        // The batched list refreshed the registry raw statuses.
        assert_eq!(oms.super_order("SO-9").unwrap().entry_status_raw, "TRADED");
        assert_eq!(oms.order("SO-9").unwrap().status, OrderStatus::Traded);
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_super_closed_applies_transition() {
        // Super CLOSED → Terminal{Closed} verdict + the Ruling-4 transition
        // on the tracked entry + leg reconcile from legDetails.
        let body = r#"[{"orderId":"SO-9","orderStatus":"CLOSED","legDetails":[{"orderId":"SO-9-T","legName":"TARGET_LEG","orderStatus":"TRADED","price":110.0}]}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_super(&mut oms, "SO-9", "TRADED", 75);
        insert_tracked_order(&mut oms, "SO-9", OrderStatus::PartTraded, 75);

        let verdict = oms.verify_order_execution("SO-9", 5, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Terminal {
                status: OrderStatus::Closed
            }
        );
        assert_eq!(oms.order("SO-9").unwrap().status, OrderStatus::Closed);
        let so = oms.super_order("SO-9").unwrap();
        assert_eq!(so.target.status_raw, "TRADED");
        handle.abort();
    }

    #[tokio::test]
    async fn test_verify_order_execution_live_super_missing_from_list_unknown() {
        // A successful list WITHOUT our id is fail-closed Unknown — a
        // failed probe ≠ absence (never dropped, never assumed filled).
        // M2 refined (refuter round 1, 2026-07-14): IN-BUDGET
        // (elapsed 5 < deadline 30) the sentinel is potential list lag —
        // NO reconciliation flag and NO EXIT-VERIFY-01 yet; the ladder's
        // remaining rungs re-probe.
        let body = r#"[{"orderId":"SO-OTHER","orderStatus":"PENDING","legDetails":[]}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_super(&mut oms, "SO-9", "PENDING", 75);
        insert_tracked_order(&mut oms, "SO-9", OrderStatus::Pending, 75);

        let verdict = oms.verify_order_execution("SO-9", 5, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Unknown {
                raw_status: "NOT_IN_SUPER_LIST".to_owned()
            }
        );
        assert!(
            !oms.order("SO-9").unwrap().needs_reconciliation,
            "M2 refined: an in-budget NOT_IN_SUPER_LIST is list lag — never flagged yet"
        );
        handle.abort();
    }

    /// M2 refined (refuter round 1, 2026-07-14): NOT_IN_SUPER_LIST at/past
    /// the budget (the ladder's FINAL floored probe) IS flagged —
    /// `needs_reconciliation = true` + the EXIT-VERIFY-01 arm fires.
    #[tokio::test]
    async fn test_verify_live_super_missing_at_budget_flags_reconciliation() {
        let body = r#"[{"orderId":"SO-OTHER","orderStatus":"PENDING","legDetails":[]}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_super(&mut oms, "SO-9", "PENDING", 75);
        insert_tracked_order(&mut oms, "SO-9", OrderStatus::Pending, 75);

        let verdict = oms.verify_order_execution("SO-9", 30, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::Unknown {
                raw_status: "NOT_IN_SUPER_LIST".to_owned()
            }
        );
        assert!(
            oms.order("SO-9").unwrap().needs_reconciliation,
            "M2 refined: NOT_IN_SUPER_LIST at the budget must flag reconciliation"
        );
        handle.abort();
    }

    // --- 2026-07-14 hostile-review fixes (H1/H2/M2/M4 + L-series) ---

    /// H1: a still-resting order probed AT the deadline classifies
    /// PendingAtLimit AND is reconciliation-flagged — verify-ladder
    /// exhaustion is never a silent Pending.
    #[tokio::test]
    async fn test_verify_live_pending_at_limit_flags_needs_reconciliation() {
        let body = r#"{"orderId":"D-1","orderStatus":"PENDING"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 30, 30).await.unwrap();
        assert_eq!(
            verdict,
            ExecutionVerdict::PendingAtLimit { elapsed_secs: 30 }
        );
        assert!(
            oms.order("D-1").unwrap().needs_reconciliation,
            "H1: at-limit resting order must be reconciliation-flagged"
        );
        handle.abort();
    }

    /// M2: a fail-closed Unknown verdict (unparsable body) flags the
    /// tracked order for reconciliation.
    #[tokio::test]
    async fn test_verify_live_unknown_body_flags_needs_reconciliation() {
        let body = "definitely not json";
        let (base_url, handle) = start_oms_mock(200, body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "D-1", OrderStatus::Pending, 50);

        let verdict = oms.verify_order_execution("D-1", 5, 30).await.unwrap();
        assert!(matches!(verdict, ExecutionVerdict::Unknown { .. }));
        assert!(
            oms.order("D-1").unwrap().needs_reconciliation,
            "M2: Unknown verdict must be reconciliation-flagged"
        );
        handle.abort();
    }

    /// H2 (cancel): a fill recorded on the tracked ManagedOrder refuses
    /// the ENTRY_LEG cancel even when the super registry still reads
    /// pre-fill (PENDING) — the stale-registry defense at the gate.
    #[tokio::test]
    async fn test_cancel_entry_refused_when_tracked_order_filled_registry_stale() {
        let mut oms = make_dry_oms();
        for (id, tracked_status) in [
            ("SO-H2-T", OrderStatus::Traded),
            ("SO-H2-P", OrderStatus::PartTraded),
        ] {
            insert_tracked_super(&mut oms, id, "PENDING", 75);
            insert_tracked_order(&mut oms, id, tracked_status, 75);

            let refused = oms.cancel_super_order_leg(id, OrderLeg::EntryLeg).await;
            let err = refused.unwrap_err();
            assert!(
                matches!(err, OmsError::RiskRejected { .. }),
                "{tracked_status:?}"
            );
            assert!(
                err.to_string().contains("registry stale"),
                "refusal must name the stale registry, got: {err}"
            );
        }
    }

    /// H2 (modify): a terminal tracked entry refuses the ENTRY_LEG modify
    /// even when the registry's entry_status_raw still reads PENDING.
    #[tokio::test]
    async fn test_modify_entry_refused_when_tracked_order_terminal_registry_stale() {
        let mut oms = make_dry_oms();
        insert_tracked_super(&mut oms, "SO-H2-M", "PENDING", 75);
        insert_tracked_order(&mut oms, "SO-H2-M", OrderStatus::Traded, 75);

        let refused = oms
            .modify_super_order_leg(
                "SO-H2-M",
                ModifySuperOrderLeg::Entry {
                    order_type: OrderType::Limit,
                    quantity: 75,
                    price: 101.0,
                    target_price: 111.0,
                    stop_loss_price: 96.0,
                    trailing_jump: 0.0,
                },
            )
            .await;
        let err = refused.unwrap_err();
        assert!(matches!(err, OmsError::RiskRejected { .. }));
        assert!(err.to_string().contains("registry stale"));
    }

    /// M4: a Target/StopLoss modify on a DEAD leg is refused; an
    /// empty/unknown leg status stays fail-open (Dhan re-validates).
    #[tokio::test]
    async fn test_modify_dead_target_and_stop_legs_refused() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        oms.super_orders
            .get_mut("PAPER-SO-1")
            .unwrap()
            .target
            .status_raw = "TRADED".to_owned();
        let refused = oms
            .modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::Target {
                    target_price: 112.5,
                },
            )
            .await;
        let err = refused.unwrap_err();
        assert!(matches!(err, OmsError::RiskRejected { .. }));
        assert!(err.to_string().contains("TARGET_LEG modify refused"));

        oms.super_orders
            .get_mut("PAPER-SO-1")
            .unwrap()
            .stop_loss
            .status_raw = "CANCELLED".to_owned();
        let refused = oms
            .modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::StopLoss {
                    stop_loss_price: 96.0,
                    trailing_jump: 0.0,
                },
            )
            .await;
        assert!(matches!(refused, Err(OmsError::RiskRejected { .. })));

        // Fail-open: an EMPTY leg status allows the modify.
        oms.super_orders
            .get_mut("PAPER-SO-1")
            .unwrap()
            .target
            .status_raw = String::new();
        assert!(
            oms.modify_super_order_leg(
                "PAPER-SO-1",
                ModifySuperOrderLeg::Target {
                    target_price: 113.0,
                },
            )
            .await
            .is_ok()
        );
    }

    /// L3: malformed caller-supplied ids are refused typed (never
    /// URL-embedded, never echoed raw).
    #[tokio::test]
    async fn test_exit_methods_refuse_malformed_order_id_inputs() {
        let mut oms = make_dry_oms();
        let bad = "SO/../100";

        let modify = oms
            .modify_super_order_leg(
                bad,
                ModifySuperOrderLeg::Target {
                    target_price: 111.0,
                },
            )
            .await;
        assert!(matches!(modify, Err(OmsError::RiskRejected { .. })));

        let cancel = oms.cancel_super_order_leg(bad, OrderLeg::TargetLeg).await;
        assert!(matches!(cancel, Err(OmsError::RiskRejected { .. })));

        let verify = oms.verify_order_execution(bad, 1, 30).await;
        match verify {
            Err(OmsError::OrderNotFound { order_id }) => {
                assert_eq!(order_id, "<malformed-order-id>", "raw id must not echo");
            }
            other => panic!("expected OrderNotFound, got {other:?}"),
        }
    }
}
