//! HTTP API server — axum endpoints for health, stats, quote, and debug.
//!
//! # Endpoints
//! - `GET /` — redirect to `/dashboard`
//! - `GET /dashboard` — comprehensive operator dashboard (feeds + ticks + candles + DB + health)
//! - `GET /board` — animated Live Board operator page (approved design, real data)
//! - `GET /api/board/data` — the JSON snapshot the Live Board polls (~3s)
//! - `GET /chain`, `GET /chain/{name}` — the live option chain (Rust only, no script)
//! - `GET /flow`, `GET /flow/{contract}` — who started an option's trades (Rust only, no script)
//! - `GET /premarket` — the morning check (Rust only, no script)
//! - `GET /health` — health check
//! - `GET /feeds` — operator feed-control webpage (turn feeds on/off, single or multiple)
//! - `GET /api/stats` — QuestDB table counts
//! - `GET /api/quote/{security_id}` — latest tick for a security (from QuestDB)
//! - `POST /api/trading/{action}` — the owner's stop, pause, close and resume buttons
//! - `GET /api/debug/logs/summary` — Claude MCP read-only log summary
//! - `GET /api/debug/logs/jsonl/latest` — Claude MCP read-only error JSONL
//! - `GET /api/debug/spill/status` — spill & DLQ disk-health snapshot
//! - `GET /api/debug/speed-health` — plain-English `/dashboard` evidence JSON
//! - `GET /api/debug/cas` — O(1) CAS live-capture & ring-search snapshot
//! - `GET /api/debug/coverage` — latest after-close coverage page, plain text
//! - `GET /api/debug/cross-verify/latest` — newest saved daily price check against Dhan (`dhan_live_crossverify_daily`)
//!
//! # AWS-lifecycle PR #7d (2026-05-19) — frontend retired
//! Every `/portal/*` HTML route + the dead `/api/option-chain`,
//! `/api/pcr`, `/api/market/indices` endpoints were deleted. The
//! replacement surface is Grafana + Telegram + MCP tools + the
//! QuestDB Console at `localhost:9000`.
//!
//! # Boot Sequence Position
//! Pipeline → **API Server**

#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
// Phase 0.2: no dropped Result/JoinHandle/must-use values (silent error swallowing).
#![cfg_attr(not(test), deny(unused_must_use))]
#![cfg_attr(not(test), warn(clippy::let_underscore_must_use))]
#![cfg_attr(test, allow(clippy::assertions_on_constants))]
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]
#![allow(missing_docs)]
// APPROVED: clippy 1.95 tightened these doc-formatting lints; the codebase
// predates them. Allow rather than churn doc comments for a cosmetic
// markdown-rendering nicety with zero runtime/behavior impact.
#![allow(clippy::doc_lazy_continuation)]
#![allow(clippy::doc_overindented_list_items)]

pub mod feed_state;
pub mod feed_state_persist;
pub mod handlers;
pub mod listener;
pub mod middleware;
pub mod public_guard;
pub mod response_cache;
pub mod state;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use tower_http::cors::CorsLayer;

use middleware::{ApiAuthConfig, request_tracing, require_bearer_auth};
use public_guard::{PublicEndpointLimiter, public_rate_limit};
use state::SharedAppState;

/// Maximum concurrent in-flight HTTP requests on ONE route and method before
/// [`tower::load_shed::LoadShedLayer`] rejects excess load with `503`.
///
/// This is not a limit for the whole API: `Router::layer` applies the layer to
/// each route's handler, and every `ConcurrencyLimitLayer` application makes
/// its own semaphore. A flood on one route therefore cannot shed another. The
/// whole server is bounded by
/// [`listener::MAX_CONCURRENT_CONNECTIONS`]. Pinned by
/// `test_inflight_limit_counts_each_route_separately`.
pub const MAX_INFLIGHT_REQUESTS: usize = 128;

/// End-to-end per-request timeout in seconds enforced by `tower::timeout`.
pub const REQUEST_TIMEOUT_SECS: u64 = 30;

/// End-to-end per-request timeout enforced by `tower::timeout`.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(REQUEST_TIMEOUT_SECS);

/// Hard request-body ceiling (64 KiB) enforced on every API route.
pub const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;

/// Maps outer `tower` middleware rejections (`Timeout` -> `408`, `LoadShed` ->
/// `503`, other -> `500`) into clean HTTP responses so the router stays
/// infallible. O(1).
pub async fn handle_api_middleware_error(err: tower::BoxError) -> (StatusCode, &'static str) {
    if err.is::<tower::timeout::error::Elapsed>() {
        (StatusCode::REQUEST_TIMEOUT, "request timed out")
    } else if err.is::<tower::load_shed::error::Overloaded>() {
        (StatusCode::SERVICE_UNAVAILABLE, "server overloaded")
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }
}

/// Builds the full axum router with all routes and middleware.
///
/// GAP-SEC-01: Mutating endpoints (POST /api/instruments/rebuild) are protected
/// by bearer token auth. Read-only GET endpoints remain unauthenticated.
///
/// Auth source: legacy env-var path via [`ApiAuthConfig::from_env`].
/// Production callers in `crates/app/src/main.rs` should use
/// [`build_router_with_auth`] with a `SecretString` resolved from AWS SSM
/// (path `/tickvault/<env>/api/bearer-token`) so the bearer token never
/// transits a process env var.
///
/// # Arguments
/// * `state` — shared application state for handlers
/// * `allowed_origins` — list of allowed CORS origin URLs (from config)
/// * `dry_run` — whether the system is in dry-run mode (relaxed auth when token unset)
// O(1) EXEMPT: begin — cold path, called once at boot
pub fn build_router(state: SharedAppState, allowed_origins: &[String], dry_run: bool) -> Router {
    // GAP-SEC-01: Load auth config from TV_API_TOKEN env var (legacy fallback).
    // In dry_run mode: missing token = passthrough (dev mode).
    // In live mode: missing token = auto-generated token, auth still enforced.
    let auth_config = ApiAuthConfig::from_env(dry_run);
    // 2026-07-04 operator quote (websocket-connection-scope-lock.md): the feed
    // toggle is bearer-gated in ALL modes — the 4th argument is now ignored.
    build_router_with_auth(state, allowed_origins, auth_config, dry_run)
}

