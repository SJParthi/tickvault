//! WebSocket connection for Dhan live order updates.
//!
//! Connects to `wss://api-order-update.dhan.co`, sends a login message,
//! then receives JSON order updates and broadcasts them via `broadcast::Sender`.
//!
//! # Protocol
//! - JSON-based (NOT binary like the market feed)
//! - Login message: `{"LoginReq": {"MsgCode": 42, "ClientId": "...", "Token": "..."}, "UserType": "SELF"}`
//! - Order updates arrive automatically after login (no subscription needed)
//!
//! # Performance
//! Cold path — orders are infrequent (~1-100/day). Allocations are acceptable here.

use std::sync::Arc;
use std::time::Duration;

use super::connection::DIAL_TIMEOUT;
use super::ws_dial::{DialedWs, dial_ws_tls_with_keepalive};
use futures_util::{SinkExt, StreamExt};
use secrecy::ExposeSecret;
use tokio::sync::broadcast;
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, error, info, warn};

use chrono::Utc;

use tickvault_common::constants::{
    ORDER_UPDATE_AUTH_TIMEOUT_SECS, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS,
    ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS, ORDER_UPDATE_READ_TIMEOUT_SECS,
    ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS, ORDER_UPDATE_RECONNECT_MAX_DELAY_MS,
};
use tickvault_common::order_types::OrderUpdate;
use tickvault_common::trading_calendar::{TradingCalendar, ist_offset};
use tickvault_storage::ws_frame_spill::{AppendOutcome, WsFrameSpill, WsType};

use crate::auth::TokenHandle;
use crate::parser::order_update::{
    ORDER_UPDATE_MAX_FRAME_BYTES, OrderUpdateParseError, build_order_update_login,
    parse_order_update, unreadable_order_frame_type,
};

/// PR-E: poll cadence (secs) while the Dhan feed is disabled at runtime — the
/// order-update WS idles, re-checking the enable flag at this interval.
const ORDER_UPDATE_FEED_DISABLE_POLL_SECS: u64 = 2;

/// 2026-07-06 RC1: consecutive in-market connect/read failures before the ONE
/// \[HIGH\] `OrderUpdateDisconnected` Telegram fires per outage episode
/// (edge-triggered per audit-findings Rule 4; market-hours-aware per Rule 3).
/// With the 0ms/0ms/500ms backoff ladder the page lands ~1s into a genuine
/// outage.
const ORDER_UPDATE_OUTAGE_PAGE_FAILURE_THRESHOLD: u32 = 3;

/// 2026-07-06 RC2: a reconnect counts as a REAL recovery only after the socket
/// survives this long. TIME-survival, NOT first-frame gating: the order-update
/// stream is legitimately silent for hours on idle days (watchdog threshold
/// history 660s -> 1800s -> 14400s), so a frame gate would never fire. 60s is
/// far beyond the observed die-after-login window (~10ms, 2026-07-06 incident)
/// and far below `WATCHDOG_THRESHOLD_ORDER_UPDATE_SECS`.
const ORDER_UPDATE_RECONNECT_STABILITY_SECS: u64 = 60;

/// Largest message (and frame) the order-update socket accepts (audit J4,
/// 2026-10-26). A Dhan order update is one JSON object; the documented sample
/// in `docs/dhan-ref/10-live-order-update-websocket.md` is 1,448 bytes, so
/// 64 KiB is about 45x headroom. tungstenite's default is a 64 MiB message
/// and a 16 MiB frame, which let a hostile or MITM'd endpoint make us buffer
/// 64 MiB before the JSON parser ran. Over-cap input is refused by the
/// library as a read error, which ends this connection and takes the normal
/// reconnect path.
const ORDER_UPDATE_MAX_MESSAGE_BYTES: usize = 64 * 1024;

// The socket refuses first, so the parser's own cap is only the backstop and
// a refusal is counted in `unreadable_frames::note_oversize_read_error`.
const _: () = assert!(ORDER_UPDATE_MAX_MESSAGE_BYTES <= ORDER_UPDATE_MAX_FRAME_BYTES);

/// Read buffer of the order-update socket: one typical message fits many
/// times over.
const ORDER_UPDATE_READ_BUFFER_BYTES: usize = 16 * 1024;

/// Write buffer: the login message and pongs are a few hundred bytes.
const ORDER_UPDATE_WRITE_BUFFER_BYTES: usize = 4 * 1024;

/// Bound on queued outgoing bytes (tungstenite's default is unbounded). Must
/// exceed [`ORDER_UPDATE_WRITE_BUFFER_BYTES`] by at least one message.
const ORDER_UPDATE_MAX_WRITE_BUFFER_BYTES: usize = 64 * 1024;

// The library requires the write ceiling to sit above the write buffer.
const _: () = assert!(ORDER_UPDATE_MAX_WRITE_BUFFER_BYTES > ORDER_UPDATE_WRITE_BUFFER_BYTES);

/// The explicit WebSocket configuration of the order-update socket. Every
/// field this product cares about is set, never inherited; message and frame
/// caps are equal so fragments cannot add up past the frame cap. Cold path,
/// once per connect.
fn order_update_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(ORDER_UPDATE_READ_BUFFER_BYTES)
        .write_buffer_size(ORDER_UPDATE_WRITE_BUFFER_BYTES)
        .max_write_buffer_size(ORDER_UPDATE_MAX_WRITE_BUFFER_BYTES)
        .max_message_size(Some(ORDER_UPDATE_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(ORDER_UPDATE_MAX_MESSAGE_BYTES))
        .accept_unmasked_frames(false)
}
use crate::websocket::activity_watchdog::{
    WATCHDOG_THRESHOLD_ORDER_UPDATE_SECS, build_heartbeat_gauge, note_activity,
};
use crate::websocket::tls::build_websocket_tls_connector;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "order_update_connection/idle_probe.rs"]
mod idle_probe;
use idle_probe::{IdleProbe, SessionWatchdog};
#[path = "order_update_connection/outage.rs"]
mod outage;
#[path = "order_update_connection/unreadable_frames.rs"]
mod unreadable_frames;
use outage::{ConnectRow, OrderOutage};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Runs the order update WebSocket connection lifecycle.
///
/// Connects, logs in, reads order updates, and broadcasts them.
/// Reconnects with exponential backoff on failure.
///
/// # Arguments
/// * `order_update_url` — Dhan order update WebSocket URL.
/// * `client_id` — Dhan client identifier.
/// * `token_handle` — Atomic token handle for O(1) reads.
/// * `order_sender` — Broadcast channel for order updates.
///
/// Runs until the task is aborted or reconnection attempts are exhausted.
#[allow(clippy::too_many_arguments)] // APPROVED: STAGE-C + O2 authenticated signal + 2026-04-21 reconnect notifier
pub async fn run_order_update_connection(
    order_update_url: String,
    client_id: String,
    token_handle: TokenHandle,
    order_sender: broadcast::Sender<OrderUpdate>,
    calendar: Arc<TradingCalendar>,
    wal_spill: Option<Arc<WsFrameSpill>>,
    authenticated_signal: Option<Arc<tokio::sync::Notify>>,
    authenticated_latch: Option<Arc<std::sync::atomic::AtomicBool>>,
    notifier: Option<Arc<crate::notification::NotificationService>>,
    ws_audit_tx: Option<
        tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
    // PR-E (2026-06-21): shared runtime Dhan feed-enable flag. `None` = always-on.
    // When `Some` and `false`, the loop does not (re)connect — it idles, polling
    // the flag — so disabling Dhan from the webpage also stops the order-update WS.
    dhan_feed_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    let mut consecutive_failures: u32 = 0;
    // 2026-07-06 RC1: once-per-outage-episode latch for the [HIGH]
    // OrderUpdateDisconnected page (audit-findings Rule 4 — edge-triggered).
    // Re-armed ONLY by a real recovery (a reconnect surviving the stability
    // window), the WS-GAP-04 post-close sleep, or a PR-E Dhan re-enable.
    let mut outage_paged: bool = false;
    // One `disconnected` row per outage and the seconds it lasted.
    let mut outage = OrderOutage::default();
    let m_reconnections = metrics::counter!("tv_order_update_reconnections_total");

    info!("order update WebSocket starting");

    // Off-hours boot gate: Dhan's `api-order-update.dhan.co` TCP-RSTs idle
    // sockets outside market hours. If we open a socket at 06:00 IST the
    // server resets it within seconds, and the reconnect loop flaps until
    // 09:00 IST. Defer the first connect until market open to eliminate
    // the flap (Parthiban directive, 2026-04-24).
    crate::websocket::market_hours_gate::defer_until_market_open_ist(
        "order_update",
        "run_order_update_connection",
    )
    .await;

    loop {
        // PR-E (2026-06-21): Dhan runtime on/off gate. When the operator disables
        // Dhan, do not (re)connect the order-update WS — idle here, polling the
        // flag every 2s, until Dhan is re-enabled. A currently-open socket is left
        // to close on its next natural disconnect; in the only phase where Dhan
        // disable is permitted (no orders live), this WS carries nothing.
        if let Some(flag) = dhan_feed_flag.as_ref()
            && !flag.load(std::sync::atomic::Ordering::Relaxed)
        {
            info!("PR-E: Dhan disabled — order-update WS dormant until re-enabled");
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_secs(
                    ORDER_UPDATE_FEED_DISABLE_POLL_SECS,
                ))
                .await;
            }
            info!("PR-E: Dhan re-enabled — order-update WS resuming");
            consecutive_failures = 0;
            outage_paged = false;
            outage = OrderOutage::default();
        }

        // Snapshot the failure count BEFORE the connect attempt. If the
        // attempt succeeds AND this counter is > 0, we may be recovering
        // from a streak of failures. 2026-07-06 RC2: the operator-facing
        // OrderUpdateReconnected Telegram fires from the stability arm
        // inside `connect_and_listen` ONLY after the new socket survives
        // the 60s stability window — a connect that dies ~10ms after login
        // must never read as "recovered" (the 2026-07-06 false-recovery
        // storm). The audit row waits for the same proof, or for the first
        // order frame (2026-12-24): see `outage::ConnectRow`.
        let failures_before_attempt = consecutive_failures;
        let mut stability_reached = false;

        let attempt_result = connect_and_listen(
            &order_update_url,
            &client_id,
            &token_handle,
            &order_sender,
            &calendar,
            wal_spill.as_ref(),
            authenticated_signal.as_ref(),
            authenticated_latch.as_ref(),
            notifier.as_ref(),
            failures_before_attempt,
            ws_audit_tx.as_ref(),
            &mut stability_reached,
            &mut outage,
        )
        .await;
        if stability_reached {
            // REAL recovery (survived the stability window): the outage
            // episode is over — re-arm the per-episode HIGH page latch
            // (Rule 4 falling edge) and reset the streak so the next error
            // starts a fresh episode.
            outage_paged = false;
            consecutive_failures = 0;
        }

        match attempt_result {
            Ok(()) => {
                // Clean disconnect — 2026-07-06 RC1 (hostile-review fix, same
                // day): a session that ended BEFORE the stability window is a
                // FAILURE regardless of delivery mode. Dhan's documented
                // auth-rejection path is a clean Close frame, so a dead-token
                // outage delivered as clean closes must reach the same
                // 3-failure HIGH page as the TCP-reset regime. Sessions that
                // survived ≥60s reset via the stability arm above.
                let within_hours = is_within_market_hours(&calendar);
                consecutive_failures =
                    streak_after_clean_close(consecutive_failures, stability_reached);
                if stability_reached {
                    info!(
                        "order update WebSocket disconnected cleanly after stable session — reconnecting"
                    );
                } else {
                    warn!(
                        consecutive_failures,
                        "order update WebSocket closed cleanly before the stability window — \
                         counted as a failure"
                    );
                }
                // 2026-06-12 (hostile-review fix): a clean server-initiated close
                // (the documented Dhan idle-RST case) returns Ok(()) — it is STILL
                // a disconnect and MUST be tracked, else a clean disconnect/reconnect
                // cycle is invisible in ws_event_audit. Kind mirrors in-market vs
                // off-hours; no transport error → source "clean close".
                let ou_clean_kind = outage.next_close_kind(within_hours);
                emit_order_update_ws_audit(
                    ws_audit_tx.as_ref(),
                    ou_clean_kind,
                    "clean close",
                    "order-update connection closed cleanly (server close / stream end)",
                    0,
                    consecutive_failures,
                );
                if !stability_reached {
                    // Same in-loop [HIGH] page decision as the error arm —
                    // without this, a pure clean-close outage regime would
                    // grow the streak but never page (the 2026-07-06
                    // hostile-review finding).
                    if should_page_outage(within_hours, consecutive_failures, outage_paged) {
                        outage_paged = true;
                        emit_in_market_outage_page(
                            notifier.as_ref(),
                            consecutive_failures,
                            "clean close",
                        );
                    }
                    // Off-hours parity with the error arm: after the same
                    // attempt budget, sleep until the next market open
                    // instead of flapping backoff-capped all night
                    // (WS-GAP-04). `error_is_read_timeout = false`: a clean
                    // close is not the expected off-hours idle timeout.
                    if decide_reconnect_action(false, within_hours, consecutive_failures)
                        == ReconnectAction::Exhausted
                    {
                        error!(
                            attempts = consecutive_failures,
                            code = tickvault_common::error_code::ErrorCode::WsGap04PostCloseSleep
                                .code_str(),
                            "WS-GAP-04 order update WebSocket exhausted reconnection attempts \
                             (clean-close flap) — sleeping until next market open"
                        );
                        order_update_post_close_sleep(
                            &calendar,
                            consecutive_failures,
                            notifier.as_ref(),
                            ws_audit_tx.as_ref(),
                        )
                        .await;
                        // The WS-GAP-04 sleep ends the outage episode —
                        // fresh streak + re-armed page latch.
                        consecutive_failures = 0;
                        outage_paged = false;
                        outage = OrderOutage::default();
                        continue;
                    }
                }
            }
            Err(err) => {
                let is_timeout = matches!(err, OrderUpdateConnectionError::ReadTimeout);
                let within_hours = is_within_market_hours(&calendar);
                let tentative_failures = consecutive_failures.saturating_add(1);

                // 2026-06-12: forensic disconnect row for EVERY order-update
                // disconnect/error (kind mirrors in-market vs off-hours, like
                // the main-feed choke point). No Dhan disconnect-code surface
                // here → dhan_code None; source from the transport-error string.
                // O(1) EXEMPT: begin — COLD PATH, once per disconnect cycle of
                // the order-update feed, never per order message.
                let ou_reason = err.to_string();
                let ou_kind = outage.next_close_kind(within_hours);
                let ou_source =
                    tickvault_common::disconnect_cause::classify_disconnect_cause(&ou_reason, None)
                        .label();
                emit_order_update_ws_audit(
                    ws_audit_tx.as_ref(),
                    ou_kind,
                    ou_source,
                    &ou_reason,
                    0,
                    tentative_failures,
                );

                match decide_reconnect_action(is_timeout, within_hours, tentative_failures) {
                    ReconnectAction::ResetAndReconnect => {
                        debug!(
                            "order update WebSocket idle timeout outside market hours — reconnecting"
                        );
                        consecutive_failures = 0;
                    }
                    ReconnectAction::Exhausted => {
                        consecutive_failures = tentative_failures;
                        // Wave 2 Item 6 (G1, WS-GAP-04) — instead of giving
                        // up (legacy `return`) outside market hours, sleep
                        // until the next NSE market open and resume the
                        // reconnect loop. Mirrors the main-feed +
                        // depth-20/200 sleep path. Order-Update has its own
                        // independent sleep clock per feed.
                        error!(
                            attempts = consecutive_failures,
                            code = tickvault_common::error_code::ErrorCode::WsGap04PostCloseSleep
                                .code_str(),
                            "WS-GAP-04 order update WebSocket exhausted reconnection attempts — \
                             sleeping until next market open"
                        );
                        order_update_post_close_sleep(
                            &calendar,
                            consecutive_failures,
                            notifier.as_ref(),
                            ws_audit_tx.as_ref(),
                        )
                        .await;
                        // Reset attempt counter so the post-sleep attempt
                        // starts fresh. 2026-07-06 RC1: the WS-GAP-04 sleep
                        // ends the outage episode — re-arm the page latch.
                        consecutive_failures = 0;
                        outage_paged = false;
                        outage = OrderOutage::default();
                        // Continue the reconnect loop after sleep.
                        continue;
                    }
                    ReconnectAction::IncrementAndRetry => {
                        consecutive_failures = tentative_failures;
                        // 2026-07-06 RC1: the REACHABLE [HIGH] disconnect page
                        // — in-loop, edge-triggered once per outage episode,
                        // market-hours-gated (audit-findings Rules 3+4). The
                        // old emit site at the main.rs spawn point was dead
                        // code: this function never returns (WS-GAP-04).
                        if should_page_outage(within_hours, consecutive_failures, outage_paged) {
                            outage_paged = true;
                            emit_in_market_outage_page(
                                notifier.as_ref(),
                                consecutive_failures,
                                ou_source,
                            );
                        }
                        // Parthiban directive (2026-04-21): always ERROR on
                        // 10-failure streak and WARN on every error,
                        // regardless of market hours. Full audit +
                        // Telegram visibility on every WS event.
                        if consecutive_failures.is_multiple_of(10) {
                            error!(
                                consecutive_failures,
                                code = tickvault_common::error_code::ErrorCode::WsGap10OrderUpdateOutage
                                    .code_str(),
                                reason = "threshold_streak",
                                "order update WebSocket reconnection threshold hit — still retrying"
                            );
                        } else {
                            warn!(
                                ?err,
                                attempt = consecutive_failures,
                                "order update WebSocket error — will reconnect"
                            );
                        }
                    }
                }
            }
        }

        // Exponential backoff: delay_ms = initial * 2^(failures-1), capped at max.
        m_reconnections.increment(1);
        let delay_ms = compute_reconnect_backoff_ms(consecutive_failures);
        debug!(delay_ms, "order update WebSocket reconnect backoff");
        time::sleep(Duration::from_millis(delay_ms)).await;
    }
}

// ---------------------------------------------------------------------------
// Internal
// ---------------------------------------------------------------------------

/// Stamp one order-update WebSocket lifecycle event to the `ws_event_audit`
/// table (if the audit channel is attached).
///
/// COLD PATH — fires at most once per disconnect/reconnect/sleep, NEVER per
/// order message. `WsType::OrderUpdate`, single connection (`connection_index`
/// 0, `pool_size` 1). No Dhan disconnect-code surface on this feed → `dhan_code`
/// is the none-sentinel. Non-blocking `try_send`: drop on full/closed so the
/// order-confirmation read loop is never stalled by the forensic side-record.
fn emit_order_update_ws_audit(
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
    event_kind: tickvault_common::ws_event_types::WsEventKind,
    source: &str,
    reason: &str,
    down_secs: u64,
    attempts: u32,
) {
    emit_order_update_ws_audit_ago(
        ws_audit_tx,
        Duration::ZERO,
        event_kind,
        source,
        reason,
        down_secs,
        attempts,
    );
}

