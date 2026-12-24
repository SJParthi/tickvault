//! Order-book capacity & live-exit audit tests, moved out of `engine.rs` so the
//! file stays under its size pin (`source_size_ratchet_guard`). A child of
//! `engine.rs`'s `mod tests`, so its helpers are in scope.
//!
//! The body sits in a `#[cfg(test)]` block so the exit-order seam guard
//! (`dhan_exit_order_lockout_guard`, check 12) reads its exit-method calls as
//! test code, as it did inside `engine.rs`'s `mod tests`.

#[cfg(test)]
mod cases {
    use super::super::*;

    /// L3: a malformed SERVER-supplied id is never tracked (super, sliced,
    /// forever place paths refuse with a typed error).
    #[tokio::test]
    async fn test_place_paths_refuse_malformed_server_ids() {
        // Super order: path-traversal-shaped entry id.
        let body = r#"{"orderId":"SO/../1","orderStatus":"PENDING","legDetails":[]}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(result, Err(OmsError::DhanApiError { .. })));
        assert_eq!(oms.total_placed(), 0);
        assert!(oms.all_orders().is_empty());
        handle.abort();

        // Sliced: ONE malformed id refuses the whole response.
        let body = r#"[{"orderId":"S-1","orderStatus":"TRANSIT"},{"orderId":"S 2","orderStatus":"TRANSIT"}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let mut request = make_place_request();
        request.quantity = 250;
        let result = oms.place_order_sliced(request, 100).await;
        assert!(matches!(result, Err(OmsError::DhanApiError { .. })));
        assert!(oms.all_orders().is_empty());
        handle.abort();

        // Forever: malformed id refused.
        let body = r#"{"orderId":"FO\n1","orderStatus":"CONFIRM"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let result = oms.place_forever_oco(make_forever_request()).await;
        assert!(matches!(result, Err(OmsError::DhanApiError { .. })));
        assert!(oms.all_orders().is_empty());
        handle.abort();
    }

    /// L4: a live TARGET_LEG cancel success updates the registry leg state
    /// exactly like dry-run (the pre-fix asymmetry left it PENDING).
    #[tokio::test]
    async fn test_cancel_target_leg_live_updates_registry_leg_state() {
        let place_body =
            r#"{"orderId":"SO-100","orderStatus":"PENDING","legDetails":[]}"#.to_owned();
        let cancel_body = r#"{"orderId":"SO-100","orderStatus":"PENDING"}"#.to_owned();
        let (base_url, handle) =
            start_multi_mock(vec![(200, place_body), (200, cancel_body)]).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        oms.cancel_super_order_leg("SO-100", OrderLeg::TargetLeg)
            .await
            .unwrap();
        let so = oms.super_order("SO-100").unwrap();
        assert_eq!(so.target.status_raw, "CANCELLED");
        // The entry + stop loss stay untouched.
        assert_eq!(so.entry_status_raw, "PENDING");
        assert_ne!(so.stop_loss.status_raw, "CANCELLED");
        handle.abort();
    }

    /// L5: a 2xx modify with an UNPARSABLE body applies locally BUT flags
    /// the tracked entry for reconciliation (the mutation may not have
    /// applied broker-side).
    #[tokio::test]
    async fn test_modify_live_accepted_unparsed_body_flags_reconciliation() {
        let place_body =
            r#"{"orderId":"SO-100","orderStatus":"PENDING","legDetails":[]}"#.to_owned();
        let modify_body = "garbage not json".to_owned();
        let (base_url, handle) =
            start_multi_mock(vec![(200, place_body), (200, modify_body)]).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();

        oms.modify_super_order_leg(
            "SO-100",
            ModifySuperOrderLeg::Target {
                target_price: 112.5,
            },
        )
        .await
        .unwrap();

        let so = oms.super_order("SO-100").unwrap();
        assert!((so.target.price - 112.5).abs() < f64::EPSILON);
        assert!(
            oms.order("SO-100").unwrap().needs_reconciliation,
            "L5: ACCEPTED_UNPARSED_BODY must flag reconciliation"
        );
        handle.abort();
    }

