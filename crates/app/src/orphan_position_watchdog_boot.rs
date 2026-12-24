//! Phase 0 Item 20 — pre-close orphan-position watchdog **boot runner**.
//!
//! The strategy is intraday option-buying — NO overnight derivative
//! positions are allowed. Every trading day at the regular check time
//! (`ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST`, 15:40 IST), or 5 minutes
//! before a Muhurat session ends, this
//! supervised task:
//!
//!  1. Reads the live JWT (degrades — never panics — if absent).
//!  2. Calls Dhan REST `GET /v2/positions` (one retry on transient error).
//!  3. Runs the pure `evaluate_orphan_positions` verdict.
//!  4. Orphans → `error!(code = ORPHAN-POSITION-01)` + Telegram CRITICAL
//!     `OrphanPositionDetected` (dry-run = alert-only). Flat → Telegram
//!     INFO `OrphanPositionsClean` (positive ping, audit Rule 11).
//!  5. Fetch-failure / missing-token → CRITICAL degraded Telegram — it is
//!     **NEVER** reported as "clean" (false-OK avoidance, audit Rule 11).
//!
//! The 5-minute headroom before the close lets the operator act. Every clock
//! time in the page comes from `position_check_times`, which also sets the
//! schedule.
//!
//! **Why this lives in `app` (not `trading`):** like the retired 15:31
//! cross-verify runner was (`cross_verify_1m_boot.rs`, deleted PR-C3
//! 2026-07-14), the async runner is the composition root — it wires `trading`'s pure
//! evaluator + `OrderApiClient` to `core`'s `TokenHandle`/`NotificationService`
//! and `common`'s `TradingCalendar`. The pure pieces stay in
//! `tickvault_trading::orphan_position_watchdog`.
//!
//! ## Daily compliance gate — NOT edge-triggered
//! Unlike the depth-stale alert, orphans page CRITICAL **every** day they
//! exist (the operator must exit before close each day; edge-suppression
//! would silently swallow day-2 of an ongoing overnight-risk breach).
//!
//! ## Safety contract (3-agent adversarial review, 2026-06-13)
//! - **No busy-loop:** a 60s floor-sleep after every run advances past the
//!   check-time boundary before the next boundary is recomputed (the clock
//!   helper returns 0 at exactly that second).
//! - **No silent death:** the loop body never panics/`unwrap`s and is wrapped
//!   in a respawn supervisor (mirrors the WS-GAP-05 / DISK-WATCHER-01 pattern)
//!   — a daily safety gate must not disappear on a single transient fault.
//! - **No secret leak:** the JWT is exposed once in a short-lived block and
//!   never logged; every REST error body is routed through
//!   `capture_rest_error_body` before it reaches a log or Telegram.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate};
use secrecy::ExposeSecret;
use secrecy::zeroize::Zeroizing;
use tracing::{error, info, warn};

use tickvault_api::feed_state::FeedRuntimeState;
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS, ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST, SECONDS_PER_DAY,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::capture_rest_error_body;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::auth::token_manager::{TokenHandle, global_token_manager};
use tickvault_core::notification::events::html_escape;
use tickvault_core::notification::{NotificationEvent, NotificationService, PositionCheckTimes};
use tickvault_storage::http_client::{HttpClientBuildError, client_from_build_result};
use tickvault_trading::oms::OrderApiClient;
use tickvault_trading::orphan_position_watchdog::{
    OrphanPositionInfo, OrphanPositionVerdict, evaluate_orphan_positions,
    sleep_duration_until_orphan_watchdog,
};

/// Floor sleep after each run (and each non-trading-day skip) before the
/// next check boundary is recomputed. MUST exceed the 1-second window where
/// `seconds_until_orphan_watchdog_ist(...) == 0`, so we use a full minute —
/// this closes the boundary busy-loop (3-agent CRITICAL finding).
const ORPHAN_WATCHDOG_POST_RUN_FLOOR_SECS: u64 = 60;
/// Delay before the single `get_positions` retry on a transient error.
const ORPHAN_WATCHDOG_FETCH_RETRY_DELAY_SECS: u64 = 2;
/// Backoff before the supervisor respawns a dead loop.
const ORPHAN_WATCHDOG_RESPAWN_BACKOFF_SECS: u64 = 30;
/// HTTP connect timeout for the positions REST call.
const ORPHAN_WATCHDOG_HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
/// HTTP overall timeout for the positions REST call.
const ORPHAN_WATCHDOG_HTTP_TIMEOUT_SECS: u64 = 30;
/// Max positions named in the Telegram payload. The coded detection line in
/// the log carries up to [`ORPHAN_WATCHDOG_MAX_LOGGED_POSITIONS`].
const ORPHAN_WATCHDOG_MAX_SAMPLE_SYMBOLS: usize = 5;
/// Max positions listed on the coded detection line (about 100 bytes each);
/// the line also carries how many were left out.
const ORPHAN_WATCHDOG_MAX_LOGGED_POSITIONS: usize = 100;
/// What the page says when no HTTP client could be built for the check.
const NO_HTTP_CLIENT_REASON: &str = "this computer could not open a connection";

/// IST calendar date for a given UTC epoch-seconds instant. Pure helper so
/// the trading-day gate is unit-testable without a wall clock.
#[must_use]
pub fn ist_date_from_utc(now_utc_secs: i64) -> NaiveDate {
    let utc = DateTime::from_timestamp(now_utc_secs, 0).unwrap_or_default();
    (utc + ChronoDuration::seconds(i64::from(IST_UTC_OFFSET_SECONDS))).date_naive()
}

