//! Shared application state for the API server.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Timeout for QuestDB HTTP queries from API handlers (seconds).
const QUESTDB_HTTP_CLIENT_TIMEOUT_SECS: u64 = 10;

/// TTL for the cached `/api/stats` response body (2026-07-09 audit
/// hardening). The `/dashboard` page polls every ~5s, so a 5s TTL means at
/// most one 5-query QuestDB pass per poll interval regardless of how many
/// internet clients hammer the endpoint.
const STATS_CACHE_TTL_SECS: u64 = 5;

/// TTL for cached `/api/quote/{security_id}` 200 bodies. "Latest tick"
/// honestly becomes "latest tick, ≤1s old" — documented envelope change.
const QUOTE_CACHE_TTL_SECS: u64 = 1;

/// TTL for the cached `/api/board/data` response body (2026-07-09
/// follow-up — closes the #1458 HIGH residual). The `/board` page polls
/// every ~3s, so a 2s TTL keeps a single tab's data fresh (poll interval
/// exceeds the TTL). Attack cost: one 3-query QuestDB pass per 2s in the
/// healthy regime; with QuestDB black-holed (computes ~3s > TTL, no
/// single-flight) the honest bound is the LIMITER — ≤5 computes/s (see the
/// `board_data` handler docs).
const BOARD_CACHE_TTL_SECS: u64 = 2;

/// TTL for the cached `/api/debug/speed-health` body (owner 2026-10-30). The
/// `/dashboard` page polls every 5 s, so one QuestDB-and-metrics pass per 5 s
/// covers any number of open tabs.
const SPEED_HEALTH_CACHE_TTL_SECS: u64 = 5;
/// TTL for the cached `/api/fno-stocks` response body (2026-10-30). The
/// dashboard polls every 5 s, so each poll sees a fresh answer; a burst of
/// tabs costs at most one movers query per 2 s while QuestDB is healthy.
const FNO_STOCKS_CACHE_TTL_SECS: u64 = 2;

use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};
use tickvault_common::feed_health::FeedHealthRegistry;

// PR #6a (2026-05-19): SharedConstituencyMap + IndexConstituencyMap import RETIRED
// (4-IDX_I LOCKED_UNIVERSE — NSE index composition not tracked).

/// Shared handle to system health status for the `/health` endpoint.
pub type SharedHealthStatus = Arc<SystemHealthStatus>;

/// Subsystem health tracking — updated by background tasks, read by `/health`.
///
/// All fields are atomic for lock-free O(1) reads on the API hot path.
pub struct SystemHealthStatus {
    /// Number of active Live Market Feed WebSocket connections (0-5).
    websocket_connections: AtomicU64,
    /// Whether the order update WebSocket is connected.
    order_update_connected: AtomicBool,
    /// Whether the tick pipeline is actively processing.
    pipeline_active: AtomicBool,
    /// Whether QuestDB was reachable at last check (RAW single-probe signal).
    /// Read by `/health`, `overall_status`, and observability. A single
    /// momentary blip flips this — that is correct for observability.
    questdb_reachable: AtomicBool,
    /// Whether the auth token is currently valid.
    token_valid: AtomicBool,
    /// Seconds remaining until token expiry (0 = expired or unknown).
    token_remaining_secs: AtomicU64,
    /// Whether the tick persistence writer is connected to QuestDB.
    tick_persistence_connected: AtomicBool,
    /// Number of ticks currently buffered in the ring buffer (waiting for QuestDB).
    tick_buffer_size: AtomicU64,
    /// Total ticks spilled to disk (ring buffer overflow).
    ticks_spilled: AtomicU64,
    /// Boot timestamp (epoch seconds) — 0 if not yet booted.
    boot_epoch_secs: AtomicU64,

    // -------------------------------------------------------------------
    // "Has any producer EVER reported this subsystem?" flags (2026-08-09,
    // observability-blind-spot audit).
    // -------------------------------------------------------------------
    // THE BUG THESE CLOSE: four setters above — `set_websocket_connections`,
    // `set_order_update_connected`, `set_pipeline_active` and
    // `set_tick_persistence_connected` — have ZERO production call sites
    // (verified 2026-08-09: every caller is inside `#[cfg(test)]` or
    // `crates/api/tests/`). Their fields therefore sit at their `new()`
    // defaults forever, and `/health` rendered those defaults as hard
    // failures: websocket "disconnected", tick_persistence "unavailable",
    // pipeline "inactive", order_update "disconnected".
    //
    // Worse, `overall_status()` degraded on `websocket_connections() == 0`,
    // so the endpoint's TOP-LEVEL verdict was permanently "degraded" no
    // matter how healthy the system was — which trains every reader to
    // ignore it, destroying the signal entirely.
    //
    // A zero here means "nobody has told us", which is NOT the same claim as
    // "we looked and it is down". Distinguishing the two is the whole point:
    // `/health` may now say `retired` / `unreported` instead of inventing a
    // red status for a subsystem that either no longer exists or simply has
    // no writer yet.
    //
    // ARM-ON-ARRIVAL (the house pattern, cf. order-side-alarms.tf): these
    // flags flip the instant ANY producer calls the corresponding setter, so
    // when the Dhan live main-feed WS revival lands (authorized 2026-08-09,
    // `websocket-connection-scope-lock.md`) its pool watchdog re-arms both
    // the `/health` rendering AND the `overall_status()` predicate with ZERO
    // further edits here. Nothing needs to remember to undo this.
    websocket_reported: AtomicBool,
    order_update_reported: AtomicBool,
    pipeline_reported: AtomicBool,
    tick_persistence_reported: AtomicBool,
}

impl SystemHealthStatus {
    /// Creates a new health status with all subsystems in unknown/down state.
    pub fn new() -> Self {
        Self {
            websocket_connections: AtomicU64::new(0),
            order_update_connected: AtomicBool::new(false),
            pipeline_active: AtomicBool::new(false),
            questdb_reachable: AtomicBool::new(false),
            // Inits `true`: before the first probe the exit gate must NOT read
            // "down" (that would pre-force a genuine-fatal exit). The gate has
            // other predicates (token valid, no non-reconnectable code) so this
            // default never rides out an absent pool on its own.
            token_valid: AtomicBool::new(false),
            token_remaining_secs: AtomicU64::new(0),
            tick_persistence_connected: AtomicBool::new(false),
            tick_buffer_size: AtomicU64::new(0),
            ticks_spilled: AtomicU64::new(0),
            boot_epoch_secs: AtomicU64::new(0),
            // 2026-08-09: all four start UNREPORTED — see the field docs.
            websocket_reported: AtomicBool::new(false),
            order_update_reported: AtomicBool::new(false),
            pipeline_reported: AtomicBool::new(false),
            tick_persistence_reported: AtomicBool::new(false),
        }
    }

    /// Updates the WebSocket connection count.
    ///
    /// Also marks the websocket subsystem as REPORTED (2026-08-09) — see
    /// [`SystemHealthStatus::websocket_reported`].
    pub fn set_websocket_connections(&self, count: u64) {
        self.websocket_connections.store(count, Ordering::Relaxed);
        self.websocket_reported.store(true, Ordering::Relaxed);
    }