    /// L6: the shared recovery helper fires CircuitBreakerClosed exactly
    /// when a success closes a previously-open breaker (all exit live
    /// arms — place/modify/cancel/forever/sliced — call it).
    #[test]
    fn test_record_api_success_fires_cb_closed_recovery_alert() {
        use std::sync::{Arc, Mutex};
        struct CapturingSink(Arc<Mutex<Vec<&'static str>>>);
        impl OmsAlertSink for CapturingSink {
            fn fire(&self, alert: OmsAlert) {
                let label = match alert {
                    OmsAlert::CircuitBreakerClosed => "cb_closed",
                    _ => "other",
                };
                if let Ok(mut alerts) = self.0.lock() {
                    alerts.push(label);
                }
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut oms = make_dry_oms();
        oms.set_alert_sink(Box::new(CapturingSink(Arc::clone(&captured))));

        // Below threshold: success fires NO recovery alert.
        oms.circuit_breaker.record_failure();
        let mut probe1 = oms.circuit_breaker.check_owned_guard().expect("closed");
        oms.record_api_success_and_alert_recovery(&mut probe1);
        assert!(
            captured
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );

        // At/above threshold: the closing success fires exactly one alert.
        for _ in 0..tickvault_common::constants::OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            oms.circuit_breaker.record_failure();
        }
        oms.circuit_breaker.force_half_open_for_test();
        let mut probe2 = oms.circuit_breaker.check_owned_guard().expect("half-open");
        oms.record_api_success_and_alert_recovery(&mut probe2);
        assert_eq!(
            captured
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_slice(),
            &["cb_closed"]
        );
        assert_eq!(oms.circuit_breaker.failure_count(), 0);
    }

    /// L7: duplicate list rows for one id — classification reads the LAST
    /// occurrence, matching refresh_super_registry's last-write-wins walk.
    #[tokio::test]
    async fn test_verify_live_super_duplicate_rows_last_occurrence_wins() {
        let body = r#"[{"orderId":"SO-9","orderStatus":"PENDING","legDetails":[]},{"orderId":"SO-9","orderStatus":"TRADED","filledQty":75,"averageTradedPrice":101.5,"legDetails":[]}]"#;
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
        // The registry read the same (LAST) row.
        assert_eq!(oms.super_order("SO-9").unwrap().entry_status_raw, "TRADED");
        handle.abort();
    }

    /// H3b: a server response beyond MAX_ORDER_SLICES rows is truncated at
    /// the cap — bounded per-row work, every tracked row flagged (M3).
    #[tokio::test]
    async fn test_place_order_sliced_live_beyond_cap_truncated_and_flagged() {
        let cap = usize::try_from(exit_rules::MAX_ORDER_SLICES).unwrap_or(0);
        let rows: Vec<String> =
            (0..=cap) // cap + 1 rows
                .map(|i| format!(r#"{{"orderId":"S-{i}","orderStatus":"TRANSIT"}}"#))
                .collect();
        let body = format!("[{}]", rows.join(","));
        let (base_url, handle) = start_oms_mock(200, &body).await;

        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let mut request = make_place_request();
        request.quantity = 250;

        let ids = oms.place_order_sliced(request, 100).await.unwrap();
        assert_eq!(ids.len(), cap, "beyond-cap rows must be dropped");
        assert_eq!(oms.total_placed(), u64::try_from(cap).unwrap_or(0));
        assert!(oms.order("S-0").unwrap().needs_reconciliation);
        assert!(oms.order(&format!("S-{cap}")).is_none(), "row past the cap");
        handle.abort();
    }

    // --- registry accessor + daily reset ---

    #[tokio::test]
    async fn test_super_order_accessor_and_reset_daily_clears_exit_registries() {
        let mut oms = make_dry_oms();
        oms.place_super_order(make_super_request(), 1_800)
            .await
            .unwrap();
        oms.verify_order_execution("PAPER-SO-1", 1, 30)
            .await
            .unwrap();

        assert!(oms.super_order("PAPER-SO-1").is_some());
        assert!(!oms.verify_states.is_empty());

        oms.reset_daily();

        assert!(oms.super_order("PAPER-SO-1").is_none());
        assert!(oms.verify_states.is_empty());
        assert!(oms.all_orders().is_empty());
    }

    // -- 2026-08-22: the order book is bounded -------------------------------

    fn capacity_test_oms() -> OrderManagementSystem {
        let api_client = OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        );
        OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(10),
            Box::new(TestTokenProvider),
            "100".to_owned(),
        )
    }

    #[test]
    fn order_book_capacity_refuses_before_any_api_call() {
        // The daily bound two documents attributed to these maps did not
        // exist: OrderRateLimiter is per-SECOND, and DailyRequestTracker has
        // zero occurrences anywhere in this workspace. This is the bound that
        // actually does, and it refuses BEFORE the placement so no order can
        // exist that the book has not recorded.
        let mut oms = capacity_test_oms();
        for i in 0..OrderManagementSystem::MAX_TRACKED_ORDERS {
            oms.orders.insert(
                format!("O{i}"),
                make_reconcile_order(&format!("O{i}"), OrderStatus::Pending),
            );
        }
        match oms.check_order_book_capacity() {
            Err(OmsError::OrderBookFull { tracked, max }) => {
                assert_eq!(tracked, OrderManagementSystem::MAX_TRACKED_ORDERS);
                assert_eq!(max, OrderManagementSystem::MAX_TRACKED_ORDERS);
            }
            other => panic!("expected OrderBookFull, got {other:?}"),
        }
    }

    #[test]
    fn one_order_can_produce_many_aliases_so_they_are_bounded_separately() {
        // The load-bearing fact, pinned because a 2026-08-25 change assumed the
        // opposite and shipped on it. The alias insert is guarded on
        // `update.order_no` alone -- there is NO guard on the canonical id --
        // so one order yields one alias per distinct broker order_no it is
        // ever reported under. Five updates, one order, five aliases.
        //
        // This is why the alias map has its OWN ceiling: it grows on inbound
        // broker updates (no budget, no rate limiter), not on orders placed.
        let mut oms = capacity_test_oms();
        oms.orders.insert(
            "O1".to_owned(),
            make_reconcile_order("O1", OrderStatus::Pending),
        );
        for n in 0..5 {
            oms.order_no_aliases
                .insert(format!("BROKER-NO-{n}"), "O1".to_owned());
        }
        assert_eq!(oms.orders.len(), 1);
        assert_eq!(
            oms.order_no_aliases.len(),
            5,
            "one order can be aliased under many broker order_no values"
        );
    }

    #[test]
    fn a_full_alias_table_never_blocks_placing_modifying_or_cancelling() {
        // The dangerous half of the reverted change. `check_order_book_capacity`
        // is NOT placement-only despite its name: it gates place_order,
        // modify_order, cancel_order, verify_order_execution and
        // check_order_gates. Summing the alias map into it meant inbound broker
        // chatter could refuse a CANCEL -- blocking the exit of a position we
        // already hold, the exact failure MAX_TRACKED_POSITIONS rejects as
        // strictly worse than memory growth.
        //
        // A completely full alias table must leave the order book fully usable.
        let mut oms = capacity_test_oms();
        for n in 0..OrderManagementSystem::MAX_TRACKED_ORDER_ALIASES {
            oms.order_no_aliases
                .insert(format!("BROKER-NO-{n}"), "O1".to_owned());
        }
        oms.orders.insert(
            "O1".to_owned(),
            make_reconcile_order("O1", OrderStatus::Pending),
        );
        assert!(
            oms.check_order_book_capacity().is_ok(),
            "a saturated alias table must never block a cancel or a modify"
        );
    }

    #[test]
    fn a_book_below_the_ceiling_admits_normally() {
        let mut oms = capacity_test_oms();
        oms.orders.insert(
            "O1".to_owned(),
            make_reconcile_order("O1", OrderStatus::Pending),
        );
        assert!(oms.check_order_book_capacity().is_ok());
    }

    #[test]
    fn the_daily_reset_reopens_a_full_book() {
        // The ceiling is per trading day, not per process.
        let mut oms = capacity_test_oms();
        for i in 0..OrderManagementSystem::MAX_TRACKED_ORDERS {
            oms.orders.insert(
                format!("O{i}"),
                make_reconcile_order(&format!("O{i}"), OrderStatus::Pending),
            );
        }
        assert!(oms.check_order_book_capacity().is_err());
        oms.reset_daily();
        assert!(
            oms.check_order_book_capacity().is_ok(),
            "the daily reset must clear the book"
        );
    }

    #[test]
    fn the_order_ceiling_agrees_with_every_other_per_entity_ceiling() {
        assert_eq!(OrderManagementSystem::MAX_TRACKED_ORDERS, 25_000);
    }

    /// Wave-30 CRITICAL fix: server returning more slice rows than remaining
    /// book capacity MUST truncate to `remaining_book_cap` so `orders.len()`
    /// never exceeds `MAX_TRACKED_ORDERS` (preventing permanent CorruptSafetyState
    /// on reboot).
    #[tokio::test]
    async fn test_wave30_place_order_sliced_never_overshoots_max_tracked_orders() {
        let body = r#"[
            {"orderId":"SL-1","orderStatus":"TRANSIT"},
            {"orderId":"SL-2","orderStatus":"TRANSIT"},
            {"orderId":"SL-3","orderStatus":"TRANSIT"},
            {"orderId":"SL-4","orderStatus":"TRANSIT"},
            {"orderId":"SL-5","orderStatus":"TRANSIT"}
        ]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);

        // Pre-fill book to MAX_TRACKED_ORDERS - 2 so a 2-slice plan passes
        // pre-check, while a 5-row server response would otherwise overshoot.
        let prefill = OrderManagementSystem::MAX_TRACKED_ORDERS - 2;
        for i in 0..prefill {
            let id = format!("PRE-{i}");
            oms.orders
                .insert(id.as_str(), make_reconcile_order(&id, OrderStatus::Traded));
        }

        let mut req = make_place_request();
        req.quantity = 200; // freeze_limit=100 => 2 planned slices
        let ids = oms.place_order_sliced(req, 100).await.unwrap();
        assert_eq!(ids, vec!["SL-1".to_owned(), "SL-2".to_owned()]);
        assert_eq!(
            oms.orders.len(),
            OrderManagementSystem::MAX_TRACKED_ORDERS,
            "order book must never exceed MAX_TRACKED_ORDERS"
        );
        assert!(oms.order("SL-1").unwrap().needs_reconciliation);
        assert!(oms.order("SL-2").unwrap().needs_reconciliation);
        assert!(oms.order("SL-3").is_none());

        // Checkpoint round-trip must succeed cleanly without CorruptSafetyState.
        let snap = oms.snapshot_safety_state();
        assert!(snap.active_orders.len() <= OrderManagementSystem::MAX_TRACKED_ORDERS);
        let mut restored = make_dry_oms();
        assert!(
            restored
                .restore_safety_state(&snap, 1_796_200_000, true)
                .is_ok()
        );
        handle.abort();
    }