/// How the daily check obtains its Dhan session (JWT + client id).
///
/// Re-home 2026-07-14: the watchdog previously ran ONLY from the Dhan-gated
/// `spawn_post_market_tasks` family in `main.rs` — dead on `dhan_enabled =
/// false` boots (the production default since the 2026-07-13 Dhan live-WS
/// retirement). The process-global prefix spawn cannot thread a
/// `TokenHandle`/client id at boot (the Dhan REST stack mints asynchronously
/// in its Phase 2), so this enum lets each call site choose:
#[derive(Clone)]
pub enum WatchdogAuth {
    /// Boot-time handles, byte-identical behaviour to the pre-2026-07-14
    /// signature. Used by the fast crash-recovery arm's
    /// `spawn_post_market_tasks` family (both are in scope there).
    Static {
        /// O(1) atomic JWT handle from the lane-owned `TokenManager`.
        token_handle: TokenHandle,
        /// Dhan client id (plain header value — not secret-classed).
        client_id: String,
    },
    /// Resolve the Dhan session at each fire: PREFER the live
    /// lane-owned `TokenManager` on `FeedRuntimeState` (fresh across a
    /// runtime lane stop→re-start — the D2c `gauge_token_headroom_secs`
    /// pattern in main.rs), FALL BACK to `global_token_manager()` (the
    /// OnceLock is registered by BOTH the Dhan lane and the Dhan REST
    /// stack's Phase 2, so a dhan-off boot has it well before the check — but
    /// it is set-once and would pin a dead boot manager across a runtime
    /// stop→re-start, hence the live-first order). Neither present at fire
    /// time = LOUD degraded Critical page — never a clean signal.
    GlobalAtFireTime {
        /// Runtime feed state carrying the live lane-owned manager slot.
        feed_runtime: Arc<FeedRuntimeState>,
    },
}

/// Fire-time manager preference for [`WatchdogAuth::GlobalAtFireTime`]: the
/// LIVE lane-owned manager wins over the boot-time global `OnceLock` (the
/// D2c `gauge_token_headroom_secs` pattern — the OnceLock is set-once at
/// first boot and forever points at the dead boot-time manager after a
/// runtime lane stop→re-start; the live slot tracks the CURRENT manager).
/// Generic + pure so the preference order is unit-testable without a real
/// `TokenManager` (its only test constructor is `#[cfg(test)]`-gated inside
/// `tickvault-core`).
fn prefer_live_session<T>(live: Option<T>, global_fallback: Option<T>) -> Option<T> {
    live.or(global_fallback)
}

/// Resolve the (JWT handle, client id) pair for one fire. `Static` is
/// byte-identical to the pre-2026-07-14 signature; `GlobalAtFireTime`
/// prefers the live lane-owned manager and falls back to the global
/// OnceLock (both reads deliberately live HERE, not in main.rs — main.rs
/// ratchets exactly one `global_token_manager()` read in its production
/// region). `None` = no broker session anywhere — the caller fires the
/// degraded arm.
fn resolve_watchdog_session(auth: &WatchdogAuth) -> Option<(TokenHandle, String)> {
    match auth {
        WatchdogAuth::Static {
            token_handle,
            client_id,
        } => Some((token_handle.clone(), client_id.clone())),
        WatchdogAuth::GlobalAtFireTime { feed_runtime } => prefer_live_session(
            feed_runtime.live_token_manager(),
            global_token_manager().cloned(),
        )
        .map(|tm| (tm.token_handle(), tm.client_id_string())),
    }
}

/// Degraded-arm Telegram wording: fire-time resolution found NO broker
/// session anywhere (no live lane manager AND no global manager). Pure so
/// the operator-facing wording is unit-pinned (the 10 Telegram
/// commandments — plain English, one decision, action verb).
fn degraded_no_session_message(times: PositionCheckTimes) -> String {
    let (at, advice) = (times.check_clock(), times.exit_advice());
    format!(
        "🆘 {at} IST open-position check could NOT run — no broker session exists. \
         Check your Dhan app by hand now. {advice}"
    )
}

/// Degraded-arm Telegram wording: a manager exists but holds no active
/// token at fire time (mint failed / token invalidated). Pure — see
/// [`degraded_no_session_message`].
fn degraded_no_token_message(times: PositionCheckTimes) -> String {
    let (at, advice) = (times.check_clock(), times.exit_advice());
    format!(
        "🆘 {at} IST open-position check SKIPPED — no active session token. \
         Check your Dhan positions by hand now. {advice}"
    )
}

/// Degraded-arm Telegram wording: the positions REST fetch failed after one
/// retry. `safe_reason` MUST already be redacted via
/// `capture_rest_error_body` (the caller's contract). It is HTML-escaped
/// here: the page goes out as `NotificationEvent::Custom`, which is sent
/// unescaped with `parse_mode` HTML, and a gateway error page
/// (`<html>...`) made Telegram answer 400, so the page was lost
/// (2026-12-24). Pure — see [`degraded_no_session_message`].
fn degraded_fetch_failed_message(safe_reason: &str, times: PositionCheckTimes) -> String {
    let (at, advice) = (times.check_clock(), times.exit_advice());
    let safe_reason = html_escape(safe_reason);
    format!(
        "🆘 {at} IST open-position check FAILED ({safe_reason}). Could not read \
         your positions — check Dhan by hand now. {advice}"
    )
}