    /// Whether ANY producer has ever pushed a websocket connection count.
    ///
    /// `false` means "no writer exists". `/health` renders that as `retired`,
    /// never as `disconnected`, and
    /// [`SystemHealthStatus::overall_status`] skips the connection-count
    /// predicate while it holds.
    ///
    /// **The producer exists again as of 2026-08-22.** It died with the Dhan
    /// live lane (retired 2026-07-13, Groww 2026-07-15) and the revival
    /// (2026-08-09, default ON 2026-08-11) did not replace it, so for eleven
    /// days a box running sixteen sockets still answered `retired` here.
    /// `dhan_feed_stack::publish_alive_connections` now pushes the live count
    /// on every socket transition, which arms this flag on the first dial.
    /// A dhan-off boot still reads `false`, which is the truth on that boot.
    pub fn websocket_reported(&self) -> bool {
        self.websocket_reported.load(Ordering::Relaxed)
    }

    /// Whether ANY producer has ever pushed an order-update WS state.
    ///
    /// `false` means "no writer exists". Unlike the websocket/pipeline/
    /// tick-persistence cases this subsystem IS alive — `dhan_rest_stack`
    /// spawns the paper-mode receive-only order-update connection when
    /// `[dhan_order_push] enabled = true` — it simply never reports into
    /// `/health`. Rendered as `unreported` (an honest "we don't know"),
    /// never as `disconnected`.
    pub fn order_update_reported(&self) -> bool {
        self.order_update_reported.load(Ordering::Relaxed)
    }

    /// Whether ANY producer has ever pushed a pipeline-active state.
    ///
    /// `false` means "no writer exists": `spawn_trading_pipeline` has no
    /// production call site (the tick pipeline spawned only under the
    /// now-retired live feeds).
    pub fn pipeline_reported(&self) -> bool {
        self.pipeline_reported.load(Ordering::Relaxed)
    }

    /// Whether ANY producer has ever pushed a tick-persistence state.
    ///
    /// `false` means "no writer exists": `crates/storage/src/tick_persistence.rs`
    /// was DELETED in the 2026-07-17 stage-2 dead-WS sweep, so the subsystem
    /// this field describes no longer exists in the binary at all.
    pub fn tick_persistence_reported(&self) -> bool {
        self.tick_persistence_reported.load(Ordering::Relaxed)
    }

    /// Returns current WebSocket connection count.
    pub fn websocket_connections(&self) -> u64 {
        self.websocket_connections.load(Ordering::Relaxed)
    }

    /// Marks order update WebSocket as connected/disconnected.
    // TEST-EXEMPT: trivial AtomicBool store, tested indirectly by health endpoint tests
    pub fn set_order_update_connected(&self, connected: bool) {
        self.order_update_connected
            .store(connected, Ordering::Relaxed);
        self.order_update_reported.store(true, Ordering::Relaxed);
    }

    /// Returns whether order update WebSocket is connected.
    // TEST-EXEMPT: trivial AtomicBool load, tested indirectly by health endpoint tests
    pub fn order_update_connected(&self) -> bool {
        self.order_update_connected.load(Ordering::Relaxed)
    }

    /// Marks the tick pipeline as active/inactive.
    ///
    /// Also emits the `tv_pipeline_active` Prometheus gauge (0 = stopped,
    /// 1 = running) so the System Overview dashboard's "Pipeline Status"
    /// tile reflects the live flag instead of "No data". Without this
    /// emission the Grafana panel queries a metric that never gets
    /// scraped → tile reads RED "STOPPED" forever even when the tick
    /// processor is consuming ticks.
    pub fn set_pipeline_active(&self, active: bool) {
        self.pipeline_active.store(active, Ordering::Relaxed);
        self.pipeline_reported.store(true, Ordering::Relaxed);
        metrics::gauge!("tv_pipeline_active").set(if active { 1.0 } else { 0.0 });
    }

    /// Returns whether the tick pipeline is active.
    pub fn pipeline_active(&self) -> bool {
        self.pipeline_active.load(Ordering::Relaxed)
    }

    /// Marks QuestDB as reachable/unreachable.
    pub fn set_questdb_reachable(&self, reachable: bool) {
        self.questdb_reachable.store(reachable, Ordering::Relaxed);
    }

    /// Returns whether QuestDB is reachable (RAW single-probe signal).
    pub fn questdb_reachable(&self) -> bool {
        self.questdb_reachable.load(Ordering::Relaxed)
    }

    /// Marks the auth token as valid/invalid.
    pub fn set_token_valid(&self, valid: bool) {
        self.token_valid.store(valid, Ordering::Relaxed);
    }

    /// Returns whether the auth token is valid.
    pub fn token_valid(&self) -> bool {
        self.token_valid.load(Ordering::Relaxed)
    }

    /// Updates token remaining seconds (for health endpoint).
    // TEST-EXEMPT: trivial AtomicU64 store, tested indirectly by health endpoint tests
    pub fn set_token_remaining_secs(&self, secs: u64) {
        self.token_remaining_secs.store(secs, Ordering::Relaxed);
    }

    /// Returns seconds until token expiry (0 = expired or unknown).
    // TEST-EXEMPT: trivial AtomicU64 load, tested indirectly by health endpoint tests
    pub fn token_remaining_secs(&self) -> u64 {
        self.token_remaining_secs.load(Ordering::Relaxed)
    }

    // Valkey reachability setter/getter DELETED in #O4 (2026-05-24) —
    // Valkey removed from the runtime.

    /// Marks tick persistence as connected/disconnected.
    // TEST-EXEMPT: trivial AtomicBool store, tested indirectly by health endpoint tests
    pub fn set_tick_persistence_connected(&self, connected: bool) {
        self.tick_persistence_connected
            .store(connected, Ordering::Relaxed);
        self.tick_persistence_reported
            .store(true, Ordering::Relaxed);
    }

    /// Returns whether tick persistence is connected to QuestDB.
    // TEST-EXEMPT: trivial AtomicBool load, tested indirectly by health endpoint tests
    pub fn tick_persistence_connected(&self) -> bool {
        self.tick_persistence_connected.load(Ordering::Relaxed)
    }

    /// Updates tick buffer size (ring buffer count).
    // TEST-EXEMPT: trivial AtomicU64 store, tested indirectly by health endpoint tests
    pub fn set_tick_buffer_size(&self, size: u64) {
        self.tick_buffer_size.store(size, Ordering::Relaxed);
    }

    /// Returns tick buffer size.
    // TEST-EXEMPT: trivial AtomicU64 load, tested indirectly by health endpoint tests
    pub fn tick_buffer_size(&self) -> u64 {
        self.tick_buffer_size.load(Ordering::Relaxed)
    }

    /// Updates total ticks spilled to disk.
    // TEST-EXEMPT: trivial AtomicU64 store, tested indirectly by health endpoint tests
    pub fn set_ticks_spilled(&self, count: u64) {
        self.ticks_spilled.store(count, Ordering::Relaxed);
    }

    /// Returns total ticks spilled to disk.
    // TEST-EXEMPT: trivial AtomicU64 load, tested indirectly by health endpoint tests
    pub fn ticks_spilled(&self) -> u64 {
        self.ticks_spilled.load(Ordering::Relaxed)
    }

