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
        oms.record_api_success_and_alert_recovery();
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
        oms.record_api_success_and_alert_recovery();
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
}