/// [`emit_order_update_ws_audit`] for an event that happened `ago`.
fn emit_order_update_ws_audit_ago(
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
    ago: Duration,
    event_kind: tickvault_common::ws_event_types::WsEventKind,
    source: &str,
    reason: &str,
    down_secs: u64,
    attempts: u32,
) {
    let Some(tx) = ws_audit_tx else {
        return;
    };
    // O(1) EXEMPT: begin — COLD PATH, once per order-update lifecycle event,
    // never per order message; the owned-String row fields are off the hot path.
    let now_ist_nanos = chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or_default()
        .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
        .saturating_sub(i64::try_from(ago.as_nanos()).unwrap_or(0));
    let nanos_per_day: i64 = 86_400 * 1_000_000_000;
    let trading_date_ist_nanos =
        now_ist_nanos.saturating_sub(now_ist_nanos.rem_euclid(nanos_per_day));
    let row = tickvault_common::ws_event_types::WsEventAuditRow {
        event_ts_ist_nanos: now_ist_nanos,
        trading_date_ist_nanos,
        // Order-update WS is Dhan-only (Groww has no order feed in scope).
        feed: tickvault_common::feed::Feed::Dhan,
        ws_type: tickvault_common::ws_event_types::WsType::OrderUpdate,
        connection_index: 0,
        pool_size: 1,
        event_kind,
        source: source.to_string(),
        reason: reason.to_string(),
        dhan_code: tickvault_common::ws_event_types::WS_EVENT_NO_DHAN_CODE,
        down_secs: i64::try_from(down_secs).unwrap_or(i64::MAX),
        attempts: i64::from(attempts),
        market_hours: tickvault_common::market_hours::is_trading_or_mcx_session_now(),
        // The order-update socket changes no subscription (audit M8).
        subscription: tickvault_common::ws_event_types::WsSubscriptionDetail::NONE,
    };
    // O(1) EXEMPT: end
    // 2026-07-05: upgraded from debug! (silent-loss window — the operator found
    // ws_event_audit EMPTY with zero signal). Static reason label only — never
    // the dropped row, whose pre-redaction reason must never reach a log
    // (security review).
    if let Err(err) = tx.try_send(row) {
        let drop_reason = ws_audit_drop_reason(&err);
        error!(
            code = tickvault_common::error_code::ErrorCode::AuditWs01EventWriteFailed.code_str(),
            reason = drop_reason,
            "order-update ws_event_audit channel full/closed — row dropped (log+Telegram still fired)"
        );
        metrics::counter!("tv_ws_event_audit_dropped_total", "reason" => drop_reason).increment(1);
    }
}

/// Stamps the row of a proven come-back, dated `up_for` ago (its dial).
fn emit_connect_row(
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
    failures_before_attempt: u32,
    down_secs: u64,
    up_for: Duration,
) {
    // `Connected` is the boot-time connect or the one after a clean close of a
    // stable session; `Reconnected` ends a streak of failed attempts.
    let (event_kind, reason) = if failures_before_attempt > 0 {
        (
            tickvault_common::ws_event_types::WsEventKind::Reconnected,
            "order-update reconnected after failure streak",
        )
    } else {
        (
            tickvault_common::ws_event_types::WsEventKind::Connected,
            "order-update initial connect / clean-close reconnect",
        )
    };
    emit_order_update_ws_audit_ago(
        ws_audit_tx,
        up_for,
        event_kind,
        "n/a",
        reason,
        down_secs,
        failures_before_attempt,
    );
}

/// Maps a ws_event_audit channel `TrySendError` to its static drop-reason
/// label. Pure, no allocation. Relocated from the deleted main-feed
/// `connection.rs` in PR-C2 (2026-07-13) — the order-update WS (and the
/// Groww bridge's own copy) are the surviving AUDIT-WS-01 drop sites.
pub(crate) fn ws_audit_drop_reason(
    err: &tokio::sync::mpsc::error::TrySendError<tickvault_common::ws_event_types::WsEventAuditRow>,
) -> &'static str {
    match err {
        tokio::sync::mpsc::error::TrySendError::Full(_) => "full",
        tokio::sync::mpsc::error::TrySendError::Closed(_) => "closed",
    }
}

/// 2026-07-06 RC1: the once-per-episode \[HIGH\] in-market outage page —
/// coded `error!` (WS-GAP-10) + `[HIGH]` `OrderUpdateDisconnected` Telegram +
/// page counter. Shared by BOTH reconnect-loop arms: the transport-error arm
/// AND the sub-stability clean-close arm (hostile-review fix, same day —
/// Dhan's documented auth-rejection delivery is a clean Close frame, so the
/// page must be reachable from that arm too).
///
/// The Telegram and the page counter happen only when a notifier is attached.
/// The production spawn (`dhan_rest_stack`) passes none (Dhan noise lock), so
/// there the coded line is the only signal, and it says nobody was paged.
///
/// COLD PATH — at most once per outage episode (caller gates via
/// `should_page_outage` + the `outage_paged` latch).
fn emit_in_market_outage_page(
    notifier: Option<&Arc<crate::notification::NotificationService>>,
    consecutive_failures: u32,
    cause: &str,
) {
    let page_state = if notifier.is_some() {
        "paging operator"
    } else {
        "no notifier attached, nobody is paged"
    };
    error!(
        consecutive_failures,
        cause,
        code = tickvault_common::error_code::ErrorCode::WsGap10OrderUpdateOutage.code_str(),
        reason = "in_market_outage",
        "WS-GAP-10 order update WebSocket outage during market hours — \
         {page_state}, reconnect loop continues"
    );
    if let Some(n) = notifier {
        metrics::counter!("tv_order_update_outage_pages_total").increment(1);
        // O(1) EXEMPT: begin — cold path, at most once per outage episode.
        n.notify(
            crate::notification::events::NotificationEvent::OrderUpdateDisconnected {
                reason: format!(
                    "Order confirmations from the broker have STOPPED during market hours — \
                     {consecutive_failures} connection attempts in a row failed ({cause}). \
                     The system keeps retrying automatically. \
                     What you need to do RIGHT NOW: 1. Check the Dhan login token is still \
                     valid — a dead token makes every attempt fail within milliseconds. \
                     2. If any order is live, watch it in the Dhan app until this recovers."
                ),
            },
        );
        // O(1) EXEMPT: end
    }
}

/// Fallback sleep duration (1 hour) when the calendar cannot resolve the next
/// market open (e.g., timestamp out of `NaiveDate` range).
const ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS: u64 = 3_600;

/// Resolves the post-close sleep duration in seconds for `now_utc`, falling back
/// to [`ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS`] if the calendar returns `None`.
fn resolve_post_close_sleep_secs(calendar: &TradingCalendar, now_utc: i64) -> u64 {
    calendar
        .secs_until_next_mcx_aware_open(now_utc)
        .unwrap_or(ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS)
}

/// Wave 2 Item 6 (G1, WS-GAP-04) — order update post-close sleep.
///
/// Mirrors the main-feed + depth sleep paths. Sleeps until the next
/// NSE market open via `TradingCalendar::secs_until_next_market_open`,
/// emits `WebSocketSleepEntered`/`WebSocketSleepResumed` Telegram
/// events, and force-renews the JWT (AUTH-GAP-03) before the post-sleep
/// reconnect when < 4h validity remains.
///
/// Always returns — caller resets the attempt counter and continues
/// the reconnect loop. If the calendar cannot resolve the next open
/// (e.g., test fixture exhausted), falls back to a 1h sleep.
/// Maximum single sleep slice during post-close dormancy (60 s).
/// Recomputing remaining wall time every slice ensures a forward NTP step or
/// host suspend/resume never sleeps through live trading.
const ORDER_UPDATE_POST_CLOSE_SLICE_SECS: u64 = 60;

async fn order_update_post_close_sleep(
    calendar: &TradingCalendar,
    attempt: u32,
    notifier: Option<&Arc<crate::notification::NotificationService>>,
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
) {
    order_update_post_close_sleep_with_clock(
        calendar,
        || chrono::Utc::now().timestamp(),
        attempt,
        notifier,
        ws_audit_tx,
    )
    .await;
}

#[cfg(test)]
async fn order_update_post_close_sleep_at(
    calendar: &TradingCalendar,
    now_utc: i64,
    attempt: u32,
    notifier: Option<&Arc<crate::notification::NotificationService>>,
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
) {
    order_update_post_close_sleep_with_clock(calendar, || now_utc, attempt, notifier, ws_audit_tx)
        .await;
}

async fn order_update_post_close_sleep_with_clock(
    calendar: &TradingCalendar,
    mut now_utc: impl FnMut() -> i64,
    attempt: u32,
    notifier: Option<&Arc<crate::notification::NotificationService>>,
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
) {
    let sleep_secs = resolve_post_close_sleep_secs(calendar, now_utc());
    if sleep_secs == 0 {
        return;
    }
    info!(
        attempt,
        sleep_secs,
        feed = "order_update",
        code = tickvault_common::error_code::ErrorCode::WsGap04PostCloseSleep.code_str(),
        "WS-GAP-04 order update WebSocket entered post-close sleep until next market open"
    );
    metrics::counter!("tv_ws_post_close_sleep_total", "feed" => "order_update").increment(1);
    if let Some(n) = notifier {
        n.notify(
            crate::notification::events::NotificationEvent::WebSocketSleepEntered {
                feed: "order_update".to_string(), // O(1) EXEMPT: cold path, once per post-close
                connection_index: 0,
                sleep_secs,
            },
        );
    }
    // 2026-06-12: forensic sleep-entered row (sleep duration in down_secs).
    emit_order_update_ws_audit(
        ws_audit_tx,
        tickvault_common::ws_event_types::WsEventKind::SleepEntered,
        "n/a",
        "order-update post-close dormant sleep until next market open",
        sleep_secs,
        attempt,
    );
    let mut slept_secs = 0_u64;
    while slept_secs < sleep_secs {
        let wall_rem = resolve_post_close_sleep_secs(calendar, now_utc());
        if wall_rem == 0 {
            break;
        }
        let budget_rem = sleep_secs.saturating_sub(slept_secs);
        let step = wall_rem
            .min(budget_rem)
            .min(ORDER_UPDATE_POST_CLOSE_SLICE_SECS);
        time::sleep(Duration::from_secs(step)).await;
        slept_secs = slept_secs.saturating_add(step);
    }
    info!(
        attempt,
        slept_for_secs = slept_secs,
        feed = "order_update",
        "Order update WebSocket sleep resumed — attempting reconnect"
    );
    // 2026-06-12: forensic sleep-resumed row.
    emit_order_update_ws_audit(
        ws_audit_tx,
        tickvault_common::ws_event_types::WsEventKind::SleepResumed,
        "n/a",
        "order-update resumed from dormant sleep at market open",
        slept_secs,
        attempt,
    );
    // AUTH-GAP-03 — proactively renew the token if < 4h validity remains
    // before reattempting connect, preventing the "wake → connect → 901 →
    // renew → reconnect" cascade.
    if let Some(tm) = crate::auth::token_manager::global_token_manager() {
        let remaining_secs_before = tm
            .next_renewal_at()
            .map(|exp| (exp - chrono::Utc::now().with_timezone(&ist_offset())).num_seconds())
            .unwrap_or(i64::MIN);
        match tm.force_renewal_if_stale(14_400).await {
            Ok(true) => {
                if let Some(n) = notifier {
                    n.notify(
                        crate::notification::events::NotificationEvent::WebSocketTokenForceRenewedOnWake {
                            feed: "order_update".to_string(), // O(1) EXEMPT: cold path
                            connection_index: 0,
                            remaining_secs_before,
                            threshold_secs: 14_400,
                        },
                    );
                }
            }
            Ok(false) => {
                // Fresh token — no Telegram noise.
            }
            Err(e) => {
                error!(
                    feed = "order_update",
                    error = ?e,
                    code = tickvault_common::error_code::ErrorCode::AuthGap03TokenForceRenewedOnWake
                        .code_str(),
                    "AUTH-GAP-03 order update wake-time token renewal failed — will rely on reconnect retry"
                );
            }
        }
    }
    if let Some(n) = notifier {
        n.notify(
            crate::notification::events::NotificationEvent::WebSocketSleepResumed {
                feed: "order_update".to_string(), // O(1) EXEMPT: cold path
                connection_index: 0,
                slept_for_secs: sleep_secs,
            },
        );
    }
}

/// Single connection lifecycle: connect → login → read loop.
#[allow(clippy::too_many_arguments)] // APPROVED: STAGE-C wal_spill + O2 authenticated signal + 2026-07-06 stability flag
async fn connect_and_listen(
    url: &str,
    client_id: &str,
    token_handle: &TokenHandle,
    order_sender: &broadcast::Sender<OrderUpdate>,
    calendar: &TradingCalendar,
    wal_spill: Option<&Arc<WsFrameSpill>>,
    authenticated_signal: Option<&Arc<tokio::sync::Notify>>,
    authenticated_latch: Option<&Arc<std::sync::atomic::AtomicBool>>,
    notifier: Option<&Arc<crate::notification::NotificationService>>,
    failures_before_attempt: u32,
    ws_audit_tx: Option<
        &tokio::sync::mpsc::Sender<tickvault_common::ws_event_types::WsEventAuditRow>,
    >,
    // 2026-07-06 RC2: set to true once this session survives the stability
    // window; the caller uses it to end the outage episode (re-arm the HIGH
    // page latch + reset the streak).
    stability_reached: &mut bool,
    // The caller's open outage; a proven login ends it, not the dial.
    outage: &mut OrderOutage,
) -> Result<(), OrderUpdateConnectionError> {
    // Read current token.
    let token_guard = token_handle.load();
    let token_state = token_guard
        .as_ref()
        .as_ref()
        .ok_or(OrderUpdateConnectionError::NoToken)?;

    if !token_state.is_valid() {
        return Err(OrderUpdateConnectionError::TokenExpired);
    }

    // O(1) EXEMPT: begin — cold path, runs once per WebSocket connect
    // SEC-3: Zeroize the access token after use to prevent heap residency.
    let access_token =
        zeroize::Zeroizing::new(token_state.access_token().expose_secret().to_string());

    // Build TLS connector.
    let tls_connector = build_websocket_tls_connector()
        .map_err(|err| OrderUpdateConnectionError::Tls(err.to_string()))?;

    // Connect to order update WebSocket.
    let request = url
        .into_client_request()
        .map_err(|err| OrderUpdateConnectionError::Connect(err.to_string()))?;

    // Third argument is `disable_nagle`, set `true` (2026-08-18) to match the
    // main feed, which has disabled Nagle since the lane was revived. It was
    // `false` here, so this socket alone still coalesced small writes.
    //
    // Why it matters on THIS socket specifically: the traffic is almost
    // entirely tiny control frames — the MsgCode-42 auth payload at connect,
    // then pong replies. Nagle holds a small write until the previous segment
    // is ACKed, adding up to ~40ms of delay to exactly those frames, and Dhan
    // tears the connection down on a missed ping deadline. A delayed pong is
    // therefore a self-inflicted disconnect, and a reconnect on the
    // order-update channel costs a full re-auth.
    //
    // Free and orthogonal to TLS (a socket option is not a TLS setting), and
    // standard practice for trading sockets. Receive-only paper mode today,
    // so the present blast radius is small — but this is the socket the live
    // order path re-uses, and the disconnect it prevents is the expensive one.
    //
    // 2026-11-13 (audit B2 findings 6 and 7): the dial is bounded by the same
    // `DIAL_TIMEOUT` (15 s) as the main feed, and its TCP socket has
    // SO_KEEPALIVE on (`ws_dial`). Before, a peer that accepted the TCP
    // connection and never answered the TLS hello or the upgrade parked this
    // task for the rest of the session: the session watchdog is built only
    // after the dial returns, so nothing counted a failure and the outage page
    // never fired. A timed-out dial is now an ordinary `Connect` error and
    // takes the same reconnect and paging path as a refused one.
    let ws_stream = dial_order_update_socket(request, tls_connector, DIAL_TIMEOUT).await?;
    // O(1) EXEMPT: end

    // The dial is not the recovery (2026-12-24): Dhan refuses a login only
    // after it, so the come-back row waits until the session is proven.
    outage.dialed();
    info!("order update WebSocket connected");

    let _ = calendar; // market-hours flag no longer needed in the read loop
    listen_on_connected_order_stream(
        ws_stream,
        metrics::gauge!("tv_order_update_ws_active"),
        OrderUpdateSession {
            client_id,
            access_token: &access_token,
            order_sender,
            wal_spill,
            authenticated_signal,
            authenticated_latch,
            notifier,
            failures_before_attempt,
            stability_reached,
            connect_row: ConnectRow::new(outage, ws_audit_tx, failures_before_attempt),
            #[cfg(test)]
            test_watchdog_notify: None,
        },
    )
    .await
}

/// Dials the order-update socket: keepalive TCP, TLS, upgrade, all bounded by
/// `limit`. A dial that does not finish inside `limit` is a `Connect` error, so
/// the run loop counts it and reconnects exactly as for a refused dial.
async fn dial_order_update_socket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    tls_connector: tokio_tungstenite::Connector,
    limit: Duration,
) -> Result<DialedWs, OrderUpdateConnectionError> {
    // Third argument is `disable_nagle` (kept `true`, see the comment above).
    let dial = dial_ws_tls_with_keepalive(
        request,
        Some(order_update_websocket_config()),
        true,
        Some(tls_connector),
    );
    match time::timeout(limit, dial).await {
        Ok(Ok((ws_stream, _response))) => Ok(ws_stream),
        // O(1) EXEMPT: begin, cold path, once per failed dial
        Ok(Err(err)) => Err(OrderUpdateConnectionError::Connect(err.to_string())),
        Err(_elapsed) => Err(OrderUpdateConnectionError::Connect(format!(
            "dial timed out after {} s (TCP, TLS or upgrade never finished)",
            limit.as_secs()
        ))),
        // O(1) EXEMPT: end
    }
}

/// Owns the connected-socket gauge until login/read finishes or is dropped.
/// A scope guard also clears it on early errors, task cancellation and unwind.
struct OrderUpdateActiveGuard(metrics::Gauge);

impl OrderUpdateActiveGuard {
    fn new(gauge: metrics::Gauge) -> Self {
        gauge.set(1.0);
        Self(gauge)
    }
}

impl Drop for OrderUpdateActiveGuard {
    fn drop(&mut self) {
        self.0.set(0.0);
    }
}

/// Borrowed inputs for one connected login/read session.
struct OrderUpdateSession<'a> {
    client_id: &'a str,
    access_token: &'a str,
    order_sender: &'a broadcast::Sender<OrderUpdate>,
    wal_spill: Option<&'a Arc<WsFrameSpill>>,
    authenticated_signal: Option<&'a Arc<tokio::sync::Notify>>,
    authenticated_latch: Option<&'a Arc<std::sync::atomic::AtomicBool>>,
    notifier: Option<&'a Arc<crate::notification::NotificationService>>,
    failures_before_attempt: u32,
    stability_reached: &'a mut bool,
    connect_row: ConnectRow<'a>,
    /// Inject only the idle signal in unit tests; production uses its watchdog.
    #[cfg(test)]
    test_watchdog_notify: Option<Arc<tokio::sync::Notify>>,
}