    /// Returns the boot timestamp (0 if not yet booted).
    pub fn boot_epoch_secs(&self) -> u64 {
        self.boot_epoch_secs.load(Ordering::Relaxed)
    }

    /// Derives overall system status from subsystem states.
    ///
    /// Predicates are only applied to subsystems that a producer actually
    /// REPORTS. `token_valid` and `questdb_reachable` both have verified
    /// production writers (`dhan_rest_stack.rs` and `main.rs` respectively),
    /// so they always count.
    ///
    /// The websocket connection count is gated on
    /// [`SystemHealthStatus::websocket_reported`] (2026-08-09,
    /// observability-blind-spot audit). BEFORE this gate, `/health` returned
    /// `"degraded"` **permanently**: no production code has called
    /// `set_websocket_connections` since the Dhan live-WS lane (and its pool
    /// watchdog) was deleted on 2026-07-13, so the count sat at 0 forever and
    /// this predicate fired on every single request. A verdict that is always
    /// "degraded" carries no information — it cannot distinguish a real
    /// outage from a healthy REST-only runtime, so an operator learns to
    /// ignore it, which is strictly worse than having no endpoint.
    ///
    /// This is NOT a relaxation of the check: the moment the authorized Dhan
    /// live main-feed WS revival (2026-08-09,
    /// `websocket-connection-scope-lock.md`) pushes its first count, the flag
    /// flips and a drop to 0 degrades the verdict exactly as before —
    /// arm-on-arrival, no further edit needed here.
    pub fn overall_status(&self) -> &'static str {
        if !self.token_valid() {
            return "degraded";
        }
        if self.websocket_reported() && self.websocket_connections() == 0 {
            return "degraded";
        }
        if !self.questdb_reachable() {
            return "degraded";
        }
        // 2026-12-24: the database can answer while it takes no price (the
        // table refused, every batch going to spill files).
        if self.tick_persistence_reported() && !self.tick_persistence_connected() {
            return "degraded";
        }
        "healthy"
    }
}

impl Default for SystemHealthStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared state available to all API handlers via axum's `State` extractor.
#[derive(Clone)]
pub struct SharedAppState {
    inner: Arc<AppStateInner>,
}

// PR #2 (2026-05-18): movers pipeline retired. `top_movers_snapshot`,
// `cascade_fanout`, and `new_with_cascade_fanout()` constructor were
// removed alongside the deleted `/api/movers/v2` route + the
// `top_movers` / `option_movers` core modules.
struct AppStateInner {
    /// QuestDB config for SQL queries (stats endpoint) and instrument persistence.
    questdb_config: QuestDbConfig,
    /// Dhan API config (CSV URLs for manual instrument rebuild).
    dhan_config: DhanConfig,
    /// Instrument config (cache dir, timeout, build window).
    instrument_config: InstrumentConfig,
    /// Concurrency guard: prevents concurrent instrument rebuilds.
    rebuild_in_progress: AtomicBool,
    // PR #6a (2026-05-19): constituency_map field RETIRED (4-IDX_I scope).
    /// Subsystem health status for the `/health` endpoint.
    health_status: SharedHealthStatus,
    /// Shared HTTP client for QuestDB queries (connection pooling + keep-alive).
    /// Reused across all handler invocations instead of creating per-request.
    questdb_http_client: reqwest::Client,
    /// Runtime per-feed enable/disable flags (feed-toggle API). The SAME `Arc`
    /// is shared with the Groww bridge so a `POST /api/feeds/{feed}` toggle is
    /// observed live by the feed lane. Lock-free O(1) reads.
    feed_runtime: Arc<crate::feed_state::FeedRuntimeState>,
    /// Per-feed live-feed health signals (ticks/candles/drops/connected). The
    /// SAME `Arc` the feed lanes update, so `GET /api/feeds/health` reports the
    /// truthful live verdict. Lock-free O(1). The 4/5-arg constructors create a
    /// fresh empty registry (tests); production injects the boot-shared one.
    feed_health: Arc<FeedHealthRegistry>,
    /// TTL cache for the `/api/stats` response body (2026-07-09 audit
    /// hardening — public-funnel DoS/DB-load surface). Single slot, 5s TTL.
    stats_cache: crate::response_cache::SingleSlotTtlCache,
    /// Single-flight lock for `/api/stats` cache misses, so concurrent misses
    /// run one pass per `SharedAppState` instead of contending globally.
    stats_refresh: tokio::sync::Mutex<()>,
    /// TTL cache for `/api/quote/{security_id}` 200 bodies. Per-(SID, segment), 1s TTL,
    /// hard entry cap; the handler caches ONLY 200 responses so garbage
    /// attacker-chosen security_ids can never grow the map.
    quote_cache: crate::response_cache::BoundedTtlCache,
    /// Fixed 16-stripe O(1) single-flight locks for `/api/quote/{security_id}`
    /// cache misses, keyed by hash of `(security_id, segment)`. Coalesces
    /// concurrent cache-miss stampedes for the same instrument without
    /// serializing unrelated instruments globally.
    quote_refresh_stripes: [tokio::sync::Mutex<()>; QUOTE_REFRESH_STRIPES],
    /// TTL cache for the `/api/board/data` response body (2026-07-09
    /// follow-up). Single slot, 2s TTL — see [`BOARD_CACHE_TTL_SECS`].
    board_cache: crate::response_cache::SingleSlotTtlCache,
    /// Single-flight lock for `/api/board/data` cache misses, so concurrent misses
    /// run one pass per `SharedAppState` instead of contending globally.
    board_refresh: tokio::sync::Mutex<()>,
    /// TTL cache for the `/api/debug/speed-health` body. Single slot, 5 s TTL.
    speed_health_cache: crate::response_cache::SingleSlotTtlCache,
    /// Single-flight lock for a speed-health cache miss, so concurrent misses
    /// run one pass instead of one each.
    speed_health_refresh: tokio::sync::Mutex<()>,
    /// Address of this process's own metrics page, set once at boot from
    /// `[observability]` when metrics are on; unset in tests and when off, in
    /// which case the speed-health figures read from it show "not available".
    metrics_scrape_url: std::sync::OnceLock<String>,
    /// TTL cache for the `/api/fno-stocks` response body (2026-10-30).
    /// Single slot, 2s TTL — see [`FNO_STOCKS_CACHE_TTL_SECS`].
    fno_stocks_cache: crate::response_cache::SingleSlotTtlCache,
    fno_stocks_settled: crate::handlers::fno_stocks::SettledSlot,
    stock_movers_cache: crate::handlers::stock_movers::MoversCache,
}

/// Number of fixed O(1) single-flight stripes for `/api/quote/{security_id}`
/// cache-miss coalescing (power of two for bitmask indexing).
const QUOTE_REFRESH_STRIPES: usize = 16;

/// O(1) deterministic stripe selector for `(security_id, segment_code)` into
/// `[0, QUOTE_REFRESH_STRIPES)`. Mixes both fields via SplitMix64 finalizer so
/// sequential IDs and cross-segment IDs distribute across all 16 stripes.
#[inline]
fn quote_refresh_stripe_index(security_id: u64, segment_code: u8) -> usize {
    let mut x = security_id ^ (u64::from(segment_code).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as usize) & (QUOTE_REFRESH_STRIPES - 1)
}