/// One open position for the page: contract, quantity and side, e.g.
/// "NIFTY-Jun2026-28500-CE (75 bought)". Pure.
fn position_for_page(p: &OrphanPositionInfo) -> String {
    let side = if p.net_qty < 0 { "sold" } else { "bought" };
    format!("{} ({} {side})", p.trading_symbol, p.net_qty.unsigned_abs())
}

/// One open position for the log: contract, id, segment, product, signed net
/// quantity and profit or loss. Pure.
fn position_for_log(p: &OrphanPositionInfo) -> String {
    format!(
        "{} id={} {} {} net={} realized={:.2} unrealized={:.2}",
        p.trading_symbol,
        p.security_id,
        p.exchange_segment,
        p.product_type,
        p.net_qty,
        p.realized_profit,
        p.unrealized_profit
    )
}

/// The positions listed on the coded detection line, at most
/// [`ORPHAN_WATCHDOG_MAX_LOGGED_POSITIONS`]. One line for all of them: the
/// error file keeps one line a second per call site, so a line per position
/// would lose the rest. Pure, O(positions listed).
fn positions_for_log(orphans: &[OrphanPositionInfo]) -> Vec<String> {
    orphans
        .iter()
        .take(ORPHAN_WATCHDOG_MAX_LOGGED_POSITIONS)
        .map(position_for_log)
        .collect()
}

/// Builds the positions HTTP client: bounded timeouts, and NO redirects. The
/// session token travels in a custom `access-token` header, which reqwest
/// does not strip on a cross-host redirect, so a followed redirect would
/// hand it to another host (the `oms_wiring` pin; 2026-12-24).
///
/// # Errors
/// The builder failed (TLS, resolver or file handles). Never the panicking
/// `Client::default()` fallback; reported here once per try (HTTP-CLIENT-01).
fn build_positions_http_client() -> Result<reqwest::Client, HttpClientBuildError> {
    let built = client_from_build_result(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(
                ORPHAN_WATCHDOG_HTTP_CONNECT_TIMEOUT_SECS,
            ))
            .timeout(Duration::from_secs(ORPHAN_WATCHDOG_HTTP_TIMEOUT_SECS))
            .build(),
    );
    if let Err(err) = &built {
        error!(
            code = ErrorCode::HttpClient01BuildFailed.code_str(),
            site = "orphan_position_watchdog",
            error = %err,
            "HTTP-CLIENT-01: the open-position check's HTTP client could not be built; \
             it is tried again at check time"
        );
        metrics::counter!(
            "tv_http_client_build_failed_total",
            "site" => "orphan_position_watchdog"
        )
        .increment(1);
    }
    built
}