/// Runs the same login/read lifecycle for any connected WebSocket transport.
/// Keeping the transport boundary here allows in-memory failure tests.
async fn listen_on_connected_order_stream<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    m_active: metrics::Gauge,
    session: OrderUpdateSession<'_>,
) -> Result<(), OrderUpdateConnectionError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let OrderUpdateSession {
        client_id,
        access_token,
        order_sender,
        wal_spill,
        authenticated_signal,
        authenticated_latch,
        notifier,
        failures_before_attempt,
        stability_reached,
        mut connect_row,
        #[cfg(test)]
        test_watchdog_notify,
    } = session;
    let m_messages = metrics::counter!("tv_order_update_messages_total");
    let m_watchdog_fired =
        metrics::counter!("tv_ws_activity_watchdog_fired_total", "label" => "order-update");
    let m_idle_probe_started =
        metrics::counter!("tv_order_update_idle_probe_total", "result" => "started");
    let m_idle_probe_live =
        metrics::counter!("tv_order_update_idle_probe_total", "result" => "live");
    let m_idle_probe_send_error =
        metrics::counter!("tv_order_update_idle_probe_total", "result" => "send_error");
    let m_idle_probe_send_timeout =
        metrics::counter!("tv_order_update_idle_probe_total", "result" => "send_timeout");
    let m_idle_probe_response_timeout =
        metrics::counter!("tv_order_update_idle_probe_total", "result" => "response_timeout");
    let m_stable_reconnects = metrics::counter!("tv_order_update_stable_reconnects_total");
    let m_hollow_decode = metrics::counter!(ORDER_UPDATE_HOLLOW_DECODE_COUNTER);
    let m_broadcast_drops = metrics::counter!("tv_order_update_broadcast_drops_total");
    let m_frames_dropped_too_large =
        metrics::counter!("tv_order_update_frames_dropped_total", "reason" => "too_large");
    let m_frames_dropped_unparseable =
        metrics::counter!("tv_order_update_frames_dropped_total", "reason" => "unparseable_order");
    let m_non_order_messages = metrics::counter!(ORDER_UPDATE_NON_ORDER_MESSAGES_COUNTER);
    let _active = OrderUpdateActiveGuard::new(m_active);

    let (mut write, mut read) = ws_stream.split();

    // The read watchdog starts after login. Bound a stalled login write so the
    // connection can return to the reconnect loop even with no writable capacity.
    let login_msg = build_order_update_login(client_id, access_token);
    time::timeout(DIAL_TIMEOUT, write.send(Message::Text(login_msg.into())))
        .await
        .map_err(|_elapsed| OrderUpdateConnectionError::LoginSendTimeout)?
        .map_err(|err| OrderUpdateConnectionError::Send(err.to_string()))?; // O(1) EXEMPT: cold path, once per connect

    debug!("order update WebSocket login sent");

    // Dhan's order update WS does NOT send an explicit auth response.
    // After accepting the login, it silently starts streaming order updates
    // when new ones arrive. If auth fails, the server sends a Close frame
    // which the read loop below detects. No need to wait for a response
    // that may never come (causes false AuthTimeout reconnect loops).
    info!("order update WebSocket login sent — entering read loop");

    // Order updates can be legitimately silent for hours. Keep the existing
    // four-hour, market-hours-gated idle backstop, then probe the socket before
    // deciding to reconnect. Dhan's order-stream docs do not promise pings on
    // a cadence; RFC 6455 requires peers to answer Ping with matching Pong.
    let _ = select_read_timeout_secs; // retained for existing compatibility tests
    let activity_counter = Arc::new(crate::sync::AtomicU64::new(0));
    let watchdog_notify = Arc::new(tokio::sync::Notify::new());
    #[cfg(test)]
    let watchdog_notify = test_watchdog_notify.unwrap_or(watchdog_notify);
    let mut watchdog =
        SessionWatchdog::new(Arc::clone(&activity_counter), Arc::clone(&watchdog_notify));
    let mut idle_probe: Option<IdleProbe> = None;
    let mut probe_sequence = 0_u64;

    // ZL-P0-1: heartbeat gauge handle for the order update WS.
    // O(1) EXEMPT: one gauge lookup per reconnect cycle
    let m_last_frame_epoch = build_heartbeat_gauge("order_update", "order-update".to_string());

    // 2026-07-06 RC2: honest recovery signal — announce "reconnected" only
    // after the socket survives the stability window. TIME-survival, never
    // frame-gated: the order-update stream is legitimately silent for hours
    // on idle days. In the 2026-07-06 incident every connect died ~10ms
    // after login, so the old connect-edge emit produced false
    // "[LOW] reconnected x8" storms.
    let stability_sleep = time::sleep(stability_window());
    tokio::pin!(stability_sleep);

    // The watchdog guard aborts its task on return, cancellation and unwind.
    loop {
        let probe_deadline = idle_probe.as_ref().map(IdleProbe::deadline);
        let probe_sending = idle_probe.as_ref().is_some_and(IdleProbe::sending);
        let frame_result = tokio::select! {
            // An expired deadline wins a simultaneous ready read. This keeps
            // the probe bounded; it is not an exactly-once delivery guarantee.
            biased;
            () = idle_probe::wait_deadline(probe_deadline), if idle_probe.is_some() => {
                if let Some(probe) = idle_probe.as_ref() {
                    let (phase, timeout_secs) = probe.timeout_phase();
                    m_watchdog_fired.increment(1);
                    if probe.sending() {
                        m_idle_probe_send_timeout.increment(1);
                    } else {
                        m_idle_probe_response_timeout.increment(1);
                    }
                    error!(
                        code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                        source = "order_update_liveness_probe",
                        idle_threshold_secs = WATCHDOG_THRESHOLD_ORDER_UPDATE_SECS,
                        phase, timeout_secs,
                        "order stream idle probe timed out; reconnecting after bounded liveness check"
                    );
                    break Err(OrderUpdateConnectionError::LivenessProbeTimeout { phase, timeout_secs });
                }
                continue;
            }
            sent = std::future::poll_fn(|cx| match idle_probe.as_mut() {
                Some(probe) => probe.poll_send(&mut write, cx),
                None => std::task::Poll::Pending,
            }), if probe_sending => {
                match sent {
                    Ok(()) => {
                        if idle_probe.as_mut().is_some_and(IdleProbe::sent) {
                            m_idle_probe_live.increment(1);
                            idle_probe = None;
                            watchdog.restart();
                        }
                    }
                    Err(err) => {
                        m_idle_probe_send_error.increment(1);
                        // O(1) EXEMPT: cold failed-probe transport error, never per tick.
                        break Err(OrderUpdateConnectionError::LivenessProbeSend(err.to_string()));
                    }
                }
                continue;
            }
            () = watchdog_notify.notified(), if idle_probe.is_none() => {
                probe_sequence = probe_sequence.wrapping_add(1);
                idle_probe = Some(IdleProbe::new(probe_sequence));
                m_idle_probe_started.increment(1);
                continue;
            }
            () = &mut stability_sleep, if !*stability_reached => {
                // Guard is load-bearing: a completed tokio Sleep must never
                // be re-polled. Set unconditionally (also on fresh-connect
                // sessions with failures==0) so the caller's episode re-arm
                // always works; the Telegram fires only on genuine recovery.
                *stability_reached = true;
                connect_row.write_once();
                if should_emit_stable_recovery(failures_before_attempt) {
                    m_stable_reconnects.increment(1);
                    info!(
                        failures_before_attempt,
                        stability_secs = ORDER_UPDATE_RECONNECT_STABILITY_SECS,
                        "order update WebSocket reconnect survived stability window — recovery confirmed"
                    );
                    if let Some(n) = notifier {
                        n.notify(
                            crate::notification::events::NotificationEvent::OrderUpdateReconnected {
                                consecutive_failures: failures_before_attempt,
                            },
                        );
                    }
                }
                continue;
            }
            next_frame = read.next() => next_frame,
        };
        // STAGE-C.3: bump the activity counter on every Some(Ok(_)) event.
        // ZL-P0-1: also set heartbeat gauge.
        if matches!(frame_result, Some(Ok(_))) {
            note_activity(&activity_counter);
            m_last_frame_epoch.set(chrono::Utc::now().timestamp() as f64);
        }

        let msg = match frame_result {
            Some(Ok(msg)) => unreadable_frames::binary_as_text(msg),
            Some(Err(err)) => {
                unreadable_frames::note_oversize_read_error(&err);
                // O(1) EXEMPT: error path, not hot path — .to_string() on cold disconnect
                break Err(OrderUpdateConnectionError::Read(err.to_string()));
            }
            None => {
                // Stream ended (server closed connection).
                break Ok(());
            }
        };

        if idle_probe.as_mut().is_some_and(|probe| probe.observe(&msg)) {
            m_idle_probe_live.increment(1);
            idle_probe = None;
            watchdog.restart();
        }

        match msg {
            Message::Text(text) => {
                // STAGE-C: persist raw JSON frame to WAL first, so even if
                // the parser rejects it or the broadcast has no subscribers,
                // the frame is durable for boot-time replay.
                if let Some(spill) = wal_spill {
                    // O(1) EXEMPT: one allocation per frame on a cold path
                    // (orders are sparse — ~1-100/day).
                    let frame_vec = text.as_bytes().to_vec();
                    // TICK-SEQ-01: order-update frames are JSON (not ticks) and are
                    // not broadcast to the tick processor, but they still get a
                    // monotonic frame_seq for WAL replay-ordering parity.
                    let outcome = spill.append_with_seq(
                        WsType::OrderUpdate,
                        frame_vec,
                        tickvault_storage::ws_frame_spill::next_frame_seq(),
                    );
                    if outcome == AppendOutcome::Dropped {
                        // The spill counts the drop itself, per frame type
                        // (`drop_critical` / `ticks_lost_*`); this line names
                        // the frame type the spill's own log line does not.
                        error!(
                            code = tickvault_common::error_code::ErrorCode::WsSpill02FrameDropped
                                .code_str(),
                            source = "order_update_wal",
                            "CRITICAL: WAL spill dropped OrderUpdate frame — disk writer stalled"
                        );
                    }
                }
                match parse_order_update(&text) {
                    Ok(update) => {
                        m_messages.increment(1);
                        // O2 (2026-04-17): First successful order-update parse
                        // proves Dhan accepted our auth and is streaming. Fire
                        // the authenticated signal exactly once per process
                        // lifetime (CAS latch).
                        fire_authenticated_signal_once(authenticated_signal, authenticated_latch);
                        debug!(
                            order_no = %update.order_no,
                            status = %update.status,
                            symbol = %update.symbol,
                            "order update received"
                        );
                        // ORDER-EVT-02 (2026-08-25) — HOLLOW DECODE.
                        //
                        // `OrderUpdate` carries `#[serde(default)]` on every
                        // field, so a frame whose key names do not match
                        // deserializes into a full struct of defaults and
                        // returns `Ok`. There is no error to catch: the parse
                        // genuinely succeeded, it just produced nothing.
                        //
                        // Found live on 2026-08-25, when ten captured rows
                        // held only `ref_ltp`, `tick_size`, `mkt_type`,
                        // `multiplier`, `good_till_days_date` and
                        // `algo_ord_no` — every core field empty, and the
                        // operator's manual super order nowhere in them.
                        // Diagnosing it was impossible after the fact
                        // because `text` is dropped here and never logged.
                        //
                        // So the excerpt is the point of this block, not the
                        // counter: it is the only place the raw frame still
                        // exists. Bounded to keep a malformed-frame storm
                        // from flooding the sink, and the client id is
                        // redacted because an order payload carries it.
                        //
                        // Cheap by construction: three `is_empty()` calls on
                        // an already-decoded struct. The excerpt is built
                        // ONLY on the hollow branch, so a healthy frame pays
                        // nothing beyond the three compares.
                        //
                        // 2026-10-28 (18 live ORDER-EVT-02 lines). The parser
                        // now reads both casings of every field (it read the
                        // other casing of only seven before). A frame whose
                        // order keys came in camelCase (`orderNo`, `status`)
                        // therefore no longer decodes hollow. That this was
                        // the cause of the live lines is ASSUMED, not proven:
                        // the 2026-08-25 rows had `mkt_type` filled, which the
                        // old parser read only from PascalCase `MktType`, so
                        // those frames carried at least one PascalCase field
                        // and do not fit an all-camelCase frame. ORDER-EVT-02
                        // stays open until a captured excerpt confirms it.
                        // Every hollow frame, whatever its `Type` tag, stays
                        // ORDER-EVT-02 at ERROR on the hollow counter and is
                        // still broadcast: Dhan documents only `order_alert`
                        // on this socket, so an unknown tag is the format
                        // change this page exists for. So does a frame with
                        // no order number whose tag names another type (it
                        // may now decode a camelCase `status` and not be
                        // hollow). The tag is logged so the next capture
                        // says what the frame was. A frame carrying an order
                        // number pays one `is_empty()` here.
                        if let Some(msg_type) = unreadable_order_frame_type(&update, &text) {
                            // Pre-resolved handle for ORDER_UPDATE_HOLLOW_DECODE_COUNTER.
                            m_hollow_decode.increment(1);
                            error!(
                                code = tickvault_common::error_code::ErrorCode::OrderEvt02DecodedHollow
                                    .code_str(),
                                msg_type = %msg_type,
                                excerpt = %redacted_frame_excerpt(&text),
                                "order update PARSED but decoded HOLLOW — order_no, status and \
                                 security_id are all empty in either casing (or a blank order_no \
                                 or status hid a real one in the other casing), so this frame's \
                                 keys do not match what OrderUpdate expects. The row is still \
                                 captured; the excerpt above is the raw frame (client id \
                                 redacted, length bounded) and is what a schema fix must be \
                                 written against — do not guess at Dhan's field names from this \
                                 message alone."
                            );
                        } else {
                            // A real order frame proves the login.
                            connect_row.write_once();
                        }
                        // Broadcast to subscribers (OMS, notification, etc.).
                        // 2026-04-24 audit finding #4: previously discarded the
                        // SendError with "no receivers — that's fine". BUT if
                        // the OMS subscriber task panics or drops its receiver
                        // mid-session, filled-order updates are silently lost
                        // (status stays Pending → reconciliation alert fires
                        // ≥60s later — too slow + too indirect). Now we emit
                        // an ERROR + increment a Prometheus counter so the
                        // drop is observable in real time.
                        //
                        // `broadcast::Sender::send` returns Err only when there
                        // are zero active receivers. During normal operation
                        // at least one OMS task IS subscribed; zero receivers
                        // means the subscriber task crashed or the channel
                        // was torn down — both are real bugs worth paging.
                        //
                        // Zero-alloc hot path: the `broadcast::error::SendError(T)`
                        // gives back the original `update` on failure, so we can
                        // read order_no from `err.0` without cloning. The happy
                        // path (success) does not touch err at all.
                        if let Err(err) = order_sender.send(update) {
                            m_broadcast_drops.increment(1);
                            error!(
                                code = tickvault_common::error_code::ErrorCode::OrderEvt01PersistFailed
                                    .code_str(),
                                stage = "broadcast_no_receiver",
                                order_no = %err.0.order_no,
                                "order update broadcast dropped — no active receivers \
                                 (OMS subscriber likely crashed or channel torn down)"
                            );
                        }
                    }
                    Err(OrderUpdateParseError::FrameTooLarge { len }) => {
                        // Refuter-A M1 (2026-07-14): an oversized frame must
                        // NEVER be re-parsed by classify_auth_response — a
                        // hostile/garbage frame past the size cap could
                        // classify AuthFailed and break the connection loop.
                        // Bounded fields only (frame length, never content).
                        // Pre-resolved handle for tv_order_update_frames_dropped_total{reason="too_large"}.
                        m_frames_dropped_too_large.increment(1);
                        warn!(
                            frame_len = len,
                            "order update frame dropped — exceeds the frame-size cap; \
                             skipped without auth classification"
                        );
                    }
                    Err(err) => {
                        // Not a valid order update — check if it's an auth error.
                        match classify_auth_response(&text) {
                            AuthResponseKind::Failed(reason) => {
                                error!(
                                    code = tickvault_common::error_code::ErrorCode::WsGapDisconnectClassification
                                        .code_str(),
                                    reason = %reason,
                                    "order update WebSocket auth/API error from server"
                                );
                                break Err(OrderUpdateConnectionError::AuthFailed(reason));
                            }
                            // R4 (2026-10-01, reality check): a frame carrying the
                            // documented order envelope that failed the typed parse
                            // is an order event this process cannot read. It used to
                            // fall into the arm below as a "non-order" frame at
                            // debug level, so a vendor format change would drop every
                            // order update without a trace.
                            AuthResponseKind::Success if looks_like_order_update(&text) => {
                                // Dhan streams order events only to an
                                // authenticated session.
                                fire_authenticated_signal_once(
                                    authenticated_signal,
                                    authenticated_latch,
                                );
                                let seen = UNPARSEABLE_ORDER_FRAMES
                                    .fetch_add(1, Ordering::Relaxed)
                                    .saturating_add(1);
                                // Pre-resolved handle for tv_order_update_frames_dropped_total{reason="unparseable_order"}.
                                m_frames_dropped_unparseable.increment(1);
                                if unreadable_frames::excerpt_due(seen) {
                                    // Line and column only: a serde type error
                                    // can quote a field value such as the client id.
                                    let (err_line, err_column) = match &err {
                                        OrderUpdateParseError::JsonError(e) => {
                                            (e.line(), e.column())
                                        }
                                        OrderUpdateParseError::FrameTooLarge { .. } => (0, 0),
                                    };
                                    error!(
                                        code = tickvault_common::error_code::ErrorCode::OrderEvt02DecodedHollow
                                            .code_str(),
                                        stage = "typed_parse_failed",
                                        seen,
                                        err_line,
                                        err_column,
                                        excerpt = %redacted_frame_excerpt(&text),
                                        "order update DROPPED: the frame carries the order-update \
                                         envelope but failed the typed parse, so this order event \
                                         never reaches the order book. Excerpt is the raw frame \
                                         (client id redacted, length bounded); the first 100 of \
                                         a process are all logged, then powers of two."
                                    );
                                }
                            }
                            AuthResponseKind::Success => {
                                // Login ack or heartbeat — not all messages are order updates.
                                // Pre-resolved handle for tv_order_update_non_order_messages_total.
                                m_non_order_messages.increment(1);
                                // O2: a Success classification (typical: the
                                // first login ACK from Dhan) is the earliest
                                // proof of authentication. Fire the signal.
                                fire_authenticated_signal_once(
                                    authenticated_signal,
                                    authenticated_latch,
                                );
                                debug!(
                                    ?err,
                                    // Char-boundary-safe truncation (the raw
                                    // byte slice could panic mid-codepoint).
                                    text_preview = truncate_for_log(&text, 200),
                                    "non-order JSON message"
                                );
                            }
                        }
                    }
                }
            }
            Message::Ping(_) => {
                // tokio-tungstenite auto-pongs.
                debug!("order update WebSocket ping received");
            }
            Message::Close(frame) => {
                info!(?frame, "order update WebSocket close frame received");
                break Ok(());
            }
            _ => {
                // Pong, Frame, and a binary frame that was not text (already
                // counted by `unreadable_frames::binary_as_text`).
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Market hours check
// ---------------------------------------------------------------------------

/// Returns `true` if the current IST time is within an active NSE or MCX
/// Choice B trading session (not a closed weekend or NSE holiday).
///
/// Cold path — called once per connection lifecycle. Allocation-free.
fn is_within_market_hours(calendar: &TradingCalendar) -> bool {
    let now_utc = Utc::now();
    is_within_market_hours_at(calendar, now_utc)
}

/// Pure function: returns `true` if `now_utc` falls inside an active NSE or
/// MCX Choice B trading session (regular weekday `09:00..23:30` IST summer /
/// `09:00..23:55` IST winter when MCX subscriptions are enabled, or
/// `09:00..15:45` IST when MCX subscriptions are disabled; weekend `FullDay`
/// capped at `15:45` IST; or configured Muhurat/special session).
fn is_within_market_hours_at(calendar: &TradingCalendar, now_utc: chrono::DateTime<Utc>) -> bool {
    tickvault_common::market_hours::is_trading_or_mcx_session_with_calendar(
        Some(calendar),
        now_utc.timestamp(),
        false,
    )
}

/// Computes exponential backoff delay in milliseconds for order update reconnection.
///
/// Phase 0 Item 4 (operator-locked 2026-05-15): the FIRST retry attempt
/// (`consecutive_failures == 1`) fires INSTANTLY (0ms) to mirror the
/// main-feed `compute_reconnect_base_delay_ms` pattern. The TCP socket
/// is already in `Err` state when this is called, so adding 500ms of
/// initial delay was pure unnecessary downtime — the operator's
/// 2026-05-15 lock makes order-update the second of the only two
/// WebSocket types this product will ever use, so its reconnect
/// behaviour must match main-feed parity.
///
/// Formula (after Phase 0 Item 4 fix):
/// - `consecutive_failures <= 1` → `0` ms (instant)
/// - `consecutive_failures >= 2` → `initial * 2^(failures-2)`, capped at `max_delay_ms`
///
/// Pure function — no I/O. Tested by `test_backoff_calculation` +
/// `test_first_reconnect_attempt_is_zero_ms_instant`.
fn compute_reconnect_backoff_ms(consecutive_failures: u32) -> u64 {
    // Phase 0 Item 4 — first retry attempt is instant.
    if consecutive_failures <= 1 {
        return 0;
    }
    // Subsequent retries: initial * 2^(failures-2), so failures=2 → initial,
    // failures=3 → 2*initial, etc. Matches the pre-fix exponential curve
    // but shifted by one to make room for the 0ms first attempt.
    let shift = consecutive_failures.saturating_sub(2).min(63);
    ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS
        .saturating_mul(1_u64 << shift)
        .min(ORDER_UPDATE_RECONNECT_MAX_DELAY_MS)
}

/// Selects the appropriate read timeout for the order update WebSocket.
///
/// Always uses the longer timeout (600s) to avoid false reconnects when the
/// trader is idle — no orders for 2 minutes does NOT mean Dhan is down.
/// The order update WS only sends messages when orders arrive; idle silence
/// is normal and expected even during market hours.
///
/// Pure function — no I/O.
fn select_read_timeout_secs(_within_market_hours: bool) -> u64 {
    // Always use the longer timeout. The shorter 120s timeout caused
    // unnecessary reconnects every 2 minutes when no orders were placed.
    ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS
}

// ---------------------------------------------------------------------------
// Auth response classification
// ---------------------------------------------------------------------------

/// Result of classifying the server's auth response.
#[derive(Debug, PartialEq, Eq)]
enum AuthResponseKind {
    /// Auth handshake succeeded (no error indicators found).
    Success,
    /// Auth handshake failed with the given reason.
    Failed(String),
}

/// Prometheus counter for ORDER-EVT-02 hollow decodes.
pub const ORDER_UPDATE_HOLLOW_DECODE_COUNTER: &str = "tv_order_update_hollow_decode_total";

/// Prometheus counter for non-order JSON messages (login acks / heartbeats).
const ORDER_UPDATE_NON_ORDER_MESSAGES_COUNTER: &str = "tv_order_update_non_order_messages_total";

/// R4 (2026-10-01). Order-update frames that failed the typed parse but carry
/// the order envelope, process-wide. Read only to throttle the ORDER-EVT-02
/// `typed_parse_failed` log (`unreadable_frames::excerpt_due`).
static UNPARSEABLE_ORDER_FRAMES: AtomicU64 = AtomicU64::new(0);

/// R4 (2026-10-01). Pure, allocation-free. True iff a frame that FAILED
/// `parse_order_update` still carries the documented order envelope: the
/// `"order_alert"` tag, or a `"Data"` (or drifted `"data"`) key whose value
/// opens an object or an array. An array `Data` is refused by the typed
/// parse (`parse_order_update`), and this is what routes that refusal to
/// the coded ORDER-EVT-02 `typed_parse_failed` arm instead of the debug-only
/// non-order arm.
///
/// # Complexity
/// O(frame bytes), bounded by `ORDER_UPDATE_MAX_FRAME_BYTES`, the same bound
/// as the two parses this path already runs. Not O(1); runs only on a frame
/// the typed parse refused.
fn looks_like_order_update(text: &str) -> bool {
    if text.contains("\"order_alert\"") {
        return true;
    }
    ["\"Data\"", "\"data\""].iter().any(|key| {
        let mut rest = text;
        while let Some(at) = rest.find(key) {
            rest = &rest[at + key.len()..];
            if let Some(value) = rest.trim_start().strip_prefix(':')
                && value.trim_start().starts_with(['{', '['])
            {
                return true;
            }
        }
        false
    })
}

/// Longest raw-frame excerpt ORDER-EVT-02 will log.
///
/// An order-update frame is small; 1 KiB carries the whole key set, which is
/// the only thing the excerpt exists to show. The bound is here so a storm of
/// malformed frames cannot flood the log sink — the same reasoning as
/// `ORDER_UPDATE_MAX_FRAME_BYTES`, applied to the logging side.
const ORDER_UPDATE_EXCERPT_MAX_BYTES: usize = 1024;

/// Builds a bounded, client-id-redacted excerpt of a raw order-update frame.
///
/// Redacts the client-id VALUE whatever the key's casing: the parser reads
/// `ClientId` and `clientId`, and the key is matched ASCII
/// case-insensitively, so `DhanClientId`, `dhanClientId` and a snake_case
/// `client_id` are redacted too. A string value and a bare JSON number
/// are both redacted. An order payload carries the account identifier, and
/// this string goes to a log sink. The KEY is deliberately preserved: a
/// schema fix needs to see which keys the frame contained, and a
/// wholly-removed key would misrepresent that. An occurrence that is not a
/// `key: value` pair (the word inside another value, say) is left verbatim
/// and the walk continues past it, so a later real key is still redacted.
///
/// Truncation is on a CHARACTER boundary, never a byte index, so a multi-byte
/// symbol name cannot panic the logging path.
fn redacted_frame_excerpt(raw: &str) -> String {
    const NEEDLES: [&str; 2] = ["clientid", "client_id"];
    // ASCII lowercasing keeps every byte offset, so a match in `lower` is the
    // same span in `raw`.
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len().min(ORDER_UPDATE_EXCERPT_MAX_BYTES) + 16);
    let mut pos = 0;
    // Walk the frame replacing each client-id VALUE. A frame carries at most
    // one, but the loop costs nothing and a repeated key cannot slip through.
    while let Some((found, len)) = NEEDLES
        .iter()
        .filter_map(|n| lower[pos..].find(n).map(|i| (pos + i, n.len())))
        .min_by_key(|(i, _)| *i)
    {
        let key_end = found + len;
        let after_key = &raw[key_end..];
        out.push_str(&raw[pos..key_end]);
        // Expect `"` `:` then a quoted string or a bare number. Anything else
        // is left verbatim rather than guessed at — a redactor that reshapes a
        // frame it did not understand would corrupt the evidence it exists to
        // preserve.
        match split_key_value(after_key) {
            Some((prefix_end, value_end)) => {
                out.push_str(&after_key[..prefix_end]);
                out.push_str("<redacted>");
                pos = key_end + value_end;
            }
            None => pos = key_end,
        }
    }
    out.push_str(&raw[pos..]);
    if out.len() > ORDER_UPDATE_EXCERPT_MAX_BYTES {
        let cut = out
            .char_indices()
            .take_while(|(i, _)| *i <= ORDER_UPDATE_EXCERPT_MAX_BYTES)
            .last()
            .map_or(0, |(i, _)| i);
        out.truncate(cut);
        out.push_str("…[truncated]");
    }
    out
}

/// Given the text immediately AFTER a JSON key name, locates that key's
/// value: a quoted string or a bare JSON number.
///
/// Returns `(prefix_end, value_end)` where `[..prefix_end]` is everything up
/// to the value (including a string's opening quote) and `value_end` indexes
/// the first byte after the value's content (a string's closing quote, or the
/// end of the number). `None` when the text is not `"` `:` followed by such a
/// value — the caller then leaves that occurrence untouched.
fn split_key_value(after_key: &str) -> Option<(usize, usize)> {
    // 1. The key's own closing quote.
    let kq = after_key.find('"')?;
    let after_kq = &after_key[kq + 1..];
    // 2. The colon — and it must come BEFORE the next quote, otherwise this
    //    is not `key: value` and we are looking at something else entirely.
    let colon = after_kq.find(':')?;
    if after_kq[..colon].contains('"') {
        return None;
    }
    let after_colon = &after_kq[colon + 1..];
    let ws = after_colon.len() - after_colon.trim_start().len();
    let value = &after_colon[ws..];
    let base = kq + 1 + colon + 1 + ws;
    if let Some(body) = value.strip_prefix('"') {
        // 3a. A string: its closing quote, skipping backslash escapes so an
        //     escaped quote cannot end the redaction early.
        let mut escaped = false;
        let vend = body.char_indices().find_map(|(i, c)| {
            let close = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            close.then_some(i)
        })?;
        return Some((base + 1, base + 1 + vend));
    }
    // 3b. A bare number.
    let len = value
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')))
        .unwrap_or(value.len());
    (len > 0 && matches!(value.as_bytes()[0], b'0'..=b'9' | b'-')).then_some((base, base + len))
}

/// O2 (2026-04-17): Fires the authenticated-signal notify exactly once per
/// process lifetime. Uses a CAS latch so repeated calls (many successful
/// messages in a row) are a no-op after the first. Called from both
/// successful `parse_order_update` and `AuthResponseKind::Success` paths
/// — whichever arrives first.
fn fire_authenticated_signal_once(
    signal: Option<&Arc<tokio::sync::Notify>>,
    latch: Option<&Arc<std::sync::atomic::AtomicBool>>,
) {
    if let (Some(sig), Some(lat)) = (signal, latch) {
        // Ordering: Release so the notify_waiters happens-before any
        // observer that later sees `latch = true`.
        if lat
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            sig.notify_waiters();
        }
    }
}

/// Classifies the server's first text response after sending the LoginReq.
///
/// The Dhan order update WebSocket sends JSON responses. An auth failure
/// typically contains `"error"` or `"errorCode"` fields. If none are found,
/// the response is treated as a success (could be an ack or the first order update).
///
/// Pure function, no I/O. **Not allocation-free and not once per connect**
/// (corrected 2026-10-30, O(1) sweep): the read loop calls it for EVERY text
/// frame that fails the typed order-update parse (the login ack and any
/// other non-order JSON, for the life of the connection), and each call
/// parses the frame into a `serde_json::Value` tree, O(frame bytes) with an
/// allocation per node; a non-JSON frame also gets a lowercase copy. The
/// cadence is the order-update socket's non-order traffic, which is sparse
/// (orders are 1 to 100 a day), and the frame size cap bounds the bytes, so
/// it is recorded in CLAUDE.md's O(1) table rather than reworked.
fn classify_auth_response(response_text: &str) -> AuthResponseKind {
    // Try to parse as JSON to inspect for error fields.
    match serde_json::from_str::<serde_json::Value>(response_text) {
        Ok(value) => classify_auth_json(&value),
        Err(_) => {
            // Non-JSON text response — check for error keywords.
            let lower = response_text.to_lowercase(); // O(1) EXEMPT: per non-order text frame, sparse; see the doc above
            if lower.contains("error") || lower.contains("unauthorized") || lower.contains("denied")
            {
                AuthResponseKind::Failed(
                    truncate_for_log(response_text, 200).to_string(), // O(1) EXEMPT: cold error path
                )
            } else {
                // Non-JSON, non-error text — treat as success.
                AuthResponseKind::Success
            }
        }
    }
}

/// Classifies a parsed JSON auth response.
///
/// Checks for common Dhan error patterns:
/// - Top-level `errorCode` or `errorType` fields (Dhan REST error format)
/// - Nested `error` field
/// - `status` field containing failure indicators
///
/// Pure function — no I/O.
fn classify_auth_json(value: &serde_json::Value) -> AuthResponseKind {
    // Check for Dhan REST-style error response: {"errorType": "...", "errorCode": "...", "errorMessage": "..."}
    if let Some(error_code) = auth_error_code(value) {
        let error_msg = value
            .get("errorMessage")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown"); // O(1) EXEMPT: cold error path
        return AuthResponseKind::Failed(format!("{error_code}: {error_msg}")); // O(1) EXEMPT: cold error path
    }

    // Check for a generic "error" field.
    if let Some(error_val) = value.get("error") {
        let reason = if let Some(s) = error_val.as_str() {
            s.to_string() // O(1) EXEMPT: cold error path
        } else {
            error_val.to_string() // O(1) EXEMPT: cold error path
        };
        return AuthResponseKind::Failed(reason);
    }

    // Check for status field with failure indication.
    if let Some(status) = value.get("status").and_then(|v| v.as_str()) {
        let lower = status.to_lowercase(); // O(1) EXEMPT: cold auth path
        if lower.contains("error") || lower.contains("fail") || lower.contains("denied") {
            return AuthResponseKind::Failed(format!("status: {status}")); // O(1) EXEMPT: cold error path
        }
    }

    // No error indicators found — treat as success.
    AuthResponseKind::Success
}

/// The error a login response names: `errorCode` as text, or as a number
/// other than 0 (a numeric code read as text only used to pass as an accepted
/// login), else a non-blank `errorType`. Pure; allocates on the error path.
fn auth_error_code(value: &serde_json::Value) -> Option<String> {
    match value.get("errorCode") {
        Some(serde_json::Value::String(code)) if !code.trim().is_empty() => {
            return Some(code.clone()); // O(1) EXEMPT: cold error path
        }
        Some(serde_json::Value::Number(code)) if code.as_f64() != Some(0.0) => {
            return Some(code.to_string()); // O(1) EXEMPT: cold error path
        }
        _ => {}
    }
    value
        .get("errorType")
        .and_then(serde_json::Value::as_str)
        .filter(|kind| !kind.trim().is_empty())
        .map(str::to_string) // O(1) EXEMPT: cold error path
}

/// Truncates a string for safe logging (avoids unbounded log messages).
///
/// Pure function — returns a slice, no allocation.
fn truncate_for_log(s: &str, max_len: usize) -> &str {
    if s.len() <= max_len {
        s
    } else {
        // Find a valid UTF-8 boundary at or before max_len.
        let mut end = max_len;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }
}

/// Result of processing a connection attempt error in the reconnect loop.
#[derive(Debug, PartialEq, Eq)]
enum ReconnectAction {
    /// Reset backoff and reconnect (expected idle timeout outside hours).
    ResetAndReconnect,
    /// Increment failure counter and retry.
    IncrementAndRetry,
    /// Max attempts exhausted — stop reconnecting.
    Exhausted,
}

/// Decides the reconnect action based on error type and market hours.
///
/// During market hours, NEVER returns `Exhausted` — the app lifecycle
/// (graceful shutdown at market close) controls when connections should stop.
/// A CRITICAL alert fires at the threshold, but retrying continues.
///
/// Pure function — no I/O.
fn decide_reconnect_action(
    error_is_read_timeout: bool,
    within_market_hours: bool,
    consecutive_failures_after_increment: u32,
) -> ReconnectAction {
    if error_is_read_timeout && !within_market_hours {
        ReconnectAction::ResetAndReconnect
    } else if !within_market_hours
        && consecutive_failures_after_increment > ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS
    {
        // Only give up OUTSIDE market hours. During market hours, never stop retrying.
        ReconnectAction::Exhausted
    } else {
        ReconnectAction::IncrementAndRetry
    }
}

/// 2026-07-06 RC1: decides whether the once-per-episode \[HIGH\]
/// `OrderUpdateDisconnected` page fires for the current failure streak.
///
/// Pure function — no I/O. Edge-triggered per audit-findings Rule 4 (the
/// `already_paged_this_episode` latch), market-hours-aware per Rule 3.
fn should_page_outage(
    within_market_hours: bool,
    consecutive_failures: u32,
    already_paged_this_episode: bool,
) -> bool {
    // >= (not ==) so an outage whose streak accumulated off-hours pages on the
    // FIRST in-market failure after 09:00 IST (Rule 3 + Rule 4 latch).
    within_market_hours
        && !already_paged_this_episode
        && consecutive_failures >= ORDER_UPDATE_OUTAGE_PAGE_FAILURE_THRESHOLD
}

/// 2026-07-06 RC1 (hostile-review fix, same day): streak after a CLEAN close
/// (`Ok(())` exit).
///
/// A session that ended BEFORE the stability window is a FAILURE regardless
/// of delivery mode. Dhan's documented auth-rejection path is a clean Close
/// frame (see the auth-failure notes above `connect_and_listen`'s read loop),
/// so a dead-token outage delivered as clean closes MUST count toward the
/// same 3-failure HIGH page as the TCP-reset regime — the original
/// reset-to-zero-when-unpaged version made the page unreachable for that
/// regime, and a mixed regime (≤2 errors then one clean close, repeating)
/// perpetually defeated the threshold.
///
/// Sessions that survived the stability window (≥60s connected) reset the
/// streak — normal idle-day clean closes live minutes/hours and are
/// unaffected; only sub-60s clean-close flaps count.
///
/// Pure function — no I/O.
fn streak_after_clean_close(prev_streak: u32, stability_reached: bool) -> u32 {
    if stability_reached {
        0
    } else {
        prev_streak.saturating_add(1)
    }
}

/// 2026-07-06 RC2: the stability-window arm announces a recovery Telegram
/// only when the connect attempt was actually recovering from a failure
/// streak — a fresh-boot / clean-close connect (failures 0) surviving 60s is
/// normal operation, not a recovery.
///
/// Pure function — no I/O.
fn should_emit_stable_recovery(failures_before_attempt: u32) -> bool {
    failures_before_attempt > 0
}

/// 2026-07-06 hostile-review medium B: the stability window as a single pure
/// source. A reconnected session counts as recovered only after staying
/// connected for this long; the sole production consumer is the pinned
/// `Sleep` in `connect_and_listen`'s read-loop select. The paused-time
/// boundary tests build their `Sleep` from THIS function (59s → not stable,
/// 60s/61s → stable), so the tested boundary can never silently drift from
/// the window production actually uses.
///
/// Pure function — no I/O.
fn stability_window() -> Duration {
    Duration::from_secs(ORDER_UPDATE_RECONNECT_STABILITY_SECS)
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors from the order update WebSocket connection.
#[derive(Debug, thiserror::Error)]
enum OrderUpdateConnectionError {
    #[error("no authentication token available")]
    NoToken,

    #[error("authentication token expired")]
    TokenExpired,

    #[error("TLS configuration failed: {0}")]
    Tls(String),

    #[error("connection failed: {0}")]
    Connect(String),

    #[error("failed to send login message: {0}")]
    Send(String),

    #[error("order update login send timed out after {}s", DIAL_TIMEOUT.as_secs())]
    LoginSendTimeout,

    #[error("auth response indicates failure: {0}")]
    AuthFailed(String),

    #[error("no auth response within {ORDER_UPDATE_AUTH_TIMEOUT_SECS}s")]
    #[allow(dead_code)] // APPROVED: kept for test coverage + future auth timeout detection
    AuthTimeout,

    #[error("read error: {0}")]
    Read(String),

    #[allow(dead_code)] // APPROVED: STAGE-B removed client-side read deadline; kept for Stage C watchdog
    #[error("read timeout — no messages for {ORDER_UPDATE_READ_TIMEOUT_SECS}s")]
    ReadTimeout,

    #[error("order update liveness probe timed out {phase} after {timeout_secs}s")]
    LivenessProbeTimeout {
        phase: &'static str,
        timeout_secs: u64,
    },

    #[error("order update liveness probe send failed: {0}")]
    LivenessProbeSend(String),
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "order_update_connection/tests.rs"]
mod active_gauge_tests;

#[cfg(test)]
#[path = "order_update_connection/idle_probe_tests.rs"]
mod idle_probe_tests;

#[cfg(test)]
#[path = "order_update_connection/dial_timeout_tests.rs"]
mod dial_timeout_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn production_source(src: &str) -> String {
        tickvault_common::source_scan::production_region(src)
            .expect("order-update source must retain its cfg(test) mod tests boundary")
    }

    #[test]
    fn test_regression_order_source_guard_keeps_code_after_test_only_fields() {
        // Regression: 2026-11-02 — the injected idle signal's cfg(test)
        // field hid the entire read loop from first-attribute splitters.
        let src = "struct Session {\n    #[cfg(test)]\n    signal: (),\n}\n\
                   fn read_loop() { production_read(); }\n\
                   #[cfg(test)]\nmod tests { fn fixture() { test_only_read(); } }\n\
                   fn trailing() { production_tail(); }\n";
        let prod = production_source(src);
        assert!(prod.contains("production_read();"));
        assert!(prod.contains("production_tail();"));
        assert!(!prod.contains("test_only_read();"));
        assert!(
            std::panic::catch_unwind(|| production_source("fn no_test_module() {}")).is_err(),
            "a missing test-module boundary must fail loudly"
        );
    }

    #[test]
    fn test_order_update_websocket_config_sets_every_bound_explicitly() {
        // Audit J4: the order-update dial used tungstenite's defaults (64 MiB
        // message, 16 MiB frame, unbounded write buffer).
        let config = order_update_websocket_config();
        assert_eq!(
            config.max_message_size,
            Some(ORDER_UPDATE_MAX_MESSAGE_BYTES)
        );
        assert_eq!(config.max_frame_size, Some(ORDER_UPDATE_MAX_MESSAGE_BYTES));
        assert_eq!(config.max_message_size, config.max_frame_size);
        assert_eq!(ORDER_UPDATE_READ_BUFFER_BYTES, 16_384);
        assert_eq!(ORDER_UPDATE_WRITE_BUFFER_BYTES, 4_096);
        assert_eq!(ORDER_UPDATE_MAX_MESSAGE_BYTES, 65_536);
        assert_eq!(ORDER_UPDATE_MAX_WRITE_BUFFER_BYTES, 65_536);
        assert_eq!(config.read_buffer_size, ORDER_UPDATE_READ_BUFFER_BYTES);
        assert_eq!(config.write_buffer_size, ORDER_UPDATE_WRITE_BUFFER_BYTES);
        assert_eq!(
            config.max_write_buffer_size,
            ORDER_UPDATE_MAX_WRITE_BUFFER_BYTES
        );
        assert!(config.max_write_buffer_size > config.write_buffer_size);
        assert!(!config.accept_unmasked_frames);
        // Tens of KiB, never the library's megabyte-scale defaults.
        let defaults = WebSocketConfig::default();
        assert!(ORDER_UPDATE_MAX_MESSAGE_BYTES <= 64 * 1024);
        assert!(config.max_message_size < defaults.max_message_size);
        assert!(config.max_frame_size < defaults.max_frame_size);
        assert!(config.max_write_buffer_size < defaults.max_write_buffer_size);
    }

    #[test]
    fn test_order_update_cap_holds_a_documented_order_update_with_headroom() {
        // The documented sample is 1,448 bytes; a real update must never hit
        // the cap and force a reconnect.
        let sample = r#"{"Data":{"Exchange":"NSE","Segment":"E","Source":"P","SecurityId":"14366","ClientId":"1000000001","ExchOrderNo":"1100000000000000","OrderNo":"1124091136546","Product":"C","TxnType":"B","OrderType":"LMT","Validity":"DAY","DiscQuantity":0,"DiscQtyRem":0,"RemainingQuantity":1,"Quantity":1,"TradedQty":0,"Price":13,"TriggerPrice":0,"TradedPrice":0,"AvgTradedPrice":0,"AlgoOrdNo":"","OffMktFlag":"0","OrderDateTime":"2024-09-11 14:39:29","ExchOrderTime":"2024-09-11 14:39:29","LastUpdatedTime":"2024-09-11 14:39:29","Remarks":"NA","MktType":"NL","ReasonDescription":"CONFIRMED","LegNo":1,"Instrument":"EQUITY","Symbol":"IDEA","ProductName":"CNC","Status":"Pending","LotSize":1,"StrikePrice":0,"ExpiryDate":"0001-01-01 00:00:00","OptType":"XX","DisplayName":"Vodafone Idea","Isin":"INE669E01016","Series":"EQ","GoodTillDaysDate":"2024-09-11","RefLtp":13.1,"TickSize":0.01,"AlgoId":"0","Multiplier":1,"CorrelationId":"00000000-0000-0000-0000-000000000000"},"Type":"order_alert"}"#;
        assert!(sample.len().saturating_mul(30) < ORDER_UPDATE_MAX_MESSAGE_BYTES);
    }

    #[test]
    fn test_order_update_dial_passes_the_explicit_config() {
        let src = include_str!("order_update_connection.rs");
        let production = production_source(src);
        assert!(production.contains("Some(order_update_websocket_config())"));
        assert!(!production.contains(concat!("request, ", "None, true")));
    }

    // R4 (2026-10-01, reality check): an order frame the typed parse cannot
    // read is flagged, not filed as a harmless non-order message.
    #[test]
    fn test_looks_like_order_update_detects_an_unreadable_order_frame() {
        // A documented order frame whose Quantity changed type: the typed
        // parse fails while the envelope stays.
        let drifted = r#"{"Data":{"OrderNo":"999","Quantity":"ten"},"Type":"order_alert"}"#;
        assert!(
            parse_order_update(drifted).is_err(),
            "precondition: the typed parse fails"
        );
        assert_eq!(
            classify_auth_response(drifted),
            AuthResponseKind::Success,
            "precondition: the old path filed it as a non-order frame"
        );
        assert!(looks_like_order_update(drifted));
        assert!(
            looks_like_order_update(r#"{ "Data" :  {"OrderNo":1} }"#),
            "whitespace around the key"
        );
        assert!(
            looks_like_order_update(r#"{"Data":null,"Type":"order_alert"}"#),
            "the tag alone"
        );
        assert!(
            looks_like_order_update(r#"{"data":{"orderNo":"1"}}"#),
            "casing drift"
        );
    }

    #[test]
    fn test_looks_like_order_update_leaves_genuine_non_order_frames_alone() {
        for frame in [
            r#"{"status":"success"}"#,
            "{}",
            "pong",
            "",
            r#"{"Data":null}"#,
            r#"{"Data":"ok"}"#,
            r#"{"Message":"Data received"}"#,
            "\u{20b9}\u{20b9}\"Data\"",
            "\"Data\"",
        ] {
            assert!(!looks_like_order_update(frame), "{frame:?}");
        }
    }

    /// Source pin: the envelope arm must precede the plain Success arm (a
    /// guarded arm after it would be unreachable), count the drop and log the
    /// coded line.
    #[test]
    fn test_unparseable_order_arm_precedes_the_non_order_arm_and_counts_the_drop() {
        let src = include_str!("order_update_connection.rs");
        let prod = production_source(src);
        let arm = prod
            .find("AuthResponseKind::Success if looks_like_order_update(&text)")
            .expect("the envelope arm exists");
        let generic = prod
            .find("tv_order_update_non_order_messages_total")
            .expect("the non-order arm exists");
        assert!(arm < generic, "the envelope arm must be matched first");
        let between = &prod[arm..generic];
        assert!(between.contains("\"unparseable_order\""));
        assert!(between.contains("OrderEvt02DecodedHollow"));
        assert!(between.contains("stage = \"typed_parse_failed\""));
    }

    /// An array `Data` is refused by the typed parse (it would decode
    /// positionally or as an all-default update). The refusal must reach the
    /// coded ORDER-EVT-02 `typed_parse_failed` arm, not the debug-only
    /// non-order arm: the parse fails, the auth classifier calls it Success,
    /// and the envelope check (matched first, pinned by the source test
    /// above) recognises it.
    #[test]
    fn test_array_data_frame_reaches_the_typed_parse_failed_arm() {
        for frame in [
            r#"{"Data":[]}"#,
            r#"{"data":[]}"#,
            r#"{ "Data" : [ ] }"#,
            r#"{"Data":["NSE","D","52432","c","1124"]}"#,
            r#"{"data":[{"OrderNo":"1"}],"Type":"login_ack"}"#,
            r#"[{"Data":{"OrderNo":"1"}}]"#,
        ] {
            assert!(parse_order_update(frame).is_err(), "precondition: {frame}");
            assert_eq!(
                classify_auth_response(frame),
                AuthResponseKind::Success,
                "precondition: {frame}"
            );
            assert!(looks_like_order_update(frame), "{frame}");
        }
    }

    // ========================================================================
    // O2 (2026-04-17) — Authenticated-signal latch tests
    // ========================================================================

    #[tokio::test]
    async fn test_fire_authenticated_signal_once_wakes_waiter() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let latch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Spawn a waiter BEFORE firing to avoid the notify-before-await race.
        let waiter_notify = Arc::clone(&notify);
        let wait_handle = tokio::spawn(async move {
            waiter_notify.notified().await;
            true
        });
        // Give the waiter a moment to register.
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        fire_authenticated_signal_once(Some(&notify), Some(&latch));
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), wait_handle)
            .await
            .expect("notify must wake waiter within 1s")
            .expect("task must not panic");
        assert!(result);
        assert!(latch.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn test_fire_authenticated_signal_latch_is_one_shot() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let latch = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // First fire flips the latch.
        fire_authenticated_signal_once(Some(&notify), Some(&latch));
        assert!(latch.load(std::sync::atomic::Ordering::Acquire));

        // Second fire is a no-op. We verify by attaching a waiter AFTER the
        // second fire — if the second fire notified waiters, the waiter
        // would never be woken by anything else and the timeout would fire.
        fire_authenticated_signal_once(Some(&notify), Some(&latch));
        let waiter_notify = Arc::clone(&notify);
        let wait = tokio::spawn(async move {
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                waiter_notify.notified(),
            )
            .await
            .is_ok()
        });
        let woken = wait.await.unwrap();
        assert!(
            !woken,
            "second fire must be a no-op — late waiter should NOT wake"
        );
    }

    #[test]
    fn test_fire_authenticated_signal_accepts_none() {
        // Both signal and latch absent — must not panic.
        fire_authenticated_signal_once(None, None);
        // Signal absent with latch present — latch must stay false.
        let latch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        fire_authenticated_signal_once(None, Some(&latch));
        assert!(!latch.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn test_fire_authenticated_signal_partial_none_is_safe() {
        // Only one side present — still a no-op, must not panic.
        let notify = Arc::new(tokio::sync::Notify::new());
        let latch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        fire_authenticated_signal_once(Some(&notify), None);
        fire_authenticated_signal_once(None, Some(&latch));
        // Neither side should have been flipped because the helper requires
        // BOTH to be present (atomic-latch semantics need the pair).
        assert!(!latch.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn test_order_update_connection_error_display_variants() {
        let err = OrderUpdateConnectionError::NoToken;
        assert!(err.to_string().contains("no authentication token"));

        let err = OrderUpdateConnectionError::TokenExpired;
        assert!(err.to_string().contains("token expired"));

        let err = OrderUpdateConnectionError::Tls("test".to_string());
        assert!(err.to_string().contains("TLS"));

        let err = OrderUpdateConnectionError::Connect("refused".to_string());
        assert!(err.to_string().contains("connection failed"));

        let err = OrderUpdateConnectionError::Send("broken pipe".to_string());
        assert!(err.to_string().contains("login message"));

        let err = OrderUpdateConnectionError::AuthFailed("bad token".to_string());
        assert!(err.to_string().contains("auth response indicates failure"));
        assert!(err.to_string().contains("bad token"));

        let err = OrderUpdateConnectionError::AuthTimeout;
        assert!(err.to_string().contains("no auth response"));

        let err = OrderUpdateConnectionError::Read("reset".to_string());
        assert!(err.to_string().contains("read error"));

        let err = OrderUpdateConnectionError::ReadTimeout;
        assert!(err.to_string().contains("read timeout"));
    }

    #[test]
    fn test_backoff_calculation() {
        // Phase 0 Item 4 (operator-locked 2026-05-15): post-fix curve.
        // consecutive_failures=0 OR 1 → 0ms (instant).
        // consecutive_failures=2 → initial (500ms first non-zero attempt).
        // consecutive_failures=3 → 2*initial. Etc.
        let initial = ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS;
        let max = ORDER_UPDATE_RECONNECT_MAX_DELAY_MS;

        assert_eq!(compute_reconnect_backoff_ms(0), 0);
        assert_eq!(compute_reconnect_backoff_ms(1), 0);
        assert_eq!(compute_reconnect_backoff_ms(2), initial);
        assert_eq!(compute_reconnect_backoff_ms(3), initial.saturating_mul(2));
        assert_eq!(compute_reconnect_backoff_ms(4), initial.saturating_mul(4));

        // Large failure count: caps at max.
        assert_eq!(compute_reconnect_backoff_ms(30), max);
        assert_eq!(compute_reconnect_backoff_ms(100), max);
    }

    // Phase 0 Item 4 (operator-locked 2026-05-15) — order-update first
    // reconnect 0ms ratchet. Operator lock pins parity with main-feed
    // `compute_reconnect_base_delay_ms(0, _, _) == 0`. Changing this
    // requires operator re-approval. Anti-regression: locks the 2026-05-15
    // fix in place so no future PR can silently restore 500ms first-retry
    // latency on the only-two-WS-types-ever-allowed product.
    #[test]
    fn test_first_reconnect_attempt_is_zero_ms_instant() {
        assert_eq!(
            compute_reconnect_backoff_ms(1),
            0,
            "First retry (consecutive_failures=1) must be 0ms instant — \
             see Phase 0 Item 4, operator lock 2026-05-15. SubscribeRxGuard-equivalent \
             state is preserved by the order-update WS itself across reconnects, \
             so any non-zero first-attempt delay is pure downtime."
        );
    }

    #[test]
    fn test_max_reconnect_attempts_constant() {
        const _: () = assert!(ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS >= 5);
        const _: () = assert!(ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS <= 20);
    }

    #[test]
    fn test_read_timeout_is_reasonable() {
        // Must be long enough for idle periods but short enough to detect dead connections
        const _: () = assert!(ORDER_UPDATE_READ_TIMEOUT_SECS >= 30);
        const _: () = assert!(ORDER_UPDATE_READ_TIMEOUT_SECS <= 600);
    }

    #[test]
    fn test_reconnect_initial_delay_positive() {
        const _: () = assert!(ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS > 0);
        const _: () = assert!(ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS <= 10000);
    }

    #[test]
    fn test_reconnect_max_delay_greater_than_initial() {
        const _: () =
            assert!(ORDER_UPDATE_RECONNECT_MAX_DELAY_MS > ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS);
    }

    #[test]
    fn test_backoff_does_not_overflow() {
        // Ensure backoff calculation handles large failure counts. Phase 0
        // Item 4 (2026-05-15): the lower-bound `delay > 0` invariant was
        // relaxed to `delay >= 0` because consecutive_failures <= 1 now
        // returns 0ms (instant first retry). Upper bound + non-panic
        // properties are unchanged.
        let max = ORDER_UPDATE_RECONNECT_MAX_DELAY_MS;

        for failures in 0..100_u32 {
            let delay = compute_reconnect_backoff_ms(failures);
            assert!(delay <= max, "delay exceeded max for failures={failures}");
        }
    }

    #[test]
    fn test_error_variants_are_distinct() {
        let errors = [
            OrderUpdateConnectionError::NoToken.to_string(),
            OrderUpdateConnectionError::TokenExpired.to_string(),
            OrderUpdateConnectionError::Tls("x".to_string()).to_string(),
            OrderUpdateConnectionError::Connect("x".to_string()).to_string(),
            OrderUpdateConnectionError::Send("x".to_string()).to_string(),
            OrderUpdateConnectionError::AuthFailed("x".to_string()).to_string(),
            OrderUpdateConnectionError::AuthTimeout.to_string(),
            OrderUpdateConnectionError::Read("x".to_string()).to_string(),
            OrderUpdateConnectionError::ReadTimeout.to_string(),
        ];

        // All error messages should be unique
        for (i, a) in errors.iter().enumerate() {
            for (j, b) in errors.iter().enumerate() {
                if i != j {
                    assert_ne!(a, b, "error variants {i} and {j} have identical messages");
                }
            }
        }
    }

    #[test]
    fn test_error_debug_formatting() {
        let err = OrderUpdateConnectionError::Connect("connection refused".to_string());
        let debug_str = format!("{err:?}");
        assert!(debug_str.contains("Connect"));
        assert!(debug_str.contains("connection refused"));
    }

    #[test]
    fn test_backoff_doubling_pattern() {
        let initial = ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS;
        let max = ORDER_UPDATE_RECONNECT_MAX_DELAY_MS;

        let mut prev_delay = 0_u64;
        for failures in 1..=5_u32 {
            let shift = failures.saturating_sub(1).min(63);
            let delay = initial.saturating_mul(1_u64 << shift).min(max);

            if delay < max && prev_delay > 0 && prev_delay < max {
                assert_eq!(delay, prev_delay * 2, "backoff should double each attempt");
            }
            prev_delay = delay;
        }
    }

    // -----------------------------------------------------------------------
    // compute_reconnect_backoff_ms — extracted pure function
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_reconnect_backoff_zero_failures() {
        // PR #624 (Phase 0 Item 4): first reconnect is 0 ms instant to
        // match main-feed parity. See `websocket-connection-scope-lock.md`
        // reconnect parity table.
        let delay = compute_reconnect_backoff_ms(0);
        assert_eq!(delay, 0);
    }

    #[test]
    fn test_compute_reconnect_backoff_one_failure() {
        // PR #624: `consecutive_failures <= 1` → 0 ms instant.
        let delay = compute_reconnect_backoff_ms(1);
        assert_eq!(delay, 0);
    }

    #[test]
    fn test_compute_reconnect_backoff_two_failures() {
        // PR #624: from the 2nd failure onwards exponential backoff kicks
        // in at `INITIAL * 2^(failures-2)`.
        let delay = compute_reconnect_backoff_ms(2);
        assert_eq!(delay, ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS);
    }

    #[test]
    fn test_compute_reconnect_backoff_three_failures() {
        let delay = compute_reconnect_backoff_ms(3);
        assert_eq!(delay, ORDER_UPDATE_RECONNECT_INITIAL_DELAY_MS * 2);
    }

    #[test]
    fn test_compute_reconnect_backoff_capped_at_max() {
        let delay = compute_reconnect_backoff_ms(50);
        assert_eq!(delay, ORDER_UPDATE_RECONNECT_MAX_DELAY_MS);
    }

    #[test]
    fn test_compute_reconnect_backoff_u32_max() {
        let delay = compute_reconnect_backoff_ms(u32::MAX);
        assert_eq!(delay, ORDER_UPDATE_RECONNECT_MAX_DELAY_MS);
    }

    // -----------------------------------------------------------------------
    // select_read_timeout_secs — extracted pure function
    // -----------------------------------------------------------------------

    #[test]
    fn test_select_read_timeout_always_uses_long_timeout() {
        // Always uses 600s to avoid false reconnects when trader is idle.
        // No market-hours distinction — order WS only sends when orders arrive.
        let during_hours = select_read_timeout_secs(true);
        let off_hours = select_read_timeout_secs(false);
        assert_eq!(during_hours, ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS);
        assert_eq!(off_hours, ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS);
        assert_eq!(during_hours, off_hours);
    }

    // -----------------------------------------------------------------------
    // is_within_market_hours_at & resolve_post_close_sleep_secs (Wave 51)
    // -----------------------------------------------------------------------

    fn wave51_order_update_calendar() -> TradingCalendar {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:45:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_string(),
                name: "Republic Day".to_string(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-01-31".to_string(),
                    name: "Union Budget Saturday".to_string(),
                    session_start_ist: "09:00".to_string(),
                    session_end_ist: "15:45".to_string(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-08".to_string(),
                    name: "Diwali Muhurat".to_string(),
                    session_start_ist: "18:00".to_string(),
                    session_end_ist: "19:15".to_string(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            order_rules_enabled: false,
            days: vec![SpecialDayEntry {
                date: "2026-01-31".to_string(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/BUDGET/2026".to_string(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            }],
            strategy_rules: vec![],
        };
        TradingCalendar::from_config(&cfg)
            .and_then(|cal| cal.with_special_days(&special))
            .expect("wave51 test calendar builds")
    }

    fn ist_datetime(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        min: u32,
        sec: u32,
    ) -> chrono::DateTime<Utc> {
        let naive = chrono::NaiveDate::from_ymd_opt(year, month, day)
            .expect("valid date")
            .and_hms_opt(hour, min, sec)
            .expect("valid time");
        let utc_secs = naive.and_utc().timestamp()
            - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
        chrono::DateTime::from_timestamp(utc_secs, 0).expect("valid utc timestamp")
    }

    #[test]
    fn test_time_before_market_open() {
        let cal = wave51_order_update_calendar();
        let pre_open = ist_datetime(2026, 6, 16, 8, 59, 59);
        assert!(!is_within_market_hours_at(&cal, pre_open));
        assert_eq!(resolve_post_close_sleep_secs(&cal, pre_open.timestamp()), 1);
    }

    #[test]
    fn test_time_at_market_open() {
        let cal = wave51_order_update_calendar();
        let open = ist_datetime(2026, 6, 16, 9, 0, 0);
        assert!(is_within_market_hours_at(&cal, open));
        assert_eq!(resolve_post_close_sleep_secs(&cal, open.timestamp()), 0);
    }

    #[test]
    fn test_time_during_market_hours() {
        let cal = wave51_order_update_calendar();
        let midday = ist_datetime(2026, 6, 16, 12, 30, 0);
        assert!(is_within_market_hours_at(&cal, midday));
        assert_eq!(resolve_post_close_sleep_secs(&cal, midday.timestamp()), 0);
    }

    #[test]
    fn test_weekday_mcx_restart_at_1553_stays_in_session() {
        let cal = wave51_order_update_calendar();
        // 15:53 IST on a regular weekday is inside MCX Choice B evening hours.
        let restart = ist_datetime(2026, 6, 16, 15, 53, 0);
        assert!(is_within_market_hours_at(&cal, restart));
        assert_eq!(resolve_post_close_sleep_secs(&cal, restart.timestamp()), 0);
    }

    #[test]
    fn test_summer_weekday_mcx_close_boundary_2330() {
        let cal = wave51_order_update_calendar();
        // Summer Tuesday 2026-06-16 closes at 23:30:00 IST.
        let before = ist_datetime(2026, 6, 16, 23, 29, 59);
        let at_close = ist_datetime(2026, 6, 16, 23, 30, 0);
        assert!(is_within_market_hours_at(&cal, before));
        assert_eq!(resolve_post_close_sleep_secs(&cal, before.timestamp()), 0);
        assert!(!is_within_market_hours_at(&cal, at_close));
        // 23:30 IST Tuesday -> 09:00 IST Wednesday = 9h 30m = 34_200s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, at_close.timestamp()),
            34_200
        );
    }

    #[test]
    fn test_winter_weekday_mcx_close_boundary_2355() {
        let cal = wave51_order_update_calendar();
        // Winter Tuesday 2026-12-15 stays open past 23:30 and closes at 23:55:00 IST.
        let at_2330 = ist_datetime(2026, 12, 15, 23, 30, 0);
        let before = ist_datetime(2026, 12, 15, 23, 54, 59);
        let at_close = ist_datetime(2026, 12, 15, 23, 55, 0);
        assert!(is_within_market_hours_at(&cal, at_2330));
        assert!(is_within_market_hours_at(&cal, before));
        assert_eq!(resolve_post_close_sleep_secs(&cal, before.timestamp()), 0);
        assert!(!is_within_market_hours_at(&cal, at_close));
        // 23:55 IST Tuesday -> 09:00 IST Wednesday = 9h 05m = 32_700s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, at_close.timestamp()),
            32_700
        );
    }

    #[test]
    fn test_time_midnight() {
        let cal = wave51_order_update_calendar();
        let midnight = ist_datetime(2026, 6, 16, 0, 0, 0);
        assert!(!is_within_market_hours_at(&cal, midnight));
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, midnight.timestamp()),
            9 * 3_600
        );
    }

    // -----------------------------------------------------------------------
    // decide_reconnect_action — extracted pure function
    // -----------------------------------------------------------------------

    #[test]
    fn test_reconnect_action_timeout_outside_hours_resets() {
        let action = decide_reconnect_action(true, false, 5);
        assert_eq!(action, ReconnectAction::ResetAndReconnect);
    }

    #[test]
    fn test_reconnect_action_timeout_during_hours_increments() {
        let action = decide_reconnect_action(true, true, 3);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_non_timeout_during_hours_increments() {
        let action = decide_reconnect_action(false, true, 3);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_non_timeout_outside_hours_increments() {
        let action = decide_reconnect_action(false, false, 3);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_never_exhausted_during_market_hours() {
        // During market hours, NEVER give up — infinite resilience mode.
        let action = decide_reconnect_action(false, true, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS + 1);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_exhausted_outside_market_hours() {
        // Outside market hours, respect the max attempts limit.
        let action = decide_reconnect_action(false, false, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS + 1);
        assert_eq!(action, ReconnectAction::Exhausted);
    }

    #[test]
    fn test_reconnect_action_at_max_not_exhausted() {
        let action = decide_reconnect_action(false, true, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_timeout_outside_hours_even_at_max() {
        // Off-hours timeout always resets, even if we're at max attempts
        let action = decide_reconnect_action(true, false, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS + 1);
        assert_eq!(action, ReconnectAction::ResetAndReconnect);
    }

    // -----------------------------------------------------------------------
    // OrderUpdateConnectionError — additional coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_error_is_read_timeout_check() {
        // Verify the pattern matching used in reconnect logic
        let timeout = OrderUpdateConnectionError::ReadTimeout;
        assert!(matches!(timeout, OrderUpdateConnectionError::ReadTimeout));

        let connect = OrderUpdateConnectionError::Connect("test".to_string());
        assert!(!matches!(connect, OrderUpdateConnectionError::ReadTimeout));
    }

    #[test]
    fn test_no_token_error_display() {
        let err = OrderUpdateConnectionError::NoToken;
        assert_eq!(err.to_string(), "no authentication token available");
    }

    #[test]
    fn test_token_expired_error_display() {
        let err = OrderUpdateConnectionError::TokenExpired;
        assert_eq!(err.to_string(), "authentication token expired");
    }

    #[test]
    fn test_read_timeout_error_display_contains_timeout_value() {
        let err = OrderUpdateConnectionError::ReadTimeout;
        let msg = err.to_string();
        assert!(
            msg.contains(&ORDER_UPDATE_READ_TIMEOUT_SECS.to_string()),
            "ReadTimeout message should contain the timeout value"
        );
    }

    #[test]
    fn test_tls_error_display() {
        let err = OrderUpdateConnectionError::Tls("cert expired".to_string());
        let msg = err.to_string();
        assert!(msg.contains("TLS"));
        assert!(msg.contains("cert expired"));
    }

    #[test]
    fn test_send_error_display() {
        let err = OrderUpdateConnectionError::Send("broken pipe".to_string());
        let msg = err.to_string();
        assert!(msg.contains("login message"));
        assert!(msg.contains("broken pipe"));
    }

    // -----------------------------------------------------------------------
    // compute_reconnect_backoff_ms — additional edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_reconnect_backoff_monotonically_increases() {
        let mut prev = 0_u64;
        for failures in 0..=10 {
            let delay = compute_reconnect_backoff_ms(failures);
            assert!(
                delay >= prev,
                "backoff must not decrease: {prev} -> {delay} at failures={failures}"
            );
            prev = delay;
        }
    }

    #[test]
    fn test_compute_reconnect_backoff_always_non_negative() {
        // PR #624: the first two attempts return 0 by design (instant
        // first reconnect). Beyond that the exponential progression
        // must stay strictly positive and bounded by the configured cap.
        assert_eq!(compute_reconnect_backoff_ms(0), 0);
        assert_eq!(compute_reconnect_backoff_ms(1), 0);
        for failures in 2..=100 {
            let delay = compute_reconnect_backoff_ms(failures);
            assert!(
                delay > 0 && delay <= ORDER_UPDATE_RECONNECT_MAX_DELAY_MS,
                "backoff for failures={failures} must be in (0, {ORDER_UPDATE_RECONNECT_MAX_DELAY_MS}], got {delay}"
            );
        }
    }

    #[test]
    fn test_compute_reconnect_backoff_capped_consistently() {
        // Once capped, all higher failure counts return the same max
        let max_delay = ORDER_UPDATE_RECONNECT_MAX_DELAY_MS;
        let high = compute_reconnect_backoff_ms(30);
        let higher = compute_reconnect_backoff_ms(50);
        let highest = compute_reconnect_backoff_ms(u32::MAX);
        assert_eq!(high, max_delay);
        assert_eq!(higher, max_delay);
        assert_eq!(highest, max_delay);
    }

    // -----------------------------------------------------------------------
    // select_read_timeout_secs — additional coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_select_read_timeout_returns_600s_regardless_of_input() {
        // Both true and false must return the same long timeout (600s).
        // This prevents false reconnects when no orders are placed.
        assert_eq!(
            select_read_timeout_secs(true),
            ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS
        );
        assert_eq!(
            select_read_timeout_secs(false),
            ORDER_UPDATE_OFF_HOURS_READ_TIMEOUT_SECS
        );
    }

    // -----------------------------------------------------------------------
    // is_within_market_hours_at & resolve_post_close_sleep_secs — special days
    // -----------------------------------------------------------------------

    #[test]
    fn test_time_at_0915_and_1530_and_2359_regular_weekday() {
        let cal = wave51_order_update_calendar();
        assert!(is_within_market_hours_at(
            &cal,
            ist_datetime(2026, 6, 16, 9, 15, 0)
        ));
        assert!(is_within_market_hours_at(
            &cal,
            ist_datetime(2026, 6, 16, 15, 30, 0)
        ));
        assert!(is_within_market_hours_at(
            &cal,
            ist_datetime(2026, 6, 16, 16, 0, 0)
        ));
        assert!(!is_within_market_hours_at(
            &cal,
            ist_datetime(2026, 6, 16, 23, 59, 59)
        ));
    }

    #[test]
    fn test_budget_saturday_fullday_closes_at_1545_no_mcx_evening() {
        let cal = wave51_order_update_calendar();
        // Union Budget Saturday 2026-01-31 (winter Saturday FullDay):
        // open 09:00..15:45 IST only — NO MCX evening session because COMEX/NYMEX is closed.
        let before_open = ist_datetime(2026, 1, 31, 8, 59, 59);
        let at_open = ist_datetime(2026, 1, 31, 9, 0, 0);
        let before_close = ist_datetime(2026, 1, 31, 15, 44, 59);
        let at_close = ist_datetime(2026, 1, 31, 15, 45, 0);
        let evening = ist_datetime(2026, 1, 31, 20, 0, 0);

        assert!(!is_within_market_hours_at(&cal, before_open));
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, before_open.timestamp()),
            1
        );
        assert!(is_within_market_hours_at(&cal, at_open));
        assert_eq!(resolve_post_close_sleep_secs(&cal, at_open.timestamp()), 0);
        assert!(is_within_market_hours_at(&cal, before_close));
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, before_close.timestamp()),
            0
        );
        assert!(!is_within_market_hours_at(&cal, at_close));
        assert!(!is_within_market_hours_at(&cal, evening));
        // Saturday 15:45 IST -> Monday 2026-02-02 09:00 IST = 41h 15m = 148_500s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, at_close.timestamp()),
            41 * 3_600 + 15 * 60
        );
    }

    #[test]
    fn test_diwali_sunday_muhurat_and_closed_holiday_and_weekend() {
        let cal = wave51_order_update_calendar();
        // Diwali Sunday 2026-11-08 Muhurat 18:00..19:15 IST.
        let sun_before = ist_datetime(2026, 11, 8, 17, 59, 59);
        let sun_start = ist_datetime(2026, 11, 8, 18, 0, 0);
        let sun_last = ist_datetime(2026, 11, 8, 19, 14, 59);
        let sun_end = ist_datetime(2026, 11, 8, 19, 15, 0);
        assert!(!is_within_market_hours_at(&cal, sun_before));
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, sun_before.timestamp()),
            1
        );
        assert!(is_within_market_hours_at(&cal, sun_start));
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, sun_start.timestamp()),
            0
        );
        assert!(is_within_market_hours_at(&cal, sun_last));
        assert!(!is_within_market_hours_at(&cal, sun_end));
        // Sunday 19:15 IST -> Monday 2026-11-09 09:00 IST = 13h 45m = 49_500s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, sun_end.timestamp()),
            13 * 3_600 + 45 * 60
        );

        // Closed NSE holiday: Republic Day Monday 2026-01-26.
        let hol_midday = ist_datetime(2026, 1, 26, 12, 0, 0);
        let hol_evening = ist_datetime(2026, 1, 26, 20, 0, 0);
        assert!(!is_within_market_hours_at(&cal, hol_midday));
        assert!(!is_within_market_hours_at(&cal, hol_evening));
        // Monday 12:00 IST -> Tuesday 2026-01-27 09:00 IST = 21h = 75_600s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, hol_midday.timestamp()),
            21 * 3_600
        );

        // Closed regular Saturday 2026-06-20.
        let sat_midday = ist_datetime(2026, 6, 20, 12, 0, 0);
        assert!(!is_within_market_hours_at(&cal, sat_midday));
        // Saturday 12:00 IST -> Monday 2026-06-22 09:00 IST = 45h = 162_000s.
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, sat_midday.timestamp()),
            45 * 3_600
        );
    }

    // -----------------------------------------------------------------------
    // decide_reconnect_action — exhaustive matrix
    // -----------------------------------------------------------------------

    #[test]
    fn test_reconnect_action_exhausted_outside_hours_non_timeout() {
        // Non-timeout outside hours at max+1 → exhausted (timeout check is first)
        let action = decide_reconnect_action(false, false, ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS + 1);
        assert_eq!(action, ReconnectAction::Exhausted);
    }

    #[test]
    fn test_reconnect_action_zero_failures_increments() {
        // First failure (tentative_failures=1) should increment
        let action = decide_reconnect_action(false, true, 1);
        assert_eq!(action, ReconnectAction::IncrementAndRetry);
    }

    #[test]
    fn test_reconnect_action_timeout_outside_hours_at_zero_failures() {
        let action = decide_reconnect_action(true, false, 0);
        assert_eq!(action, ReconnectAction::ResetAndReconnect);
    }

    // -----------------------------------------------------------------------
    // Post-close fallback constant & out-of-range calendar guard
    // -----------------------------------------------------------------------

    #[test]
    fn test_post_close_fallback_sleep_constant_and_out_of_range_fallback() {
        let cal = wave51_order_update_calendar();
        assert_eq!(ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS, 3_600);
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, i64::MAX),
            ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS
        );
    }

    // -----------------------------------------------------------------------
    // ReconnectAction derive coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_reconnect_action_debug() {
        let action = ReconnectAction::ResetAndReconnect;
        let debug = format!("{action:?}");
        assert!(debug.contains("ResetAndReconnect"));
    }

    #[test]
    fn test_reconnect_action_all_variants_distinct() {
        let variants = [
            ReconnectAction::ResetAndReconnect,
            ReconnectAction::IncrementAndRetry,
            ReconnectAction::Exhausted,
        ];
        for (i, a) in variants.iter().enumerate() {
            for (j, b) in variants.iter().enumerate() {
                if i != j {
                    assert_ne!(a, b, "variants {i} and {j} must be distinct");
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // classify_auth_response — auth validation (H3)
    // -----------------------------------------------------------------------

    /// Tests auth validation logic for the order update WebSocket.
    ///
    /// After sending LoginReq (MsgCode 42), the server responds with JSON.
    /// `classify_auth_response` classifies the response as success or failure.
    #[test]
    fn test_order_update_ws_auth_validation() {
        // Dhan REST-style error response — auth failure with errorCode.
        let dhan_error = r#"{"errorType":"AUTHENTICATION_ERROR","errorCode":"DH-901","errorMessage":"Invalid access token"}"#;
        let result = classify_auth_response(dhan_error);
        assert_eq!(
            result,
            AuthResponseKind::Failed("DH-901: Invalid access token".to_string())
        );

        // Valid order update message — should be treated as success (auth passed).
        let order_update = r#"{"Data":{"OrderNo":"123","Status":"TRADED"},"Type":"order_alert"}"#;
        let result = classify_auth_response(order_update);
        assert_eq!(result, AuthResponseKind::Success);

        // Empty JSON object — no error fields, treat as success (ack).
        let empty_json = "{}";
        let result = classify_auth_response(empty_json);
        assert_eq!(result, AuthResponseKind::Success);

        // Non-JSON error text from server.
        let text_error = "Unauthorized: invalid token";
        let result = classify_auth_response(text_error);
        assert!(matches!(result, AuthResponseKind::Failed(_)));

        // Non-JSON non-error text — treat as success.
        let text_ok = "connected";
        let result = classify_auth_response(text_ok);
        assert_eq!(result, AuthResponseKind::Success);
    }

    #[test]
    fn test_classify_auth_response_dhan_error_code() {
        // Dhan REST error format: {"errorType": "...", "errorCode": "...", "errorMessage": "..."}
        let json = r#"{"errorType":"DATA_API_ERROR","errorCode":"DH-904","errorMessage":"Rate limit exceeded"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("DH-904: Rate limit exceeded".to_string())
        );
    }

    /// A numeric `errorCode`, or an `errorType` alone, used to be filed as a
    /// harmless non-order message at debug level.
    #[test]
    fn test_regression_auth_error_code_reads_a_number_and_an_error_type() {
        for (json, reason) in [
            (
                r#"{"errorCode":807,"errorMessage":"token expired"}"#,
                "807: token expired",
            ),
            (r#"{"errorType":"INVALID_AUTH"}"#, "INVALID_AUTH: unknown"),
            (
                r#"{"errorCode":0,"errorType":"INVALID_AUTH"}"#,
                "INVALID_AUTH: unknown",
            ),
            (
                r#"{"errorCode":"  ","errorType":"INVALID_AUTH"}"#,
                "INVALID_AUTH: unknown",
            ),
        ] {
            assert_eq!(
                classify_auth_response(json),
                AuthResponseKind::Failed(reason.to_string()),
                "{json}"
            );
        }
        // No error named: an accepted login, as before.
        for json in [
            r#"{"errorCode":0}"#,
            r#"{"errorCode":""}"#,
            r#"{"errorCode":"   "}"#,
            r#"{"errorCode":null,"errorType":null}"#,
            r#"{"errorType":" "}"#,
        ] {
            assert_eq!(
                classify_auth_response(json),
                AuthResponseKind::Success,
                "{json}"
            );
        }
    }

    #[test]
    fn test_classify_auth_response_error_code_without_message() {
        let json = r#"{"errorCode":"DH-901"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("DH-901: unknown".to_string())
        );
    }

    #[test]
    fn test_classify_auth_response_generic_error_field_string() {
        let json = r#"{"error":"authentication failed"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("authentication failed".to_string())
        );
    }

    #[test]
    fn test_classify_auth_response_generic_error_field_object() {
        let json = r#"{"error":{"code":401,"message":"unauthorized"}}"#;
        let result = classify_auth_response(json);
        match result {
            AuthResponseKind::Failed(reason) => {
                assert!(reason.contains("401"));
                assert!(reason.contains("unauthorized"));
            }
            AuthResponseKind::Success => panic!("expected failure"),
        }
    }

    #[test]
    fn test_classify_auth_response_status_field_failure() {
        let json = r#"{"status":"error","message":"token expired"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("status: error".to_string())
        );
    }

    #[test]
    fn test_classify_auth_response_status_field_failed() {
        let json = r#"{"status":"failed"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("status: failed".to_string())
        );
    }

    #[test]
    fn test_classify_auth_response_status_field_denied() {
        let json = r#"{"status":"access denied"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("status: access denied".to_string())
        );
    }

    #[test]
    fn test_classify_auth_response_status_field_success() {
        // Status that does NOT indicate failure should be treated as success.
        let json = r#"{"status":"ok"}"#;
        let result = classify_auth_response(json);
        assert_eq!(result, AuthResponseKind::Success);
    }

    #[test]
    fn test_classify_auth_response_non_json_error_keywords() {
        let inputs_and_expected = [
            ("Error: connection refused", true),
            ("unauthorized access", true),
            ("access denied by server", true),
            ("welcome to the server", false),
            ("pong", false),
            ("", false),
        ];

        for (input, should_fail) in inputs_and_expected {
            let result = classify_auth_response(input);
            if should_fail {
                assert!(
                    matches!(result, AuthResponseKind::Failed(_)),
                    "expected failure for: {input}"
                );
            } else {
                assert_eq!(
                    result,
                    AuthResponseKind::Success,
                    "expected success for: {input}"
                );
            }
        }
    }

    #[test]
    fn test_classify_auth_response_valid_order_update_is_success() {
        // If the first message after login is already an order update, auth succeeded.
        let json = r#"{
            "Data": {
                "OrderNo": "999",
                "Status": "PENDING",
                "Symbol": "NIFTY"
            },
            "Type": "order_alert"
        }"#;
        let result = classify_auth_response(json);
        assert_eq!(result, AuthResponseKind::Success);
    }

    #[test]
    fn test_classify_auth_response_error_code_takes_precedence_over_status() {
        // errorCode should be detected before status field.
        let json = r#"{"errorCode":"DH-901","errorMessage":"bad token","status":"ok"}"#;
        let result = classify_auth_response(json);
        assert_eq!(
            result,
            AuthResponseKind::Failed("DH-901: bad token".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // truncate_for_log — pure function
    // -----------------------------------------------------------------------

    #[test]
    fn test_truncate_for_log_short_string() {
        let s = "hello";
        assert_eq!(truncate_for_log(s, 200), "hello");
    }

    #[test]
    fn test_truncate_for_log_exact_length() {
        let s = "abcde";
        assert_eq!(truncate_for_log(s, 5), "abcde");
    }

    #[test]
    fn test_truncate_for_log_long_string() {
        let s = "a".repeat(300);
        let truncated = truncate_for_log(&s, 200);
        assert_eq!(truncated.len(), 200);
    }

    #[test]
    fn test_truncate_for_log_empty_string() {
        assert_eq!(truncate_for_log("", 200), "");
    }

    #[test]
    fn test_truncate_for_log_multibyte_boundary() {
        // Multi-byte character that would be split at max_len.
        let s = "abc\u{00E9}def"; // 'e' with accent = 2 bytes in UTF-8
        // "abc" = 3 bytes, "\u{00E9}" = 2 bytes (bytes 3-4), "def" = 3 bytes
        // Truncate at 4 would split the multi-byte char — should back up to 3.
        let truncated = truncate_for_log(s, 4);
        assert!(truncated.len() <= 4);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    // -----------------------------------------------------------------------
    // AuthResponseKind — derive coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_auth_response_kind_debug() {
        let success = AuthResponseKind::Success;
        assert!(format!("{success:?}").contains("Success"));

        let failed = AuthResponseKind::Failed("reason".to_string());
        assert!(format!("{failed:?}").contains("Failed"));
        assert!(format!("{failed:?}").contains("reason"));
    }

    #[test]
    fn test_auth_response_kind_eq() {
        assert_eq!(AuthResponseKind::Success, AuthResponseKind::Success);
        assert_eq!(
            AuthResponseKind::Failed("a".to_string()),
            AuthResponseKind::Failed("a".to_string())
        );
        assert_ne!(
            AuthResponseKind::Success,
            AuthResponseKind::Failed("a".to_string())
        );
        assert_ne!(
            AuthResponseKind::Failed("a".to_string()),
            AuthResponseKind::Failed("b".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // AuthFailed / AuthTimeout error variants — display coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_auth_failed_error_display() {
        let err = OrderUpdateConnectionError::AuthFailed("DH-901: bad token".to_string());
        let msg = err.to_string();
        assert!(msg.contains("auth response indicates failure"));
        assert!(msg.contains("DH-901: bad token"));
    }

    #[test]
    fn test_auth_timeout_error_display() {
        let err = OrderUpdateConnectionError::AuthTimeout;
        let msg = err.to_string();
        assert!(msg.contains("no auth response"));
        assert!(
            msg.contains(&ORDER_UPDATE_AUTH_TIMEOUT_SECS.to_string()),
            "AuthTimeout message should contain the timeout value"
        );
    }

    #[test]
    fn test_auth_failed_debug_formatting() {
        let err = OrderUpdateConnectionError::AuthFailed("test reason".to_string());
        let debug = format!("{err:?}");
        assert!(debug.contains("AuthFailed"));
        assert!(debug.contains("test reason"));
    }

    #[test]
    fn test_auth_timeout_debug_formatting() {
        let err = OrderUpdateConnectionError::AuthTimeout;
        let debug = format!("{err:?}");
        assert!(debug.contains("AuthTimeout"));
    }

    // -----------------------------------------------------------------------
    // 2026-07-06 RC1 — should_page_outage (in-loop [HIGH] page decision)
    // -----------------------------------------------------------------------

    #[test]
    fn test_should_page_outage_fires_at_threshold_in_market() {
        assert!(should_page_outage(true, 3, false));
    }

    #[test]
    fn test_should_page_outage_below_threshold_is_silent() {
        assert!(!should_page_outage(true, 1, false));
        assert!(!should_page_outage(true, 2, false));
    }

    #[test]
    fn test_should_page_outage_never_off_hours() {
        // Rule 3: off-hours failures never page HIGH — the existing
        // off-hours Low/audit semantics stand.
        assert!(!should_page_outage(false, 3, false));
        assert!(!should_page_outage(false, 100, false));
    }

    #[test]
    fn test_should_page_outage_edge_triggered_once_per_episode() {
        // Rule 4: the per-episode latch suppresses re-pages while the
        // streak keeps climbing.
        assert!(!should_page_outage(true, 4, true));
        assert!(!should_page_outage(true, 50, true));
    }

    #[test]
    fn test_should_page_outage_fires_on_first_in_market_failure_after_off_hours_streak() {
        // The `>=` (not `==`) comparison: a streak accumulated off-hours
        // pages on the FIRST in-market failure after 09:00 IST.
        assert!(should_page_outage(true, 7, false));
    }

    #[test]
    fn test_should_page_outage_at_u32_max_saturation() {
        // The streak uses saturating_add; the decision must hold at the cap.
        assert!(should_page_outage(true, u32::MAX, false));
    }

    // -----------------------------------------------------------------------
    // 2026-07-06 RC1 — streak_after_clean_close (hostile-review fix: a
    // sub-stability clean close is a FAILURE — Dhan's documented
    // auth-rejection delivery is a clean Close frame)
    // -----------------------------------------------------------------------

    #[test]
    fn test_streak_after_clean_close_counts_as_failure_when_unstable() {
        // A session that ended BEFORE the 60s stability window increments the
        // streak — the original reset-to-zero made the HIGH page unreachable
        // for a pure clean-close dead-token regime.
        assert_eq!(streak_after_clean_close(0, false), 1);
        assert_eq!(streak_after_clean_close(5, false), 6);
    }

    #[test]
    fn test_streak_after_clean_close_mixed_regime_reaches_page_threshold() {
        // The hostile-review mixed regime: 2 transport errors then one clean
        // close, repeating, must NOT perpetually defeat the 3-failure page.
        let streak = streak_after_clean_close(2, false);
        assert_eq!(streak, 3);
        assert!(should_page_outage(true, streak, false));
    }

    #[test]
    fn test_streak_after_clean_close_resets_after_stable_session() {
        // Surviving the stability window ends the episode — a normal
        // idle-day clean close (session lived minutes/hours) never counts.
        assert_eq!(streak_after_clean_close(5, true), 0);
        assert_eq!(streak_after_clean_close(0, true), 0);
    }

    #[test]
    fn test_streak_after_clean_close_saturates_at_u32_max() {
        assert_eq!(streak_after_clean_close(u32::MAX, false), u32::MAX);
    }

    // -----------------------------------------------------------------------
    // 2026-07-06 RC2 — should_emit_stable_recovery (honest recovery signal)
    // -----------------------------------------------------------------------

    #[test]
    fn test_should_emit_stable_recovery_requires_prior_failures() {
        // A fresh connect (failures 0) surviving 60s is normal operation,
        // not a recovery — no Telegram.
        assert!(!should_emit_stable_recovery(0));
        assert!(should_emit_stable_recovery(1));
        assert!(should_emit_stable_recovery(39));
    }

    // -----------------------------------------------------------------------
    // 2026-07-06 hostile-review medium B — stability-window BOUNDARY tests
    // (59s vs 60s vs 61s). Exercises the REAL mechanism: a `Sleep` built
    // from the same `stability_window()` the production select arm pins,
    // driven under paused tokio time.
    // -----------------------------------------------------------------------

    /// Polls a pinned `Sleep` once with a noop waker. The first poll
    /// registers the timer with the (paused) driver so `time::advance`
    /// can complete it — mirrors how the production select arm polls the
    /// pinned stability sleep.
    fn poll_stability_sleep_once(
        sleep: &mut std::pin::Pin<&mut tokio::time::Sleep>,
    ) -> std::task::Poll<()> {
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        sleep.as_mut().poll(&mut cx)
    }

    #[test]
    fn test_stability_window_is_the_pinned_60s_constant() {
        assert_eq!(
            stability_window(),
            Duration::from_secs(ORDER_UPDATE_RECONNECT_STABILITY_SECS),
            "stability_window() must derive from the pinned constant"
        );
        assert_eq!(
            stability_window().as_secs(),
            60,
            "the stability window must stay 60s — far beyond the observed \
             ~10ms die-after-login window, far below the 14400s watchdog"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_stability_boundary_59s_is_not_stable() {
        let sleep = time::sleep(stability_window());
        tokio::pin!(sleep);
        assert!(
            poll_stability_sleep_once(&mut sleep).is_pending(),
            "a fresh session must not count as stable at 0s"
        );
        time::advance(Duration::from_secs(59)).await;
        assert!(
            poll_stability_sleep_once(&mut sleep).is_pending(),
            "a session dying at 59s must NOT count as stable — the \
             2026-07-06 incident sockets died ~10ms after login; anything \
             short of the full window is an unstable session (the streak \
             keeps growing, the recovery Telegram must not fire)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_stability_boundary_60s_is_stable() {
        let sleep = time::sleep(stability_window());
        tokio::pin!(sleep);
        assert!(poll_stability_sleep_once(&mut sleep).is_pending());
        time::advance(Duration::from_secs(60)).await;
        assert!(
            poll_stability_sleep_once(&mut sleep).is_ready(),
            "surviving EXACTLY the 60s window flips the stability arm ready \
             — this is the boundary where the streak resets and the page \
             latch re-arms"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_stability_boundary_61s_is_stable() {
        let sleep = time::sleep(stability_window());
        tokio::pin!(sleep);
        assert!(poll_stability_sleep_once(&mut sleep).is_pending());
        time::advance(Duration::from_secs(61)).await;
        assert!(
            poll_stability_sleep_once(&mut sleep).is_ready(),
            "any survival beyond the window remains stable (monotonic)"
        );
    }

    // -----------------------------------------------------------------------
    // 2026-07-06 — outage paging constants pinned
    // -----------------------------------------------------------------------

    #[test]
    fn test_outage_constants_pinned() {
        // Threshold 3: with the 0/0/500ms backoff ladder the HIGH page lands
        // ~1s into a genuine outage; anything shorter is absorbed silently.
        assert_eq!(ORDER_UPDATE_OUTAGE_PAGE_FAILURE_THRESHOLD, 3);
        // Stability 60s: far beyond the observed die-after-login window
        // (~10ms, 2026-07-06 incident), far below the activity watchdog.
        assert_eq!(ORDER_UPDATE_RECONNECT_STABILITY_SECS, 60);
        assert!(
            ORDER_UPDATE_RECONNECT_STABILITY_SECS < WATCHDOG_THRESHOLD_ORDER_UPDATE_SECS,
            "the stability window must complete well before the activity \
             watchdog could kill a healthy idle socket"
        );
    }

    // -----------------------------------------------------------------------
    // Refuter-A M1 (2026-07-14) — oversized frames never reach auth classify
    // -----------------------------------------------------------------------

    /// `FrameTooLarge` is a distinct, matchable variant — the read-loop's
    /// early arm depends on matching it BEFORE the generic parse-error arm.
    #[test]
    fn test_frame_too_large_error_variant_is_matchable() {
        let oversized = "x".repeat(crate::parser::order_update::ORDER_UPDATE_MAX_FRAME_BYTES + 1);
        match parse_order_update(&oversized) {
            Err(OrderUpdateParseError::FrameTooLarge { len }) => {
                assert_eq!(len, oversized.len());
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    /// Source-order ratchet: inside the read-loop frame arm, the
    /// `FrameTooLarge` early match must precede the
    /// `classify_auth_response(&text)` call — an oversized/hostile frame
    /// must never be re-parsed into a false `AuthFailed` that breaks the
    /// connection loop.
    #[test]
    fn test_frame_too_large_arm_precedes_auth_classification() {
        let src = include_str!("order_update_connection.rs");
        let prod = production_source(src);
        let arm_region = &prod[prod
            .find("match parse_order_update(&text)")
            .expect("frame parse match must exist in the read loop")..];
        let too_large = arm_region
            .find("OrderUpdateParseError::FrameTooLarge")
            .expect("FrameTooLarge arm must exist in the frame match");
        let classify = arm_region
            .find("classify_auth_response(&text)")
            .expect("auth classification call must exist");
        assert!(
            too_large < classify,
            "the FrameTooLarge arm must be matched BEFORE \
             classify_auth_response — never auth-classify an oversized frame"
        );
        assert!(
            arm_region[too_large..classify].contains("tv_order_update_frames_dropped_total"),
            "the FrameTooLarge arm must count the dropped frame"
        );
    }

    /// ORDER-EVT-02: the excerpt must redact the client id VALUE while
    /// KEEPING the key. A schema fix needs to see which keys the frame
    /// carried; a removed key would misrepresent the frame it is meant to
    /// document.
    #[test]
    fn test_hollow_excerpt_redacts_client_id_value_but_keeps_the_key() {
        let raw = r#"{"Data":{"DhanClientId":"1106656882","MktType":"XX"}}"#;
        let out = redacted_frame_excerpt(raw);
        assert!(
            !out.contains("1106656882"),
            "the account id must never reach a log sink: {out}"
        );
        assert!(
            out.contains("DhanClientId"),
            "the KEY must survive — the excerpt exists to show the key set: {out}"
        );
        assert!(
            out.contains("<redacted>"),
            "redaction must be visible: {out}"
        );
        assert!(
            out.contains("\"MktType\":\"XX\""),
            "every other field must pass through verbatim: {out}"
        );
    }

    /// A frame with no client id at all passes through unchanged — the
    /// redactor must not mangle the common case.
    #[test]
    fn test_hollow_excerpt_passes_through_a_frame_with_no_client_id() {
        let raw = r#"{"Data":{"RefLtp":11.15,"TickSize":0.05}}"#;
        assert_eq!(redacted_frame_excerpt(raw), raw);
    }

    /// Review 2026-10-28: the parser now reads camelCase frames, so the
    /// excerpt must redact `clientId` / `dhanClientId` too, a bare numeric
    /// value as well as a string, and must keep walking past an occurrence
    /// that is not a key/value pair.
    #[test]
    fn test_hollow_excerpt_redacts_every_client_id_casing_and_value_shape() {
        let id = "1106656882";
        let frames = [
            format!(r#"{{"Data":{{"clientId":"{id}","mktType":"XX"}}}}"#),
            format!(r#"{{"Data":{{"dhanClientId":"{id}","mktType":"XX"}}}}"#),
            format!(r#"{{"Data":{{"ClientId": {id},"MktType":"XX"}}}}"#),
            format!(r#"{{"Data":{{"clientId":-{id},"MktType":"XX"}}}}"#),
            format!(r#"{{"Data":{{"client_id" : "{id}","MktType":"XX"}}}}"#),
            format!(r#"{{"Data":{{"CLIENTID":"{id}","MktType":"XX"}}}}"#),
            // The word inside another value first, then the real key.
            format!(r#"{{"Data":{{"Remarks":"clientId","ClientId":"{id}"}}}}"#),
            // A non-value occurrence (`null`) does not stop the walk.
            format!(r#"{{"Data":{{"ClientId":null,"clientId":"{id}"}}}}"#),
            // Two keys, both redacted.
            format!(r#"{{"Data":{{"ClientId":"{id}","clientId":{id}}}}}"#),
            // An escaped quote inside the value does not end it early.
            format!(r#"{{"Data":{{"clientId":"{id}\"{id}","X":"Y"}}}}"#),
        ];
        for raw in &frames {
            let out = redacted_frame_excerpt(raw);
            assert!(
                !out.contains(id),
                "the account id reached the excerpt: {out}"
            );
            assert!(
                out.contains("<redacted>"),
                "redaction must be visible: {out}"
            );
            assert!(
                out.to_ascii_lowercase().contains("clientid")
                    || out.to_ascii_lowercase().contains("client_id"),
                "the KEY must survive: {out}"
            );
        }
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"clientId":1106656882,"mktType":"XX"}}"#),
            r#"{"Data":{"clientId":<redacted>,"mktType":"XX"}}"#
        );
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"Remarks":"clientId","ClientId":"7"}}"#),
            r#"{"Data":{"Remarks":"clientId","ClientId":"<redacted>"}}"#
        );
        // Exact redaction with spaces around colon (colon > 0, ws > 0) and suffix after key (kq > 0).
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"client_id" : "1106656882","MktType":"XX"}}"#),
            r#"{"Data":{"client_id" : "<redacted>","MktType":"XX"}}"#
        );
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"ClientId": 1106656882,"MktType":"XX"}}"#),
            r#"{"Data":{"ClientId": <redacted>,"MktType":"XX"}}"#
        );
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"clientIdKey"  :  "1106656882"}}"#),
            r#"{"Data":{"clientIdKey"  :  "<redacted>"}}"#
        );
        assert_eq!(
            redacted_frame_excerpt(r#"{"Data":{"clientId":-1106656882}}"#),
            r#"{"Data":{"clientId":<redacted>}}"#
        );
        // `null`, booleans, empty value, and non-numeric leading dot/plus pass through verbatim.
        for verbatim in [
            r#"{"Data":{"clientId":null,"MktType":"XX"}}"#,
            r#"{"clientId":"#,
            r#"{"clientId":.5}"#,
            r#"{"clientId":+5}"#,
        ] {
            assert_eq!(
                redacted_frame_excerpt(verbatim),
                verbatim,
                "non-account value must not be redacted: {verbatim}"
            );
        }
    }

    /// The bound exists so a malformed-frame storm cannot flood the sink.
    #[test]
    fn test_hollow_excerpt_is_length_bounded() {
        // Exact 1024-byte input must pass through untouched without truncation.
        let exact = "a".repeat(ORDER_UPDATE_EXCERPT_MAX_BYTES);
        assert_eq!(exact.len(), 1024);
        assert_eq!(
            redacted_frame_excerpt(&exact),
            exact,
            "exact 1024-byte excerpt must not be truncated"
        );

        // Over-cap ASCII input keeps exact 1024-byte prefix + truncation marker.
        let over = format!("HEAD{}", "x".repeat(ORDER_UPDATE_EXCERPT_MAX_BYTES + 50));
        let out_over = redacted_frame_excerpt(&over);
        let prefix = out_over
            .strip_suffix("…[truncated]")
            .expect("over-cap excerpt must end with truncation marker");
        assert_eq!(
            prefix.len(),
            ORDER_UPDATE_EXCERPT_MAX_BYTES,
            "truncated prefix must keep exact max byte budget"
        );
        assert!(prefix.starts_with("HEAD"));
        assert_eq!(prefix, &over[..ORDER_UPDATE_EXCERPT_MAX_BYTES]);

        let raw = format!(r#"{{"Data":{{"Remarks":"{}"}}}}"#, "x".repeat(4096));
        let out = redacted_frame_excerpt(&raw);
        assert!(
            out.len() <= ORDER_UPDATE_EXCERPT_MAX_BYTES + 16,
            "excerpt must stay bounded, got {} bytes",
            out.len()
        );
        assert!(out.ends_with("…[truncated]"), "truncation must be visible");
    }

    /// Truncation must land on a CHARACTER boundary. A multi-byte symbol
    /// name near the cut would panic a byte-index `truncate`, and this
    /// logging path runs inside the order-update read loop.
    #[test]
    fn test_hollow_excerpt_truncates_on_a_char_boundary_not_a_byte_index() {
        // '₹' is 3 bytes, so a naive byte cut lands mid-character.
        let raw = format!(r#"{{"Data":{{"Remarks":"{}"}}}}"#, "₹".repeat(2048));
        let out = redacted_frame_excerpt(&raw);
        assert!(out.ends_with("…[truncated]"));
        // Reaching here without a panic IS the assertion; this re-states it.
        assert!(out.is_char_boundary(out.len()));
    }

    /// The detector's own condition, stated as a test so the three-field
    /// AND cannot silently become an OR: a frame missing ONLY the status
    /// is a partial update, not a hollow decode, and must NOT fire.
    #[test]
    fn test_hollow_detector_requires_all_three_core_fields_empty() {
        // Built through the REAL parser, not a struct literal: the whole
        // defect is that `parse_order_update` returns Ok on a frame whose
        // keys it does not recognise, so the test must go through it.
        let hollow = parse_order_update(r#"{"Data":{"MktType":"XX","RefLtp":11.15}}"#)
            .expect("an unrecognised-key frame still parses Ok — that IS the defect");
        assert!(
            hollow.order_no.is_empty() && hollow.status.is_empty() && hollow.security_id.is_empty(),
            "a frame of unknown keys decodes hollow: {hollow:?}"
        );
        // And the shape that must NOT fire: a real update missing only the
        // status is a partial frame, not a hollow decode.
        let partial = parse_order_update(r#"{"Data":{"OrderNo":"12345"}}"#)
            .expect("a partial but recognisable frame parses");
        assert!(
            !(partial.order_no.is_empty()
                && partial.status.is_empty()
                && partial.security_id.is_empty()),
            "an update carrying an order number is NOT hollow — firing here would \
             page on every legitimately partial frame"
        );
    }
    /// 2026-10-28 (hostile review): every frame the parser cannot read as
    /// an order (hollow, or no order number with a foreign `Type`) stays on
    /// ORDER-EVT-02 at ERROR and on the hollow counter that feeds the
    /// order-path loss page, and is STILL broadcast: no `continue`, no
    /// second counter, no info-level side path between the verdict and the
    /// send.
    #[test]
    fn test_unreadable_order_frame_type_verdict_pages_and_still_broadcasts() {
        let src = include_str!("order_update_connection.rs");
        let prod = production_source(src);
        let gate = prod
            .find("if let Some(msg_type) = unreadable_order_frame_type(&update, &text)")
            .expect("the ORDER-EVT-02 gate uses the parser's verdict");
        let send = prod
            .find("order_sender.send(update)")
            .expect("the broadcast exists");
        assert!(gate < send);
        let arm = &prod[gate..send];
        assert!(arm.contains("ORDER_UPDATE_HOLLOW_DECODE_COUNTER"));
        assert!(arm.contains("OrderEvt02DecodedHollow"));
        assert!(arm.contains(concat!("error", "!(")));
        assert!(arm.contains("msg_type = %msg_type"));
        assert!(
            !arm.contains("continue;"),
            "an unreadable order frame must never skip the broadcast"
        );
        assert!(!arm.contains("info!("));
        assert!(
            !prod.contains("non_order_typed"),
            "no side counter may take frames off the loss page"
        );
    }

    /// The frame shapes behind the live ORDER-EVT-02 lines, end to end
    /// through the real parser: an all-camelCase order event is readable;
    /// a hollow one pages whatever its tag; a foreign-typed frame with no
    /// order number pages even when it decodes a camelCase status.
    #[test]
    fn test_live_hollow_shapes_parse_or_page() {
        let camel = r#"{"Data":{"exchange":"NSE","segment":"D","source":"N","securityId":"52432","orderNo":"1124091136546","txnType":"B","status":"TRADED","quantity":75,"tradedQty":75,"refLtp":11.15,"tickSize":0.05,"mktType":"NL","multiplier":1,"goodTillDaysDate":"2026-10-28","algoOrdNo":"0"},"Type":"order_alert"}"#;
        let update = parse_order_update(camel).expect("camelCase order event parses");
        assert_eq!(unreadable_order_frame_type(&update, camel), None);
        assert_eq!(update.order_no, "1124091136546");
        assert_eq!(update.status, "TRADED");
        assert_eq!(update.traded_qty, 75);

        for (frame, tag) in [
            (
                r#"{"Data":{"MktType":"XX","RefLtp":11.15},"Type":"order_alert"}"#,
                "order_alert",
            ),
            (
                r#"{"Data":{"Message":"session ok"},"Type":"heartbeat"}"#,
                "heartbeat",
            ),
            (
                r#"{"Data":{"status":"success"},"Type":"login_ack"}"#,
                "login_ack",
            ),
        ] {
            let update = parse_order_update(frame).expect("parses");
            assert_eq!(
                unreadable_order_frame_type(&update, frame).as_deref(),
                Some(tag),
                "{frame}"
            );
        }
    }

    #[test]
    fn test_hollow_decode_detector_is_wired_at_the_parse_site() {
        let src = include_str!("order_update_connection.rs");
        assert!(
            src.contains("OrderEvt02DecodedHollow"),
            "the ORDER-EVT-02 emit must stay at the parse site"
        );
        assert!(
            src.contains(ORDER_UPDATE_HOLLOW_DECODE_COUNTER),
            "the hollow-decode counter must stay wired"
        );
        assert!(
            src.contains("excerpt = %redacted_frame_excerpt(&text)"),
            "the RAW excerpt is the whole point — a counter alone leaves the \
             next occurrence as undiagnosable as this one was"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave42_post_close_sleep_slices_wake_early_on_forward_clock_jump() {
        let cfg = tickvault_common::config::TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");
        // Wednesday 2026-07-08 06:00:00 IST == 00:30:00 UTC (3h before 09:00 IST open).
        let pre_open_utc = chrono::NaiveDate::from_ymd_opt(2026, 7, 8)
            .expect("date")
            .and_hms_opt(0, 30, 0)
            .expect("time")
            .and_utc()
            .timestamp();
        // Wednesday 2026-07-08 09:05:00 IST == 03:35:00 UTC (inside live trading).
        let in_session_utc = pre_open_utc + 3 * 3_600 + 5 * 60;

        let calls = std::cell::Cell::new(0_u32);
        let (audit_tx, mut audit_rx) = tokio::sync::mpsc::channel(8);
        let start = tokio::time::Instant::now();
        order_update_post_close_sleep_with_clock(
            &cal,
            || {
                let n = calls.get();
                calls.set(n + 1);
                // Initial read + first 2 slice checks are pre-open; third check jumps into live session.
                if n < 3 {
                    pre_open_utc + i64::from(n) * 60
                } else {
                    in_session_utc
                }
            },
            1,
            None,
            Some(&audit_tx),
        )
        .await;
        // Must wake after 2 slices (120s), NOT 3h (10_800s).
        assert_eq!(start.elapsed(), Duration::from_secs(120));
        let entered = audit_rx.try_recv().expect("SleepEntered");
        let resumed = audit_rx.try_recv().expect("SleepResumed");
        assert_eq!(entered.down_secs, 10_800);
        assert_eq!(resumed.down_secs, 120);
    }

    #[test]
    fn test_wave50_order_update_loop_counters_preserve_exact_labels() {
        use crate::test_support::metric_totals::MetricTotals;
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

        let totals = MetricTotals::default();
        metrics::with_local_recorder(&totals, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("paused runtime builds");
            rt.block_on(async {
                let (client, server) = tokio::io::duplex(512 * 1024);
                let ws_client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
                let mut ws_server =
                    WebSocketStream::from_raw_socket(server, Role::Server, None).await;

                // Drop the only receiver immediately so broadcast drops are counted.
                let (order_sender, order_rx) = broadcast::channel::<OrderUpdate>(8);
                drop(order_rx);

                let watchdog_notify = Arc::new(tokio::sync::Notify::new());
                let session_notify = Arc::clone(&watchdog_notify);
                let session = tokio::spawn(async move {
                    let mut stable = false;
                    let mut outage = OrderOutage::default();
                    listen_on_connected_order_stream(
                        ws_client,
                        metrics::Gauge::noop(),
                        OrderUpdateSession {
                            client_id: "wave50-client",
                            access_token: "wave50-token",
                            order_sender: &order_sender,
                            wal_spill: None,
                            authenticated_signal: None,
                            authenticated_latch: None,
                            notifier: None,
                            failures_before_attempt: 1,
                            stability_reached: &mut stable,
                            connect_row: ConnectRow::new(&mut outage, None, 0),
                            test_watchdog_notify: Some(session_notify),
                        },
                    )
                    .await
                });

                // Consume initial login frame.
                let login = time::timeout(Duration::from_secs(1), ws_server.next())
                    .await
                    .expect("login deadline")
                    .expect("login frame")
                    .expect("valid login frame");
                assert!(matches!(login, Message::Text(_)));

                // 1. Valid order update (no receivers -> messages +1, broadcast_drops +1).
                ws_server
                    .send(Message::Text(
                        r#"{"Data":{"OrderNo":"w50-1","Status":"TRADED","SecurityId":"1333"},"Type":"order_alert"}"#
                            .into(),
                    ))
                    .await
                    .expect("send valid order");
                // 2. Hollow order update (messages +1, hollow_decode +1, broadcast_drops +1).
                ws_server
                    .send(Message::Text(
                        r#"{"Data":{"MktType":"XX","RefLtp":11.15},"Type":"order_alert"}"#.into(),
                    ))
                    .await
                    .expect("send hollow order");
                // 3. Oversized frame (> ORDER_UPDATE_MAX_FRAME_BYTES -> frames_dropped{reason=too_large} +1).
                let oversized = "x".repeat(ORDER_UPDATE_MAX_FRAME_BYTES + 1);
                ws_server
                    .send(Message::Text(oversized.into()))
                    .await
                    .expect("send oversized frame");
                // 4. Unparseable order envelope (frames_dropped{reason=unparseable_order} +1).
                ws_server
                    .send(Message::Text(
                        r#"{"Data":{"OrderNo":"999","Quantity":"ten"},"Type":"order_alert"}"#
                            .into(),
                    ))
                    .await
                    .expect("send unparseable order");
                // 5. Non-order JSON message (non_order_messages +1).
                ws_server
                    .send(Message::Text(r#"{"status":"success"}"#.into()))
                    .await
                    .expect("send non-order message");

                for _ in 0..100 {
                    if totals.counter("tv_order_update_non_order_messages_total") == Some(1) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }

                // 6. Stability window elapses with failures_before_attempt == 1 -> stable_reconnects +1.
                time::advance(stability_window() + Duration::from_secs(1)).await;
                for _ in 0..50 {
                    if totals.counter("tv_order_update_stable_reconnects_total") == Some(1) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }

                // 7. First idle probe answered with Pong -> started +1, live +1.
                watchdog_notify.notify_one();
                let ping1 = time::timeout(Duration::from_secs(1), ws_server.next())
                    .await
                    .expect("ping1 deadline")
                    .expect("ping1 frame")
                    .expect("valid ping1");
                assert!(matches!(ping1, Message::Ping(_)));
                ws_server.flush().await.expect("flush automatic pong");

                // 8. Second idle probe left unanswered -> started +1, watchdog_fired +1, response_timeout +1.
                watchdog_notify.notify_one();
                let ping2 = time::timeout(Duration::from_secs(1), ws_server.next())
                    .await
                    .expect("ping2 deadline")
                    .expect("ping2 frame")
                    .expect("valid ping2");
                assert!(matches!(ping2, Message::Ping(_)));
                time::advance(idle_probe::RESPONSE_TIMEOUT + Duration::from_secs(1)).await;

                let outcome = time::timeout(Duration::from_secs(1), session)
                    .await
                    .expect("session exit deadline")
                    .expect("session join");
                assert!(
                    matches!(
                        outcome,
                        Err(OrderUpdateConnectionError::LivenessProbeTimeout { .. })
                    ),
                    "expected LivenessProbeTimeout, got {outcome:?}"
                );
            });
        });

        assert_eq!(totals.counter("tv_order_update_messages_total"), Some(2));
        assert_eq!(
            totals.counter("tv_order_update_broadcast_drops_total"),
            Some(2)
        );
        assert_eq!(totals.counter(ORDER_UPDATE_HOLLOW_DECODE_COUNTER), Some(1));
        assert_eq!(
            totals.counter("tv_order_update_frames_dropped_total{reason=too_large}"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_order_update_frames_dropped_total{reason=unparseable_order}"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_order_update_non_order_messages_total"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_order_update_stable_reconnects_total"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_order_update_idle_probe_total{result=started}"),
            Some(2)
        );
        assert_eq!(
            totals.counter("tv_order_update_idle_probe_total{result=live}"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_order_update_idle_probe_total{result=response_timeout}"),
            Some(1)
        );
        assert_eq!(
            totals.counter("tv_ws_activity_watchdog_fired_total{label=order-update}"),
            Some(1)
        );
    }
}

#[cfg(test)]
#[path = "order_update_connection_run_loop_cov_tests.rs"]
mod order_update_connection_run_loop_cov_tests;