/// Builds the hardened shared HTTP client for internal QuestDB and loopback
/// metrics requests: disables system proxy resolution (`no_proxy`), refuses
/// HTTP redirects (`Policy::none()`), and pins a bounded timeout. On primary
/// builder error, logs a coded `HTTP-CLIENT-01` error and constructs a minimal
/// bounded-timeout client instead of silently falling back to timeout-less
/// `reqwest::Client::default()`.
fn build_questdb_http_client() -> reqwest::Client {
    let timeout = std::time::Duration::from_secs(QUESTDB_HTTP_CLIENT_TIMEOUT_SECS);
    build_questdb_http_client_with(
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .pool_max_idle_per_host(4)
            .build(),
        timeout,
    )
}

fn build_questdb_http_client_with(
    primary: Result<reqwest::Client, reqwest::Error>,
    timeout: std::time::Duration,
) -> reqwest::Client {
    match primary {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(
                code = tickvault_common::error_code::ErrorCode::HttpClient01BuildFailed.code_str(),
                site = "api_questdb_http_client",
                error = %err,
                "HTTP-CLIENT-01 primary QuestDB HTTP client build failed; building minimal bounded-timeout fallback client"
            );
            match reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .build()
            {
                Ok(client) => client,
                Err(fallback_err) => {
                    tracing::error!(
                        code = tickvault_common::error_code::ErrorCode::HttpClient01BuildFailed
                            .code_str(),
                        site = "api_questdb_http_client_fallback",
                        error = %fallback_err,
                        "HTTP-CLIENT-01 minimal QuestDB HTTP client build failed; building bare timeout fallback client"
                    );
                    reqwest::Client::builder()
                        .timeout(timeout)
                        .build()
                        .unwrap_or_default()
                }
            }
        }
    }
}

impl SharedAppState {
    /// Creates new shared state with a DEFAULT [`crate::feed_state::FeedRuntimeState`]
    /// (Dhan ON, Groww OFF). Production uses [`Self::new_with_feed_runtime`] to
    /// inject the config-seeded, bridge-shared instance; this 4-arg constructor is
    /// retained unchanged for the existing call sites (tests).
    pub fn new(
        questdb_config: QuestDbConfig,
        dhan_config: DhanConfig,
        instrument_config: InstrumentConfig,
        health_status: SharedHealthStatus,
    ) -> Self {
        Self::new_with_feed_runtime(
            questdb_config,
            dhan_config,
            instrument_config,
            health_status,
            Arc::new(crate::feed_state::FeedRuntimeState::default()),
        )
    }

    /// Creates new shared state, injecting the shared [`crate::feed_state::FeedRuntimeState`]
    /// `Arc` (the SAME instance passed to the Groww bridge) so the feed-toggle API
    /// and the feed lanes observe one source of truth.
    pub fn new_with_feed_runtime(
        questdb_config: QuestDbConfig,
        dhan_config: DhanConfig,
        instrument_config: InstrumentConfig,
        health_status: SharedHealthStatus,
        feed_runtime: Arc<crate::feed_state::FeedRuntimeState>,
    ) -> Self {
        Self::new_with_feed_runtime_and_health(
            questdb_config,
            dhan_config,
            instrument_config,
            health_status,
            feed_runtime,
            Arc::new(FeedHealthRegistry::new()),
        )
    }

    /// Creates new shared state, also injecting the boot-shared per-feed
    /// [`FeedHealthRegistry`] `Arc` (the SAME instance the feed lanes update) so
    /// `GET /api/feeds/health` reports each feed's truthful live verdict.
    pub fn new_with_feed_runtime_and_health(
        questdb_config: QuestDbConfig,
        dhan_config: DhanConfig,
        instrument_config: InstrumentConfig,
        health_status: SharedHealthStatus,
        feed_runtime: Arc<crate::feed_state::FeedRuntimeState>,
        feed_health: Arc<FeedHealthRegistry>,
    ) -> Self {
        // Single shared HTTP client for all QuestDB queries (connection pooling).
        let questdb_http_client = build_questdb_http_client();

        Self {
            inner: Arc::new(AppStateInner {
                questdb_config,
                dhan_config,
                instrument_config,
                rebuild_in_progress: AtomicBool::new(false),
                health_status,
                questdb_http_client,
                feed_runtime,
                feed_health,
                stats_cache: crate::response_cache::SingleSlotTtlCache::new(
                    std::time::Duration::from_secs(STATS_CACHE_TTL_SECS),
                ),
                stats_refresh: tokio::sync::Mutex::new(()),
                quote_cache: crate::response_cache::BoundedTtlCache::new(
                    std::time::Duration::from_secs(QUOTE_CACHE_TTL_SECS),
                    crate::response_cache::QUOTE_CACHE_MAX_ENTRIES,
                ),
                quote_refresh_stripes: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
                board_cache: crate::response_cache::SingleSlotTtlCache::new(
                    std::time::Duration::from_secs(BOARD_CACHE_TTL_SECS),
                ),
                board_refresh: tokio::sync::Mutex::new(()),
                speed_health_cache: crate::response_cache::SingleSlotTtlCache::new(
                    std::time::Duration::from_secs(SPEED_HEALTH_CACHE_TTL_SECS),
                ),
                metrics_scrape_url: std::sync::OnceLock::new(),
                speed_health_refresh: tokio::sync::Mutex::new(()),
                stock_movers_cache: crate::handlers::stock_movers::MoversCache::default(),
                fno_stocks_settled: crate::handlers::fno_stocks::SettledSlot::default(),
                fno_stocks_cache: crate::response_cache::SingleSlotTtlCache::new(
                    std::time::Duration::from_secs(FNO_STOCKS_CACHE_TTL_SECS),
                ),
            }),
        }
    }

    /// Returns the QuestDB config for making SQL queries.
    pub fn questdb_config(&self) -> &QuestDbConfig {
        &self.inner.questdb_config
    }

    /// Returns the shared HTTP client for QuestDB queries.
    /// Reuses connections via keep-alive instead of creating per-request.
    pub fn questdb_http_client(&self) -> &reqwest::Client {
        &self.inner.questdb_http_client
    }

    /// Returns the Dhan API config (CSV URLs).
    pub fn dhan_config(&self) -> &DhanConfig {
        &self.inner.dhan_config
    }

    /// Returns the instrument config (cache dir, timeout, build window).
    pub fn instrument_config(&self) -> &InstrumentConfig {
        &self.inner.instrument_config
    }

    /// Returns the rebuild-in-progress atomic flag.
    pub fn rebuild_in_progress(&self) -> &AtomicBool {
        &self.inner.rebuild_in_progress
    }

    // PR #6a (2026-05-19): constituency_map accessor RETIRED (4-IDX_I scope).

    /// Returns the shared system health status handle.
    pub fn health_status(&self) -> &SharedHealthStatus {
        &self.inner.health_status
    }

    /// Returns the shared runtime per-feed enable/disable state (feed-toggle API).
    pub fn feed_runtime(&self) -> &Arc<crate::feed_state::FeedRuntimeState> {
        &self.inner.feed_runtime
    }