    /// A TRADED update that names no filled quantity (the vendor renamed or
    /// left out `TradedQty`) closed the order with no fill and no error. It is
    /// flagged now, and a later update with the quantity still books the fill.
    #[test]
    fn test_regression_traded_without_quantity_is_flagged_and_still_recovers() {
        let mut oms = make_oms_with_order("1", OrderStatus::Pending);
        let blind = make_order_update("1", "TRADED");
        assert!(oms.handle_order_update(&blind).unwrap().is_none());
        let order = oms.order("1").unwrap();
        assert_eq!(order.status, OrderStatus::Traded);
        assert!(order.needs_reconciliation);

        let mut full = make_order_update("1", "TRADED");
        full.traded_qty = 50;
        full.avg_traded_price = 100.0;
        full.exchange = "NSE".to_owned();
        full.segment = "D".to_owned();
        assert!(
            oms.handle_order_update(&full).unwrap().is_some(),
            "the quantity arriving late still books the fill"
        );
        assert_eq!(oms.order("1").unwrap().traded_qty, 50);

        // A normal fill is not flagged.
        let mut normal = make_oms_with_order("2", OrderStatus::Pending);
        let mut update = make_order_update("2", "TRADED");
        update.traded_qty = 50;
        update.avg_traded_price = 100.0;
        update.exchange = "NSE".to_owned();
        update.segment = "D".to_owned();
        assert!(normal.handle_order_update(&update).unwrap().is_some());
        assert!(!normal.order("2").unwrap().needs_reconciliation);
    }

