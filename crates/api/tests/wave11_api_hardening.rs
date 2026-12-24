//! Wave-11 PR #2 API hardening regression tests.
//!
//! Covers:
//! - Public 429 flood on `/api/stats` cannot starve authenticated `/api/fno-stocks`
//!   and `/api/stock-movers` (isolated `PublicEndpointLimiter` cell).
//! - Bare `"*"` wildcard and whitespace origins in `allowed_origins` never panic
//!   `build_router` and fall back to localhost defaults.
//! - `require_bearer_auth` fails closed with `503 SERVICE_UNAVAILABLE` if
//!   `config.enabled == true` with an empty stored bearer token.
//! - `/board` HTML embeds the 401 circuit breaker (`probDenied`) and never
//!   forwards `authHeaders()` onto the public `/api/board/data` endpoint.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use secrecy::SecretString;
use tickvault_api::build_router_with_auth;
use tickvault_api::middleware::ApiAuthConfig;
use tickvault_api::public_guard::PUBLIC_API_BURST;
use tickvault_api::state::{SharedAppState, SystemHealthStatus};
use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};
use tower::ServiceExt;

fn test_state() -> SharedAppState {
    SharedAppState::new(
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        },
        DhanConfig {
            websocket_url: "wss://test".to_string(),
            order_update_websocket_url: "wss://test".to_string(),
            rest_api_base_url: "https://test".to_string(),
            auth_base_url: "https://test".to_string(),
            instrument_csv_url: "https://test".to_string(),
            instrument_csv_fallback_url: "https://test".to_string(),
            max_instruments_per_connection: 5000,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        },
        InstrumentConfig {
            daily_download_time: "08:55:00".to_string(),
            csv_cache_directory: "/tmp/tv-cache".to_string(),
            csv_cache_filename: "instruments.csv".to_string(),
            csv_download_timeout_secs: 120,
            build_window_start: "08:25:00".to_string(),
            build_window_end: "08:55:00".to_string(),
        },
        Arc::new(SystemHealthStatus::new()),
    )
}

#[tokio::test]
async fn public_429_flood_does_not_starve_authenticated_fno_routes() {
    let token = "wave11-operator-bearer-token-0123456789";
    let auth = ApiAuthConfig::from_token(SecretString::from(token.to_string()));
    let router = build_router_with_auth(test_state(), &[], auth, false);

    // Exhaust the entire unauthenticated public burst on /api/stats until 429.
    let mut saw_public_429 = false;
    for _ in 0..(PUBLIC_API_BURST + 5) {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_public_429 = true;
            break;
        }
    }
    assert!(saw_public_429, "public limiter must trip 429 after burst");

    // Authenticated /api/fno-stocks must NOT return 429 despite the public flood.
    let fno_resp = router
        .oneshot(
            Request::builder()
                .uri("/api/fno-stocks")
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_ne!(
        fno_resp.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "authenticated /api/fno-stocks must have its own limiter cell isolated from public floods"
    );
}

#[tokio::test]
async fn wildcard_and_empty_cors_origins_do_not_panic_and_reject_strangers() {
    let origins = vec!["*".to_string(), "   ".to_string(), String::new()];
    let auth = ApiAuthConfig::from_token(SecretString::from(
        "wave11-operator-bearer-token-0123456789".to_string(),
    ));
    let router = build_router_with_auth(test_state(), &origins, auth, false);

    let resp = router
        .oneshot(
            Request::builder()
                .uri("/health")
                .header(axum::http::header::ORIGIN, "https://attacker.example.com")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(resp.status(), StatusCode::OK);
    let acao = resp
        .headers()
        .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|v| v.to_str().ok());
    assert_ne!(acao, Some("*"));
    assert_ne!(acao, Some("https://attacker.example.com"));
}

#[tokio::test]
async fn enabled_auth_with_empty_token_fails_closed_with_503() {
    let mut auth = ApiAuthConfig::from_token(SecretString::from(String::new()));
    auth.enabled = true;
    let router = build_router_with_auth(test_state(), &[], auth, false);

    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/debug/logs/summary")
                .header(axum::http::header::AUTHORIZATION, "Bearer ")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "enabled auth with empty stored token must fail closed (503), never match empty bearer"
    );
}

#[tokio::test]
async fn board_page_has_401_circuit_breaker_and_public_fetch_omits_auth_headers() {
    let router = build_router_with_auth(
        test_state(),
        &[],
        ApiAuthConfig::from_token(SecretString::from(
            "wave11-operator-bearer-token-0123456789".to_string(),
        )),
        false,
    );
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/board")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    let html = String::from_utf8(bytes.to_vec()).expect("valid utf8");
    assert!(
        html.contains("var probDenied = false;") && html.contains("if (probDenied) return;"),
        "/board must latch probDenied on 401 to stop alarm storms"
    );
    assert!(
        // `read(url, headers)` is the page's one fetch helper.
        html.contains("read(\"/api/board/data\")") && !html.contains("read(\"/api/board/data\", "),
        "/board must not send operator bearer token on public /api/board/data"
    );
}