/// Builds the router with a pre-resolved [`ApiAuthConfig`].
///
/// 2026-04-25 security audit (PR #357): production code path. The caller
/// (typically `crates/app/src/main.rs`) is responsible for resolving the
/// bearer token from AWS SSM Parameter Store
/// (`/tickvault/<env>/api/bearer-token` via
/// `tickvault_core::auth::secret_manager::fetch_api_bearer_token`) and
/// constructing `ApiAuthConfig::from_token(SecretString)`. This keeps the
/// bearer token out of process env vars / Docker `environment:` blocks.
///
/// # Arguments
/// * `state` — shared application state for handlers
/// * `allowed_origins` — list of allowed CORS origin URLs (from config)
/// * `auth_config` — pre-resolved auth config (SSM-fetched in prod, env-fallback in dev)
/// * `_feed_toggle_public` — ACCEPTED BUT IGNORED since 2026-07-04. The mutating
///   `POST /api/feeds/{feed}` is bearer-protected in ALL modes per the dated
///   operator quote in `.claude/rules/project/websocket-connection-scope-lock.md`
///   ("⚠ 2026-07-04 OPERATOR UPDATE — FEED TOGGLE BEARER-GATED IN ALL MODES",
///   verbatim: "whicghever is recommended go ahea dudde okay?"). The parameter is
///   kept only to avoid an 11-call-site signature cascade (both main.rs boot
///   paths, the `build_router` wrapper, and the router test suites); it changes
///   NOTHING. The Dhan-disable safety gate (`can_disable_dhan`) is unchanged.
// O(1) EXEMPT: begin — cold path, called once at boot
pub fn build_router_with_auth(
    state: SharedAppState,
    allowed_origins: &[String],
    auth_config: ApiAuthConfig,
    _feed_toggle_public: bool,
) -> Router {
    // API bearer-auth 401 counter pre-registration (2026-07-10, wave-2 #2):
    // the CW agent's prometheus pipeline drops each counter series' FIRST
    // sample as its delta baseline, and tv_api_auth_failed_total increments
    // ONLY on a bearer-auth rejection (middleware.rs::require_bearer_auth,
    // all 3 rejection arms). Without a boot-time registration the series is
    // born AT the first 401 and the dropped baseline sample eats part of the
    // session's first burst — silently raising the tv-<env>-api-auth-failed
    // alarm's effective threshold (deploy/aws/terraform/auth-failed-alarm.tf,
    // Sum >= 25 per 300s). Registering at 0 HERE — router construction, the
    // single choke point BOTH boot paths call — is provably before the first
    // possible 401 (the server cannot serve a request before its router
    // exists) and runs after the boot Step-3 recorder install (main.rs calls
    // observability::init_metrics before either API-server spawn; ratcheted
    // by the source-order scan in
    // crates/app/tests/auth_failed_alarm_wiring_guard.rs), so the series is
    // DENSE from API-server start (a 0-delta /metrics event per 60s scrape)
    // and the alarm sees every 401, including the first.
    metrics::counter!("tv_api_auth_failed_total").increment(0);
    public_guard::register_rate_limit_counters();

    let cors = build_cors_layer(allowed_origins);

    // PR #6b (2026-05-19): /api/instruments/rebuild route RETIRED.
    // Under 4-IDX_I LOCKED_UNIVERSE there is no CSV to rebuild — the
    // universe is a compile-time constant. The endpoint and its handler
    // (handlers::instruments::rebuild_instruments) are deleted.
    // Feed-toggle API (operator AskUserQuestion 2026-06-19): authenticated
    // runtime per-feed enable/disable. `GET /api/feeds` reports state;
    // `POST /api/feeds/{feed}` flips it. Behind bearer auth so only the
    // operator can change the live feed topology.
    // The read-only status + health GETs carry no secrets (FeedHealthRow is
    // &'static str only) → always PUBLIC (below) so the /feeds page renders with
    // no token (operator 2026-06-23 "public read, authed toggle" — the READ half
    // of that ruling still holds).
    //
    // RESOLVED (2026-07-04, dated operator quote — supersedes the former
    // "⚠ SECURITY NOTE ... DEFERRED" here): the MUTATING `POST /api/feeds/{feed}`
    // is bearer-protected UNCONDITIONALLY, in ALL modes. The 2026-06-23
    // tokenless-localhost dry-run carve-out (`feed_toggle_public=true` → public
    // toggle) is RETIRED — with the 3001 tailscale funnel live it exposed a
    // tokenless feed-disable DoS to the internet. Rule file updated FIRST per
    // the PR-E lock protocol: websocket-connection-scope-lock.md
    // "⚠ 2026-07-04 OPERATOR UPDATE — FEED TOGGLE BEARER-GATED IN ALL MODES"
    // (verbatim: "whicghever is recommended go ahea dudde okay?"). Localhost
    // dry-run toggling now uses the same SSM bearer token as live mode.
    // The Dhan-disable safety gate (can_disable_dhan) is unchanged.
    const FEED_TOGGLE_PATH: &str = "/api/feeds/{feed}";
    let protected_routes: Router<SharedAppState> = Router::new()
        .route(
            FEED_TOGGLE_PATH,
            axum::routing::post(handlers::feeds::set_feed),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            auth_config.clone(),
            require_bearer_auth,
        ));

    // Security trim 2026-07-04 (operator directive, Session A): the read-only (4 then,
    // 5 with speed-health) `/api/debug/*` routes move OFF the public router and behind the SAME
    // bearer-auth middleware — applied UNCONDITIONALLY (deliberately NOT gated
    // on `feed_toggle_public`).
    //
    // 2026-11-02: corrected the former always-enabled runtime claim.
    // 2026-12-24: corrected again. An empty SSM token refuses the boot in every
    // mode, paper included (`bearer_token_boot_verdict`), so the running app
    // always has these gates on. The disabled passthrough is reachable only
    // from tests and the `from_env` config. The movers routes below use
    // require_configured_bearer_auth and return 503 even there.
    // Kept for the F&O stocks route below; `auth_config` itself moves into
    // `debug_routes`.
    let fno_auth_config = auth_config.clone();
    let halt_auth_config = auth_config.clone();
    // The owner's trading buttons (practice trading only). No limiter: a stop
    // must never be turned away for being pressed twice.
    let trading_routes: Router<SharedAppState> = Router::new()
        .route(
            "/api/trading/{action}",
            axum::routing::post(handlers::trading_control::trading_control),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            auth_config.clone(),
            middleware::require_configured_bearer_auth,
        ));
    let debug_routes: Router<SharedAppState> = Router::new()
        // Autonomous-ops Layer 1 (observability): read-only log access
        // for Claude MCP / remote sessions.
        .route(
            "/api/debug/logs/summary",
            axum::routing::get(handlers::debug::logs_summary),
        )
        .route(
            "/api/debug/logs/jsonl/latest",
            axum::routing::get(handlers::debug::logs_jsonl_latest),
        )
        .route(
            "/api/debug/spill/status",
            axum::routing::get(handlers::debug::spill_status),
        )
        // Visibility directive 2026-06-10: the newest daily price check
        // against Dhan, read from the row it saves (files until 2026-12-24).
        .route(
            "/api/debug/cross-verify/latest",
            axum::routing::get(handlers::debug::cross_verify_latest),
        )
        // Owner 2026-10-30: speed and health numbers for the /dashboard page
        // (step latencies, ticks per minute, the daily tick check, backlog,
        // reconnects, candle overflow). Read-only, 5 s cached, bearer-gated
        // like the other debug reads.
        .route(
            "/api/debug/speed-health",
            axum::routing::get(handlers::speed_health::speed_health),
        )
        // Wave-19B: O(1) read-only CAS capture telemetry (0 SQL, 0 locks).
        .route(
            "/api/debug/cas",
            axum::routing::get(handlers::cas_debug::cas_debug),
        )
        // What the app wanted to record today and what it missed, by name:
        // the after-close coverage page, plain text, written by the app.
        .route(
            "/api/debug/coverage",
            axum::routing::get(handlers::coverage::coverage_latest),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            auth_config,
            require_bearer_auth,
        ));

    // Public routes — read-only GET endpoints (no auth required).
    //
    // PR #7d (2026-05-19): the entire `/portal/*` HTML route family +
    // `/api/option-chain` + `/api/pcr` + `/api/market/indices` routes
    // have been retired. Their handlers (`static_file`, `option_chain`,
    // `market_data`) are deleted. Replacement surface: Grafana
    // dashboards, Telegram alerts, MCP tools, QuestDB Console.
    //
    // Earlier retirements:
    // - PR #2 (2026-05-18): movers route family.
    // - PR #6a (2026-05-19): 3 index-constituency routes + diagnostic route.
    // - PR #6b (2026-05-19): /api/instruments/rebuild route.
    let public_routes = Router::new()
        // Comprehensive operator dashboard (operator directive 2026-06-29: "the full
        // everything dashboard page"). A single self-contained HTML page showing
        // per-feed status + live tick counts + candles + DB row counts + overall
        // health. Pure VIEW — it client-side fetches the existing `/health`,
        // `/api/feeds`, `/api/feeds/health`, `/api/stats` endpoints (no new backend).
        // The HTML shell is public (no secrets); `GET /` lands the operator here.
        .route(
            "/",
            axum::routing::get(handlers::dashboard_page::root_redirect),
        )
        .route(
            "/dashboard",
            axum::routing::get(handlers::dashboard_page::dashboard_page),
        )
        // Live Board (operator-approved design mockup, 2026-07-05 "as of now
        // just go ahead"): animated at-a-glance operator page. The HTML shell
        // is public (no secrets — same posture as /feeds + /dashboard); it
        // polls the public read-only `/api/board/data` snapshot below every
        // ~3s. The problems panel client-fetches the EXISTING bearer-gated
        // /api/debug/logs/jsonl/latest (2026-07-04 security trim respected —
        // no raw error text is duplicated onto a public route).
        .route(
            "/board",
            axum::routing::get(handlers::board_page::board_page),
        )
        // NOTE (2026-07-09 follow-up): `/api/board/data` moved DOWN to the
        // rate-limited sub-router — the HTML shell above stays unlimited.
        .route(
            "/health",
            axum::routing::get(handlers::health::health_check),
        )
        // Operator feed-control webpage (operator directive 2026-06-21): a single
        // self-contained HTML page to turn feeds on/off (single or multiple). The
        // HTML shell is public (no secrets); every read/toggle it performs goes
        // through the bearer-auth `/api/feeds` endpoints below.
        .route(
            "/feeds",
            axum::routing::get(handlers::feeds_page::feeds_page),
        )
        // Public read-only feed status + per-feed health (operator 2026-06-23:
        // "public read, authed toggle"). No secrets — FeedHealthRow is
        // &'static str only — so the /feeds page renders these with no token.
        // The MUTATING POST /api/feeds/{feed} stays bearer-protected above.
        .route("/api/feeds", axum::routing::get(handlers::feeds::get_feeds))
        .route(
            "/api/feeds/health",
            axum::routing::get(handlers::feeds::get_feeds_health),
        );

    // 2026-07-09 audit hardening (+ same-day follow-up): the THREE
    // unauthenticated QuestDB-backed endpoints live on their OWN sub-router
    // behind a shared GCRA rate limiter (`route_layer` — structurally
    // cannot wrap /api/feeds, /health, the HTML shells, the debug routes,
    // or the bearer-gated POST). Handler-level TTL caches (SharedAppState)
    // are the second line; limit-first is the documented ordering. See
    // `public_guard.rs` module docs for the global-not-per-IP rationale +
    // the budget analysis (one /board tab + one /dashboard tab ≈ 0.53 req/s
    // vs the 5 req/s sustained budget).
    let public_limiter = Arc::new(PublicEndpointLimiter::new());
    let limited_public_routes: Router<SharedAppState> = Router::new()
        .route("/api/stats", axum::routing::get(handlers::stats::get_stats))
        .route(
            "/api/quote/{security_id}",
            axum::routing::get(handlers::quote::get_quote),
        )
        // 2026-07-09 follow-up (closes the #1458 HIGH residual): the board
        // JSON snapshot (3 QuestDB queries/hit) is budgeted + 2s-cached.
        .route(
            "/api/board/data",
            axum::routing::get(handlers::board::board_data),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&public_limiter),
            public_rate_limit,
        ));
    // Owner 2026-12-24: the live option chain and the morning check, built
    // from memory, no script. A budget of their own, so a flood here cannot
    // use up the one above, and no other page can use up this one.
    let chain_limiter = Arc::new(PublicEndpointLimiter::new());
    let chain_routes: Router<SharedAppState> = Router::new()
        .route(
            "/chain",
            axum::routing::get(handlers::option_chain_page::chain_list),
        )
        .route(
            "/chain/{name}",
            axum::routing::get(handlers::option_chain_page::chain_of),
        )
        .route("/flow", axum::routing::get(handlers::flow_page::flow_list))
        .route(
            "/flow/{contract}",
            axum::routing::get(handlers::flow_page::flow_of),
        )
        .route(
            "/premarket",
            axum::routing::get(handlers::premarket_page::premarket),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            chain_limiter,
            public_rate_limit,
        ));
    // Owner 2026-10-30 ("yes add the fno stocks page to dashboard dude"): the
    // F&O stocks movers JSON the /dashboard page polls. One bounded QuestDB
    // query per miss (2 s cache), bearer-gated AND given its own limiter cell
    // so an unauthenticated 429 flood on /api/stats or /api/quote cannot
    // starve the authenticated operator dashboard. `route_layer` order: the
    // last one added runs first, so invalid tokens fail before spending budget.
    let fno_limiter = Arc::new(PublicEndpointLimiter::new());
    let fno_stocks_routes: Router<SharedAppState> = Router::new()
        .route(
            "/api/stock-movers",
            axum::routing::get(handlers::stock_movers::get_stock_movers),
        )
        .route(
            "/api/fno-stocks",
            axum::routing::get(handlers::fno_stocks::get_fno_stocks),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            fno_limiter,
            public_rate_limit,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            fno_auth_config,
            middleware::require_configured_bearer_auth,
        ));
    // The market-wide halt state and the owner's command to it. Changes only
    // the halt state; no order, no feed toggle.
    let market_halt_routes: Router<SharedAppState> = Router::new()
        .route(
            "/api/market-halt",
            axum::routing::get(handlers::market_halt::get_market_halt)
                .post(handlers::market_halt::set_market_halt),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            halt_auth_config,
            middleware::require_configured_bearer_auth,
        ));
    // The 4 `/api/debug/*` routes live on `debug_routes` above (bearer-auth
    // gated, security trim 2026-07-04) — no longer on the public router.
    //
    // 2026-07-04 operator quote: the former dry-run PUBLIC feed-toggle branch
    // (tokenless POST /api/feeds/{feed} when feed_toggle_public=true) is
    // DELETED — the toggle lives in `protected_routes` above in ALL modes.

    // PR #2 (2026-05-18): conditional `/api/movers/v2` route + the
    // `cascade_fanout` accessor on AppState retired. See above comment
    // on the merged routes block.
    public_routes
        .merge(limited_public_routes)
        .merge(chain_routes)
        .merge(fno_stocks_routes)
        .merge(market_halt_routes)
        .merge(debug_routes)
        .merge(protected_routes)
        .merge(trading_routes)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(
            tower::ServiceBuilder::new()
                .layer(axum::error_handling::HandleErrorLayer::new(
                    handle_api_middleware_error,
                ))
                .layer(tower::load_shed::LoadShedLayer::new())
                .layer(tower::limit::ConcurrencyLimitLayer::new(
                    MAX_INFLIGHT_REQUESTS,
                ))
                .layer(tower::timeout::TimeoutLayer::new(REQUEST_TIMEOUT)),
        )
        .layer(cors)
        .layer(axum::middleware::from_fn(request_tracing))
        .with_state(state)
}
// O(1) EXEMPT: end

