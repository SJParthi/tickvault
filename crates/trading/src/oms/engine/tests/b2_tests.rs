//! Audit B2 (2026-11-13) order-engine tests, moved out of `engine.rs` so the
//! file stays under its size pin (`source_size_ratchet_guard`). A child of
//! `engine.rs`'s `mod tests`, so its helpers are in scope.
//!
//! The body sits in a `#[cfg(test)]` block so the exit-order seam guard
//! (`dhan_exit_order_lockout_guard`, check 12) reads its exit-method calls as
//! test code, as it did inside `engine.rs`'s `mod tests`.

#[cfg(test)]
mod cases {
    use super::super::*;
    // ==== Audit B2 (2026-11-13): exit live arms take place_order's gates ====

    /// Finding 8: with no readiness snapshot installed, every exit method that
    /// sends a NEW order refuses in live mode before any token fetch, exactly
    /// as `place_order` does. Before the fix each arm went straight to the
    /// token fetch and the network call.
    #[tokio::test]
    async fn test_regression_exit_live_arms_refuse_without_readiness_before_token_fetch() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        let super_result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(
            matches!(super_result, Err(OmsError::OrderReadinessRefused { .. })),
            "super: {super_result:?}"
        );
        let forever_result = oms.place_forever_oco(make_forever_request()).await;
        assert!(
            matches!(forever_result, Err(OmsError::OrderReadinessRefused { .. })),
            "forever: {forever_result:?}"
        );
        let mut sliced = make_place_request();
        sliced.quantity = 250;
        let sliced_result = oms.place_order_sliced(sliced, 100).await;
        assert!(
            matches!(sliced_result, Err(OmsError::OrderReadinessRefused { .. })),
            "sliced: {sliced_result:?}"
        );
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "no token may be fetched"
        );
        assert!(oms.all_orders().is_empty());
    }

    /// Finding 8: an engaged order-path halt (DH-902/903 class) refuses the
    /// exit arms too, even with readiness green.
    #[tokio::test]
    async fn test_regression_exit_live_arms_refuse_while_order_path_halted() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        install_ready(&mut oms);
        assert!(oms.engage_halt("DH-903", "test halt".to_owned()));
        let super_result = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(
            super_result,
            Err(OmsError::OrderPathHalted { .. })
        ));
        let forever_result = oms.place_forever_oco(make_forever_request()).await;
        assert!(matches!(
            forever_result,
            Err(OmsError::OrderPathHalted { .. })
        ));
        let mut sliced = make_place_request();
        sliced.quantity = 250;
        let sliced_result = oms.place_order_sliced(sliced, 100).await;
        assert!(matches!(
            sliced_result,
            Err(OmsError::OrderPathHalted { .. })
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
    }

    /// Finding 8 (source pin): the sandbox sentinel sits in the shared exit
    /// gate, and each new-order exit arm calls that gate between its
    /// `// LIVE-EXIT-ARM` marker and its token fetch. The sentinel is
    /// compiled out of tests, so only a source pin can prove it is there.
    #[test]
    fn test_exit_live_arms_call_the_shared_gate_before_the_token_fetch() {
        let src = include_str!("../../engine.rs");
        let production = src
            .split(concat!("#[cfg(", "test)]\nmod tests"))
            .next()
            .unwrap_or(src);
        let gate_start = production
            .find("fn check_live_exit_gates(")
            .expect("shared exit gate exists");
        let gate_len = production[gate_start..]
            .find("\n    \u{7d}\n")
            .expect("gate body end");
        let exit_gate_body = &production[gate_start..gate_start + gate_len];
        let sandbox_call = exit_gate_body
            .find("self.refuse_inside_sandbox()?")
            .expect("the exit gate runs the sandbox sentinel");
        let order_gate = exit_gate_body
            .find("self.check_live_order_gates(endpoint")
            .expect("then halt and readiness");
        assert!(sandbox_call < order_gate);
        let sandbox_start = production
            .find("fn refuse_inside_sandbox(")
            .expect("shared sandbox sentinel exists");
        let sandbox_len = production[sandbox_start..]
            .find("\n    \u{7d}\n")
            .expect("sandbox body end");
        let gate_body = &production[sandbox_start..sandbox_start + sandbox_len];
        assert!(gate_body.contains("#[cfg(not(test))]"));
        assert!(gate_body.contains("now_secs < SANDBOX_DEADLINE_EPOCH_SECS"));
        assert!(gate_body.contains("OmsError::SandboxEnforcement"));
        // The sandbox refusal gives back the HalfOpen probe and the order
        // budget (nothing was sent; B2 review 2026-11-13).
        let sandbox_return = gate_body
            .find("return Err(OmsError::SandboxEnforcement)")
            .expect("sandbox return");
        let release = gate_body
            .find("self.release_unsent_order()")
            .expect("probe and budget release");
        assert!(release < sandbox_return, "probe released before the return");
        // The same in place_order's own sandbox branch.
        let place = production
            .find("pub async fn place_order(&mut self")
            .expect("place_order");
        let place_body = &production[place..];
        let sentinel = place_body
            .find("now_secs < SANDBOX_DEADLINE_EPOCH_SECS")
            .expect("place_order sandbox gate");
        let place_branch = &place_body[sentinel..];
        let place_return = place_branch
            .find("return Err(OmsError::SandboxEnforcement)")
            .expect("place_order sandbox return");
        assert!(
            place_branch[..place_return].contains("self.release_unsent_order()"),
            "place_order's sandbox refusal must give back the HalfOpen probe and the budget"
        );
        for method in [
            "place_super_order",
            "place_forever_oco",
            "place_order_sliced",
            "modify_super_order_leg",
        ] {
            let start = production
                .find(&format!("pub async fn {method}("))
                .expect("every exit method named in the list exists");
            let body = &production[start..];
            let marker = body.find("// LIVE-EXIT-ARM").expect("marker");
            let gate = body.find("self.check_live_exit_gates(").expect("gate call");
            let token = body.find("get_access_token()").expect("token fetch");
            assert!(
                marker < gate && gate < token,
                "{method}: marker@{marker} gate@{gate} token@{token}"
            );
        }
    }

    /// Finding 9: clearing an order-path halt must not wipe today's order
    /// budget counters.
    #[test]
    fn test_regression_clear_order_halt_keeps_the_order_budget() {
        let mut oms = make_dry_oms();
        let now = now_epoch_s();
        for _ in 0..5 {
            oms.order_budget.try_consume(now).expect("budget room");
        }
        assert_eq!(oms.order_budget.used_today(), 5);
        assert!(oms.engage_halt("DH-903", "test halt".to_owned()));
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());
        assert_eq!(
            oms.order_budget.used_today(),
            5,
            "clearing a halt must keep the day's order count"
        );
    }

    /// B2 review (2026-11-13): an order refused by the halt gate sends
    /// nothing, so it spends no order budget. Before, the budget was spent
    /// before the gate and nothing gave it back, and since the halt clear no
    /// longer resets the budget, refusals during a halt used it up: after
    /// the clear, every place, modify and CANCEL was refused with
    /// `OrderBudgetExhausted` until the window rolled. Here the minute tier
    /// is one short of full, one place is refused by the halt, and the
    /// cancel after the clear must still go out.
    #[tokio::test]
    async fn test_regression_halt_refused_orders_spend_no_budget() {
        let body = r#"{"orderId":"1","orderStatus":"CANCELLED"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_open_order(&mut oms, "1");
        let now = now_epoch_s();
        for _ in 0..(OrderBudget::MAX_PER_MINUTE - 1) {
            oms.order_budget.try_consume(now).expect("budget room");
        }
        let before = oms.order_budget.used_today();
        assert!(oms.engage_halt("DH-903", "test halt".to_owned()));
        let refused = oms.place_order(make_place_request()).await;
        assert!(matches!(
            refused,
            Err(OmsError::OrderPathHalted { cause: "DH-903" })
        ));
        assert_eq!(
            oms.order_budget.used_today(),
            before,
            "a halt-refused order must give its budget back"
        );
        oms.clear_order_halt();
        let cancel = oms.cancel_order("1").await;
        assert!(
            cancel.is_ok(),
            "the cancel after the clear must not be refused by the budget: {cancel:?}"
        );
        handle.abort();
    }

    /// B2 review (2026-11-13): a readiness refusal (no snapshot installed)
    /// also gives the budget back, on `modify_order` as on `place_order`.
    #[tokio::test]
    async fn test_regression_readiness_refused_modify_spends_no_budget() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        insert_open_order(&mut oms, "1");
        let before = oms.order_budget.used_today();
        let modify = ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 246.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        assert!(oms.modify_order("1", modify).await.is_err());
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "nothing was sent");
        assert_eq!(oms.order_budget.used_today(), before);
    }

    /// B2 review (2026-11-13): a circuit-breaker refusal on the cancel and
    /// place paths sends nothing and spends no budget.
    #[tokio::test]
    async fn test_regression_circuit_refused_orders_spend_no_budget() {
        let mut oms = make_dry_oms();
        insert_open_order(&mut oms, "1");
        for _ in 0..tickvault_common::constants::OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            oms.circuit_breaker.record_failure();
        }
        let before = oms.order_budget.used_today();
        assert!(matches!(
            oms.cancel_order("1").await,
            Err(OmsError::CircuitBreakerOpen)
        ));
        assert!(matches!(
            oms.place_order(make_place_request()).await,
            Err(OmsError::CircuitBreakerOpen)
        ));
        assert_eq!(oms.order_budget.used_today(), before);
    }

    /// Audit B2 follow-up (2026-11-13): the 16:00 IST daily reset does NOT
    /// reopen the day tier. The day tier is the IST calendar date (finding 9
    /// is met by the date rolling at 00:00 IST); clearing it at 16:00 let a
    /// day's 7,000 be spent twice inside one IST date.
    #[test]
    fn test_regression_reset_daily_keeps_the_day_tier_of_the_ist_date() {
        let mut oms = make_dry_oms();
        // 2026-11-13 15:59:00 IST.
        let t = 1_794_565_740_u64;
        for _ in 0..5 {
            oms.order_budget.try_consume(t).expect("budget room");
        }
        oms.reset_daily();
        assert_eq!(
            oms.order_budget.used_today(),
            5,
            "the 16:00 reset keeps the IST date's count"
        );
        // 2026-11-14 00:00:00 IST: a new date, a new day window.
        oms.order_budget
            .try_consume(1_794_594_600)
            .expect("new IST date");
        assert_eq!(oms.order_budget.used_today(), 1);
    }

    /// Audit B2 (2026-11-13): the daily reset leaves the minute tier to roll
    /// by time. A burst that fills the minute just before the 16:00 reset must
    /// stay refused for the rest of that minute, or the broker's 250/min is
    /// exceeded inside one rolling window.
    #[test]
    fn test_regression_reset_daily_keeps_a_full_minute_tier() {
        let mut oms = make_dry_oms();
        let t = 1_000_000_u64;
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            oms.order_budget.try_consume(t).expect("fills the minute");
        }
        oms.reset_daily();
        assert!(matches!(
            oms.order_budget.try_consume(t + 5),
            Err(OmsError::OrderBudgetExhausted { tier: "minute", .. })
        ));
        oms.order_budget
            .try_consume(t + 60)
            .expect("the minute rolls by time");
    }

    /// Audit B2 (2026-11-13): a leg modify on a pending super order takes the
    /// same live gates as `modify_order`. With no readiness, and while the
    /// order path is halted, it refuses before any token fetch.
    #[tokio::test]
    async fn test_regression_super_leg_modify_takes_the_live_gates() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        insert_tracked_super(&mut oms, "SO-9", "PENDING", 75);
        let stop = || ModifySuperOrderLeg::StopLoss {
            stop_loss_price: 96.0,
            trailing_jump: 0.0,
        };
        let refused = oms.modify_super_order_leg("SO-9", stop()).await;
        assert!(
            matches!(refused, Err(OmsError::OrderReadinessRefused { .. })),
            "no readiness: {refused:?}"
        );
        install_ready(&mut oms);
        assert!(oms.engage_halt("DH-903", "test halt".to_owned()));
        let halted = oms.modify_super_order_leg("SO-9", stop()).await;
        assert!(
            matches!(halted, Err(OmsError::OrderPathHalted { .. })),
            "halted: {halted:?}"
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "no token fetched");
    }

    /// Audit B2 (2026-11-13): a live gate that refuses after the circuit
    /// breaker gave out its single HalfOpen probe gives the probe back, so
    /// the next order is not refused with CircuitBreakerOpen until the daily
    /// reset. Covers an exit arm and `place_order`.
    #[tokio::test]
    async fn test_regression_live_gate_refusal_gives_back_the_half_open_probe() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        oms.circuit_breaker.force_half_open_for_test();
        let refused = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(
            matches!(refused, Err(OmsError::OrderReadinessRefused { .. })),
            "super: {refused:?}"
        );
        let refused = oms.place_order(make_place_request()).await;
        assert!(
            matches!(refused, Err(OmsError::OrderReadinessRefused { .. })),
            "place_order after a refused exit arm: {refused:?}"
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
        install_ready(&mut oms);
        let sent = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(
            !matches!(sent, Err(OmsError::CircuitBreakerOpen)),
            "the probe must be free once readiness is green: {sent:?}"
        );
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            1,
            "the probe request reached the token fetch"
        );
    }

    // -----------------------------------------------------------------------
    // Audit B2 follow-up (2026-11-13): every exit after the breaker's check
    // that records no outcome gives the HalfOpen probe back.
    // -----------------------------------------------------------------------

    /// Token provider whose token is always missing.
    struct NoTokenProvider;
    impl TokenProvider for NoTokenProvider {
        fn get_access_token(&self) -> Result<SecretString, OmsError> {
            Err(OmsError::NoToken)
        }
        fn request_token_rotation(&self) -> bool {
            false
        }
    }

    fn make_live_oms_without_token() -> OrderManagementSystem {
        let http = reqwest::Client::builder().build().unwrap();
        let api_client =
            OrderApiClient::new(http, "http://127.0.0.1:1".to_owned(), "100".to_owned());
        let mut oms = OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(10),
            Box::new(NoTokenProvider),
            "100".to_owned(),
        );
        oms.enable_live_mode();
        install_ready(&mut oms);
        oms
    }

    /// A failed token fetch after the probe was taken sends nothing, so the
    /// next order must be refused for its own reason, never for a probe
    /// "already in flight". Covers place, modify, cancel and an exit arm.
    #[tokio::test]
    async fn test_regression_failed_token_fetch_gives_back_the_half_open_probe() {
        let mut oms = make_live_oms_without_token();
        insert_open_order(&mut oms, "1");
        oms.circuit_breaker.force_half_open_for_test();
        let first = oms.place_order(make_place_request()).await;
        assert!(matches!(first, Err(OmsError::NoToken)), "place: {first:?}");
        let modify = ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 246.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        let second = oms.modify_order("1", modify).await;
        assert!(
            matches!(second, Err(OmsError::NoToken)),
            "modify: {second:?}"
        );
        let third = oms.cancel_order("1").await;
        assert!(matches!(third, Err(OmsError::NoToken)), "cancel: {third:?}");
        let fourth = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(
            matches!(fourth, Err(OmsError::NoToken)),
            "super: {fourth:?}"
        );
        let fifth = oms.place_order(make_place_request()).await;
        assert!(
            matches!(fifth, Err(OmsError::NoToken)),
            "place again: {fifth:?}"
        );
    }

    fn sample_modify_request() -> ModifyOrderRequest {
        ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 246.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        }
    }

    /// B2 review round 4 (2026-11-13): a failed token fetch before any send
    /// gives the order's budget back on place, modify, cancel, an exit arm
    /// and verify. Before, each attempt while the token was missing kept one
    /// order spent, so retries could fill the hour tier and lock out cancels.
    #[tokio::test]
    async fn test_regression_failed_token_fetch_spends_no_budget() {
        let mut oms = make_live_oms_without_token();
        insert_open_order(&mut oms, "1");
        let before = oms.order_budget.used_today();
        let place = oms.place_order(make_place_request()).await;
        assert!(matches!(place, Err(OmsError::NoToken)), "place: {place:?}");
        assert_eq!(oms.order_budget.used_today(), before, "place");
        let modify = oms.modify_order("1", sample_modify_request()).await;
        assert!(matches!(modify, Err(OmsError::NoToken)), "{modify:?}");
        assert_eq!(oms.order_budget.used_today(), before, "modify");
        let cancel = oms.cancel_order("1").await;
        assert!(matches!(cancel, Err(OmsError::NoToken)), "{cancel:?}");
        assert_eq!(oms.order_budget.used_today(), before, "cancel");
        let exit = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(exit, Err(OmsError::NoToken)), "super: {exit:?}");
        assert_eq!(oms.order_budget.used_today(), before, "exit arm");
        let verify = oms.verify_order_execution("1", 0, 60).await;
        assert!(matches!(verify, Err(OmsError::NoToken)), "{verify:?}");
        assert_eq!(oms.order_budget.used_today(), before, "verify");
    }

    /// Token provider that hands out a token until the first rotation, then
    /// has none: the auth retry pass of a loop fails its token fetch.
    struct TokenGoneAfterRotation {
        rotated: Arc<std::sync::atomic::AtomicBool>,
    }
    impl TokenProvider for TokenGoneAfterRotation {
        fn get_access_token(&self) -> Result<SecretString, OmsError> {
            if self.rotated.load(AtomicOrdering::SeqCst) {
                Err(OmsError::NoToken)
            } else {
                Ok(SecretString::from("test-token"))
            }
        }
        fn request_token_rotation(&self) -> bool {
            self.rotated.store(true, AtomicOrdering::SeqCst);
            true
        }
    }

    /// B2 review round 4: after an auth rotate-retry the first request WAS
    /// sent, so a token fetch that fails on the retry pass keeps that order
    /// counted (never under-counts what reached the broker).
    #[tokio::test(start_paused = true)]
    async fn test_token_fetch_failing_on_the_auth_retry_pass_keeps_the_budget() {
        let body = r#"{"errorType":"INVALID_AUTHENTICATION","errorCode":"DH-901","errorMessage":"invalid"}"#;
        let (base_url, handle) = start_multi_mock(vec![(401u16, body.to_owned())]).await;
        let http = reqwest::Client::builder().build().unwrap();
        let api_client = OrderApiClient::new(http, base_url, "100".to_owned());
        let mut oms = OrderManagementSystem::new(
            api_client,
            OrderRateLimiter::new(10),
            Box::new(TokenGoneAfterRotation {
                rotated: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            "100".to_owned(),
        );
        oms.enable_live_mode();
        install_ready(&mut oms);
        let before = oms.order_budget.used_today();
        let place = oms.place_order(make_place_request()).await;
        assert!(matches!(place, Err(OmsError::NoToken)), "{place:?}");
        assert_eq!(
            oms.order_budget.used_today(),
            before + 1,
            "the first request reached the broker and stays counted"
        );
        handle.abort();
    }

    /// B2 review round 4 (2026-11-13): while the DATA-805 STOP-ALL latch
    /// holds, place, modify and cancel are refused before any send and give
    /// their budget back; the stop-all alert still fires once per episode.
    #[tokio::test]
    async fn test_regression_stop_all_latch_refusals_spend_no_budget() {
        let body = r#"{"errorType":"x","errorCode":805,"errorMessage":"too many"}"#;
        let (base_url, handle) = start_oms_mock(400, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_open_order(&mut oms, "1");
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        let first = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(matches!(first, OmsError::DhanApiError { .. }), "{first:?}");
        let before = oms.order_budget.used_today();
        let place = oms.place_order(make_place_request()).await;
        assert!(
            matches!(place, Err(OmsError::StopAllCooldown { .. })),
            "{place:?}"
        );
        assert_eq!(oms.order_budget.used_today(), before, "place");
        let modify = oms.modify_order("1", sample_modify_request()).await;
        assert!(
            matches!(modify, Err(OmsError::StopAllCooldown { .. })),
            "{modify:?}"
        );
        assert_eq!(oms.order_budget.used_today(), before, "modify");
        let cancel = oms.cancel_order("1").await;
        assert!(
            matches!(cancel, Err(OmsError::StopAllCooldown { .. })),
            "{cancel:?}"
        );
        assert_eq!(oms.order_budget.used_today(), before, "cancel");
        assert_eq!(
            sink.count(|a| matches!(a, OmsAlert::OrderApiStopAll { .. })),
            1,
            "C2: one stop-all alert per episode"
        );
        handle.abort();
    }

    /// A throttled answer (HTTP 429 / DH-904 ladder exhaustion) to the probe on
    /// an exit arm records no breaker outcome; the probe must come back for the
    /// next order.
    #[tokio::test(start_paused = true)]
    async fn test_regression_rate_limited_exit_probe_gives_back_the_half_open_probe() {
        let body = r#"{"errorType":"RATE_LIMIT","errorCode":"DH-904","errorMessage":"throttled"}"#;
        let responses = vec![(429u16, body.to_owned()); 10];
        let (base_url, handle) = start_multi_mock(responses).await;
        let mut oms = make_live_oms_no_timeout(&base_url);
        install_ready(&mut oms);
        oms.circuit_breaker.force_half_open_for_test();
        let first = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(matches!(first, Err(OmsError::DhanRateLimited)), "{first:?}");
        let second = oms.place_super_order(make_super_request(), 1_800).await;
        assert!(
            matches!(second, Err(OmsError::DhanRateLimited)),
            "the second order must reach the broker, not CircuitBreakerOpen: {second:?}"
        );
        handle.abort();
    }

    /// A DH-904 ladder exhaustion answering the probe on `place_order` (a
    /// class the breaker does not count) gives the probe back.
    #[tokio::test(start_paused = true)]
    async fn test_regression_rate_limited_place_probe_gives_back_the_half_open_probe() {
        let body = r#"{"errorType":"RATE_LIMIT","errorCode":"DH-904","errorMessage":"throttled"}"#;
        let responses = vec![(429u16, body.to_owned()); 10];
        let (base_url, handle) = start_multi_mock(responses).await;
        let mut oms = make_live_oms_no_timeout(&base_url);
        install_ready(&mut oms);
        oms.circuit_breaker.force_half_open_for_test();
        let first = oms.place_order(make_place_request()).await;
        assert!(matches!(first, Err(OmsError::DhanRateLimited)), "{first:?}");
        let second = oms.place_order(make_place_request()).await;
        assert!(
            matches!(second, Err(OmsError::DhanRateLimited)),
            "the second order must reach the broker, not CircuitBreakerOpen: {second:?}"
        );
        handle.abort();
    }

    /// Every token fetch on a path that took the breaker probe goes through
    /// `probe_back_on_token_err`; only `reconcile` and
    /// `verify_order_execution`, which never take the probe, fetch the token
    /// bare. And `modify_order` runs the sandbox sentinel, then halt and
    /// readiness, before its token fetch.
    ///
    /// B2 review round 4 (2026-11-13): the three loops pass
    /// `!auth_retry_used` (budget back only before the first send), the five
    /// exit arms pass `true`, `verify_order_execution` gives its budget back
    /// through `budget_back_on_token_err`, and the three loops check the
    /// STOP-ALL latch before their first send. Whitespace is ignored, so a
    /// rustfmt reflow cannot hide a call.
    #[test]
    fn test_token_fetches_after_the_breaker_check_go_through_the_probe_release() {
        let src = include_str!("../../engine.rs");
        let production = src
            .split(concat!("#[cfg(", "test)]\nmod tests"))
            .next()
            .unwrap_or(src);
        let squashed: String = production.chars().filter(|c| !c.is_whitespace()).collect();
        let fetches = squashed
            .matches("self.token_provider.get_access_token()")
            .count();
        let looped = squashed
            .matches(
                "self.probe_back_on_token_err(self.token_provider.get_access_token(),!auth_retry_used",
            )
            .count();
        let exits = squashed
            .matches("self.probe_back_on_token_err(self.token_provider.get_access_token(),true)?")
            .count();
        let verify = squashed
            .matches("self.budget_back_on_token_err(self.token_provider.get_access_token())?")
            .count();
        assert_eq!(looped, 3, "place, modify and cancel");
        assert_eq!(exits, 5, "the five exit arms");
        assert_eq!(verify, 1, "verify_order_execution");
        assert_eq!(
            fetches - looped - exits - verify,
            1,
            "only reconcile fetches the token bare"
        );
        assert_eq!(
            squashed
                .matches("self.refuse_unsent_inside_stop_all()?;letmutauth_retry_used=false;")
                .count(),
            3,
            "place, modify and cancel check the STOP-ALL latch before the first send"
        );
        for method in [
            "pub async fn reconcile(",
            "pub async fn verify_order_execution(",
        ] {
            let start = production.find(method).expect("method exists");
            let body = &production[start..];
            let end = body.find("\n    \u{7d}\n").expect("body end");
            assert!(
                !body[..end].contains("circuit_breaker.check()")
                    && !body[..end].contains("self.check_order_gates()"),
                "{method} takes no probe"
            );
            assert!(body[..end].contains("self.token_provider.get_access_token()"));
        }
        let modify = production
            .find("pub async fn modify_order(")
            .expect("modify_order");
        let body = &production[modify..];
        let sandbox = body
            .find("self.refuse_inside_sandbox()?")
            .expect("modify_order runs the sandbox sentinel");
        let gate = body
            .find("self.check_live_order_gates(OrderEndpoint::Modify, order_id)?")
            .expect("then halt and readiness");
        let token = body.find("get_access_token()").expect("token fetch");
        assert!(sandbox < gate && gate < token);
        let dry = body.find("if self.dry_run").expect("dry-run branch");
        assert!(dry < sandbox, "the paper branch still returns first");
    }

    #[tokio::test]
    async fn test_modify_and_cancel_reject_path_traversal_order_id() {
        let mut oms = make_dry_oms();
        let modify = ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 246.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        for bad_id in ["../positions", "123/../../positions", "", "id?x=1", "a b"] {
            assert!(
                matches!(
                    oms.cancel_order(bad_id).await,
                    Err(OmsError::RiskRejected { .. })
                ),
                "cancel_order must refuse malformed id {bad_id:?}"
            );
            assert!(
                matches!(
                    oms.modify_order(bad_id, modify.clone()).await,
                    Err(OmsError::RiskRejected { .. })
                ),
                "modify_order must refuse malformed id {bad_id:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_place_order_sliced_refuses_book_cap_overshoot() {
        let mut oms = make_dry_oms();
        for i in 0..(OrderManagementSystem::MAX_TRACKED_ORDERS - 1) {
            oms.orders.insert(
                format!("O{i}"),
                make_reconcile_order(&format!("O{i}"), OrderStatus::Pending),
            );
        }
        let mut req = make_place_request();
        req.quantity = 300;
        let res = oms.place_order_sliced(req, 100).await;
        assert!(
            matches!(res, Err(OmsError::OrderBookFull { .. })),
            "3-slice order with only 1 free slot must fail closed: {res:?}"
        );
        assert_eq!(
            oms.orders.len(),
            OrderManagementSystem::MAX_TRACKED_ORDERS - 1
        );
    }

    #[tokio::test]
    async fn test_wave27_broker_alias_resolves_for_modify_and_cancel() {
        let mut oms = make_dry_oms();
        // Track an order under its correlation id and register a broker alias.
        insert_open_order(&mut oms, "TV-CORR-1");
        oms.order_no_aliases
            .insert("DHAN-99999".to_owned(), "TV-CORR-1".to_owned());
        assert_eq!(
            oms.resolve_canonical_order_id("DHAN-99999"),
            "TV-CORR-1",
            "broker alias must map O(1) to canonical tracked order id"
        );
        // Modifying by broker alias succeeds against the tracked order.
        oms.modify_order("DHAN-99999", sample_modify_request())
            .await
            .expect("modify by broker alias must resolve canonical order");
        // Cancelling by broker alias transitions the tracked order to Cancelled.
        oms.cancel_order("DHAN-99999")
            .await
            .expect("cancel by broker alias must resolve canonical order");
        assert_eq!(
            oms.order("TV-CORR-1").map(|o| o.status),
            Some(OrderStatus::Cancelled)
        );
    }

    #[tokio::test]
    async fn test_wave27_live_exit_arms_respect_stop_all_and_dh902_halt() {
        // 1) DH-902 on a live exit arm (place_order_sliced, qty > freeze_limit) halts order submission.
        let dh902 =
            r#"{"errorType":"ORDER_ERROR","errorCode":"DH-902","errorMessage":"segment inactive"}"#;
        let (base_url, handle) = start_oms_mock(400, dh902).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let mut sliced_req = make_place_request();
        sliced_req.quantity = 250;
        let err = oms
            .place_order_sliced(sliced_req, 100)
            .await
            .expect_err("DH-902 must fail live exit slice");
        assert!(matches!(err, OmsError::OrderPathHalted { .. }), "{err:?}");
        assert!(
            oms.is_order_halted(),
            "DH-902 on live exit arm must halt OMS just like place_order"
        );
        handle.abort();

        // 2) Active DATA-805 STOP-ALL cooldown refuses live exit arms before send.
        let body805 = r#"{"errorType":"x","errorCode":805,"errorMessage":"too many"}"#;
        let (base_url2, handle2) = start_oms_mock(400, body805).await;
        let mut oms2 = make_live_oms(&base_url2);
        install_ready(&mut oms2);
        let _ = oms2.place_order(make_place_request()).await;
        let mut sliced_req2 = make_place_request();
        sliced_req2.quantity = 250;
        let res = oms2.place_order_sliced(sliced_req2, 100).await;
        assert!(
            matches!(res, Err(OmsError::StopAllCooldown { .. })),
            "live exit arm must honour active STOP-ALL cooldown: {res:?}"
        );
        handle2.abort();
    }

    #[tokio::test]
    async fn test_wave27_apply_exit_error_policy_all_taxonomy_arms_and_modify_cancel_halt() {
        // 1) Direct unit coverage of every apply_exit_error_policy arm:
        //    unclassified -> CB failure, DATA-806 -> poison readiness,
        //    DATA-805 -> STOP-ALL episode, DH-901 -> token rotation request.
        let (mut oms, _calls, rot) = make_live_oms_counting("http://127.0.0.1:1");
        install_ready(&mut oms);

        let mut probe = oms.circuit_breaker.check_owned_guard().expect("closed");
        let (halted, suppress) = oms.apply_exit_error_policy(
            &OmsError::OrderNotFound {
                order_id: "X".to_owned(),
            },
            OrderEndpoint::Place,
            &mut probe,
        );
        assert!(halted.is_none() && !suppress);
        assert_eq!(oms.circuit_breaker.failure_count(), 1);

        let err806 = OmsError::DhanApiError {
            status_code: 400,
            message:
                r#"{"errorType":"DATA_ERROR","errorCode":"806","errorMessage":"not subscribed"}"#
                    .to_owned(),
        };
        let (halted806, suppress806) =
            oms.apply_exit_error_policy(&err806, OrderEndpoint::Place, &mut probe);
        assert!(halted806.is_none() && !suppress806);

        let err805 = OmsError::DhanApiError {
            status_code: 400,
            message: r#"{"errorType":"DATA_ERROR","errorCode":"805","errorMessage":"too many"}"#
                .to_owned(),
        };
        let (halted805, suppress805) =
            oms.apply_exit_error_policy(&err805, OrderEndpoint::Place, &mut probe);
        assert!(halted805.is_none() && suppress805);

        let err807 = OmsError::DhanApiError {
            status_code: 401,
            message: r#"{"errorType":"DATA_ERROR","errorCode":"807","errorMessage":"expired"}"#
                .to_owned(),
        };
        let (halted807, suppress807) =
            oms.apply_exit_error_policy(&err807, OrderEndpoint::Place, &mut probe);
        assert!(halted807.is_none() && !suppress807);
        assert!(!oms.is_order_halted());
        assert_eq!(rot.load(std::sync::atomic::Ordering::Relaxed), 1);

        let err901 = OmsError::DhanApiError {
            status_code: 401,
            message: r#"{"errorType":"AUTH","errorCode":"DH-901","errorMessage":"invalid"}"#
                .to_owned(),
        };
        let (halted901, suppress901) =
            oms.apply_exit_error_policy(&err901, OrderEndpoint::Place, &mut probe);
        assert_eq!(halted901, Some("DH-901"));
        assert!(suppress901);
        assert!(oms.is_order_halted());
        assert!(rot.load(std::sync::atomic::Ordering::Relaxed) >= 2);

        // 2) Live modify_super_order_leg and cancel_super_order_leg propagate DH-902 halt.
        let dh902 =
            r#"{"errorType":"ORDER_ERROR","errorCode":"DH-902","errorMessage":"segment inactive"}"#;
        let (base_m, handle_m) = start_oms_mock(400, dh902).await;
        let mut oms_m = make_live_oms(&base_m);
        install_ready(&mut oms_m);
        insert_tracked_super(&mut oms_m, "SO-M1", "PENDING", 75);
        let mod_err = oms_m
            .modify_super_order_leg(
                "SO-M1",
                ModifySuperOrderLeg::Target {
                    target_price: 120.0,
                },
            )
            .await
            .expect_err("DH-902 must halt on modify_super_order_leg");
        assert!(matches!(mod_err, OmsError::OrderPathHalted { .. }));
        assert!(oms_m.is_order_halted());
        handle_m.abort();

        let (base_c, handle_c) = start_oms_mock(400, dh902).await;
        let mut oms_c = make_live_oms(&base_c);
        install_ready(&mut oms_c);
        insert_tracked_super(&mut oms_c, "SO-C1", "PENDING", 75);
        let cancel_err = oms_c
            .cancel_super_order_leg("SO-C1", OrderLeg::TargetLeg)
            .await
            .expect_err("DH-902 must halt on cancel_super_order_leg");
        assert!(matches!(cancel_err, OmsError::OrderPathHalted { .. }));
        assert!(oms_c.is_order_halted());
        handle_c.abort();
    }

    #[tokio::test]
    async fn test_wave28_zero_price_fill_does_not_advance_qty_or_lock_traded_or_corrupt_vwap() {
        let mut oms = make_dry_oms();
        let order_id = oms
            .place_order(PlaceOrderRequest {
                security_id: 49081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 100,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 50,
                expiry_date: None,
            })
            .await
            .expect("paper place");

        // Case 1: PART_TRADED 50 @ 0.0 (invalid wire price) -> rejected, qty stays 0, status stays Pending, needs_reconciliation=true.
        let mut bad_partial = make_order_update(&order_id, "PART_TRADED");
        bad_partial.traded_qty = 50;
        bad_partial.avg_traded_price = 0.0;
        let fill1 = oms
            .handle_order_update(&bad_partial)
            .expect("bad partial handled without err");
        assert!(fill1.is_none());
        let snap1 = oms.order(&order_id).expect("tracked");
        assert_eq!(
            snap1.traded_qty, 0,
            "rejected fill must NOT advance traded_qty"
        );
        assert_eq!(snap1.status, OrderStatus::Confirmed);
        assert!(snap1.needs_reconciliation);

        // Case 2: Subsequent valid TRADED 100 @ 100.0 recovers the FULL 2 lots @ 100.0 (no 2x VWAP!).
        let mut good_full = make_order_update(&order_id, "TRADED");
        good_full.traded_qty = 100;
        good_full.avg_traded_price = 100.0;
        let fill2 = oms
            .handle_order_update(&good_full)
            .expect("valid full fill")
            .expect("must emit FillEvent for full 2 lots");
        assert_eq!(fill2.fill_lots, 2);
        assert!((fill2.avg_price - 100.0).abs() < 1e-6);

        // Case 3: Direct TRADED with NaN avg price on a fresh order does NOT lock status to Traded.
        let order_id2 = oms
            .place_order(PlaceOrderRequest {
                security_id: 49081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 50,
                expiry_date: None,
            })
            .await
            .expect("paper place 2");
        let mut bad_traded = make_order_update(&order_id2, "TRADED");
        bad_traded.traded_qty = 50;
        bad_traded.avg_traded_price = f64::NAN;
        assert!(
            oms.handle_order_update(&bad_traded)
                .expect("handled")
                .is_none()
        );
        let snap2 = oms.order(&order_id2).expect("tracked");
        assert_eq!(
            snap2.status,
            OrderStatus::Confirmed,
            "must NOT lock Traded on NaN price"
        );
        assert_eq!(snap2.traded_qty, 0);
        assert!(snap2.needs_reconciliation);
    }

    #[tokio::test]
    async fn test_wave28_super_orders_for_security_zero_empty_boundary() {
        let mut oms = make_dry_oms();
        let req = make_super_request();
        let sec_id = req.security_id;
        let placement = oms
            .place_super_order(req, 1_800)
            .await
            .expect("paper super order");
        let ids = oms.super_orders_for_security(sec_id, ExchangeSegment::NseFno);
        assert_eq!(ids, vec![placement.entry_order_id]);
        assert!(
            oms.super_orders_for_security(sec_id, ExchangeSegment::NseEquity)
                .is_empty()
        );
        assert!(
            oms.super_orders_for_security(0, ExchangeSegment::NseFno)
                .is_empty()
        );
    }

    #[test]
    fn test_wave28_super_orders_for_security_empty_zero_boundary_sync() {
        let oms = make_dry_oms();
        assert!(
            oms.super_orders_for_security(0, ExchangeSegment::NseFno)
                .is_empty()
        );
        assert!(
            oms.super_orders_for_security(49081, ExchangeSegment::NseEquity)
                .is_empty()
        );
    }

    /// Starts a local TCP listener that accepts connections and holds them open
    /// without responding until dropped, forcing live async OMS calls to suspend
    /// mid-`.await` so we can test future cancellation safety.
    async fn start_stalling_oms_mock() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalling mock");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// Wave-32 `[OMS-1]`: dropping an in-flight future mid-`.await` on ANY of
    /// the 8 live async OMS methods while the circuit breaker is `HalfOpen` MUST
    /// release the probe via RAII `Drop` and NEVER deadlock subsequent calls.
    #[tokio::test]
    async fn test_wave32_half_open_probe_cancel_safe_across_all_8_live_oms_methods() {
        use std::time::Duration;
        let (base_url, handle) = start_stalling_oms_mock().await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "ORD-1", OrderStatus::Pending, 50);
        insert_tracked_order(&mut oms, "SO-1", OrderStatus::Pending, 75);
        insert_tracked_super(&mut oms, "SO-1", "PENDING", 75);

        let timeout = Duration::from_millis(60);

        // 1. place_order
        oms.circuit_breaker.force_half_open_for_test();
        let r = tokio::time::timeout(timeout, oms.place_order(make_place_request())).await;
        assert!(
            r.is_err(),
            "place_order must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping place_order mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 2. modify_order
        oms.circuit_breaker.force_half_open_for_test();
        let modify_req = ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 101.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        let r = tokio::time::timeout(timeout, oms.modify_order("ORD-1", modify_req)).await;
        assert!(
            r.is_err(),
            "modify_order must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping modify_order mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 3. cancel_order
        oms.circuit_breaker.force_half_open_for_test();
        let r = tokio::time::timeout(timeout, oms.cancel_order("ORD-1")).await;
        assert!(
            r.is_err(),
            "cancel_order must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping cancel_order mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 4. place_super_order
        oms.circuit_breaker.force_half_open_for_test();
        let r =
            tokio::time::timeout(timeout, oms.place_super_order(make_super_request(), 1_800)).await;
        assert!(
            r.is_err(),
            "place_super_order must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping place_super_order mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 5. modify_super_order_leg
        oms.circuit_breaker.force_half_open_for_test();
        let r = tokio::time::timeout(
            timeout,
            oms.modify_super_order_leg(
                "SO-1",
                ModifySuperOrderLeg::Target {
                    target_price: 115.0,
                },
            ),
        )
        .await;
        assert!(
            r.is_err(),
            "modify_super_order_leg must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping modify_super_order_leg mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 6. cancel_super_order_leg
        oms.circuit_breaker.force_half_open_for_test();
        let r = tokio::time::timeout(
            timeout,
            oms.cancel_super_order_leg("SO-1", OrderLeg::TargetLeg),
        )
        .await;
        assert!(
            r.is_err(),
            "cancel_super_order_leg must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping cancel_super_order_leg mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 7. place_forever_oco
        oms.circuit_breaker.force_half_open_for_test();
        let r = tokio::time::timeout(timeout, oms.place_forever_oco(make_forever_request())).await;
        assert!(
            r.is_err(),
            "place_forever_oco must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping place_forever_oco mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.release_probe();

        // 8. place_order_sliced (oversize > freeze_limit)
        oms.circuit_breaker.force_half_open_for_test();
        let mut sliced_req = make_place_request();
        sliced_req.quantity = 250;
        let r = tokio::time::timeout(timeout, oms.place_order_sliced(sliced_req, 100)).await;
        assert!(
            r.is_err(),
            "place_order_sliced must time out against stalling server"
        );
        assert!(
            oms.circuit_breaker.check().is_ok(),
            "dropping place_order_sliced mid-.await must release HalfOpen probe"
        );
        oms.circuit_breaker.record_success();
        assert_eq!(
            oms.circuit_breaker.state(),
            crate::oms::circuit_breaker::CircuitState::Closed
        );
        handle.abort();
    }

    /// Wave-32 `[OMS-3]`: when carried sub-lot partial fills complete a whole lot,
    /// both `extract_fill_delta` (WS) and `extract_verify_fill_event` (REST verify)
    /// must compute `FillEvent.avg_price` from the booked-lot boundary
    /// (`old_booked_qty = (old_qty / lot) * lot`) instead of subtracting unbooked
    /// sub-lot notional.
    #[test]
    fn test_wave32_sublot_completion_uses_booked_lot_boundary_pricing() {
        let mut oms = make_dry_oms();
        insert_tracked_order(&mut oms, "SUB-1", OrderStatus::Pending, 150);
        oms.orders.get_mut("SUB-1").unwrap().lot_size = 75;

        // Slice 1 (sub-lot): 25 of 75 @ 100.0 -> 0 whole lots booked yet.
        let mut u1 = make_order_update("SUB-1", "PART_TRADED");
        u1.traded_qty = 25;
        u1.avg_traded_price = 100.0;
        let f1 = oms.handle_order_update(&u1).expect("ok");
        assert!(f1.is_none(), "25/75 floors to 0 lots");

        // Slice 2 completes lot 1: remaining 50 @ 130.0 -> cumulative 75 @ 120.0.
        // Old buggy math subtracted 25*100 and divided by 50 => 130.0 (over-pricing all 75 units!).
        // Booked-lot boundary math anchors at old_booked_qty=0 => exact 120.0.
        let mut u2 = make_order_update("SUB-1", "PART_TRADED");
        u2.traded_qty = 75;
        u2.avg_traded_price = 120.0;
        let f2 = oms
            .handle_order_update(&u2)
            .expect("ok")
            .expect("completing 75/75 emits 1 lot");
        assert_eq!(f2.fill_lots, 1);
        assert!(
            (f2.avg_price - 120.0).abs() < 1e-9,
            "expected exact lot-1 VWAP 120.0, got {}",
            f2.avg_price
        );

        // Verify parity for REST `extract_verify_fill_event`:
        // Order sitting at sub-lot 25 @ 100.0 (0 booked lots -> baseline (0, 0.0)),
        // REST verify observes full 75 @ 120.0.
        let mut order = oms.order("SUB-1").unwrap().clone();
        order.traded_qty = 25;
        order.avg_traded_price = 100.0;
        let vf = validation::extract_verify_fill_event(&order, (0, 0.0), 75, 120.0)
            .expect("verify fill event on lot completion");
        assert_eq!(vf.fill_lots, 1);
        assert!(
            (vf.avg_price - 120.0).abs() < 1e-9,
            "verify fill must also anchor at booked-lot boundary (120.0), got {}",
            vf.avg_price
        );

        // Also test multi-lot jump from carried sub-lot: 25 @ 100 -> 150 @ 140 (2 lots from 0 booked).
        let vf2 = validation::extract_verify_fill_event(&order, (0, 0.0), 150, 140.0)
            .expect("2-lot jump from sub-lot");
        assert_eq!(vf2.fill_lots, 2);
        assert!((vf2.avg_price - 140.0).abs() < 1e-9);

        // Non-zero booked baseline parity: lot_size=50, 1 lot booked at 100.0,
        // carried at 80 @ 137.5, REST verify sees 100 @ 150.0 => Lot 2 must be 200.0.
        let mut order2 = order.clone();
        order2.lot_size = 50;
        order2.traded_qty = 80;
        order2.avg_traded_price = 137.5;
        let vf3 = validation::extract_verify_fill_event(&order2, (50, 100.0), 100, 150.0)
            .expect("verify fill event for lot 2 from carried sub-lot");
        assert_eq!(vf3.fill_lots, 1);
        assert!(
            (vf3.avg_price - 200.0).abs() < 1e-9,
            "expected lot-2 price 200.0, got {}",
            vf3.avg_price
        );
    }

    /// Wave-32 `[OMS-4]`: `resolve_dhan_avg_price` and `verify_order_execution`
    /// fall back to finite positive `traded_price` when `average_traded_price`
    /// is non-finite (`NaN`/`+Inf`) or `<= 0.0`.
    #[tokio::test]
    async fn test_wave32_verify_order_execution_traded_price_fallback_and_finite_guard() {
        // Direct helper matrix:
        assert_eq!(validation::resolve_dhan_avg_price(105.5, 99.0), 105.5);
        assert_eq!(validation::resolve_dhan_avg_price(0.0, 102.25), 102.25);
        assert_eq!(validation::resolve_dhan_avg_price(-10.0, 102.25), 102.25);
        assert_eq!(validation::resolve_dhan_avg_price(f64::NAN, 102.25), 102.25);
        assert_eq!(
            validation::resolve_dhan_avg_price(f64::INFINITY, 102.25),
            102.25
        );
        assert_eq!(
            validation::resolve_dhan_avg_price(f64::NEG_INFINITY, 102.25),
            102.25
        );
        assert!(validation::resolve_dhan_avg_price(f64::NAN, 0.0).is_nan());
        assert!(validation::resolve_dhan_avg_price(f64::INFINITY, -1.0).is_infinite());
        assert_eq!(validation::resolve_dhan_avg_price(0.0, f64::NAN), 0.0);

        // Live verify_order_execution with averageTradedPrice=0.0, tradedPrice=212.5
        let body = r#"{"orderId":"ORD-TP-1","orderStatus":"TRADED","filledQty":50,"quantity":50,"averageTradedPrice":0.0,"tradedPrice":212.5}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        insert_tracked_order(&mut oms, "ORD-TP-1", OrderStatus::Pending, 50);

        let verdict = oms
            .verify_order_execution("ORD-TP-1", 1, 30)
            .await
            .expect("verify ok");
        assert_eq!(
            verdict,
            ExecutionVerdict::Filled {
                traded_qty: 50,
                avg_price: 212.5,
            }
        );
        let fills = oms.drain_verify_fills();
        assert_eq!(fills.len(), 1);
        assert!((fills[0].avg_price - 212.5).abs() < 1e-9);
        handle.abort();
    }
}
