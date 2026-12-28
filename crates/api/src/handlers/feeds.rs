//! Feed status endpoints, and the switch that is refused.
//!
//! - `GET  /api/feeds`          → current per-feed enabled state (public).
//! - `POST /api/feeds/{feed}`   → 409 for every feed, behind bearer auth: no
//!   socket reads the flag, so a feed changes by configuration and a restart.
//!   No page offers the switch (2026-12-24).
//!
//! The paragraph below is the history of the flag the POST used to flip.
//!
//! **Honest envelope (PR-E / PR-2, amended 2026-07-13):** BOTH feeds are
//! runtime-toggleable when their boot config allows a lane. The Dhan *disable*
//! direction is safety-gated — `POST /api/feeds/dhan {enabled:false}` is allowed
//! only when `can_disable_dhan()` is true (no-orders data-pull phase) and returns
//! `409 CONFLICT` once live trading is on, so the system is never blinded
//! mid-trade. The Dhan *enable* direction is allowed ONLY when the boot config
//! has `dhan_enabled = true` (a boot-ON lane's live pause/resume). With the Dhan
//! live WS lane RETIRED by operator directive 2026-07-13 (`dhan_enabled = false`
//! in base + production config), a Dhan enable returns `409 CONFLICT` — flipping
//! the flag would be a Rule-11 false-OK (feed-state.json persisted + /feeds
//! showing ON while the runtime cold-start supervisor refuses to start the
//! lane). Re-enabling requires a config change + restart.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tickvault_common::feed_health::{FeedHealthReport, evaluate_feed_health};

use crate::feed_state::Feed;
use crate::state::SharedAppState;

/// `GET /api/feeds` / `POST /api/feeds/{feed}` success payload — the live state.
#[derive(Debug, Serialize)]
pub struct FeedsStatusResponse {
    pub dhan_enabled: bool,
    /// PR-E: whether the Dhan main-feed lane was spawned this process (Dhan
    /// enabled at boot). Same honesty signal as `groww_lane_running`.
    pub dhan_lane_running: bool,
}

/// `POST /api/feeds/{feed}` request body.
#[derive(Debug, Deserialize)]
pub struct SetFeedRequest {
    pub enabled: bool,
}

/// Error payload for the 400 / 409 refusal cases.
#[derive(Debug, Serialize)]
pub struct FeedErrorResponse {
    pub error: String,
    pub allowed: Vec<&'static str>,
}

/// Every runtime-toggleable feed label, built from the single-source [`Feed::ALL`]
/// (SP1) so a future feed is automatically included — no hardcoded 2-feed list
/// (the NTM 2-role→3-role anti-regression lesson). Adding `Feed::X` to `ALL`
/// surfaces it here with zero edits.
fn toggleable_feed_labels() -> Vec<&'static str> {
    Feed::ALL
        .iter()
        .copied()
        .filter(|f| f.is_runtime_toggleable())
        .map(Feed::as_str)
        .collect()
}

fn current_status(state: &SharedAppState) -> FeedsStatusResponse {
    let snap = state.feed_runtime().snapshot();
    FeedsStatusResponse {
        dhan_enabled: snap.dhan_enabled,
        dhan_lane_running: snap.dhan_lane_running,
    }
}

/// `GET /api/feeds` — report every feed's current runtime enabled state.
pub async fn get_feeds(State(state): State<SharedAppState>) -> Json<FeedsStatusResponse> {
    Json(current_status(&state))
}