    /// Wave-30 HIGH fix: synchronous REST placement returning `"TRADED"` carries
    /// `traded_qty == 0` and must stay non-terminal (`Pending`, `needs_reconciliation=true`)
    /// so: (a) OrderBook / OrderTracker see it, (b) checkpoint + restart preserves
    /// it for subsequent fills, and (c) multi-fill PART_TRADED -> TRADED delivers
    /// every fill delta cleanly.
    #[tokio::test]
    async fn test_wave30_sync_traded_placement_preserves_restart_multifill_and_tracker() {
        let body = r#"{"orderId":"SYNC-ORD-1","orderStatus":"TRADED"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);

        let mut req = make_place_request();
        req.quantity = 100;
        req.lot_size = 50;
        let order_id = oms.place_order(req).await.unwrap();
        assert_eq!(order_id, "SYNC-ORD-1");

        // (c) OrderTracker / active_orders visibility immediately after placement.
        let tracked = oms.order(&order_id).unwrap();
        assert_eq!(tracked.status, OrderStatus::Pending);
        assert_eq!(tracked.traded_qty, 0);
        assert!(tracked.needs_reconciliation);
        assert_eq!(oms.active_order_count(), 1);
        assert_eq!(
            oms.active_orders_iter()
                .map(|o| o.order_id.as_str())
                .collect::<Vec<_>>(),
            vec!["SYNC-ORD-1"]
        );

        // (a) Restart preservation: snapshot -> restore on fresh OMS -> fill arrives.
        let snap = oms.snapshot_safety_state();
        assert_eq!(snap.active_orders.len(), 1);
        let mut restarted = make_dry_oms();
        restarted
            .restore_safety_state(&snap, 1_796_200_000, true)
            .expect("sync TRADED order must survive safety-state restore");
        assert_eq!(restarted.active_order_count(), 1);

        // (b) Multi-fill PART_TRADED (50) -> TRADED (100) after sync TRADED placement.
        let mut partial = make_order_update(&order_id, "PART_TRADED");
        partial.traded_qty = 50;
        partial.avg_traded_price = 100.0;
        let fill1 = restarted
            .handle_order_update(&partial)
            .expect("Pending -> PartTraded must succeed")
            .expect("must emit FillEvent for first 50");
        assert_eq!(fill1.fill_lots, 1);
        assert!((fill1.avg_price - 100.0).abs() < 1e-6);
        assert_eq!(
            restarted.order(&order_id).unwrap().status,
            OrderStatus::PartTraded
        );

        let mut final_fill = make_order_update(&order_id, "TRADED");
        final_fill.traded_qty = 100;
        final_fill.avg_traded_price = 102.0;
        let fill2 = restarted
            .handle_order_update(&final_fill)
            .expect("PartTraded -> Traded must succeed")
            .expect("must emit FillEvent for second 50");
        assert_eq!(fill2.fill_lots, 1);
        assert!((fill2.avg_price - 104.0).abs() < 1e-6);
        assert_eq!(
            restarted.order(&order_id).unwrap().status,
            OrderStatus::Traded
        );
        assert_eq!(restarted.active_order_count(), 0);
        handle.abort();
    }