/// Process-global once-guard: the watchdog family may be spawned from BOTH
/// the process-global prefix and the fast crash-recovery arm's
/// `spawn_post_market_tasks`. The two call sites are mutually exclusive by
/// control flow today (the fast arm early-returns before the process-global
/// block) — this guard is belt-and-braces against future refactors making
/// both reachable (a double page would violate the one-decision-per-
/// Telegram commandment).
static ORPHAN_WATCHDOG_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Claim the single orphan-watchdog spawn slot. `true` = this caller owns
/// the spawn; `false` = another call site already spawned it.
fn claim_orphan_watchdog_once() -> bool {
    ORPHAN_WATCHDOG_CLAIMED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Test-only reset so the once-guard is exercisable deterministically.
#[cfg(test)]
fn reset_orphan_watchdog_claim() {
    ORPHAN_WATCHDOG_CLAIMED.store(false, Ordering::SeqCst);
}

/// Spawn the supervised orphan-position watchdog. The supervisor catches a
/// panicked/exited inner loop and respawns it after a backoff, so the daily
/// compliance gate can never silently disappear.
///
/// `dry_run` only shapes the Telegram wording — this runner is alert-only by
/// construction (no order/cancel call exists on any path; auto-exit is a
/// future Phase-1 change, out of scope until the sandbox window ends).
// Pure decision logic is covered by `ist_date_from_utc` tests + the
// trading-crate `evaluate_orphan_positions` / clock-helper tests; source-scan
// wiring is pinned by `crates/app/tests/orphan_position_watchdog_wiring_guard.rs`.
// TEST-EXEMPT: live-token + REST + tokio supervisor wiring (no pure logic here).
pub fn spawn_supervised_orphan_position_watchdog(
    auth: WatchdogAuth,
    notifier: Arc<NotificationService>,
    calendar: Arc<TradingCalendar>,
    rest_api_base_url: String,
    dry_run: bool,
) -> tokio::task::JoinHandle<()> {
    if !claim_orphan_watchdog_once() {
        info!(
            "orphan watchdog already spawned by another call site — skipping \
             duplicate spawn (once-guard)"
        );
        return tokio::spawn(async {});
    }
    tokio::spawn(async move {
        loop {
            let inner = tokio::spawn(orphan_watchdog_loop(
                auth.clone(),
                Arc::clone(&notifier),
                Arc::clone(&calendar),
                rest_api_base_url.clone(),
                dry_run,
            ));
            match inner.await {
                // The inner loop never returns normally; a clean return means
                // it broke out unexpectedly — respawn it.
                Ok(()) => {
                    error!(
                        code = ErrorCode::FeedSupervisor01Respawned.code_str(),
                        source = "orphan_watchdog_exited",
                        "orphan watchdog loop exited unexpectedly — respawning \
                         the daily open-position safety gate"
                    );
                }
                Err(join_err) if join_err.is_panic() => {
                    error!(
                        code = ErrorCode::FeedSupervisor01Respawned.code_str(),
                        source = "orphan_watchdog_panicked",
                        "orphan watchdog loop PANICKED — respawning the daily \
                         open-position safety gate"
                    );
                }
                // Cancelled (graceful shutdown) — stop supervising.
                Err(_) => break,
            }
            metrics::counter!("tv_orphan_position_watchdog_respawns_total").increment(1);
            tokio::time::sleep(Duration::from_secs(ORPHAN_WATCHDOG_RESPAWN_BACKOFF_SECS)).await;
        }
    })
}

/// The check and close times of one IST day: a Muhurat day follows its own
/// session end, every other day the regular schedule. The one source for both
/// the sleep below and the clock times in the page.
fn position_check_times(calendar: &TradingCalendar, day: NaiveDate) -> PositionCheckTimes {
    calendar
        .muhurat_session_secs(day)
        .map_or_else(PositionCheckTimes::regular, |(_start, end)| {
            PositionCheckTimes::special_session(end)
        })
}

/// Computes sleep duration until the next orphan-position compliance check:
/// `muhurat_end - 5m` on configured Diwali Muhurat trading days, and the
/// regular pre-close target (`ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST`) on
/// regular days. Pure and O(1).
fn sleep_duration_until_orphan_watchdog_for_calendar(
    calendar: &TradingCalendar,
    now_utc_secs: i64,
) -> Duration {
    let ist_secs = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let secs_of_day = u32::try_from(ist_secs.rem_euclid(i64::from(SECONDS_PER_DAY))).unwrap_or(0);
    let today_ist = ist_date_from_utc(now_utc_secs);
    let until_midnight = SECONDS_PER_DAY.saturating_sub(secs_of_day);

    // 1. If TODAY is a Muhurat day, today has ONLY the Muhurat target
    //    (never fall through to today's regular 15:40 target after firing at
    //    15:35 on an early Muhurat like 2026-11-08 14:05-15:40, Wave-28 W27-1).
    if calendar.muhurat_session_secs(today_ist).is_some() {
        let target = position_check_times(calendar, today_ist).check_secs();
        if secs_of_day <= target {
            return Duration::from_secs(u64::from(target - secs_of_day));
        }
        // Past today's Muhurat target: advance to tomorrow's target.
        let tomorrow_target = today_ist
            .succ_opt()
            .map_or(ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST, |d| {
                position_check_times(calendar, d).check_secs()
            });
        return Duration::from_secs(u64::from(until_midnight.saturating_add(tomorrow_target)));
    }

    // 2. If TODAY is a regular trading day and today's target is still ahead,
    //    never skip today's check just because tomorrow is a Muhurat day.
    if calendar.is_trading_day(today_ist) && secs_of_day <= ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST {
        return Duration::from_secs(u64::from(
            ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST - secs_of_day,
        ));
    }

    // 3. Past today's regular target (or today is a weekend/holiday): check if
    //    tomorrow is a Muhurat day before falling back to regular cadence.
    if let Some(tomorrow) = today_ist.succ_opt()
        && calendar.muhurat_session_secs(tomorrow).is_some()
    {
        let target = position_check_times(calendar, tomorrow).check_secs();
        return Duration::from_secs(u64::from(until_midnight.saturating_add(target)));
    }
    sleep_duration_until_orphan_watchdog(now_utc_secs)
}

/// The perpetual daily loop. Never panics, never `unwrap`s — every fault
/// path logs + (where operator-actionable) pages, then continues.
async fn orphan_watchdog_loop(
    auth: WatchdogAuth,
    notifier: Arc<NotificationService>,
    calendar: Arc<TradingCalendar>,
    rest_api_base_url: String,
    dry_run: bool,
) {
    // Build the HTTP client once, outside the loop (the per-fire
    // `OrderApiClient` shares it via reqwest's internal Arc — no per-fire
    // TLS/resolver init, the HTTP-CLIENT-01 lesson).
    // A failed build is reported by the builder and tried again at each fire.
    let mut http = build_positions_http_client().ok();

    loop {
        let sleep_dur = sleep_duration_until_orphan_watchdog_for_calendar(
            &calendar,
            chrono::Utc::now().timestamp(),
        );
        info!(
            secs_until = sleep_dur.as_secs(),
            "orphan watchdog: sleeping until next pre-close open-position check"
        );
        tokio::time::sleep(sleep_dur).await;

        let today_ist = ist_date_from_utc(chrono::Utc::now().timestamp());
        if calendar.is_trading_day(today_ist) || calendar.muhurat_session_secs(today_ist).is_some()
        {
            let times = position_check_times(&calendar, today_ist);
            // Resolve the Dhan session at fire time. `Static` behaves
            // exactly as the pre-2026-07-14 signature; `GlobalAtFireTime`
            // prefers the live lane-owned manager and falls back to the
            // global OnceLock (see `resolve_watchdog_session` — the reads
            // deliberately live in THIS module, not main.rs).
            match resolve_watchdog_session(&auth) {
                Some((token_handle, client_id)) => {
                    if http.is_none() {
                        http = build_positions_http_client().ok();
                    }
                    if let Some(client) = http.clone() {
                        let api = OrderApiClient::new(client, rest_api_base_url.clone(), client_id);
                        run_orphan_check_once(&api, &token_handle, &notifier, dry_run, times).await;
                    } else {
                        page_positions_unreadable(&notifier, NO_HTTP_CLIENT_REASON, times);
                    }
                }
                None => {
                    // Degraded arm (fire-time, no broker session at all —
                    // fully-dhan-less boot, or the Dhan REST stack parked /
                    // still pre-Phase-2). NEVER a clean signal (audit Rule
                    // 11) — mirrors the existing no-token degraded arm's
                    // un-coded Custom-Critical style.
                    error!(
                        code = ErrorCode::OrphanPosition01Detected.code_str(),
                        source = "no_broker_session",
                        check_ist = %times.check_clock(),
                        close_ist = %times.close_clock(),
                        "orphan watchdog: no broker session at check time — the \
                         orphan-position check could NOT run (no live-lane or \
                         global token manager registered); operator must check \
                         Dhan manually before the close (degraded — NOT \
                         reported as flat)"
                    );
                    notifier.notify(NotificationEvent::Custom {
                        message: degraded_no_session_message(times),
                    });
                    metrics::counter!("tv_orphan_position_watchdog_fetch_failures_total")
                        .increment(1);
                }
            }
        } else {
            info!(
                date = %today_ist,
                "orphan watchdog: non-trading day — skipping the open-position check"
            );
        }

        // Floor-sleep past the check minute before recomputing the next
        // boundary — closes the busy-loop (clock helper returns 0 at the check second).
        tokio::time::sleep(Duration::from_secs(ORPHAN_WATCHDOG_POST_RUN_FLOOR_SECS)).await;
    }
}

/// The degraded arm of a check that could not read the positions: one coded
/// line, one page, one count. NEVER a clean signal (audit Rule 11).
/// `safe_reason` must already be redacted.
fn page_positions_unreadable(
    notifier: &Arc<NotificationService>,
    safe_reason: &str,
    times: PositionCheckTimes,
) {
    error!(
        code = ErrorCode::OrphanPosition01Detected.code_str(),
        source = "positions_fetch_failed",
        reason = %safe_reason,
        check_ist = %times.check_clock(),
        close_ist = %times.close_clock(),
        "orphan watchdog: get_positions FAILED — operator must verify open \
         positions manually before the close (degraded — NOT reported as flat)"
    );
    notifier.notify(NotificationEvent::Custom {
        message: degraded_fetch_failed_message(safe_reason, times),
    });
    metrics::counter!("tv_orphan_position_watchdog_fetch_failures_total").increment(1);
}

/// One daily compliance check. Alert-only (dry-run/sandbox). Never
/// reports "clean" on a token/fetch failure (false-OK avoidance).
async fn run_orphan_check_once(
    api: &OrderApiClient,
    token_handle: &TokenHandle,
    notifier: &Arc<NotificationService>,
    dry_run: bool,
    times: PositionCheckTimes,
) {
    metrics::counter!("tv_orphan_position_watchdog_runs_total").increment(1);

    // Expose the JWT once, in a short-lived block; never logged.
    let token = {
        let guard = token_handle.load();
        match guard.as_ref() {
            Some(state) => Zeroizing::new(state.access_token().expose_secret().to_string()),
            None => {
                error!(
                    code = ErrorCode::OrphanPosition01Detected.code_str(),
                    source = "no_session_token",
                    check_ist = %times.check_clock(),
                    close_ist = %times.close_clock(),
                    "orphan watchdog: no active session token at check time — cannot \
                     verify open positions; operator must check Dhan manually before \
                     the close (degraded — NOT reported as flat)"
                );
                notifier.notify(NotificationEvent::Custom {
                    message: degraded_no_token_message(times),
                });
                metrics::counter!("tv_orphan_position_watchdog_fetch_failures_total").increment(1);
                return;
            }
        }
    };

    let positions = match fetch_positions_with_retry(api, &token).await {
        Ok(positions) => positions,
        Err(safe_reason) => {
            page_positions_unreadable(notifier, &safe_reason, times);
            return;
        }
    };

    match evaluate_orphan_positions(&positions) {
        OrphanPositionVerdict::NoOrphans => {
            info!(
                check_ist = %times.check_clock(),
                "orphan watchdog: account flat — no open positions"
            );
            notifier.notify(NotificationEvent::OrphanPositionsClean { times });
        }
        OrphanPositionVerdict::OrphansDetected {
            count,
            total_abs_net_qty,
            orphans,
        } => {
            let sample_symbols: Vec<String> = orphans
                .iter()
                .take(ORPHAN_WATCHDOG_MAX_SAMPLE_SYMBOLS)
                .map(position_for_page)
                .collect();
            let logged = positions_for_log(&orphans);
            error!(
                code = ErrorCode::OrphanPosition01Detected.code_str(),
                count,
                total_abs_net_qty,
                positions = ?logged,
                positions_not_listed = orphans.len().saturating_sub(logged.len()),
                check_ist = %times.check_clock(),
                close_ist = %times.close_clock(),
                "orphan watchdog: OPEN positions detected — operator must exit \
                 before the close"
            );
            notifier.notify(NotificationEvent::OrphanPositionDetected {
                count,
                total_abs_net_qty,
                sample_symbols,
                dry_run,
                times,
            });
        }
    }
}

/// `get_positions` with one retry on a transient error. The Dhan error body
/// is redacted via `capture_rest_error_body` before it is ever surfaced.
async fn fetch_positions_with_retry(
    api: &OrderApiClient,
    token: &str,
) -> Result<Vec<tickvault_trading::oms::types::DhanPositionResponse>, String> {
    match api.get_positions(token).await {
        Ok(positions) => return Ok(positions),
        Err(err) => {
            let safe = capture_rest_error_body(&err.to_string()).to_string();
            warn!(
                reason = %safe,
                "orphan watchdog: get_positions failed — retrying once"
            );
        }
    }
    tokio::time::sleep(Duration::from_secs(ORPHAN_WATCHDOG_FETCH_RETRY_DELAY_SECS)).await;
    api.get_positions(token)
        .await
        .map_err(|err| capture_rest_error_body(&err.to_string()).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ist_date_from_utc_at_utc_midnight_is_same_day_ist() {
        // UTC 1970-01-01 00:00:00 → IST 05:30 same day.
        assert_eq!(
            ist_date_from_utc(0),
            NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid date")
        );
    }

    #[test]
    fn test_ist_date_from_utc_late_utc_rolls_to_next_ist_day() {
        // UTC 2026-06-12 20:00:00 → IST 2026-06-13 01:30 → next day.
        let utc = DateTime::parse_from_rfc3339("2026-06-12T20:00:00Z")
            .expect("parse")
            .timestamp();
        assert_eq!(
            ist_date_from_utc(utc),
            NaiveDate::from_ymd_opt(2026, 6, 13).expect("valid date")
        );
    }

    #[test]
    fn test_ist_date_from_utc_before_ist_midnight_same_utc_day() {
        // UTC 2026-06-12 10:00:00 → IST 2026-06-12 15:30 → same day.
        let utc = DateTime::parse_from_rfc3339("2026-06-12T10:00:00Z")
            .expect("parse")
            .timestamp();
        assert_eq!(
            ist_date_from_utc(utc),
            NaiveDate::from_ymd_opt(2026, 6, 12).expect("valid date")
        );
    }

    #[test]
    fn test_floor_sleep_exceeds_boundary_zero_window() {
        // The post-run floor MUST be > 1s so we advance past the 1-second
        // window where the clock helper returns 0 at exactly the check second.
        assert!(ORPHAN_WATCHDOG_POST_RUN_FLOOR_SECS > 1);
    }

    #[test]
    fn test_orphan_watchdog_claim_once_guard() {
        // Single test owns the guard (no parallel-test race): claim wins
        // once, the second claim is refused, and the test-only reset re-arms.
        reset_orphan_watchdog_claim();
        assert!(claim_orphan_watchdog_once(), "first claim must win");
        assert!(
            !claim_orphan_watchdog_once(),
            "second claim must be refused (once-guard)"
        );
        reset_orphan_watchdog_claim();
        assert!(claim_orphan_watchdog_once(), "claim must win after reset");
        reset_orphan_watchdog_claim();
    }

    #[test]
    fn test_watchdog_auth_enum_arms_construct() {
        // Compile-path pin: both arms are constructible and Clone — the
        // supervisor respawn loop clones the auth per inner spawn.
        let handle: TokenHandle = Arc::new(arc_swap::ArcSwap::new(Arc::new(None)));
        let static_arm = WatchdogAuth::Static {
            token_handle: handle,
            client_id: "test-client-id".to_string(),
        };
        let global_arm = WatchdogAuth::GlobalAtFireTime {
            feed_runtime: Arc::new(FeedRuntimeState::default()),
        };
        match static_arm.clone() {
            WatchdogAuth::Static { client_id, .. } => assert_eq!(client_id, "test-client-id"),
            WatchdogAuth::GlobalAtFireTime { .. } => panic!("expected Static arm"),
        }
        assert!(matches!(
            global_arm.clone(),
            WatchdogAuth::GlobalAtFireTime { .. }
        ));
    }

    #[test]
    fn test_prefer_live_session_prefers_live_when_both_present() {
        // The live lane-owned manager MUST win over the boot-time global
        // OnceLock (the D2c staleness class: the OnceLock pins the dead
        // boot manager forever after a runtime lane stop→re-start).
        assert_eq!(
            prefer_live_session(Some("live"), Some("global")),
            Some("live")
        );
    }

    #[test]
    fn test_prefer_live_session_falls_back_to_global_when_live_absent() {
        // Boot-OFF / Groww-only / pre-start: no live lane manager — the
        // global OnceLock (registered by the Dhan REST stack's Phase 2)
        // is the fallback.
        assert_eq!(prefer_live_session(None, Some("global")), Some("global"));
    }

    #[test]
    fn test_prefer_live_session_none_when_both_absent() {
        // Fully-dhan-less shape: no session anywhere — the caller must
        // fire the degraded arm (never a clean signal).
        assert_eq!(prefer_live_session::<&str>(None, None), None);
    }

    #[test]
    fn test_resolve_watchdog_session_static_arm_returns_boot_handles() {
        // `Static` must be byte-identical to the pre-2026-07-14 behaviour:
        // the boot-time handle + client id come back unchanged.
        let handle: TokenHandle = Arc::new(arc_swap::ArcSwap::new(Arc::new(None)));
        let auth = WatchdogAuth::Static {
            token_handle: handle,
            client_id: "static-client-id".to_string(),
        };
        let (_token_handle, client_id) =
            resolve_watchdog_session(&auth).expect("Static arm always resolves");
        assert_eq!(client_id, "static-client-id");
    }

    #[test]
    fn test_resolve_watchdog_session_global_arm_none_when_no_managers() {
        // Mirror of main.rs's `gauge_token_headroom_falls_back_to_global_...`
        // test: in this test binary the global OnceLock is never set and a
        // fresh FeedRuntimeState has no live manager, so resolution is None
        // (the degraded-arm trigger). Precondition asserted so a future
        // test that installs the global fails HERE with a clear message.
        let feed_runtime = Arc::new(FeedRuntimeState::default());
        assert!(
            feed_runtime.live_token_manager().is_none(),
            "fresh FeedRuntimeState must carry no live lane manager"
        );
        assert!(
            global_token_manager().is_none(),
            "precondition: the global TokenManager OnceLock must be unset in \
             this test binary (no lib test installs it)"
        );
        let auth = WatchdogAuth::GlobalAtFireTime { feed_runtime };
        assert!(
            resolve_watchdog_session(&auth).is_none(),
            "no live + no global manager must resolve to None (degraded arm)"
        );
    }

    #[test]
    fn test_degraded_no_session_message_wording() {
        // Operator-facing wording pin (10 Telegram commandments): severity
        // emoji, plain English, the manual action, the close.
        let msg = degraded_no_session_message(PositionCheckTimes::regular());
        assert!(msg.starts_with("🆘"), "severity emoji must lead: {msg}");
        assert!(
            msg.contains("could NOT run — no broker session exists"),
            "must say the check could not run: {msg}"
        );
        assert!(
            msg.contains("Check your Dhan app by hand now. Act before 3:45 PM IST"),
            "must carry the manual action + deadline: {msg}"
        );
    }

    #[test]
    fn test_degraded_no_token_message_wording() {
        let msg = degraded_no_token_message(PositionCheckTimes::regular());
        assert!(msg.starts_with("🆘"), "severity emoji must lead: {msg}");
        assert!(
            msg.contains("SKIPPED — no active session token"),
            "must say why the check was skipped: {msg}"
        );
        assert!(
            msg.contains("Act before 3:45 PM IST"),
            "must carry the deadline: {msg}"
        );
    }

    #[test]
    fn test_degraded_fetch_failed_message_embeds_redacted_reason() {
        let msg = degraded_fetch_failed_message("timeout after 30s", PositionCheckTimes::regular());
        assert!(msg.starts_with("🆘"), "severity emoji must lead: {msg}");
        assert!(
            msg.contains("FAILED (timeout after 30s)"),
            "must embed the redacted reason: {msg}"
        );
        assert!(
            msg.contains("check Dhan by hand now. Act before 3:45 PM IST"),
            "must carry the manual action + deadline: {msg}"
        );
    }

    /// Regression (2026-12-24): a gateway's HTML error page went into the
    /// page unescaped; Telegram refused the message and it was never seen.
    #[test]
    fn test_regression_degraded_fetch_failed_message_escapes_an_html_error_body() {
        let msg = degraded_fetch_failed_message(
            "dhan API error: 502 <html><title>502 Bad Gateway</title> a&b",
            PositionCheckTimes::regular(),
        );
        assert!(!msg.contains('<') && !msg.contains('>'), "{msg}");
        assert!(msg.contains("502 &lt;html&gt;&lt;title&gt;"), "{msg}");
        assert!(msg.contains("a&amp;b"), "{msg}");
    }

    fn open_position(i: i64, net_qty: i64) -> OrphanPositionInfo {
        OrphanPositionInfo {
            security_id: 49_000 + i,
            exchange_segment: "NSE_FNO".to_string(),
            trading_symbol: format!("NIFTY-Jun2026-{}-CE", 28_000 + i),
            product_type: "INTRADAY".to_string(),
            net_qty,
            buy_qty: net_qty.max(0),
            sell_qty: net_qty.min(0).saturating_abs(),
            realized_profit: -1.5,
            unrealized_profit: 12.25,
        }
    }

    /// Regression (2026-12-24): with eight positions open the page named five
    /// with no quantity and the other three were written nowhere.
    #[test]
    fn test_regression_every_open_position_is_named_in_the_log() {
        let open: Vec<OrphanPositionInfo> = (0..8).map(|i| open_position(i, 75)).collect();
        let logged = positions_for_log(&open);
        assert_eq!(logged.len(), 8);
        for (p, line) in open.iter().zip(&logged) {
            assert!(line.contains(&p.trading_symbol), "{line}");
        }
        assert_eq!(
            logged[7],
            "NIFTY-Jun2026-28007-CE id=49007 NSE_FNO INTRADAY net=75 \
             realized=-1.50 unrealized=12.25"
        );
        assert_eq!(
            position_for_page(&open[0]),
            "NIFTY-Jun2026-28000-CE (75 bought)"
        );
        assert_eq!(
            position_for_page(&open_position(1, -150)),
            "NIFTY-Jun2026-28001-CE (150 sold)"
        );
        let many: Vec<OrphanPositionInfo> = (0..130).map(|i| open_position(i, 1)).collect();
        assert_eq!(
            positions_for_log(&many).len(),
            ORPHAN_WATCHDOG_MAX_LOGGED_POSITIONS
        );
    }

    /// Regression (2026-12-24): the positions client followed redirects, and
    /// reqwest keeps custom headers on a cross-host hop, so the `access-token`
    /// header would have gone to the redirect target. The client must hand the
    /// 302 back and never contact the target.
    #[tokio::test]
    async fn test_regression_build_positions_http_client_never_follows_a_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind target");
        let target_port = target.local_addr().expect("target addr").port();
        let broker = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind broker");
        let broker_port = broker.local_addr().expect("broker addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = broker.accept().await.expect("accept");
            let mut buf = [0u8; 2_048];
            let _read = sock.read(&mut buf).await.expect("read");
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/x\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            sock.write_all(reply.as_bytes()).await.expect("write");
        });
        let client = build_positions_http_client().expect("client builds");
        let status = client
            .get(format!("http://127.0.0.1:{broker_port}/positions"))
            .header("access-token", "secret")
            .send()
            .await
            .expect("the 302 itself is the answer")
            .status();
        assert_eq!(status.as_u16(), 302);
        server.await.expect("server");
        let contacted = tokio::time::timeout(Duration::from_millis(200), target.accept()).await;
        assert!(
            contacted.is_err(),
            "the redirect target must not be contacted"
        );
    }

    #[test]
    fn test_wave27_orphan_watchdog_muhurat_sleep_target() {
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");
        // At 19:00:00 IST on Muhurat evening (close 19:15 => target 19:10 IST), wait is 600s.
        let now_utc = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
            .unwrap()
            .and_hms_opt(19, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS);
        assert_eq!(
            sleep_duration_until_orphan_watchdog_for_calendar(&cal, now_utc),
            Duration::from_secs(600)
        );
    }

    #[test]
    fn test_wave28_orphan_watchdog_muhurat_no_double_fire_and_weekday_preceding_muhurat() {
        let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![
                // Early Muhurat ending 15:40 -> target 15:35 IST (before regular 15:40)
                tickvault_common::config::MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Diwali Muhurat 2026".to_owned(),
                    session_start_ist: "14:05".to_owned(),
                    session_end_ist: "15:40".to_owned(),
                },
                // Weekday Muhurat on Tuesday 2026-11-10
                tickvault_common::config::MuhuratTradingEntry {
                    date: "2026-11-10".to_owned(),
                    name: "Weekday Muhurat".to_owned(),
                    session_start_ist: "18:15".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");

        // 1) At 15:36 IST on 2026-11-08 (after Muhurat target 15:35): must sleep
        //    until tomorrow's regular target (NOT double-fire today!).
        let after_muhurat_utc = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
            .unwrap()
            .and_hms_opt(15, 36, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS);
        let sleep_after =
            sleep_duration_until_orphan_watchdog_for_calendar(&cal, after_muhurat_utc);
        let expected_to_tomorrow = u64::from(
            SECONDS_PER_DAY - (15 * 3600 + 36 * 60) + ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST,
        );
        assert_eq!(sleep_after, Duration::from_secs(expected_to_tomorrow));

        // 2) At 10:00 IST on Monday 2026-11-09 (regular trading day right before
        //    weekday Muhurat 2026-11-10): must target TODAY's regular 15:40 check!
        let monday_10am_utc = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS);
        let sleep_monday = sleep_duration_until_orphan_watchdog_for_calendar(&cal, monday_10am_utc);
        let expected_today = u64::from(ORPHAN_POSITION_WATCHDOG_TIME_SECS_IST - (10 * 3600));
        assert_eq!(sleep_monday, Duration::from_secs(expected_today));

        // 3) Regression (page sent at 3:40 PM saying "3:25 PM ... before the
        //    3:30 PM close"): on each kind of day, from 10:00 IST, the second
        //    the loop wakes at is the clock time every page prints, and the
        //    deadline it prints is that day's close, 5 minutes later.
        for (day, at, close) in [
            (8, "3:35 PM", "3:40 PM"),
            (9, "3:40 PM", "3:45 PM"),
            (10, "7:10 PM", "7:15 PM"),
        ] {
            let date = chrono::NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
            let ten_am = date.and_hms_opt(10, 0, 0).unwrap();
            let now_utc = ten_am.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS);
            let wake = ten_am + sleep_duration_until_orphan_watchdog_for_calendar(&cal, now_utc);
            assert_eq!(wake.format("%-I:%M %p").to_string(), at, "day {day}");

            let times = position_check_times(&cal, date);
            for msg in [
                degraded_no_session_message(times),
                degraded_no_token_message(times),
                degraded_fetch_failed_message("timeout", times),
                NotificationEvent::OrphanPositionDetected {
                    count: 1,
                    total_abs_net_qty: 50,
                    sample_symbols: Vec::new(),
                    dry_run: true,
                    times,
                }
                .to_message(),
            ] {
                assert!(msg.contains(&format!("{at} IST")), "day {day}: {msg}");
                assert!(
                    msg.contains(&format!("before {close} IST")),
                    "day {day}: {msg}"
                );
                assert!(!msg.contains("3:25"), "day {day}: {msg}");
            }
            let flat = NotificationEvent::OrphanPositionsClean { times }.to_message();
            assert!(flat.contains(&format!("{at} IST")), "day {day}: {flat}");
        }
    }
}