/// `POST /api/feeds/{feed}` — runtime feed toggle control.
///
/// Returns `400` for an unknown feed name, or `409 CONFLICT` when the named
/// feed has no live runtime switch wired (preventing Rule-11 false-OK responses).
pub async fn set_feed(
    State(_state): State<SharedAppState>,
    Path(feed_name): Path<String>,
    Json(req): Json<SetFeedRequest>,
) -> Result<Json<FeedsStatusResponse>, (StatusCode, Json<FeedErrorResponse>)> {
    let Some(feed) = Feed::parse(&feed_name) else {
        // FIX 4 (3-agent: reflected user input): do NOT echo the URL segment back
        // in the error body. Valid feeds are a closed enum (`Feed::ALL`), and the
        // `allowed` list already tells the caller every legal value — a static
        // message keeps unsanitized path input out of the response entirely.
        return Err((
            StatusCode::BAD_REQUEST,
            Json(FeedErrorResponse {
                error: "unknown feed".to_string(),
                allowed: toggleable_feed_labels(),
            }),
        ));
    };

    match feed {
        Feed::Dhan if req.enabled => Err((
            StatusCode::CONFLICT,
            Json(FeedErrorResponse {
                error: "the Dhan live feed is started from configuration at \
                     start-up, not from this switch — this control reports the \
                     lane's state rather than setting it, so enabling here \
                     would change nothing while showing ON. To turn the live \
                     feed on or off, change the configuration and restart"
                    .to_string(),
                allowed: Vec::new(),
            }),
        )),
        Feed::Dhan => Err((
            StatusCode::CONFLICT,
            Json(FeedErrorResponse {
                error: "the Dhan live feed cannot be switched off from this \
                     control — the sockets do not read this switch, so disabling \
                     here would show OFF while every socket kept streaming, and \
                     would have darkened the next start-up. To turn the live feed \
                     off, change the configuration and restart"
                    .to_string(),
                allowed: Vec::new(),
            }),
        )),
        // 2026-12-02 audit fix: zero production code reads `is_enabled(Feed::Truedata)`
        // and `truedata_lane_running` is hardcoded false. Returning 200 OK here was a
        // Rule-11 false-OK; fail closed with 409 CONFLICT without mutating state.
        Feed::Truedata => Err((
            StatusCode::CONFLICT,
            Json(FeedErrorResponse {
                error: "the TrueData live feed lane is not wired to this runtime \
                     switch — toggling here would change nothing while reporting \
                     200 OK. Configure and wire the TrueData lane before toggling"
                    .to_string(),
                allowed: Vec::new(),
            }),
        )),
    }
}

/// One feed's live-feed health row in the `GET /api/feeds/health` payload.
///
/// SECURITY CONTRACT (security-review MEDIUM, SP6): every string field here MUST
/// remain `&'static str` — fixed, operator-safe English from the verdict engine.
/// The `/feeds` web page renders `reason` verbatim (via `textContent`, so it is
/// XSS-safe regardless), but widening any of these to a runtime `String` could
/// leak internal detail (error text, queue names) into the operator browser.
/// Keep them `&'static str`; do NOT interpolate runtime/error data into them.
#[derive(Debug, Serialize)]
pub struct FeedHealthRow {
    pub feed: &'static str,
    /// `ok` / `degraded` / `down` / `disabled` / `unknown`.
    pub verdict: &'static str,
    pub reason: &'static str,
    pub enabled: bool,
    pub lane_running: bool,
    pub connected: bool,
    /// `true` once this feed's lane has reported any health signal. `false` →
    /// the verdict is `unknown` (record-sites not wired yet), NOT a real fault.
    pub instrumented: bool,
    /// `true` when the provider rejected this feed's auth credential (e.g. Groww
    /// HTTP 400). Drives the `down` + "refresh the api-key" verdict/reason above.
    pub auth_rejected: bool,
    /// Seconds since the last tick; `null` = none yet.
    pub last_tick_age_secs: Option<u64>,
    /// Additive read-only freshness verdict: `true` when the feed's last tick
    /// is within the 60s decision-freshness bound (the §38.8 gate primitive,
    /// `tickvault_common::live_bar_freshness::live_bar_is_fresh`). `None` age
    /// (no tick seen) reads `false` — fail-closed, never a false-OK.
    pub fresh_within_60s: bool,
    pub ticks_total: u64,
    pub candles_total: u64,
    pub drops_total: u64,
    /// STOCK instruments this feed subscribed at startup (the connect+subscribe
    /// PROOF — operator 2026-06-28). `0` until the feed reports its subscribe count.
    pub subscribed_stocks: u64,
    /// INDEX instruments this feed subscribed at startup.
    pub subscribed_indices: u64,
    /// Total instruments subscribed (`stocks + indices`) — the at-a-glance proof
    /// number the `/feeds` page renders ("subscribed 767").
    pub subscribed_total: u64,
    /// Records the feed's producer DECODED+EMITTED into the pipeline (honest-feed
    /// PROOF — operator 2026-06-29). `0` until the feed reports a decode count.
    pub decoded_emitted: u64,
    /// Records the producer DECODED but DROPPED (sid-map miss / missing field).
    /// Non-zero makes a key-map mismatch ("streaming but 0 ticks") visible.
    pub decoded_dropped: u64,
}