    /// Returns the shared per-feed live-feed health registry (the lanes update it;
    /// `GET /api/feeds/health` reads it for the truthful per-feed verdict).
    pub fn feed_health(&self) -> &Arc<FeedHealthRegistry> {
        &self.inner.feed_health
    }

    /// Returns the `/api/stats` TTL response cache (2026-07-09 hardening).
    // TEST-EXEMPT: trivial accessor; exercised by stats-handler cache tests.
    pub fn stats_cache(&self) -> &crate::response_cache::SingleSlotTtlCache {
        &self.inner.stats_cache
    }

    /// Single-flight lock held during an `/api/stats` cache miss refresh.
    pub fn stats_refresh(&self) -> &tokio::sync::Mutex<()> {
        &self.inner.stats_refresh
    }

    /// Returns the `/api/quote/{security_id}` TTL response cache
    /// (2026-07-09 hardening; only-200 bodies, bounded).
    // TEST-EXEMPT: trivial accessor; exercised by quote-handler cache tests.
    pub fn quote_cache(&self) -> &crate::response_cache::BoundedTtlCache {
        &self.inner.quote_cache
    }

    /// O(1) striped single-flight lock held during an `/api/quote/{security_id}`
    /// cache miss refresh for `(security_id, segment_code)`.
    pub fn quote_refresh_stripe(
        &self,
        security_id: u64,
        segment_code: u8,
    ) -> &tokio::sync::Mutex<()> {
        &self.inner.quote_refresh_stripes[quote_refresh_stripe_index(security_id, segment_code)]
    }

    /// Returns the `/api/board/data` TTL response cache (2026-07-09
    /// follow-up — closes the #1458 HIGH residual).
    // TEST-EXEMPT: trivial accessor; exercised by the board-handler cache test.
    pub fn board_cache(&self) -> &crate::response_cache::SingleSlotTtlCache {
        &self.inner.board_cache
    }

    /// Single-flight lock held during a `/api/board/data` cache miss refresh.
    pub fn board_refresh(&self) -> &tokio::sync::Mutex<()> {
        &self.inner.board_refresh
    }

    /// Returns the `/api/debug/speed-health` TTL response cache (5 s).
    // TEST-EXEMPT: trivial accessor; exercised by the speed-health handler cache test.
    pub fn speed_health_cache(&self) -> &crate::response_cache::SingleSlotTtlCache {
        &self.inner.speed_health_cache
    }

    /// The single-flight lock a speed-health cache miss holds while it
    /// computes (owner 2026-10-30).
    pub fn speed_health_refresh(&self) -> &tokio::sync::Mutex<()> {
        &self.inner.speed_health_refresh
    }

    /// Sets the address of this process's own metrics page. The first call
    /// wins; returns `false` when it was already set (the address is fixed for
    /// the process lifetime, like the config it comes from).
    pub fn set_metrics_scrape_url(&self, url: String) -> bool {
        self.inner.metrics_scrape_url.set(url).is_ok()
    }

    /// The metrics-page address, or `None` when metrics are off or not set.
    pub fn metrics_scrape_url(&self) -> Option<&str> {
        self.inner.metrics_scrape_url.get().map(String::as_str)
    }

    /// Returns the `/api/fno-stocks` TTL response cache (2026-10-30).
    // TEST-EXEMPT: trivial accessor; exercised by the fno-stocks cache test.
    pub(crate) fn stock_movers_cache(&self) -> &crate::handlers::stock_movers::MoversCache {
        &self.inner.stock_movers_cache
    }

    /// The settled day's `/api/fno-stocks` answer and its one-reader lock.
    pub(crate) fn fno_stocks_settled(&self) -> &crate::handlers::fno_stocks::SettledSlot {
        &self.inner.fno_stocks_settled
    }

    pub fn fno_stocks_cache(&self) -> &crate::response_cache::SingleSlotTtlCache {
        &self.inner.fno_stocks_cache
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};

    fn test_dhan_config() -> DhanConfig {
        DhanConfig {
            websocket_url: "wss://api-feed.dhan.co".to_string(),
            order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
            rest_api_base_url: "https://api.dhan.co/v2".to_string(),
            auth_base_url: "https://auth.dhan.co".to_string(),
            instrument_csv_url: "https://images.dhan.co/api-data/api-scrip-master-detailed.csv"
                .to_string(),
            instrument_csv_fallback_url: "https://images.dhan.co/api-data/api-scrip-master.csv"
                .to_string(),
            max_instruments_per_connection: 5000,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        }
    }

    fn test_instrument_config() -> InstrumentConfig {
        InstrumentConfig {
            daily_download_time: "08:55:00".to_string(),
            csv_cache_directory: "/tmp/tv-cache".to_string(),
            csv_cache_filename: "instruments.csv".to_string(),
            csv_download_timeout_secs: 120,
            build_window_start: "08:25:00".to_string(),
            build_window_end: "08:55:00".to_string(),
        }
    }

    // PR #2 (2026-05-18): empty_snapshot() helper retired alongside
    // the deleted SharedTopMoversSnapshot type.

    // PR #6a (2026-05-19): empty_constituency() helper retired.

    fn test_health_status() -> SharedHealthStatus {
        Arc::new(SystemHealthStatus::new())
    }