    /// Wave-30 HIGH fix: multi-slice orders share one correlation_id and must NEVER
    /// alias an unknown broker order_no onto slice 0 via correlation fallback.
    #[tokio::test]
    async fn test_wave30_multi_slice_refuses_correlation_fallback_aliasing() {
        let mut oms = make_dry_oms();
        let mut req = make_place_request();
        req.quantity = 200;
        let ids = oms.place_order_sliced(req, 100).await.unwrap();
        assert_eq!(ids.len(), 2);
        let shared_corr = oms.order(&ids[0]).unwrap().correlation_id.clone();
        assert_eq!(shared_corr, oms.order(&ids[1]).unwrap().correlation_id);
        assert!(oms.correlations.is_multi_slice(&shared_corr));
        assert!(oms.correlations.get_order_id(&shared_corr).is_none());

        // Unknown broker order_no carrying the shared multi-slice correlation_id:
        // must NOT alias onto slice 0, must NOT mutate slice 0, and must flag
        // both slices for reconciliation.
        let mut unknown_slice_update = make_order_update("BROKER-REASSIGNED-SLICE-2", "TRADED");
        unknown_slice_update.correlation_id = shared_corr.clone();
        unknown_slice_update.traded_qty = 100;
        unknown_slice_update.avg_traded_price = 250.0;

        let res = oms
            .handle_order_update(&unknown_slice_update)
            .expect("refused fallback returns Ok(None)");
        assert!(res.is_none(), "must not mis-attribute fill to slice 0");
        assert!(
            !oms.order_no_aliases
                .contains_key("BROKER-REASSIGNED-SLICE-2")
        );
        assert_eq!(oms.order(&ids[0]).unwrap().traded_qty, 0);
        assert_eq!(oms.order(&ids[0]).unwrap().status, OrderStatus::Confirmed);
        assert!(oms.order(&ids[0]).unwrap().needs_reconciliation);
        assert!(oms.order(&ids[1]).unwrap().needs_reconciliation);

        // Multi-slice correlation sentinel also survives checkpoint restore.
        let snap = oms.snapshot_safety_state();
        let mut restored = make_dry_oms();
        restored
            .restore_safety_state(&snap, 1_796_200_000, true)
            .unwrap();
        assert!(restored.correlations.is_multi_slice(&shared_corr));
        assert!(restored.correlations.get_order_id(&shared_corr).is_none());
    }