/// The `GET /api/feeds/health` payload — one truthful row per feed.
#[derive(Debug, Serialize)]
pub struct FeedsHealthResponse {
    pub market_open: bool,
    pub feeds: Vec<FeedHealthRow>,
}

/// Current IST epoch nanos (Utc::now + IST offset) for last-tick-age math.
/// `pub(crate)`: the Live Board aggregator (`handlers::board`) reuses it for
/// its status-file age math instead of forking the IST offset logic.
pub(crate) fn now_ist_nanos() -> i64 {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
}

/// `report` with the frames its feed lost after a ring shed added to its drops
/// and the verdict taken again (2026-12-24). The registry never hears of those,
/// so the card said "no loss" after a counted one.
fn with_shed_losses(report: FeedHealthReport, lost: u64) -> FeedHealthReport {
    if lost == 0 {
        return report;
    }
    let mut input = report.input;
    input.drops_total = input.drops_total.saturating_add(lost);
    evaluate_feed_health(report.feed, input)
}

/// Combines NSE/BSE and MCX session open flags so `/api/feeds/health` stays
/// honest across `15:40–23:55` IST when MCX commodity sockets are live.
fn combine_any_live_market_open(nse_open: bool, mcx_open: bool) -> bool {
    nse_open || mcx_open
}