/// Resolves the configured allowed origins into parsed CORS header values.
///
/// Split out of [`build_cors_layer`] so the resolution is TESTABLE: `CorsLayer`
/// exposes no getter for the origins it was built with, so a test that only
/// calls `build_cors_layer` can assert nothing beyond "it did not panic" — which
/// is what the five tests below did before 2026-09-05. On a port that is
/// publicly funnelled, an origin list that silently resolved to something wider
/// than intended would have been invisible to the suite.
///
/// Contract:
/// * empty input        -> the localhost dev defaults
/// * all inputs invalid -> the localhost dev defaults (never an empty list,
///                         because `CorsLayer::allow_origin([])` allows nothing
///                         and would take the API dark rather than fail loudly)
/// * mixed valid/invalid -> only the valid ones, invalid dropped individually
///
/// Empty/whitespace strings and bare `"*"` wildcards are rejected individually
/// (passing `"*"` to `tower_http::cors::AllowOrigin::list` panics at boot, and
/// port 3001 is publicly funnelled).
// O(1) EXEMPT: begin — cold path, called once at boot
fn resolve_cors_origins(allowed_origins: &[String]) -> Vec<axum::http::HeaderValue> {
    use axum::http::HeaderValue;

    // `from_static` is infallible for these string literals.
    let defaults = || {
        vec![
            HeaderValue::from_static("http://localhost:3000"),
            HeaderValue::from_static("http://localhost:3001"),
        ]
    };

    if allowed_origins.is_empty() {
        return defaults();
    }

    let parsed: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|o| {
            let trimmed = o.trim();
            if trimmed.is_empty() || trimmed == "*" {
                return None;
            }
            trimmed.parse::<HeaderValue>().ok()
        })
        .collect();

    if parsed.is_empty() {
        defaults()
    } else {
        parsed
    }
}
// O(1) EXEMPT: end