    /// Wave-30 hostile-review regression: when 2 slices (`SL-1`, `SL-2`) are placed,
    /// `SL-2` finishes terminal BEFORE snapshot, and only `SL-1` is restored after
    /// restart, `multi_slice_correlations` MUST still keep the shared `correlation_id`
    /// marked `MultiSlice` so a late WS frame for `SL-2` NEVER aliases onto `SL-1`.
    #[tokio::test]
    async fn test_wave30_multi_slice_survives_restart_with_one_terminal_slice_and_refuses_late_alias()
     {
        let body = r#"[{"orderId":"SL-1","orderStatus":"PENDING"},{"orderId":"SL-2","orderStatus":"PENDING"}]"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);

        let mut req = make_place_request();
        req.quantity = 200; // freeze_limit=100 => 2 slices (SL-1, SL-2)
        let ids = oms.place_order_sliced(req, 100).await.unwrap();
        assert_eq!(ids, vec!["SL-1".to_owned(), "SL-2".to_owned()]);
        let shared_corr = oms.order("SL-1").unwrap().correlation_id.clone();
        assert_eq!(shared_corr, oms.order("SL-2").unwrap().correlation_id);
        assert!(oms.correlations.is_multi_slice(&shared_corr));

        // SL-2 finishes terminal before crash/restart.
        let mut sl2_fill = make_order_update("SL-2", "TRADED");
        sl2_fill.correlation_id = shared_corr.clone();
        sl2_fill.traded_qty = 100;
        sl2_fill.avg_traded_price = 250.0;
        let fill = oms
            .handle_order_update(&sl2_fill)
            .expect("SL-2 traded succeeds")
            .expect("SL-2 emits fill");
        assert_eq!(fill.order_id, "SL-2");
        assert!(oms.order("SL-2").unwrap().is_terminal());
        assert_eq!(oms.active_order_count(), 1);

        // Snapshot contains ONLY SL-1 in active_orders, plus shared_corr in multi_slice_correlations.
        let snap = oms.snapshot_safety_state();
        assert_eq!(snap.active_orders.len(), 1);
        assert_eq!(snap.active_orders[0].order_id, "SL-1");
        assert_eq!(snap.multi_slice_correlations, vec![shared_corr.clone()]);

        // Restore into a fresh OMS after restart.
        let mut restored = make_dry_oms();
        restored
            .restore_safety_state(&snap, 1_796_200_000, true)
            .expect("restore with single surviving slice succeeds");
        assert_eq!(restored.active_order_count(), 1);
        assert!(restored.order("SL-1").is_some());
        assert!(restored.order("SL-2").is_none());
        assert!(
            restored.correlations.is_multi_slice(&shared_corr),
            "shared correlation_id must stay MultiSlice even with only SL-1 active"
        );
        assert!(restored.correlations.get_order_id(&shared_corr).is_none());

        // Late WS frame for finished SL-2 carrying the shared correlation_id MUST NOT alias onto SL-1.
        let mut late_sl2 = make_order_update("SL-2", "TRADED");
        late_sl2.correlation_id = shared_corr.clone();
        late_sl2.traded_qty = 100;
        late_sl2.avg_traded_price = 251.0;
        let late_res = restored
            .handle_order_update(&late_sl2)
            .expect("refused multi-slice fallback returns Ok(None)");
        assert!(
            late_res.is_none(),
            "late WS frame for finished SL-2 must NEVER alias or emit fill onto SL-1"
        );
        assert!(!restored.order_no_aliases.contains_key("SL-2"));
        let sl1 = restored.order("SL-1").unwrap();
        assert_eq!(sl1.traded_qty, 0);
        assert_eq!(sl1.status, OrderStatus::Pending);
        assert!(sl1.needs_reconciliation);

        // Validation fail-closed: empty or over-long multi_slice_correlations rejected atomically.
        let mut empty_corr = snap.clone();
        empty_corr.multi_slice_correlations.push(String::new());
        assert_eq!(
            make_dry_oms().restore_safety_state(&empty_corr, 1_796_200_000, true),
            Err("oms_invalid_multi_slice_correlation")
        );
        let mut too_long_corr = snap;
        too_long_corr.multi_slice_correlations.push("x".repeat(31));
        assert_eq!(
            make_dry_oms().restore_safety_state(&too_long_corr, 1_796_200_000, true),
            Err("oms_invalid_multi_slice_correlation")
        );

        handle.abort();
    }

    /// L1: a structurally-unknown id never consumes a shared GCRA cell —
    /// the existence check runs BEFORE the rate limiter.
    #[tokio::test]
    async fn test_verify_unknown_order_does_not_consume_gcra() {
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
        // Burn ZERO cells on unknown ids...
        for _ in 0..5 {
            let result = oms.verify_order_execution("NOPE", 1, 30).await;
            assert!(matches!(result, Err(OmsError::OrderNotFound { .. })));
        }
        // ...so the single burst cell is still available for a real order.
        let order_id = oms.place_order(make_place_request()).await.unwrap();
        assert!(oms.order(&order_id).is_some());
    }
}