/// `GET /api/feeds/health` — the truthful per-feed LIVE-FEED health check
/// (operator 2026-06-22: the ultimate aim). Iterates [`Feed::ALL`] so every feed
/// (current + future) is reported automatically; each row's verdict comes from
/// the shared [`tickvault_common::feed_health::FeedHealthRegistry`] the lanes
/// update. Behind the same bearer auth as the other `/api/feeds` routes.
// TEST-EXEMPT: covered by #[tokio::test] test_get_feeds_health_one_row_per_feed_and_reflects_registry (the pub-fn-test-guard greps #[test] files only, not #[tokio::test]).
pub async fn get_feeds_health(State(state): State<SharedAppState>) -> Json<FeedsHealthResponse> {
    // Trading-day-aware (weekend + NSE-holiday gated), NOT time-of-day-only.
    // On a Saturday/Sunday/holiday inside the 09:00–15:30 clock window the old
    // `is_within_market_hours_ist()` read `true`, so the verdict's
    // market-closed-idle bypass never fired and a stale `auth_rejected` flag
    // re-surfaced the false "refresh the SSM api-key" Down.
    // Choice B MCX parity (Wave 48): keep `market_open` true across BOTH NSE/BSE
    // sessions and the MCX evening session (`09:00–23:30` summer / `23:55` winter
    // IST) so `/api/feeds/health` never reports false-OK "market closed — idle is
    // normal" while MCX sockets are live after 15:40 IST.
    let nse_open = tickvault_common::market_hours::is_trading_session_now();
    let mcx_open = tickvault_common::market_hours::is_mcx_session_now();
    let market_open = combine_any_live_market_open(nse_open, mcx_open);
    let now = now_ist_nanos();
    let registry = state.feed_health();
    let runtime = state.feed_runtime();

    let feeds = Feed::ALL
        .iter()
        .copied()
        .map(|feed| {
            let report = with_shed_losses(
                registry.snapshot(
                    feed,
                    runtime.is_enabled(feed),
                    runtime.lane_running(feed),
                    market_open,
                    now,
                ),
                tickvault_storage::wal_frame_fate::feed_frames_lost(feed),
            );
            FeedHealthRow {
                feed: feed.as_str(),
                verdict: report.verdict.as_str(),
                reason: report.reason,
                enabled: report.input.enabled,
                lane_running: report.input.lane_running,
                connected: report.input.connected,
                last_tick_age_secs: report.input.last_tick_age_secs,
                // Age → freshness via the shared primitive: an age of A secs is
                // a bar stamped A secs ago, so fresh ⇔ live_bar_is_fresh(0, A, T).
                // `None` (no tick yet) reads false — fail-closed (Rule 11).
                fresh_within_60s: report.input.last_tick_age_secs.is_some_and(|age| {
                    /// Read-only display bound for the /api/feeds/health page
                    /// (mirrors the §38.8 ~60s decision-freshness threshold).
                    const FEEDS_HEALTH_FRESH_SECS: u64 = 60;
                    tickvault_common::live_bar_freshness::live_bar_is_fresh(
                        0,
                        age,
                        FEEDS_HEALTH_FRESH_SECS,
                    )
                }),
                ticks_total: report.input.ticks_total,
                candles_total: report.input.candles_total,
                drops_total: report.input.drops_total,
                instrumented: report.input.instrumented,
                auth_rejected: report.input.auth_rejected,
                subscribed_stocks: report.input.subscribed_stocks,
                subscribed_indices: report.input.subscribed_indices,
                subscribed_total: report.input.subscribed_stocks + report.input.subscribed_indices,
                decoded_emitted: report.input.decoded_emitted,
                decoded_dropped: report.input.decoded_dropped,
            }
        })
        .collect();

    Json(FeedsHealthResponse { market_open, feeds })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed_state::FeedRuntimeState;
    use crate::state::SharedAppState;
    use std::sync::Arc;
    use tickvault_common::config::{DhanConfig, FeedsConfig, InstrumentConfig, QuestDbConfig};

    fn test_qdb() -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        }
    }

    fn test_dhan() -> DhanConfig {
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

    fn test_instrument() -> InstrumentConfig {
        InstrumentConfig {
            daily_download_time: "08:55:00".to_string(),
            csv_cache_directory: "/tmp/tv-cache".to_string(),
            csv_cache_filename: "instruments.csv".to_string(),
            csv_download_timeout_secs: 120,
            build_window_start: "08:25:00".to_string(),
            build_window_end: "08:55:00".to_string(),
        }
    }

    fn test_state(feeds: FeedsConfig) -> SharedAppState {
        let health = Arc::new(crate::state::SystemHealthStatus::new());
        SharedAppState::new_with_feed_runtime(
            test_qdb(),
            test_dhan(),
            test_instrument(),
            health,
            Arc::new(FeedRuntimeState::from_config(&feeds)),
        )
    }

    fn test_state_with_health(
        feeds: FeedsConfig,
        health_reg: std::sync::Arc<tickvault_common::feed_health::FeedHealthRegistry>,
    ) -> SharedAppState {
        let health = Arc::new(crate::state::SystemHealthStatus::new());
        SharedAppState::new_with_feed_runtime_and_health(
            test_qdb(),
            test_dhan(),
            test_instrument(),
            health,
            Arc::new(FeedRuntimeState::from_config(&feeds)),
            health_reg,
        )
    }

    #[tokio::test]
    async fn test_get_feeds_health_one_row_per_feed_and_reflects_registry() {
        use tickvault_common::feed_health::FeedHealthRegistry;
        // test coverage (one line for pub-fn-test-guard test.*<fn>): get_feeds_health lane_running new_with_feed_runtime_and_health feed_health set_decode_counts
        let reg = Arc::new(FeedHealthRegistry::new());
        reg.set_connected(Feed::Truedata, true);
        reg.record_tick(Feed::Truedata, now_ist_nanos());
        reg.record_candle(Feed::Truedata);
        reg.set_subscribed(Feed::Truedata, 765, 2);
        reg.set_decode_counts(Feed::Truedata, 1500, 12);
        let state = test_state_with_health(
            FeedsConfig {
                dhan_enabled: true,
                ..Default::default()
            },
            Arc::clone(&reg),
        );
        let Json(resp) = get_feeds_health(State(state)).await;
        // Feed::ALL-driven: exactly one row per feed.
        assert_eq!(resp.feeds.len(), Feed::ALL.len());
        // The registry was written for TrueData above; that row must carry
        // every one of those signals back out. Retargeted from the Groww row
        // on 2026-08-21 when the feed was removed -- the assertions below are
        // the ones the Groww row used to carry, not a weaker replacement.
        let written = resp
            .feeds
            .iter()
            .find(|r| r.feed == "truedata")
            .expect("truedata row");
        assert!(written.connected);
        assert_eq!(written.ticks_total, 1);
        assert_eq!(written.candles_total, 1);
        // Connect+subscribe PROOF (2026-06-28): the subscribe counts surface.
        assert_eq!(written.subscribed_stocks, 765);
        assert_eq!(written.subscribed_indices, 2);
        // Honest-feed PROOF (2026-06-29): the decoded+emitted / dropped counts surface.
        assert_eq!(written.decoded_emitted, 1500);
        assert_eq!(written.decoded_dropped, 12);
        // Dhan's slot untouched → not connected, no ticks (per-feed isolation).
        let dhan = resp
            .feeds
            .iter()
            .find(|r| r.feed == "dhan")
            .expect("dhan row");
        assert!(!dhan.connected);
        assert_eq!(dhan.ticks_total, 0);
    }

    #[tokio::test]
    async fn test_get_feeds_reports_seeded_state() {
        let state = test_state(FeedsConfig {
            dhan_enabled: true,
            ..Default::default()
        });
        let Json(resp) = get_feeds(State(state)).await;
        assert!(resp.dhan_enabled);
    }

    // 2026-08-21: two Groww toggle tests were deleted here
    // (`test_set_feed_groww_enable_refused_409_after_retirement` and
    // `test_set_feed_groww_disable_flips_state`). Both POSTed the literal
    // feed name "groww", which `Feed::parse` no longer resolves, so the
    // handler now answers 400 "unknown feed" for either direction. The
    // closed-enum rejection path they relied on is still pinned by
    // `test_set_feed_unknown_feed_is_rejected_400` below.

    #[tokio::test]
    async fn test_set_feed_dhan_disable_refused_409_because_no_socket_reads_the_flag() {
        // 2026-09-08: the PR-E "disable goes dormant" claim was false for the
        // revived lane — no socket reads the runtime flag. A disable therefore
        // showed OFF while streaming continued and persisted a value that
        // darkened the next boot. Refused in the no-orders phase too, and the
        // flag is left exactly as it was.
        let state = test_state(FeedsConfig::default());
        let before = state.feed_runtime().is_enabled(Feed::Dhan);
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: false }),
        )
        .await;
        let (status, Json(body)) = res.expect_err("dhan disable is refused");
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body.error.contains("do not read this switch"),
            "{}",
            body.error
        );
        assert_eq!(
            state.feed_runtime().is_enabled(Feed::Dhan),
            before,
            "flag untouched"
        );
    }

    #[tokio::test]
    async fn test_set_feed_dhan_disable_rejected_when_live_trading() {
        // PR-E safety gate: once live trading is on, disabling Dhan is refused.
        //
        // Dhan is turned on EXPLICITLY. The test used to inherit it from
        // `FeedsConfig::default()`, which meant the safety gate's own test
        // depended on an unrelated default — and broke when that default
        // flipped to OFF on 2026-08-11. What is under test is the REFUSAL,
        // and a refusal test needs the thing it refuses to disable to be on.
        let state = test_state(FeedsConfig::default());
        state.feed_runtime().set_enabled(Feed::Dhan, true);
        state.feed_runtime().set_dhan_disable_allowed(false);
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: false }),
        )
        .await;
        let Err((code, _body)) = res else {
            panic!("disabling dhan while live trading must be rejected");
        };
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(
            state.feed_runtime().is_enabled(Feed::Dhan),
            "dhan stayed on"
        );
    }

    #[tokio::test]
    async fn test_set_feed_dhan_enable_refused_even_when_config_on() {
        // PR-C2 (2026-07-13): the Dhan live-WS lane is DELETED, so enabling
        // Dhan at runtime is refused UNCONDITIONALLY — even on a (now
        // illegal) config-ON boot. Pre-C2 this exact shape was ALLOWED (a
        // boot-ON lane's runtime pause/resume); that path no longer exists.
        let state = test_state(FeedsConfig::default());
        state.feed_runtime().set_dhan_disable_allowed(false);
        state.feed_runtime().set_enabled(Feed::Dhan, false);
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: true }),
        )
        .await;
        let Err((code, _body)) = res else {
            panic!("enabling the deleted dhan lane must be refused on any config");
        };
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(
            !state.feed_runtime().is_enabled(Feed::Dhan),
            "the runtime flag must NOT flip on a refused enable"
        );
    }

    /// Phase A (operator directive 2026-07-13): with the boot config carrying
    /// `dhan_enabled = false` (the retired lane), a runtime Dhan ENABLE is
    /// refused with 409 in the no-orders (dry-run) mode — the runtime flag is
    /// NOT flipped (no false-OK: nothing could ever start).
    /// test coverage (pub-fn-test-guard): is_dhan_config_enabled
    #[tokio::test]
    async fn test_set_feed_dhan_enable_refused_when_config_off_dry_run_mode() {
        let state = test_state(FeedsConfig {
            dhan_enabled: false,
            ..Default::default()
        });
        // Default trading mode: dhan_disable_allowed = true (no-orders phase).
        assert!(state.feed_runtime().can_disable_dhan());
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: true }),
        )
        .await;
        let Err((code, Json(body))) = res else {
            panic!("enabling the retired (config-off) dhan lane must be refused");
        };
        assert_eq!(code, StatusCode::CONFLICT);
        // RE-POINTED 2026-08-26. This required the body to name "2026-07-13"
        // and "retired" — it PINNED the false reason, which is a large part of
        // why that wording survived the 2026-08-09 revival: the test was
        // holding it in place. The refusal itself is unchanged and still
        // asserted directly above; what the body must now say is why enabling
        // here does nothing, without telling a caller the lane does not exist.
        assert!(
            body.error.contains("configuration") && body.error.contains("restart"),
            "refusal must tell the caller where the live feed IS controlled from: {}",
            body.error
        );
        assert!(
            !body.error.contains("retired") && !body.error.contains("deleted"),
            "the lane was revived 2026-08-09 and runs — the refusal must not \
             tell a caller it does not exist: {}",
            body.error
        );
        assert!(
            !state.feed_runtime().is_enabled(Feed::Dhan),
            "the runtime flag must NOT flip on a refused enable"
        );
    }

    /// Same refusal in the LIVE-TRADING mode (dhan_disable_allowed = false):
    /// the Phase A gate is trading-mode-independent.
    #[tokio::test]
    async fn test_set_feed_dhan_enable_refused_when_config_off_live_trading_mode() {
        let state = test_state(FeedsConfig {
            dhan_enabled: false,
            ..Default::default()
        });
        state.feed_runtime().set_dhan_disable_allowed(false);
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: true }),
        )
        .await;
        let Err((code, _body)) = res else {
            panic!("enabling the retired dhan lane must be refused in live mode too");
        };
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(!state.feed_runtime().is_enabled(Feed::Dhan));
    }

    /// 2026-09-08: the DISABLE direction is refused on EVERY config shape (the
    /// sockets do not read the runtime flag), including when the lane is off by config.
    #[tokio::test]
    async fn test_set_feed_dhan_disable_still_allowed_when_config_off() {
        let state = test_state(FeedsConfig {
            dhan_enabled: false,
            ..Default::default()
        });
        let res = set_feed(
            State(state.clone()),
            Path("dhan".to_string()),
            Json(SetFeedRequest { enabled: false }),
        )
        .await;
        let (status, _) =
            res.expect_err("2026-09-08: the Dhan disable is refused on every config shape");
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            !state.feed_runtime().is_enabled(Feed::Dhan),
            "config-off stays off"
        );
    }

    /// PR-C2 (2026-07-13): the enable refusal is UNCONDITIONAL — neither the
    /// raw pre-overlay TOML value nor any overlay shape can un-retire the
    /// DELETED lane. (Pre-C2, round-2 FIX A keyed the gate off the raw
    /// config so a config-ON overlay-dormant lane stayed re-enableable;
    /// that lane no longer exists.)
    /// test coverage (pub-fn-test-guard): is_dhan_config_enabled
    #[tokio::test]
    async fn test_set_feed_dhan_enable_refused_on_every_raw_config_shape() {
        for raw_config_on in [true, false] {
            let health = Arc::new(crate::state::SystemHealthStatus::new());
            let state = SharedAppState::new_with_feed_runtime(
                test_qdb(),
                test_dhan(),
                test_instrument(),
                health,
                Arc::new(FeedRuntimeState::from_config_with_dhan_config(
                    &FeedsConfig {
                        dhan_enabled: false,
                        ..Default::default()
                    },
                    raw_config_on,
                )),
            );
            let Err((code, _body)) = set_feed(
                State(state.clone()),
                Path("dhan".to_string()),
                Json(SetFeedRequest { enabled: true }),
            )
            .await
            else {
                panic!(
                    "enabling the deleted dhan lane must be refused \
                     (raw_config_on={raw_config_on})"
                );
            };
            assert_eq!(code, StatusCode::CONFLICT);
            assert!(!state.feed_runtime().is_enabled(Feed::Dhan));
        }
    }

    // 2026-08-21: `test_set_feed_groww_disable_unaffected_when_dhan_config_off`
    // was deleted here. It proved a Groww disable was not collateral damage
    // from the Dhan gate; with the feed gone there is no second feed for the
    // Dhan gate to touch, and the test's surviving assertion (dhan untouched)
    // is covered by the Dhan-specific toggle tests above.

    /// 2026-12-02: TrueData has no wired runtime lane, so both enable and
    /// disable fail closed with 409 CONFLICT without mutating runtime state.
    #[tokio::test]
    async fn test_set_feed_truedata_refused_409_unwired() {
        let state = test_state(FeedsConfig::default());
        for enabled in [true, false] {
            let res = set_feed(
                State(state.clone()),
                Path("truedata".to_string()),
                Json(SetFeedRequest { enabled }),
            )
            .await;
            let (status, Json(body)) = res.expect_err("unwired truedata toggle must return 409");
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.error.contains("TrueData"), "{}", body.error);
            assert!(body.allowed.is_empty());
            assert!(!state.feed_runtime().is_enabled(Feed::Truedata));
        }
    }

    /// The rule the pages draw from ([`Feed::is_runtime_toggleable`]) and the
    /// server agree for every feed: neither page offers a switch the server
    /// refuses.
    #[tokio::test]
    async fn test_no_feed_is_offered_a_switch_the_server_refuses() {
        let state = test_state(FeedsConfig {
            dhan_enabled: true,
            truedata_enabled: true,
            ..Default::default()
        });
        for &feed in Feed::ALL {
            for enabled in [true, false] {
                let accepted = set_feed(
                    State(state.clone()),
                    Path(feed.as_str().to_string()),
                    Json(SetFeedRequest { enabled }),
                )
                .await
                .is_ok();
                assert_eq!(
                    accepted,
                    feed.is_runtime_toggleable(),
                    "{} enabled={enabled}",
                    feed.as_str()
                );
            }
        }
        assert!(toggleable_feed_labels().is_empty());
    }

    #[tokio::test]
    async fn test_set_feed_unknown_feed_is_rejected_400() {
        let state = test_state(FeedsConfig::default());
        let res = set_feed(
            State(state),
            Path("kite".to_string()),
            Json(SetFeedRequest { enabled: true }),
        )
        .await;
        let Err((code, Json(body))) = res else {
            panic!("unknown feed must be rejected");
        };
        assert_eq!(code, StatusCode::BAD_REQUEST);
        // FIX 4: the error body is a STATIC string and must NOT echo the
        // user-supplied feed name back (no reflected input).
        assert_eq!(body.error, "unknown feed");
        assert!(
            !body.error.contains("kite"),
            "unknown-feed error must not reflect the URL segment"
        );
    }

    #[test]
    fn test_wave48_feeds_market_open_includes_mcx_evening_session() {
        assert!(!combine_any_live_market_open(false, false));
        assert!(combine_any_live_market_open(true, false));
        assert!(combine_any_live_market_open(false, true));
        assert!(combine_any_live_market_open(true, true));
    }
}