    #[test]
    fn test_shared_app_state_new_and_questdb_config() {
        let config = QuestDbConfig {
            host: "test-host".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let state = SharedAppState::new(
            config,
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        assert_eq!(state.questdb_config().host, "test-host");
        assert_eq!(state.questdb_config().ilp_port, 9009);
        assert_eq!(state.questdb_config().http_port, 9000);
        // Shared HTTP client is created and accessible
        let _client = state.questdb_http_client();
    }

    #[test]
    fn test_new_with_feed_runtime_injects_and_exposes_feed_runtime() {
        use crate::feed_state::{Feed, FeedRuntimeState};
        use tickvault_common::config::FeedsConfig;
        let fr = Arc::new(FeedRuntimeState::from_config(&FeedsConfig {
            dhan_enabled: true,
            truedata_enabled: true,
            ..Default::default()
        }));
        let state = SharedAppState::new_with_feed_runtime(
            QuestDbConfig {
                host: "h".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
            Arc::clone(&fr),
        );
        // The accessor returns the SAME shared runtime instance we injected.
        assert!(state.feed_runtime().is_enabled(Feed::Truedata));
        fr.set_enabled(Feed::Truedata, false);
        assert!(
            !state.feed_runtime().is_enabled(Feed::Truedata),
            "AppState shares the one Arc — a flip is observed through it"
        );
    }

    #[test]
    fn test_new_with_feed_runtime_and_health_exposes_feed_health() {
        use tickvault_common::feed::Feed;
        use tickvault_common::feed_health::FeedHealthRegistry;
        let reg = Arc::new(FeedHealthRegistry::new());
        reg.set_connected(Feed::Dhan, true);
        let state = SharedAppState::new_with_feed_runtime_and_health(
            QuestDbConfig {
                host: "h".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
            Arc::new(crate::feed_state::FeedRuntimeState::default()),
            Arc::clone(&reg),
        );
        // feed_health() returns the SAME shared registry — a recorded signal is seen.
        let r = state
            .feed_health()
            .snapshot(Feed::Dhan, true, true, true, 0);
        assert!(
            r.input.connected,
            "AppState shares the one health registry Arc"
        );
    }

    #[test]
    fn test_shared_app_state_clone_shares_data() {
        let config = QuestDbConfig {
            host: "clone-test".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let state1 = SharedAppState::new(
            config,
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        let state2 = state1.clone();
        assert_eq!(state2.questdb_config().host, "clone-test");
    }

    #[test]
    fn test_system_health_status_default_is_degraded() {
        let health = SystemHealthStatus::new();
        assert_eq!(health.overall_status(), "degraded");
        assert_eq!(health.websocket_connections(), 0);
        assert!(!health.order_update_connected());
        assert!(!health.pipeline_active());
        assert!(!health.questdb_reachable());
        assert!(!health.token_valid());
        assert!(!health.tick_persistence_connected());
        assert_eq!(health.boot_epoch_secs(), 0);
    }

    #[test]
    fn test_order_update_connected_set_and_get() {
        let health = SystemHealthStatus::new();
        assert!(!health.order_update_connected());
        health.set_order_update_connected(true);
        assert!(health.order_update_connected());
        health.set_order_update_connected(false);
        assert!(!health.order_update_connected());
    }

    #[test]
    fn test_system_health_status_healthy_when_all_up() {
        let health = SystemHealthStatus::new();
        health.set_websocket_connections(3);
        health.set_pipeline_active(true);
        health.set_questdb_reachable(true);
        health.set_token_valid(true);

        assert_eq!(health.overall_status(), "healthy");
        assert_eq!(health.websocket_connections(), 3);
        assert!(health.pipeline_active());
        assert!(health.questdb_reachable());
        assert!(health.token_valid());
    }

    #[test]
    fn test_system_health_status_degraded_when_ws_disconnected() {
        let health = SystemHealthStatus::new();
        health.set_token_valid(true);
        health.set_questdb_reachable(true);
        // 2026-08-09: a producer REPORTING zero is the real "ws down" case.
        // An unwritten default no longer degrades — see `overall_status`.
        health.set_websocket_connections(0);
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_system_health_status_degraded_when_token_invalid() {
        let health = SystemHealthStatus::new();
        health.set_websocket_connections(3);
        health.set_questdb_reachable(true);
        // token_valid stays false
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_system_health_status_degraded_when_questdb_down() {
        let health = SystemHealthStatus::new();
        health.set_websocket_connections(3);
        health.set_token_valid(true);
        // questdb_reachable stays false
        assert_eq!(health.overall_status(), "degraded");
    }

    // -------------------------------------------------------------------
    // Default impl — must behave identically to new()
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_default_matches_new() {
        let from_new = SystemHealthStatus::new();
        let from_default = SystemHealthStatus::default();

        assert_eq!(
            from_new.websocket_connections(),
            from_default.websocket_connections()
        );
        assert_eq!(
            from_new.order_update_connected(),
            from_default.order_update_connected()
        );
        assert_eq!(from_new.pipeline_active(), from_default.pipeline_active());
        assert_eq!(
            from_new.questdb_reachable(),
            from_default.questdb_reachable()
        );
        assert_eq!(from_new.token_valid(), from_default.token_valid());
        assert_eq!(
            from_new.tick_persistence_connected(),
            from_default.tick_persistence_connected()
        );
        assert_eq!(from_new.boot_epoch_secs(), from_default.boot_epoch_secs());
        assert_eq!(from_new.overall_status(), from_default.overall_status());
    }

    // -------------------------------------------------------------------
    // SharedAppState accessor coverage
    // -------------------------------------------------------------------

    #[test]
    fn test_shared_app_state_dhan_config_accessor() {
        let state = SharedAppState::new(
            QuestDbConfig {
                host: "test".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        assert_eq!(state.dhan_config().websocket_url, "wss://api-feed.dhan.co");
        assert_eq!(state.dhan_config().max_websocket_connections, 5);
    }

    #[test]
    fn test_shared_app_state_instrument_config_accessor() {
        let state = SharedAppState::new(
            QuestDbConfig {
                host: "test".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        assert_eq!(state.instrument_config().csv_download_timeout_secs, 120);
    }

    #[test]
    fn test_shared_app_state_rebuild_in_progress_accessor() {
        let state = SharedAppState::new(
            QuestDbConfig {
                host: "test".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        // Initially false
        assert!(!state.rebuild_in_progress().load(Ordering::SeqCst));
        // Can set
        state.rebuild_in_progress().store(true, Ordering::SeqCst);
        assert!(state.rebuild_in_progress().load(Ordering::SeqCst));
    }

    #[test]
    fn test_shared_app_state_health_status_accessor() {
        let health = test_health_status();
        health.set_token_valid(true);
        health.set_websocket_connections(2);
        health.set_questdb_reachable(true);

        let state = SharedAppState::new(
            QuestDbConfig {
                host: "test".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            health,
        );
        assert_eq!(state.health_status().overall_status(), "healthy");
        assert_eq!(state.health_status().websocket_connections(), 2);
    }

    // PR #2 (2026-05-18): test_shared_app_state_top_movers_snapshot_accessor
    // removed alongside the deleted accessor and the SharedTopMoversSnapshot
    // type.

    // PR #6a (2026-05-19): test_shared_app_state_constituency_map_accessor RETIRED.

    // -------------------------------------------------------------------
    // SystemHealthStatus: toggle operations
    // -------------------------------------------------------------------

    // -------------------------------------------------------------------
    // 2026-08-09 — observability-blind-spot audit: "has any producer ever
    // reported this subsystem?" tracking.
    // -------------------------------------------------------------------

    // NOTE (2026-08-09): each of the four getters below gets its OWN test
    // whose name embeds the fn name, so `.claude/hooks/pub-fn-test-guard.sh`
    // (which matches `fn test_.*<fn_name>`) sees explicit coverage for every
    // new public getter rather than relying on incidental substring matches.

    #[test]
    fn test_websocket_reported_starts_false_and_latches_on_first_report() {
        let health = SystemHealthStatus::new();
        assert!(
            !health.websocket_reported(),
            "no producer has reported the websocket on a fresh status"
        );
        health.set_websocket_connections(0);
        assert!(
            health.websocket_reported(),
            "reporting zero connections is still a report"
        );
    }

    #[test]
    fn test_order_update_reported_starts_false_and_latches_on_first_report() {
        let health = SystemHealthStatus::new();
        assert!(!health.order_update_reported());
        health.set_order_update_connected(false);
        assert!(health.order_update_reported());
    }

    #[test]
    fn test_pipeline_reported_starts_false_and_latches_on_first_report() {
        let health = SystemHealthStatus::new();
        assert!(!health.pipeline_reported());
        health.set_pipeline_active(false);
        assert!(health.pipeline_reported());
    }

    #[test]
    fn test_tick_persistence_reported_starts_false_and_latches_on_first_report() {
        let health = SystemHealthStatus::new();
        assert!(!health.tick_persistence_reported());
        health.set_tick_persistence_connected(false);
        assert!(health.tick_persistence_reported());
    }

    #[test]
    fn test_each_setter_marks_only_its_own_subsystem_reported() {
        // Cross-contamination would let one wired subsystem vouch for three
        // unwired ones — the exact false-OK class this tracking prevents.
        let health = SystemHealthStatus::new();
        health.set_websocket_connections(2);
        assert!(health.websocket_reported());
        assert!(!health.order_update_reported());
        assert!(!health.pipeline_reported());
        assert!(!health.tick_persistence_reported());

        let health = SystemHealthStatus::new();
        health.set_order_update_connected(false);
        assert!(health.order_update_reported());
        assert!(!health.websocket_reported());

        let health = SystemHealthStatus::new();
        health.set_pipeline_active(false);
        assert!(health.pipeline_reported());
        assert!(!health.websocket_reported());

        let health = SystemHealthStatus::new();
        health.set_tick_persistence_connected(false);
        assert!(health.tick_persistence_reported());
        assert!(!health.websocket_reported());
    }

    #[test]
    fn test_reported_flag_latches_and_survives_a_false_report() {
        // Reporting `false`/`0` IS a report — the flag must latch, otherwise
        // a genuinely-down subsystem would render as `retired`.
        let health = SystemHealthStatus::new();
        health.set_websocket_connections(0);
        assert!(
            health.websocket_reported(),
            "reporting zero connections is still a report"
        );
        health.set_websocket_connections(3);
        assert!(health.websocket_reported());
        health.set_websocket_connections(0);
        assert!(health.websocket_reported(), "the flag must never un-latch");
    }

    /// Regression, 2026-12-24 audit: a reachable database that takes no price
    /// read "healthy" while every tick went to spill files.
    #[test]
    fn test_regression_overall_status_degrades_while_no_price_is_saved() {
        let health = SystemHealthStatus::new();
        health.set_token_valid(true);
        health.set_websocket_connections(2);
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy", "no flush reported yet");
        health.set_tick_persistence_connected(false);
        assert_eq!(health.overall_status(), "degraded");
        health.set_tick_persistence_connected(true);
        assert_eq!(health.overall_status(), "healthy");
    }

    #[test]
    fn test_overall_status_ignores_unreported_websocket() {
        // THE HEADLINE REGRESSION: with no websocket producer (the live
        // REST-only runtime since 2026-07-13/15), a valid token + reachable
        // QuestDB must read HEALTHY, not a permanent "degraded".
        let health = SystemHealthStatus::new();
        health.set_token_valid(true);
        health.set_questdb_reachable(true);
        assert!(!health.websocket_reported());
        assert_eq!(
            health.overall_status(),
            "healthy",
            "an unwritten websocket counter must not pin the verdict to degraded"
        );
    }

    #[test]
    fn test_overall_status_rearms_once_websocket_is_reported() {
        // Arm-on-arrival: the authorized Dhan live-WS revival re-enables the
        // predicate purely by calling the setter.
        let health = SystemHealthStatus::new();
        health.set_token_valid(true);
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy");

        health.set_websocket_connections(4);
        assert_eq!(health.overall_status(), "healthy");

        health.set_websocket_connections(0);
        assert_eq!(
            health.overall_status(),
            "degraded",
            "a reported drop to zero must degrade exactly as before"
        );
    }

    #[test]
    fn test_system_health_status_toggle_pipeline_active() {
        let health = SystemHealthStatus::new();
        assert!(!health.pipeline_active());
        health.set_pipeline_active(true);
        assert!(health.pipeline_active());
        health.set_pipeline_active(false);
        assert!(!health.pipeline_active());
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus::default() field-by-field verification
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_default_all_fields_zero_or_false() {
        let health = SystemHealthStatus::default();
        assert_eq!(health.websocket_connections(), 0);
        assert!(!health.order_update_connected());
        assert!(!health.pipeline_active());
        assert!(!health.questdb_reachable());
        assert!(!health.token_valid());
        assert!(!health.tick_persistence_connected());
        assert_eq!(health.boot_epoch_secs(), 0);
    }

    #[test]
    fn test_system_health_status_default_overall_status_is_degraded() {
        let health = SystemHealthStatus::default();
        assert_eq!(health.overall_status(), "degraded");
    }

    // -------------------------------------------------------------------
    // overall_status priority: token checked first, then ws, then questdb
    // -------------------------------------------------------------------

    #[test]
    fn test_overall_status_token_invalid_is_degraded_regardless() {
        let health = SystemHealthStatus::default();
        health.set_websocket_connections(5);
        health.set_questdb_reachable(true);
        // token_valid stays false
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    // 2026-08-09: `set_websocket_connections(0)` added — a REPORTED zero is
    // what this test always meant; the unwritten default now renders
    // `retired` instead (observability-blind-spot audit).
    fn test_overall_status_ws_zero_is_degraded_even_with_valid_token() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_questdb_reachable(true);
        health.set_websocket_connections(0);
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_overall_status_questdb_down_is_degraded_even_with_token_and_ws() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(3);
        // questdb_reachable stays false
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_overall_status_all_conditions_met_is_healthy() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(1); // minimum 1 is enough
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy");
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus: set_websocket_connections to various values
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_websocket_connections_range() {
        let health = SystemHealthStatus::default();
        for count in [0, 1, 2, 3, 4, 5] {
            health.set_websocket_connections(count);
            assert_eq!(health.websocket_connections(), count);
        }
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus: pipeline_active does not affect overall_status
    // -------------------------------------------------------------------

    #[test]
    fn test_pipeline_active_does_not_affect_overall_status() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(3);
        health.set_questdb_reachable(true);
        // pipeline_active is false but status should still be healthy
        assert!(!health.pipeline_active());
        assert_eq!(health.overall_status(), "healthy");
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus: transition from healthy back to degraded
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_healthy_to_degraded_on_token_invalidation() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(3);
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy");

        // Invalidate token → degraded
        health.set_token_valid(false);
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_system_health_status_healthy_to_degraded_on_ws_disconnect() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(3);
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy");

        // All WS connections lost → degraded
        health.set_websocket_connections(0);
        assert_eq!(health.overall_status(), "degraded");
    }

    #[test]
    fn test_system_health_status_healthy_to_degraded_on_questdb_down() {
        let health = SystemHealthStatus::default();
        health.set_token_valid(true);
        health.set_websocket_connections(3);
        health.set_questdb_reachable(true);
        assert_eq!(health.overall_status(), "healthy");

        // QuestDB goes down → degraded
        health.set_questdb_reachable(false);
        assert_eq!(health.overall_status(), "degraded");
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus::default() via Default trait object
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_default_via_default_trait() {
        let health: SystemHealthStatus = Default::default();
        assert_eq!(health.websocket_connections(), 0);
        assert!(!health.order_update_connected());
        assert!(!health.pipeline_active());
        assert!(!health.questdb_reachable());
        assert!(!health.token_valid());
        assert!(!health.tick_persistence_connected());
        assert_eq!(health.boot_epoch_secs(), 0);
        assert_eq!(health.overall_status(), "degraded");
    }

    // -------------------------------------------------------------------
    // SystemHealthStatus: boot_epoch_secs can be overwritten
    // -------------------------------------------------------------------

    #[test]
    fn test_system_health_status_toggle_tick_persistence_connected() {
        let health = SystemHealthStatus::new();
        assert!(!health.tick_persistence_connected());
        health.set_tick_persistence_connected(true);
        assert!(health.tick_persistence_connected());
        health.set_tick_persistence_connected(false);
        assert!(!health.tick_persistence_connected());
    }

    #[test]
    fn test_set_websocket_connections_updates_count_and_reported_flag() {
        let health = SystemHealthStatus::new();
        assert!(!health.websocket_reported());
        assert_eq!(health.websocket_connections(), 0);
        health.set_websocket_connections(4);
        assert!(health.websocket_reported());
        assert_eq!(health.websocket_connections(), 4);
        health.set_websocket_connections(0);
        assert!(health.websocket_reported());
        assert_eq!(health.websocket_connections(), 0);
    }

    #[test]
    fn test_set_pipeline_active_toggles_flag_and_marks_reported() {
        let health = SystemHealthStatus::new();
        assert!(!health.pipeline_reported());
        assert!(!health.pipeline_active());
        health.set_pipeline_active(true);
        assert!(health.pipeline_reported());
        assert!(health.pipeline_active());
        health.set_pipeline_active(false);
        assert!(!health.pipeline_active());
    }

    #[test]
    fn test_set_questdb_reachable_toggles_reachability() {
        let health = SystemHealthStatus::new();
        assert!(!health.questdb_reachable());
        health.set_questdb_reachable(true);
        assert!(health.questdb_reachable());
        health.set_questdb_reachable(false);
        assert!(!health.questdb_reachable());
    }

    #[test]
    fn test_set_token_valid_and_token_valid_round_trip() {
        let health = SystemHealthStatus::new();
        assert!(!health.token_valid());
        health.set_token_valid(true);
        assert!(health.token_valid());
        health.set_token_valid(false);
        assert!(!health.token_valid());
    }

    #[test]
    fn test_token_valid_defaults_false_and_reflects_updates() {
        let health = SystemHealthStatus::new();
        assert!(!health.token_valid());
        health.set_token_valid(true);
        assert!(health.token_valid());
    }

    #[test]
    fn test_boot_epoch_secs_defaults_zero_and_updates_on_set() {
        let health = SystemHealthStatus::new();
        assert_eq!(health.boot_epoch_secs(), 0);
        health
            .boot_epoch_secs
            .store(1_760_000_000, Ordering::Relaxed);
        assert_eq!(health.boot_epoch_secs(), 1_760_000_000);
    }

    #[test]
    fn test_questdb_http_client_builds_valid_exec_request() {
        let state = SharedAppState::new(
            QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        let req = state
            .questdb_http_client()
            .get("http://127.0.0.1:9000/exec")
            .build()
            .expect("shared questdb http client must build valid GET requests");
        assert_eq!(req.url().as_str(), "http://127.0.0.1:9000/exec");
    }

    #[test]
    fn test_stats_refresh_and_board_refresh_are_per_state_and_shared_across_clones() {
        let mk = || {
            SharedAppState::new(
                QuestDbConfig {
                    host: "127.0.0.1".to_string(),
                    http_port: 9000,
                    pg_port: 8812,
                    ilp_port: 9009,
                },
                test_dhan_config(),
                test_instrument_config(),
                test_health_status(),
            )
        };
        let state_a = mk();
        let state_a_clone = state_a.clone();
        let state_b = mk();

        assert!(std::ptr::eq(
            state_a.stats_refresh(),
            state_a_clone.stats_refresh()
        ));
        assert!(std::ptr::eq(
            state_a.board_refresh(),
            state_a_clone.board_refresh()
        ));
        assert!(!std::ptr::eq(
            state_a.stats_refresh(),
            state_b.stats_refresh()
        ));
        assert!(!std::ptr::eq(
            state_a.board_refresh(),
            state_b.board_refresh()
        ));

        let _guard_a_stats = state_a.stats_refresh().try_lock().expect("lock state_a");
        assert!(state_a_clone.stats_refresh().try_lock().is_err());
        assert!(state_b.stats_refresh().try_lock().is_ok());

        let _guard_a_board = state_a.board_refresh().try_lock().expect("lock state_a");
        assert!(state_a_clone.board_refresh().try_lock().is_err());
        assert!(state_b.board_refresh().try_lock().is_ok());
    }

    #[test]
    fn test_quote_refresh_stripe_maps_deterministically_spreads_keys_and_shares_across_clones() {
        let mk = || {
            SharedAppState::new(
                QuestDbConfig {
                    host: "127.0.0.1".to_string(),
                    http_port: 9000,
                    pg_port: 8812,
                    ilp_port: 9009,
                },
                test_dhan_config(),
                test_instrument_config(),
                test_health_status(),
            )
        };
        let state_a = mk();
        let state_a_clone = state_a.clone();
        let state_b = mk();

        // Same key maps to the exact same Mutex across clones, isolated across distinct states.
        assert!(std::ptr::eq(
            state_a.quote_refresh_stripe(13_330, 1),
            state_a_clone.quote_refresh_stripe(13_330, 1)
        ));
        assert!(!std::ptr::eq(
            state_a.quote_refresh_stripe(13_330, 1),
            state_b.quote_refresh_stripe(13_330, 1)
        ));

        let _lock = state_a
            .quote_refresh_stripe(13_330, 1)
            .try_lock()
            .expect("lock stripe");
        assert!(
            state_a_clone
                .quote_refresh_stripe(13_330, 1)
                .try_lock()
                .is_err()
        );
        assert!(state_b.quote_refresh_stripe(13_330, 1).try_lock().is_ok());

        // Across a range of (security_id, segment) pairs, all 16 stripes are exercised.
        let mut seen = [false; QUOTE_REFRESH_STRIPES];
        for sid in 1u64..=256 {
            for seg in 0u8..=4 {
                let idx = quote_refresh_stripe_index(sid, seg);
                assert!(idx < QUOTE_REFRESH_STRIPES);
                seen[idx] = true;
            }
        }
        assert!(
            seen.iter().all(|&hit| hit),
            "hash must distribute keys across all {QUOTE_REFRESH_STRIPES} stripes: {seen:?}"
        );
    }

    #[tokio::test]
    async fn test_wave44_questdb_http_client_refuses_redirects_and_fallback_is_bounded() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let state = SharedAppState::new(
            QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: addr.port(),
                pg_port: 8812,
                ilp_port: 9009,
            },
            test_dhan_config(),
            test_instrument_config(),
            test_health_status(),
        );
        let url = format!("http://{addr}/exec");
        let resp = state
            .questdb_http_client()
            .get(&url)
            .send()
            .await
            .expect("302 response should return directly without following redirect");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::FOUND,
            "Policy::none() must not follow HTTP redirects"
        );

        // Exercise the fallback path via a genuine reqwest builder Err (invalid header value).
        let primary_err = reqwest::Client::builder().user_agent("\r\n").build();
        assert!(primary_err.is_err());
        let fallback_client =
            build_questdb_http_client_with(primary_err, std::time::Duration::from_secs(2));
        let resp2 = fallback_client
            .get(&url)
            .send()
            .await
            .expect("fallback bounded client must also refuse redirects");
        assert_eq!(resp2.status(), reqwest::StatusCode::FOUND);

        server.abort();
    }
}