/// Builds a CORS layer from configured allowed origins.
///
/// If the list is empty, falls back to permissive localhost defaults for dev safety.
// O(1) EXEMPT: begin — cold path, called once at boot
fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    use axum::http::{Method, header};

    // B3: Restrict methods to GET/POST/DELETE and headers to Authorization/Content-Type.
    // Prevents CSRF-style attacks from permitted origins using arbitrary methods/headers.
    let methods = [Method::GET, Method::POST, Method::DELETE];
    let headers = [header::AUTHORIZATION, header::CONTENT_TYPE];

    CorsLayer::new()
        .allow_origin(resolve_cors_origins(allowed_origins))
        .allow_methods(methods)
        .allow_headers(headers)
}
// O(1) EXEMPT: end

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert that a built router actually SERVES the configured origin, and
    /// that an origin which was NOT configured is not echoed back.
    ///
    /// ADDED 2026-09-05. The three `build_router*` tests below previously ended
    /// in `let _router = build_router(state, &origins, ..);` and asserted
    /// nothing — so "build a router with custom origins" was proven only to
    /// the extent that it did not panic. Nothing connected the origin list a
    /// caller passes to what a browser is actually told, which is the only
    /// property that matters on port 3001 (publicly funnelled).
    ///
    /// The negative half is the security half: a layer that reflected every
    /// Origin back, or answered `*`, would satisfy the positive assertion
    /// alone while allowing every site on the internet.
    async fn assert_origin_is_allowed_on_the_wire(router: Router, configured_origin: &str) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // An origin no test configures anywhere, so a pass here cannot be luck.
        const UNCONFIGURED: &str = "https://attacker.example.net";

        let allow_header = |resp: &axum::response::Response| {
            resp.headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };

        let configured = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(axum::http::header::ORIGIN, configured_origin)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        assert_eq!(
            allow_header(&configured).as_deref(),
            Some(configured_origin),
            "a configured origin must be echoed in access-control-allow-origin; \
             without this the origin list a caller passes is never proven to \
             reach the wire"
        );

        let stranger = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(axum::http::header::ORIGIN, UNCONFIGURED)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        let got = allow_header(&stranger);
        assert!(
            got.as_deref() != Some(UNCONFIGURED) && got.as_deref() != Some("*"),
            "an UNCONFIGURED origin was allowed (header: {got:?}). A layer that \
             reflects any Origin, or answers `*`, opens the API to every site \
             on the internet — and would pass the positive assertion above."
        );
    }

    /// Helper: render the resolved origins as strings so assertions read as
    /// the operator would state them.
    fn resolved(origins: &[String]) -> Vec<String> {
        resolve_cors_origins(origins)
            .iter()
            .map(|h| h.to_str().unwrap_or("<non-utf8>").to_string())
            .collect()
    }

    const LOCALHOST_DEFAULTS: [&str; 2] = ["http://localhost:3000", "http://localhost:3001"];

    #[test]
    fn test_build_cors_layer_empty_origins_uses_defaults() {
        assert_eq!(resolved(&[]), LOCALHOST_DEFAULTS.to_vec());
        // The layer itself must still build on the same input.
        let _cors = build_cors_layer(&[]);
    }

    #[test]
    fn test_build_cors_layer_valid_origins() {
        let origins = vec![
            "http://localhost:3000".to_string(),
            "http://example.com".to_string(),
        ];
        assert_eq!(
            resolved(&origins),
            vec!["http://localhost:3000", "http://example.com"],
            "both configured origins must survive resolution, in order"
        );
        let _cors = build_cors_layer(&origins);
    }

    #[test]
    fn test_build_cors_layer_all_invalid_origins_falls_back() {
        // Invalid origins that can't parse to HeaderValue — should fall back to
        // defaults, NEVER to an empty list (an empty allow_origin allows nothing
        // and would take the API dark instead of failing loudly).
        let origins = vec!["\x00invalid".to_string(), "\x01bad".to_string()];
        assert_eq!(resolved(&origins), LOCALHOST_DEFAULTS.to_vec());
        let _cors = build_cors_layer(&origins);
    }

    #[test]
    fn test_build_cors_layer_mixed_valid_invalid_origins() {
        let origins = vec![
            "http://localhost:3000".to_string(),
            "\x00invalid".to_string(),
        ];
        assert_eq!(
            resolved(&origins),
            vec!["http://localhost:3000"],
            "an unparseable origin is dropped individually — it must not \
             discard the valid sibling, and must not trigger the defaults"
        );
        let _cors = build_cors_layer(&origins);
    }

    #[test]
    fn test_build_cors_layer_single_valid_origin() {
        let origins = vec!["https://my-dashboard.example.com".to_string()];
        assert_eq!(
            resolved(&origins),
            vec!["https://my-dashboard.example.com"],
            "a single configured origin must be the ONLY one allowed — the \
             localhost defaults must not be appended to it"
        );
        let _cors = build_cors_layer(&origins);
    }

    /// The two properties that matter on a publicly funnelled port, asserted
    /// over every shape the resolver can be handed.
    #[test]
    fn cors_origins_are_never_empty_and_never_a_wildcard() {
        let cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["\x00invalid".to_string()],
            vec!["\x00a".to_string(), "\x01b".to_string()],
            vec!["http://localhost:3000".to_string()],
            vec![
                "https://ops.example.com".to_string(),
                "\x00invalid".to_string(),
            ],
            vec![String::new()],
        ];
        for case in cases {
            let out = resolved(&case);
            assert!(
                !out.is_empty(),
                "resolve_cors_origins returned an EMPTY list for {case:?} — \
                 CorsLayer::allow_origin([]) allows nothing, so the API would \
                 go dark silently instead of failing loudly"
            );
            assert!(
                !out.iter().any(|o| o == "*"),
                "resolve_cors_origins SYNTHESISED a wildcard for {case:?} — a \
                 wildcard may only ever come from explicit operator config, \
                 never from a fallback path (port 3001 is publicly funnelled)"
            );
        }
    }

    // -------------------------------------------------------------------
    // build_router: smoke test — router builds without panic
    // -------------------------------------------------------------------

    /// 2026-04-25 (PR #357): direct smoke test for `build_router_with_auth`,
    /// the production code path that takes a pre-resolved `ApiAuthConfig`
    /// (typically constructed from an SSM-fetched `SecretString` in
    /// `crates/app/src/main.rs`). Verifies the router builds without panic
    /// when given a `from_token`-constructed config — this exercises the
    /// SSM-backed code path that the legacy `build_router` wrapper does not.
    #[test]
    fn test_build_router_with_auth_from_token_smoke() {
        use middleware::ApiAuthConfig;
        use secrecy::SecretString;

        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        // Production-style call: SecretString → from_token → build_router_with_auth.
        let token = SecretString::from("ssm-fetched-token-test".to_string());
        let auth_config = ApiAuthConfig::from_token(token);
        assert!(auth_config.enabled, "from_token must enable auth");
        let _router = build_router_with_auth(state, &[], auth_config, false);
    }

    #[tokio::test]
    async fn test_build_router_smoke_test_dry_run() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        // dry_run=true → TV_API_TOKEN not needed; verify the built router
        // actually serves /health with 200 OK and Cache-Control: no-store.
        let router = build_router(state, &[], true);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .expect("build /health request"),
            )
            .await
            .expect("oneshot /health");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read /health body");
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).expect("/health returns valid JSON");
        assert!(
            parsed.get("status").is_some(),
            "/health JSON must include status field: {parsed}"
        );
    }

    #[tokio::test]
    async fn test_build_router_with_custom_origins() {
        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        let origins = vec![
            "http://localhost:3000".to_string(),
            "https://dashboard.example.com".to_string(),
        ];
        let router = build_router(state, &origins, true);
        assert_origin_is_allowed_on_the_wire(router, "https://dashboard.example.com").await;
    }

    // -------------------------------------------------------------------
    // build_router: request routing — health endpoint responds 200
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_build_router_health_endpoint_returns_200() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        let router = build_router(state, &[], true);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    /// Builds a minimal `SharedAppState` for the auth tests. The Groww feed is
    /// seeded OFF so the feed-toggle endpoints have deterministic state.
    fn auth_test_state() -> state::SharedAppState {
        state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        )
    }

    #[tokio::test]
    async fn test_feeds_get_is_public_200_without_token() {
        use axum::body::Body;
        use axum::http::Request;
        use secrecy::SecretString;
        use tower::ServiceExt;

        // Operator AskUserQuestion 2026-06-23 ("public read, authed toggle"):
        // even with auth ENABLED, the read-only GET /api/feeds carries no secrets
        // and is PUBLIC so the /feeds page renders with no token. Only the
        // mutating POST /api/feeds/{feed} is bearer-gated (next test). Regression
        // ratchet: this must stay 200 without a token.
        let auth = ApiAuthConfig::from_token(SecretString::from("secret-tok".to_string()));
        let router = build_router_with_auth(auth_test_state(), &[], auth, false);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/feeds")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn test_feeds_health_is_public_200_without_token() {
        use axum::body::Body;
        use axum::http::Request;
        use secrecy::SecretString;
        use tower::ServiceExt;

        // Same contract: the read-only per-feed health view is public (no secrets;
        // FeedHealthRow is &'static str only) so the operator can watch live-feed
        // health without a token.
        let auth = ApiAuthConfig::from_token(SecretString::from("secret-tok".to_string()));
        let router = build_router_with_auth(auth_test_state(), &[], auth, false);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/feeds/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn test_feeds_post_requires_auth_401_without_token_in_both_modes() {
        use axum::body::Body;
        use axum::http::Request;
        use secrecy::SecretString;
        use tower::ServiceExt;

        // 2026-07-04 operator quote ("whicghever is recommended go ahea dudde
        // okay?" — websocket-connection-scope-lock.md "FEED TOGGLE BEARER-GATED
        // IN ALL MODES"): the mutating POST /api/feeds/{feed} demands a bearer
        // token REGARDLESS of the (now-ignored) feed_toggle_public flag. The
        // former 2026-06-23 tokenless dry-run carve-out is RETIRED — with the
        // 3001 funnel live it was a public feed-disable DoS surface. Regression
        // ratchet: 401 without a token in BOTH modes, forever.
        for feed_toggle_public in [true, false] {
            let auth = ApiAuthConfig::from_token(SecretString::from("secret-tok".to_string()));
            let router = build_router_with_auth(auth_test_state(), &[], auth, feed_toggle_public);

            let response = router
                .oneshot(
                    Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/api/feeds/truedata")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"enabled":true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "POST /api/feeds/{{feed}} must 401 without a token \
                 (feed_toggle_public={feed_toggle_public})"
            );
        }
    }

    #[tokio::test]
    async fn test_feeds_post_with_valid_token_not_401_in_both_modes() {
        use axum::body::Body;
        use axum::http::Request;
        use secrecy::SecretString;
        use tower::ServiceExt;

        // Companion ratchet to the 401 test above: the gate OPENS for the real
        // token in BOTH modes, so the 2026-07-04 gating can never lock the
        // operator out. The probe hits TrueData, which now fails closed with
        // 409 CONFLICT (unwired runtime switch) instead of a false-OK 200 —
        // reaching 409 proves the valid bearer token passed the auth gate.
        for feed_toggle_public in [true, false] {
            let auth = ApiAuthConfig::from_token(SecretString::from("secret-tok".to_string()));
            let router = build_router_with_auth(auth_test_state(), &[], auth, feed_toggle_public);

            let response = router
                .oneshot(
                    Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/api/feeds/truedata")
                        .header("content-type", "application/json")
                        .header("authorization", "Bearer secret-tok")
                        .body(Body::from(r#"{"enabled":false}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::CONFLICT,
                "POST /api/feeds/{{feed}} with the valid bearer token must pass \
                 the gate and reach the handler refusal (feed_toggle_public={feed_toggle_public})"
            );
        }
    }

    // -------------------------------------------------------------------
    // 2026-07-09 audit hardening: public-endpoint rate limit scope
    // -------------------------------------------------------------------

    /// Fires `count` GET requests at `uri` through clones of the router
    /// (the limiter Arc is shared across clones) and returns the statuses.
    async fn fire_gets(router: &Router, uri: &str, count: usize) -> Vec<axum::http::StatusCode> {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let mut statuses = Vec::with_capacity(count);
        for _ in 0..count {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            statuses.push(response.status());
        }
        statuses
    }

    #[tokio::test]
    async fn test_public_stats_rate_limit_429_after_burst() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let router = build_router(auth_test_state(), &[], true);

        // Adversarial-review de-flake (2026-07-09): GCRA replenishes one
        // cell every 200ms, so an exact "burst+1th request is 429"
        // assertion flakes on a slow (llvm-cov) runner. Instead: prime the
        // cache with one request (the only one that does the unreachable
        // port-1 DB compute), then fire burst+5 fast cache-hit requests
        // and require BOTH ≥1 success and ≥1 429 among them.
        let _prime = fire_gets(&router, "/api/stats", 1).await;
        let burst = crate::public_guard::PUBLIC_API_BURST as usize;
        let statuses = fire_gets(&router, "/api/stats", burst + 5).await;
        assert!(
            statuses.contains(&axum::http::StatusCode::OK),
            "requests within the burst must be 200, got {statuses:?}"
        );
        assert!(
            statuses.contains(&axum::http::StatusCode::TOO_MANY_REQUESTS),
            "past the burst the limiter must return 429, got {statuses:?}"
        );

        // The 429 shape carries Retry-After (fire until we see one).
        let mut limited = None;
        for _ in 0..5 {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/stats")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
                limited = Some(response);
                break;
            }
        }
        let limited = limited.expect("a rapid request past the burst must be limited");
        assert_eq!(
            limited
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "429 must carry Retry-After"
        );
    }

    #[tokio::test]
    async fn test_public_quote_shares_rate_limit_budget() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let router = build_router(auth_test_state(), &[], true);

        // Exhaust the shared GCRA cell via stats (burst + margin; the first
        // request populates the cache so the rest are fast cache hits)...
        let burst = crate::public_guard::PUBLIC_API_BURST as usize;
        let _ = fire_gets(&router, "/api/stats", burst + 5).await;

        // ...then quote requests draw from the SAME budget → at least one
        // rapid quote must be 429 without ever reaching the handler (the
        // de-flake loop tolerates GCRA replenishment on a slow runner: 3
        // rapid requests can never ALL be replenished inside ~ms).
        let mut saw_429 = false;
        for _ in 0..3 {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/quote/13")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
                saw_429 = true;
                break;
            }
        }
        assert!(
            saw_429,
            "stats + quote share one budget (they protect the same DB)"
        );
    }

    #[tokio::test]
    async fn test_board_data_shares_rate_limit_budget() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // 2026-07-09 follow-up (closes the #1458 HIGH residual): the board
        // JSON snapshot rides the SAME shared GCRA cell as stats + quote.
        let router = build_router(auth_test_state(), &[], true);

        // Exhaust the shared cell via stats (burst + margin; the first
        // request populates the cache so the rest are fast cache hits —
        // +8 margin per the adversarial-review llvm-cov headroom note)...
        let burst = crate::public_guard::PUBLIC_API_BURST as usize;
        let _ = fire_gets(&router, "/api/stats", burst + 8).await;

        // ...then rapid board requests draw from the SAME budget → at least
        // one must be 429 (same GCRA-replenishment de-flake loop as the
        // quote budget test: 3 rapid requests can never ALL be replenished
        // inside ~ms).
        let mut saw_429 = false;
        for _ in 0..3 {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/board/data")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
                saw_429 = true;
                break;
            }
        }
        assert!(
            saw_429,
            "board/data must share the public-endpoint budget (it protects the same DB)"
        );
    }

    #[tokio::test]
    async fn test_feeds_and_health_not_rate_limited_after_burst() {
        // Locked contracts (websocket-connection-scope-lock.md 2026-07-04
        // banner + operator 2026-06-23 "public read, authed toggle"):
        // exhausting the public-endpoint limiter must NOT touch
        // GET /api/feeds, GET /api/feeds/health, or GET /health — they are
        // structurally outside the rate-limited sub-router. The /board +
        // /dashboard HTML shells (static, no DB) are pinned never-limited
        // too (2026-07-09 follow-up: only the JSON data poll is budgeted).
        let router = build_router(auth_test_state(), &[], true);

        // Exhaust the limiter (burst + a margin).
        let burst = crate::public_guard::PUBLIC_API_BURST as usize;
        let _ = fire_gets(&router, "/api/stats", burst + 3).await;

        for uri in [
            "/api/feeds",
            "/api/feeds/health",
            "/health",
            "/board",
            "/dashboard",
        ] {
            let statuses = fire_gets(&router, uri, 15).await;
            assert!(
                statuses.iter().all(|s| *s == axum::http::StatusCode::OK),
                "{uri} must never be rate limited, got {statuses:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_feeds_page_is_public_200_without_auth() {
        use axum::body::Body;
        use axum::http::Request;
        use secrecy::SecretString;
        use tower::ServiceExt;

        // Even with auth ENABLED, the operator feed-control PAGE (HTML shell) is a
        // public route — only the data/toggle `/api/feeds` calls it issues are
        // bearer-gated. The page must load so the operator can paste their token.
        let auth = ApiAuthConfig::from_token(SecretString::from("secret-tok".to_string()));
        let router = build_router_with_auth(auth_test_state(), &[], auth, false);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/feeds")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        // Anti-clickjacking: the page must ship X-Frame-Options (security-review).
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("SAMEORIGIN"),
        );
    }

    #[tokio::test]
    async fn test_build_router_dashboard_endpoint_returns_200_html() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // Comprehensive operator dashboard (operator 2026-06-29). Public route —
        // the HTML shell holds no secrets; it must serve 200 + text/html with the
        // anti-clickjacking header, even with auth disabled (dry-run).
        let router = build_router(auth_test_state(), &[], true);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("text/html")),
            "dashboard must serve text/html",
        );
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("SAMEORIGIN"),
        );
    }

    #[tokio::test]
    async fn test_build_router_root_redirects_to_dashboard() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        // `GET /` lands the operator on the everything view by redirecting.
        let router = build_router(auth_test_state(), &[], true);
        let response = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(
            response.status().is_redirection(),
            "root must redirect (3xx), got {}",
            response.status()
        );
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/dashboard"),
        );
    }

    // PR #7d (2026-05-19): `test_build_router_portal_endpoint_returns_200`
    // retired. The `/portal` route + every `/portal/*` HTML route was
    // deleted alongside the static_file handler. The 404 case is still
    // exercised by `test_build_router_unknown_route_returns_404` below.

    // -------------------------------------------------------------------
    // build_router: unknown route returns 404
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_build_router_live_mode_with_origins() {
        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        let origins = vec!["http://localhost:3000".to_string()];
        // dry_run=false exercises the live-mode auth path (auto-generates token)
        let router = build_router(state, &origins, false);
        assert_origin_is_allowed_on_the_wire(router, "http://localhost:3000").await;
    }

    #[tokio::test]
    async fn test_build_router_unknown_route_returns_404() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let state = state::SharedAppState::new(
            tickvault_common::config::QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 1,
                pg_port: 1,
                ilp_port: 1,
            },
            tickvault_common::config::DhanConfig {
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
            tickvault_common::config::InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            std::sync::Arc::new(state::SystemHealthStatus::new()),
        );
        let router = build_router(state.clone(), &[], true);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);

        // Regression: protected_routes must use `.route_layer` (not `.layer`)
        // so unmatched routes still return 404 when bearer auth is enabled.
        let authed_router = build_router(state, &[], false);
        let authed_404 = authed_router
            .oneshot(
                Request::builder()
                    .uri("/nonexistent-with-auth")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed_404.status(), axum::http::StatusCode::NOT_FOUND);
    }
}
