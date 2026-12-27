//! Cluster F readiness-gate, halt-latch, and engine error-policy tests,
//! moved out of `engine.rs` so the file stays well beneath its size ceiling
//! (`source_size_ratchet_guard`). A child of `engine.rs`'s `mod tests`, so
//! its helpers are in scope.
//!
//! Wrapped in a `#[cfg(test)]` block so `dhan_exit_order_lockout_guard`
//! (check 12) classifies every test call inside this file as test code.

#[cfg(test)]
mod cases {
    use super::super::*;

    /// DRY-RUN must be byte-identical: the readiness gate is NEVER consulted and
    /// NO token is fetched — a paper order succeeds with no readiness installed.
    #[tokio::test]
    async fn test_place_order_dry_run_ignores_readiness_gate_byte_identical() {
        // Default OMS is dry-run; NO readiness installed.
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        oms.dry_run = true;
        let result = oms.place_order(make_place_request()).await;
        assert!(result.is_ok());
        assert!(result.unwrap().starts_with("PAPER-"));
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "dry-run fetches no token"
        );
    }

    /// LIVE place with NO readiness installed is fail-closed refused BEFORE any
    /// HTTP call or token fetch.
    #[tokio::test]
    async fn test_place_order_live_refused_when_no_readiness_installed_zero_http_zero_token_fetch()
    {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        let result = oms.place_order(make_place_request()).await;
        assert!(matches!(
            result.unwrap_err(),
            OmsError::OrderReadinessRefused { reason: "no_probe" }
        ));
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "gate refuses before token fetch"
        );
    }

    /// LIVE modify with NO readiness installed is fail-closed refused (Modify is
    /// NOT exempt).
    #[tokio::test]
    async fn test_modify_order_live_refused_when_no_readiness() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        insert_open_order(&mut oms, "1");
        let request = ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 75,
            price: 250.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        let result = oms.modify_order("1", request).await;
        assert!(matches!(
            result.unwrap_err(),
            OmsError::OrderReadinessRefused { .. }
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
    }

    /// LIVE place while HALTED is refused BEFORE any token fetch.
    #[tokio::test]
    async fn test_place_order_refused_when_halted() {
        let (mut oms, calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        install_ready(&mut oms);
        oms.engage_halt("DH-903", "account issue".to_owned());
        let result = oms.place_order(make_place_request()).await;
        assert!(matches!(
            result.unwrap_err(),
            OmsError::OrderPathHalted { cause: "DH-903" }
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
    }

    /// R8: `reset_daily` does NOT clear the halt latch.
    #[test]
    fn test_reset_daily_does_not_clear_halt() {
        let mut oms = make_oms_with_order("1", OrderStatus::Confirmed);
        oms.engage_halt("DH-902", "no api access".to_owned());
        assert!(oms.is_order_halted());
        oms.reset_daily();
        assert!(oms.is_order_halted(), "halt must survive the daily reset");
    }

    /// Operator-driven `clear_order_halt` re-enables the live place path.
    #[tokio::test]
    async fn test_clear_order_halt_reenables_live_place() {
        let body = r#"{"orderId":"DHAN-9","orderStatus":"TRANSIT"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        oms.engage_halt("DH-902", "no api access".to_owned());
        assert!(oms.place_order(make_place_request()).await.is_err());
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());
        let result = oms.place_order(make_place_request()).await;
        assert!(result.is_ok());
        handle.abort();
    }

    /// R4: cancel is EXEMPT from the halt gate — it must still reach the broker so
    /// the operator can flatten during a halt.
    #[tokio::test]
    async fn test_cancel_order_exempt_from_halt_gate() {
        let body = r#"{"orderId":"1","orderStatus":"CANCELLED"}"#;
        let (base_url, handle) = start_oms_mock(200, body).await;
        let (mut oms, calls, _rot) = make_live_oms_counting(&base_url);
        insert_open_order(&mut oms, "1");
        oms.engage_halt("DH-903", "account issue".to_owned());
        // No readiness installed either — cancel is exempt from BOTH gates.
        let result = oms.cancel_order("1").await;
        assert!(result.is_ok(), "cancel must proceed despite the halt");
        assert!(
            calls.load(AtomicOrdering::SeqCst) >= 1,
            "cancel reached the token fetch"
        );
        handle.abort();
    }

    /// DH-901 rotates the token exactly once, then HALTS (R19: never trips the
    /// circuit breaker). Paused clock collapses the 5s rotate delay.
    #[tokio::test(start_paused = true)]
    async fn test_dh901_rotates_once_then_halts() {
        let body = r#"{"errorType":"INVALID_AUTHENTICATION","errorCode":"DH-901","errorMessage":"invalid"}"#;
        let responses = vec![(401u16, body.to_owned()); 2];
        let (base_url, handle) = start_multi_mock(responses).await;
        let (mut oms, _calls, rotations) = make_live_oms_counting(&base_url);
        install_ready(&mut oms);
        let result = oms.place_order(make_place_request()).await;
        assert!(matches!(
            result.unwrap_err(),
            OmsError::OrderPathHalted { cause: "DH-901" }
        ));
        assert_eq!(
            rotations.load(AtomicOrdering::SeqCst),
            1,
            "exactly one rotate"
        );
        assert!(oms.is_order_halted());
        assert_eq!(
            oms.circuit_breaker.failure_count(),
            0,
            "R19: DH-901 is circuit-breaker-exempt"
        );
        handle.abort();
    }

    /// F-A/R14: DATA-807 refreshes the token ONCE then returns TokenExpired with
    /// NO halt (the renewal loop + AUTH-GAP-05 own the self-heal); CB-exempt.
    #[tokio::test(start_paused = true)]
    async fn test_data807_retry_once_no_halt_returns_token_expired() {
        let body = r#"{"errorType":"x","errorCode":807,"errorMessage":"expired"}"#;
        let responses = vec![(401u16, body.to_owned()); 2];
        let (base_url, handle) = start_multi_mock(responses).await;
        let (mut oms, _calls, rotations) = make_live_oms_counting(&base_url);
        install_ready(&mut oms);
        let err = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(matches!(err, OmsError::TokenExpired), "got {err:?}");
        assert!(!oms.is_order_halted(), "807 must NOT halt (R14)");
        assert_eq!(
            rotations.load(AtomicOrdering::SeqCst),
            1,
            "exactly one refresh"
        );
        assert_eq!(
            oms.circuit_breaker.failure_count(),
            0,
            "807 is circuit-breaker-exempt"
        );
        handle.abort();
    }

    /// F-A/R16: DATA-806 on the order surface poisons readiness (self-heals on
    /// the next OK probe) and does NOT halt. The second place refuses at the gate.
    #[tokio::test]
    async fn test_data806_on_order_surface_poisons_readiness() {
        let body = r#"{"errorType":"x","errorCode":806,"errorMessage":"not subscribed"}"#;
        let (base_url, handle) = start_oms_mock(403, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let first = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(
            matches!(first, OmsError::DhanApiError { .. }),
            "got {first:?}"
        );
        assert!(!oms.is_order_halted(), "806 must NOT halt (R16)");
        // Second place: readiness now poisoned → refused pre-HTTP.
        let second = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(
            matches!(
                second,
                OmsError::OrderReadinessRefused {
                    reason: "profile_invalid"
                }
            ),
            "got {second:?}"
        );
        handle.abort();
    }

    /// F-A/R19: DH-902/903 and DATA-810 halt VIA an error RESPONSE (through the
    /// classifier dispatch, not a direct engage_halt), and are CB-exempt.
    #[tokio::test]
    async fn test_dh902_903_data810_halt_via_error_response() {
        let cases: [(u16, &str, &str); 3] = [
            (
                403,
                r#"{"errorType":"x","errorCode":"DH-902","errorMessage":"no access"}"#,
                "DH-902",
            ),
            (
                403,
                r#"{"errorType":"x","errorCode":"DH-903","errorMessage":"account"}"#,
                "DH-903",
            ),
            (
                400,
                r#"{"errorType":"x","errorCode":810,"errorMessage":"client id"}"#,
                "DATA-810",
            ),
        ];
        for (status, body, cause) in cases {
            let (base_url, handle) = start_oms_mock(status, body).await;
            let mut oms = make_live_oms(&base_url);
            install_ready(&mut oms);
            let err = oms.place_order(make_place_request()).await.unwrap_err();
            assert!(
                matches!(err, OmsError::OrderPathHalted { cause: c } if c == cause),
                "expected halt {cause}, got {err:?}"
            );
            assert!(oms.is_order_halted());
            assert_eq!(
                oms.circuit_breaker.failure_count(),
                0,
                "halt class {cause} must be circuit-breaker-exempt"
            );
            handle.abort();
        }
    }

    /// F-A/R19: a transient/input class (DH-908, NeverRetry on Place) DOES trip
    /// the circuit breaker and does NOT halt.
    #[tokio::test]
    async fn test_transient_error_trips_circuit_breaker_and_does_not_halt() {
        let body = r#"{"errorType":"x","errorCode":"DH-908","errorMessage":"server"}"#;
        let (base_url, handle) = start_oms_mock(500, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let err = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(matches!(err, OmsError::DhanApiError { .. }), "got {err:?}");
        assert!(!oms.is_order_halted(), "transient class must not halt");
        assert_eq!(
            oms.circuit_breaker.failure_count(),
            1,
            "R19: a transient class trips the circuit breaker"
        );
        handle.abort();
    }

    /// F-A + F-E: the exhausted DH-904 ladder fires EXACTLY ONE operator alert
    /// (Dh904LadderExhausted) — NOT a trailing OrderRejected too.
    #[tokio::test(start_paused = true)]
    async fn test_dh904_ladder_exhausted_fires_single_alert() {
        let body = r#"{"errorType":"x","errorCode":"DH-904","errorMessage":"throttled"}"#;
        let responses = vec![(429u16, body.to_owned()); 5];
        let (base_url, handle) = start_multi_mock(responses).await;
        let mut oms = make_live_oms_no_timeout(&base_url);
        install_ready(&mut oms);
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        let err = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(matches!(err, OmsError::DhanRateLimited), "got {err:?}");
        assert_eq!(
            sink.count(|a| matches!(a, OmsAlert::Dh904LadderExhausted { .. })),
            1,
            "exactly one ladder-exhausted alert"
        );
        assert_eq!(
            sink.count(|a| matches!(a, OmsAlert::OrderRejected { .. })),
            0,
            "F-E: no trailing OrderRejected on ladder exhaustion"
        );
        handle.abort();
    }

    /// C2: during ONE 60s DATA-805 stop-all episode the operator alert fires
    /// exactly ONCE, not per throttled call (audit-findings Rule 4).
    #[tokio::test]
    async fn test_stop_all_alert_fires_once_per_episode() {
        let body = r#"{"errorType":"x","errorCode":805,"errorMessage":"too many"}"#;
        let (base_url, handle) = start_oms_mock(400, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        // First place: HTTP 805 engages the cooldown latch + fires ONE alert.
        let first = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(
            matches!(first, OmsError::DhanApiError { .. }),
            "got {first:?}"
        );
        // Second place: latch engaged → refused pre-HTTP; alert NOT re-fired.
        let second = oms.place_order(make_place_request()).await.unwrap_err();
        assert!(
            matches!(second, OmsError::StopAllCooldown { .. }),
            "got {second:?}"
        );
        assert_eq!(
            sink.count(|a| matches!(a, OmsAlert::OrderApiStopAll { .. })),
            1,
            "C2: exactly one stop-all alert per 60s episode"
        );
        handle.abort();
    }

    /// C1: clearing the halt also resets the circuit breaker (it can be left
    /// stuck HalfOpen when a halt-class error lands after a CB HalfOpen probe).
    #[test]
    fn test_clear_order_halt_resets_circuit_breaker() {
        let mut oms = make_oms_with_order("1", OrderStatus::Confirmed);
        // Force the CB open, then halt.
        for _ in 0..10 {
            oms.circuit_breaker.record_failure();
        }
        assert!(oms.circuit_breaker.failure_count() >= 1);
        oms.engage_halt("DH-902", "no api access".to_owned());
        oms.clear_order_halt();
        assert!(!oms.is_order_halted());
        assert_eq!(
            oms.circuit_breaker.failure_count(),
            0,
            "C1: clear_order_halt resets the circuit breaker"
        );
        assert_eq!(
            oms.circuit_breaker.state(),
            crate::oms::circuit_breaker::CircuitState::Closed
        );
    }

    /// Security fix: the OMS-halt detail (which embeds the raw broker body) is
    /// routed through the secret-redacting REST-body capture — a JWT-shaped
    /// token in the body never survives into the OmsHalted alert detail.
    #[tokio::test]
    async fn test_halt_detail_is_sanitized() {
        let body = r#"{"errorType":"x","errorCode":"DH-902","accessToken":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.abcdefghijklmnopqrstuvwx"}"#; // secret-scan-ignore: made-up token in a test
        let (base_url, handle) = start_oms_mock(403, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        let _ = oms.place_order(make_place_request()).await.unwrap_err();
        let alerts = sink.alerts.lock().expect("sink lock");
        let detail = alerts
            .iter()
            .find_map(|a| match a {
                OmsAlert::OmsHalted { detail, .. } => Some(detail.clone()),
                _ => None,
            })
            .expect("OmsHalted alert fired");
        assert!(
            !detail.contains("eyJhbGci"),
            "raw JWT leaked into halt detail: {detail}"
        );
        assert!(
            detail.contains("REDACTED"),
            "detail must be redacted: {detail}"
        );
        handle.abort();
    }

    /// Security fix: the OrderRejected reason (raw broker body) is redacted.
    #[tokio::test]
    async fn test_order_rejected_reason_is_sanitized() {
        let body = r#"{"errorType":"x","errorCode":"DH-905","accessToken":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.abcdefghijklmnopqrstuvwx"}"#; // secret-scan-ignore: made-up token in a test
        let (base_url, handle) = start_oms_mock(400, body).await;
        let mut oms = make_live_oms(&base_url);
        install_ready(&mut oms);
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        let _ = oms.place_order(make_place_request()).await.unwrap_err();
        let alerts = sink.alerts.lock().expect("sink lock");
        let reason = alerts
            .iter()
            .find_map(|a| match a {
                OmsAlert::OrderRejected { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .expect("OrderRejected alert fired");
        assert!(
            !reason.contains("eyJhbGci"),
            "raw JWT leaked into reject reason: {reason}"
        );
        handle.abort();
    }

    /// C3/F-D: on a live boot with NO readiness installed, the no_probe refusal
    /// alert is edge-latched (loud once), not fired on every call.
    #[tokio::test]
    async fn test_no_probe_refusal_alert_is_edge_latched() {
        let (mut oms, _calls, _rot) = make_live_oms_counting("http://127.0.0.1:1");
        let sink = RecordingSink::default();
        oms.set_alert_sink(Box::new(sink.clone()));
        for _ in 0..5 {
            let err = oms.place_order(make_place_request()).await.unwrap_err();
            assert!(matches!(
                err,
                OmsError::OrderReadinessRefused { reason: "no_probe" }
            ));
        }
        assert_eq!(
            sink.count(|a| matches!(a, OmsAlert::OrderReadinessRefused { .. })),
            1,
            "C3/F-D: no_probe refusal alerts once per episode, not per call"
        );
    }

    /// Every `OmsAlert` operator message carries the 🔷 DHAN broker badge so any
    /// future sink inherits broker attribution (noise-lock strategy).
    #[test]
    fn test_all_oms_alert_operator_messages_start_with_dhan_badge() {
        let alerts = vec![
            OmsAlert::CircuitBreakerOpened {
                consecutive_failures: 3,
            },
            OmsAlert::CircuitBreakerClosed,
            OmsAlert::RateLimitExhausted {
                limit_type: "per_second".to_owned(),
            },
            OmsAlert::OrderRejected {
                correlation_id: "c".to_owned(),
                reason: "r".to_owned(),
            },
            OmsAlert::OrderReadinessRefused {
                reason: "no_probe",
                correlation_id: "c".to_owned(),
            },
            OmsAlert::OmsHalted {
                cause: "DH-902",
                detail: "d".to_owned(),
            },
            OmsAlert::Dh904LadderExhausted {
                operation: "place",
                attempts: 4,
            },
            OmsAlert::OrderApiStopAll { cooldown_secs: 60 },
        ];
        for alert in alerts {
            let msg = alert.operator_message();
            assert!(
                msg.starts_with("🔷 DHAN"),
                "operator message must carry the DHAN badge: {msg}"
            );
        }
    }
}
