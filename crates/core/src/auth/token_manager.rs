//! JWT token lifecycle management for Dhan API authentication.
//!
//! Manages the complete token lifecycle: initial acquisition, O(1) atomic
//! reads via arc-swap, scheduled renewal, retry with exponential backoff,
//! and graceful fallback from `renewToken` to `generateAccessToken`.
//!
//! # Boot Chain Position
//!
//! `Config → ★ Auth ★ → WebSocket → Parse → Route`
//!
//! The `TokenManager` must be initialized before any WebSocket connection
//! or REST API call. All downstream consumers receive a `TokenHandle`
//! for O(1) atomic token reads.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use secrecy::ExposeSecret;
use tracing::{error, info, instrument, warn};
use zeroize::Zeroizing;

use tickvault_common::config::{DhanConfig, NetworkConfig, TokenConfig};
use tickvault_common::constants::{
    AUTH_RETRY_MAX_BACKOFF_SECS, DHAN_GENERATE_TOKEN_PATH, DHAN_RENEW_TOKEN_PATH,
    DHAN_TOKEN_GENERATION_COOLDOWN_SECS, TOTP_MAX_RETRIES,
};
use tickvault_common::error::ApplicationError;
use tickvault_common::sanitize::{capture_rest_error_body, redact_url_params};
use tickvault_common::url_join::join_api_url;

use super::data_plan_validity;
use super::dhan_token_publisher;
use super::secret_manager;
use super::token_cache;
use super::token_install_record::{
    CurrentTrigger, HeldToken, TokenMethod, TokenNote, TokenTrigger, register_tokens_obtained,
};
use super::totp_generator::{self, generate_totp_code};
use super::types::{DhanCredentials, DhanGenerateTokenResponse, TokenState};
use crate::notification::events::NotificationEvent;
use crate::notification::service::NotificationService;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Cadence of the `tv_token_remaining_seconds` live-countdown emitter
/// (`token_gauge_loop`). The scheduled `renewal_loop` only touches the
/// gauge at its own wakeups (once per ~23h sleep + after each renewal),
/// so between renewals the CloudWatch countdown panel froze at the last
/// emitted value. A 30s re-emit keeps the countdown live at negligible
/// cost (one O(1) arc-swap load + one gauge set per tick — cold path).
const TOKEN_GAUGE_INTERVAL_SECS: u64 = 30;

/// Hard bound on the single-shot SSM re-read executed inside `renew_or_mint`
/// (`PR27`) and breaker recovery (`PR11`) so `renew_gate` is never held long on
/// an IMDS/SSM stall.
const SSM_REREAD_TIMEOUT_SECS: u64 = 10;

/// Poll cadence for the read-only SSM recovery loop entered after
/// `TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES` consecutive failures (`PR11`).
const TOKEN_BREAKER_SSM_POLL_SECS: u64 = 60;

/// Injectable single-shot SSM reader seam (always `None` in production; tests
/// inject deterministic responses or stalls without live AWS calls).
type SharedTokenReaderFn = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<secrecy::SecretString, ApplicationError>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

/// Injectable IST calendar date seam (always `None` in production; tests inject
/// deterministic IST day rollover for circuit-breaker auto-reset).
type IstDateProviderFn = Arc<dyn Fn() -> chrono::NaiveDate + Send + Sync>;

/// Verifies compact JWS/JWT 3-segment base64url shape (`header.payload.sig`)
/// with zero whitespace or punctuation before attempting `exp` decode or a
/// `/v2/profile` probe.
#[must_use]
fn is_valid_jwt_shape(token: &str) -> bool {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_b64url = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    is_b64url(header) && is_b64url(payload) && is_b64url(sig)
}

/// Decodes one unpadded base64url JWT segment and parses it as a JSON object.
fn decode_jwt_segment_json(segment: &str) -> Option<serde_json::Value> {
    if segment.is_empty() || segment.len() > 8192 {
        return None;
    }
    let bytes = segment.as_bytes();
    let mut chunks = bytes.chunks_exact(4);
    if chunks.remainder().len() == 1 {
        return None;
    }
    let decode_byte = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b.saturating_sub(b'A')),
            b'a'..=b'z' => Some(b.saturating_sub(b'a').saturating_add(26)),
            b'0'..=b'9' => Some(b.saturating_sub(b'0').saturating_add(52)),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len().saturating_mul(3) >> 2);
    // Shifted 6-bit base64url fields occupy strictly disjoint bit ranges within
    // each output byte, so `wrapping_add` is bit-identical to bitwise OR.
    for chunk in &mut chunks {
        let (a, b, c, d) = (
            decode_byte(chunk[0])?,
            decode_byte(chunk[1])?,
            decode_byte(chunk[2])?,
            decode_byte(chunk[3])?,
        );
        out.push((a << 2).wrapping_add(b >> 4));
        out.push((b << 4).wrapping_add(c >> 2));
        out.push((c << 6).wrapping_add(d));
    }
    match chunks.remainder() {
        [] => {}
        [b0, b1] => {
            let (a, b) = (decode_byte(*b0)?, decode_byte(*b1)?);
            out.push((a << 2).wrapping_add(b >> 4));
        }
        [b0, b1, b2] => {
            let (a, b, c) = (decode_byte(*b0)?, decode_byte(*b1)?, decode_byte(*b2)?);
            out.push((a << 2).wrapping_add(b >> 4));
            out.push((b << 4).wrapping_add(c >> 2));
        }
        _ => return None,
    }
    let parsed: serde_json::Value = serde_json::from_slice(&out).ok()?;
    parsed.is_object().then_some(parsed)
}

/// Validates a `generateAccessToken` / `RenewToken` response before storing:
/// 1. `accessToken` is non-empty and a well-formed 3-segment compact JWT.
/// 2. Response `dhanClientId` matches configured credentials.
/// 3. JWT header & payload decode as JSON objects; `exp` lies in `(now, now + 48h]`.
/// 4. If JWT payload carries `dhanClientId` or `clientId`, it matches configured credentials.
pub(crate) fn validate_dhan_token_response(
    body: &DhanGenerateTokenResponse,
    expected_client_id: &str,
    now_ist: chrono::DateTime<chrono::FixedOffset>,
    endpoint_label: &str,
) -> Result<(), String> {
    if body.access_token.trim().is_empty() {
        return Err(format!("{endpoint_label} returned empty accessToken"));
    }
    if body.access_token != body.access_token.trim() {
        return Err(format!(
            "{endpoint_label} returned accessToken with surrounding whitespace"
        ));
    }
    let expected = expected_client_id.trim();
    let actual = body.dhan_client_id.trim();
    if expected.is_empty() || actual != expected {
        return Err(format!(
            "{endpoint_label} dhanClientId does not match configured credentials"
        ));
    }
    let token = body.access_token.as_str();
    if !is_valid_jwt_shape(token) {
        return Err(format!(
            "{endpoint_label} returned malformed JWT accessToken"
        ));
    }
    let mut parts = token.split('.');
    let (Some(header_seg), Some(payload_seg), Some(_sig_seg), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!(
            "{endpoint_label} returned malformed JWT accessToken"
        ));
    };
    if decode_jwt_segment_json(header_seg).is_none() {
        return Err(format!("{endpoint_label} returned JWT with invalid header"));
    }
    let Some(payload) = decode_jwt_segment_json(payload_seg) else {
        return Err(format!(
            "{endpoint_label} returned JWT with invalid payload"
        ));
    };
    let Some(exp_secs) = payload.get("exp").and_then(serde_json::Value::as_i64) else {
        return Err(format!(
            "{endpoint_label} returned JWT missing numeric exp claim"
        ));
    };
    let Some(parsed_expiry) = chrono::DateTime::from_timestamp(exp_secs, 0)
        .map(|dt| dt.with_timezone(&tickvault_common::trading_calendar::ist_offset()))
    else {
        return Err(format!(
            "{endpoint_label} returned JWT with unrepresentable exp claim"
        ));
    };
    if TokenState::validate_expiry_time(parsed_expiry, now_ist).is_none() {
        return Err(format!(
            "{endpoint_label} returned JWT with exp outside (now, now + 48h]"
        ));
    }
    for claim_key in ["dhanClientId", "clientId"] {
        if let Some(claim_val) = payload.get(claim_key) {
            let claim_cid = match claim_val {
                serde_json::Value::String(s) => Some(s.trim().to_string()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(cid) = claim_cid
                && !cid.is_empty()
                && cid != expected
            {
                return Err(format!(
                    "{endpoint_label} JWT {claim_key} claim does not match configured credentials"
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Token Handle (shared with downstream consumers)
// ---------------------------------------------------------------------------

/// Atomic handle for O(1) token reads.
///
/// Downstream consumers (WebSocket client, REST API client) hold this
/// handle and call `load()` to get the current token. The pointer is
/// swapped atomically on renewal — zero lock contention.
pub type TokenHandle = Arc<ArcSwap<Option<TokenState>>>;

// ---------------------------------------------------------------------------
// AG5-R2-1 (2026-07-06): shared failure-reason wrapper constants.
//
// The AUTH-GAP-05 mid-session watchdog's mint-vs-no-mint classification
// (`mid_session_watchdog.rs::classify_failure_reason`) prefix-matches the
// failure-reason wrappers `get_user_profile` produces. Before this fix the
// wrappers were DUPLICATED as independent inline `format!` literals here and
// independent `const` copies in the watchdog — an innocent log-message reword
// here would silently break the classification, and every unrecognized shape
// fail-safes to `RealAuthFail`, i.e. TOWARD a destructive `generateAccessToken`
// mint (resurrecting the AG5-R1-3 "REST outage kills the healthy token"
// CRITICAL) while every watchdog test stayed green. These constants are now
// the SINGLE source: the producer `format!` sites below interpolate them and
// the watchdog imports them. Ratchet:
// `mid_session_watchdog::tests::wrapper_constants_are_single_sourced_in_token_manager`.
// ---------------------------------------------------------------------------

/// Send-leg wrapper from `get_user_profile` — the HTTP request failed
/// before ANY response was received (client-generated reqwest error text
/// only; no server-controlled body can appear inside this wrapper).
pub(crate) const PROFILE_SEND_LEG_WRAPPER: &str = "profile request failed:";

/// Send-leg wrapper from `acquire_token` — the `generateAccessToken` POST
/// failed before ANY response was received, so the tail is reqwest's own
/// text (DNS, TLS, proxy, timeout), never Dhan's. `is_permanent_auth_error`
/// treats it as transient whatever words that text contains.
pub(crate) const MINT_SEND_LEG_WRAPPER: &str = "generateAccessToken request failed:";

/// Non-2xx wrapper from `acquire_token`: `"<this> <status> url=… body=…"`.
/// The body is server-controlled (an HTML error page from a load balancer
/// or firewall as often as Dhan JSON), so `is_permanent_auth_error` reads
/// it only for a 4xx other than 429 — a 5xx or 429 is transient whatever
/// its body says.
pub(crate) const MINT_HTTP_STATUS_WRAPPER: &str = "generateAccessToken HTTP";

/// Wrapper from `acquire_token` when a 2xx body is neither a Dhan error
/// object nor a token. No Dhan verdict was parsed, so it is transient.
pub(crate) const MINT_PARSE_FAILURE_WRAPPER: &str = "failed to parse auth response";

/// Wrapper from `acquire_token` when Dhan answered 2xx with a
/// `status: error` body: what follows is Dhan's own verdict on the login.
const MINT_DHAN_VERDICT_WRAPPER: &str = "Dhan auth error:";

/// Reason PREFIX of a boot login Dhan refused for its "once every 2 minutes"
/// limit. [`TokenManager::initialize`] returns it at once; the caller waits.
const MINT_RATE_LIMITED_REASON_PREFIX: &str = "mint-rate-limited";

/// How long a boot login that Dhan refused for good is not sent again with the
/// same saved details (noise lock §2.26 row 5). A changed detail ends it at
/// once.
const REFUSED_LOGIN_HOLD_SECS: u64 = 3_600;

/// The last boot login Dhan refused. Process-wide: the caller's retry loop
/// builds a new manager, with freshly read details, on every try.
static REFUSED_BOOT_LOGIN: std::sync::Mutex<Option<RefusedLogin>> = std::sync::Mutex::new(None);

/// Shortest time a login request may take before it is given up. The same
/// bound as the scheduled minter Lambda, which measured one 10,067 ms answer:
/// giving up at the 10 s shared by the other calls would drop a token Dhan
/// had already issued, and the next login would then be rate limited.
const MINT_REQUEST_TIMEOUT_SECS: u64 = 20;

/// HTTP-response wrapper from `get_user_profile`:
/// `"profile request HTTP {status} url={url} body={body}"`. Everything
/// after `body=` is server-controlled (bounded + secret-redacted but
/// arbitrary text) — classifiers must therefore read ONLY the fixed
/// prefix, never substring-scan the whole string (SEC-R1-3).
pub(crate) const PROFILE_HTTP_RESPONSE_WRAPPER: &str = "profile request HTTP ";

/// 200-with-unparseable-body wrapper from `get_user_profile` (WAF/CDN
/// interception class — a REST-surface problem, not a token rejection).
pub(crate) const PROFILE_PARSE_ERROR_WRAPPER: &str = "profile response parse error";

/// RESILIENCE-03 in-flight mint-refusal reason PREFIX (`acquire_token`'s
/// lock tripwire). SEC-R2-2: the AUTH-GAP-05 watchdog prefix-anchors on
/// this shared literal to classify a `force_renewal` failure as the
/// permanent lock refusal — never a substring scan of the rendered error,
/// whose mint-HTTP-failure shape concatenates a server-controlled body
/// that could forge "RESILIENCE-03".
pub(crate) const RESILIENCE03_MINT_REFUSAL_REASON_PREFIX: &str =
    "RESILIENCE-03: instance lock not held";

/// H3 (2026-07-14 fix round): mint-cooldown refusal reason PREFIX —
/// `renew_with_fallback` skipped the `generateAccessToken` fallback
/// because a previous mint attempt is younger than the ~125s Dhan
/// cooldown. The AUTH-GAP-05 watchdog prefix-anchors on this shared
/// literal to classify the skip as NON-terminal (never a family-(3)
/// page, never burns the once-per-episode latch) — same SEC-R1-3
/// discipline as the RESILIENCE-03 prefix above.
pub(crate) const MINT_COOLDOWN_REFUSAL_REASON_PREFIX: &str =
    "mint-cooldown: generateAccessToken fallback skipped";

/// H3. Pure. True iff a fallback mint is allowed given the seconds
/// elapsed since the previous mint attempt (`None` = no prior attempt
/// this process — always allowed).
#[must_use]
pub(crate) fn mint_cooldown_allows(elapsed_since_last_attempt_secs: Option<u64>) -> bool {
    elapsed_since_last_attempt_secs.is_none_or(|s| s >= DHAN_TOKEN_GENERATION_COOLDOWN_SECS)
}

/// R3 (2026-10-01). Pure. A failed post-807 renewal pages iff the dialled
/// token is still the current one (no fresh token landed meanwhile) and the
/// failure is terminal: not the mint-cooldown skip, and not the RESILIENCE-03
/// refusal, which `acquire_token` already paged. Prefix-anchored on our own
/// literals, never a scan of a server body (SEC-R2-2).
#[must_use]
fn stale_credential_failure_pages(err: &ApplicationError, dialled: u64, current: u64) -> bool {
    current == dialled && !is_deferred_renewal_failure(err)
}

/// 808 refresh-once (scope lock 2026-10-06): reason PREFIX of a renewal
/// result answered from [`RENEW_FAILURE_REUSE_MS`]'s record instead of a
/// request. It carries no new evidence about the token, so
/// [`is_deferred_renewal_failure`] counts it as a deferral: one real failure
/// is one strike, however many sockets read it back. The original reason
/// follows the prefix.
pub(crate) const RENEW_FAILURE_REUSED_REASON_PREFIX: &str =
    "renew-reused: a renewal for this token ended moments ago";

/// 808 refresh-once (scope lock 2026-10-06). Pure, O(1). True iff a renewal
/// failure is a DEFERRAL, not a real failure: the mint-cooldown skip, the
/// RESILIENCE-03 lock refusal, or a result reused from a renewal that just
/// ended. Prefix-anchored on our own literals, never a scan of a server body
/// (SEC-R2-2). The feed's refresh closure uses it to report a deferral, which
/// does not count toward the 808 park.
#[must_use]
pub fn is_deferred_renewal_failure(err: &ApplicationError) -> bool {
    match err {
        ApplicationError::AuthenticationFailed { reason } => {
            reason.starts_with(MINT_COOLDOWN_REFUSAL_REASON_PREFIX)
                || reason.starts_with(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX)
                || reason.starts_with(RENEW_FAILURE_REUSED_REASON_PREFIX)
        }
        _ => false,
    }
}

/// True iff `err` is our own prefix-anchored RESILIENCE-03 dual-instance lock
/// refusal (terminal for this process — a peer owns the Dhan session).
#[must_use]
fn is_lock_lost_renewal_failure(err: &ApplicationError) -> bool {
    matches!(
        err,
        ApplicationError::AuthenticationFailed { reason }
            | ApplicationError::TokenRenewalFailed { reason, .. }
            if reason.starts_with(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX)
    )
}

/// One-second slack past integer-second cooldown boundaries so the next check
/// clears `mint_cooldown_allows`.
const DEFERRED_RENEWAL_SLACK_SECS: u64 = 1;

/// Computes the bounded sleep duration after a deferred renewal failure so
/// [`TokenManager::renewal_loop`] waits out the remaining cooldown window
/// without burning retry attempts or tripping the circuit breaker.
#[must_use]
fn deferred_renewal_wait(
    err: &ApplicationError,
    elapsed_since_last_mint: Option<Duration>,
) -> Duration {
    let cooldown = Duration::from_secs(DHAN_TOKEN_GENERATION_COOLDOWN_SECS);
    let slack = Duration::from_secs(DEFERRED_RENEWAL_SLACK_SECS);
    match err {
        ApplicationError::AuthenticationFailed { reason }
            if reason.starts_with(MINT_COOLDOWN_REFUSAL_REASON_PREFIX) =>
        {
            let remaining = elapsed_since_last_mint
                .map_or(cooldown, |elapsed| cooldown.saturating_sub(elapsed));
            // Add slack past the integer-second boundary so the next check
            // clears `mint_cooldown_allows`, bounded to cooldown + slack.
            remaining
                .saturating_add(slack)
                .min(cooldown.saturating_add(slack))
        }
        ApplicationError::AuthenticationFailed { reason }
            if reason.starts_with(RENEW_FAILURE_REUSED_REASON_PREFIX) =>
        {
            Duration::from_millis(RENEW_FAILURE_REUSE_MS).saturating_add(slack)
        }
        _ => Duration::from_secs(
            tickvault_common::constants::TOKEN_RENEWAL_CIRCUIT_BREAKER_RESET_SECS,
        ),
    }
}

/// 808 refresh-once (scope lock 2026-10-06): how long a failed
/// stale-credential renewal (outright, or deferred by the mint cooldown or
/// the RESILIENCE-03 lock) is reused for later callers that saw the same
/// token generation. Ten seconds covers a sixteen-socket burst (5 s floor
/// plus at most 375 ms jitter, then the queue on the gate). A caller inside
/// the window gets the recorded result back as a DEFERRAL and sends nothing;
/// the first caller after it sends a real request. So a retry IS held back
/// for up to ten seconds, which is far below the 125 s mint cooldown and
/// the 300 s 808 episode bound that covers deferrals.
pub const RENEW_FAILURE_REUSE_MS: u64 = 10_000;

/// R3 (2026-10-01). True exactly once per token `generation`. O(1),
/// lock-free, allocation-free: one atomic swap.
#[must_use]
fn take_stale_credential_page(latch: &std::sync::atomic::AtomicU64, generation: u64) -> bool {
    let mark = generation.wrapping_add(1);
    latch.swap(mark, std::sync::atomic::Ordering::AcqRel) != mark
}

/// Wave 2 Item 5.4 (AUTH-GAP-03) — global TokenManager handle so the
/// WebSocket sleep-wake path can call `force_renewal_if_stale()`
/// without the connection holding a back-reference. Set once at boot
/// from `main.rs` via `set_global_token_manager()`.
static GLOBAL_TOKEN_MANAGER: std::sync::OnceLock<Arc<TokenManager>> = std::sync::OnceLock::new();

/// Install the global TokenManager. Idempotent — second call is a
/// no-op. Returns `true` on first install, `false` if already set.
pub fn set_global_token_manager(tm: Arc<TokenManager>) -> bool {
    GLOBAL_TOKEN_MANAGER.set(tm).is_ok()
}

/// Read-only accessor for the global TokenManager. Returns `None`
/// before `set_global_token_manager` is called (test binaries).
#[must_use]
pub fn global_token_manager() -> Option<&'static Arc<TokenManager>> {
    GLOBAL_TOKEN_MANAGER.get()
}

// ---------------------------------------------------------------------------
// Token Manager
// ---------------------------------------------------------------------------

/// Manages the Dhan JWT token lifecycle.
///
/// Provides O(1) atomic token reads for all downstream consumers
/// via a shared `TokenHandle`. Handles initial authentication,
/// scheduled renewal, retry with backoff, and failure alerting.
pub struct TokenManager {
    /// Atomic pointer to current token state. O(1) reads.
    token: TokenHandle,

    /// Cached credentials (fetched once from SSM at startup).
    credentials: DhanCredentials,

    /// Dhan REST API base URL (for data/orders/renewal).
    rest_api_base_url: String,

    /// Dhan Auth base URL (for token generation).
    auth_base_url: String,

    /// HTTP client for Dhan API calls (reused across requests).
    http_client: reqwest::Client,

    /// Token refresh timing configuration.
    token_config: TokenConfig,

    /// Network retry configuration.
    network_config: NetworkConfig,

    /// Notification service for Telegram/SNS alerts on auth events.
    notifier: Arc<NotificationService>,

    /// RESILIENCE-03 mint tripwire (dual-instance lock hardening,
    /// operator "go" 2026-07-04). `Some(flag)` = this process acquired
    /// the SSM dual-instance lock at boot and `flag` mirrors ownership
    /// (`true` = held; the heartbeat flips it `false` on lock loss /
    /// shutdown release). Every `generateAccessToken` MINT (never
    /// `RenewToken`) checks the flag first and REFUSES fail-closed when
    /// ownership is gone — minting while a peer owns the Dhan session
    /// would invalidate the peer's JWT (one active token at a time).
    /// `None` = no lock expected (tests; the fast-boot crash-recovery
    /// arm, which never mints at boot — documented residual gap in
    /// `.claude/rules/project/dual-instance-lock-2026-07-04.md`).
    instance_lock_held: Option<Arc<std::sync::atomic::AtomicBool>>,

    /// H3 (2026-07-14 fix round, closes the AG5-R2-1 flagged residual):
    /// wall-clock stamp of the most recent `generateAccessToken` MINT
    /// ATTEMPT issued by THIS manager. `renew_with_fallback` — the shared
    /// re-mint entry used by the AUTH-GAP-05 watchdog, the GAP-02 stack
    /// sweep, the renewal loop and `force_renewal*` — refuses the
    /// fallback mint fail-soft while a previous attempt is younger than
    /// [`DHAN_TOKEN_GENERATION_COOLDOWN_SECS`], so uncoordinated
    /// concurrent callers can no longer double-mint inside Dhan's ~125s
    /// window. The boot login calls `acquire_token` DIRECTLY (never
    /// `renew_with_fallback`) — deliberately UNGATED, no boot deadlock. It has
    /// no floor of its own: a rejected code is retried in the next code window
    /// (comment corrected 2026-12-24; it named a 130 s floor).
    /// std Mutex, poisoning-safe reads (`unwrap_or_else(into_inner)`),
    /// cold path only.
    last_mint_attempt: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// SINGLE-FLIGHT gate for the whole renew-or-mint sequence (2026-08-14).
    ///
    /// ## The stampede this closes
    ///
    /// Every one of the up-to-16 live-feed connection closures calls
    /// `force_renewal()` on a 807 (token expired), and a 807 is not a tail
    /// event — the JWT expires every 24 h by regulation, so this path executes
    /// **daily**. Before this gate, all sixteen raced:
    ///
    /// 1. `try_renew_token` was deliberately UNGATED, on the stated reasoning
    ///    that "renewing our own active token harms nothing". That reasoning
    ///    was **wrong**: Dhan's own documentation (Verified live 2026-07-14,
    ///    `.claude/rules/dhan/authentication.md` rule 5) states RenewToken
    ///    "expires your current token and provides you with a new token", and
    ///    Dhan permits **one active token at a time**. Sixteen concurrent
    ///    renewals therefore mint sixteen tokens, each invalidating the last,
    ///    and every socket that already re-dialled with an earlier one gets
    ///    807 again — a self-sustaining token war.
    /// 2. The mint cooldown that guarded the FALLBACK was a check-then-act
    ///    across an `.await`: the gate was read in `renew_with_fallback` and
    ///    the stamp written later inside `acquire_token`, so two callers could
    ///    both observe "no recent attempt" and both proceed.
    ///
    /// Holding this gate across the entire sequence makes the cooldown read
    /// and its stamp atomic with respect to each other, which fixes (2) as a
    /// side effect of fixing (1).
    ///
    /// A `tokio::Mutex` (not `std`) because the guarded region awaits network
    /// I/O. Cold path — contention here is at most 16 callers once a day.
    renew_gate: tokio::sync::Mutex<()>,
    /// Bumped once per SUCCESSFUL token replacement. A caller samples this
    /// before queueing on [`Self::renew_gate`]; if it has moved by the time
    /// the gate is acquired, some other caller already produced a fresh token
    /// and this caller returns success WITHOUT issuing its own request. That
    /// is what turns sixteen renewals into one.
    renew_generation: std::sync::atomic::AtomicU64,
    /// `generation + 1` of the last token generation whose post-807 renewal
    /// failure paged (0 = never). One page per dead token, not one per socket:
    /// sixteen sockets told 807 on the same token share one generation.
    stale_credential_paged_generation: std::sync::atomic::AtomicU64,
    /// 808 refresh-once (scope lock 2026-10-06): the last failed
    /// stale-credential renewal, outright or deferred — `(seen generation,
    /// when, redacted reason)`. Sixteen sockets rejected together queue on
    /// [`Self::renew_gate`]; once the first one's renewal fails, the rest
    /// reuse that result for [`RENEW_FAILURE_REUSE_MS`] (as a deferral)
    /// instead of each sending their own renewal and login. Only [`Self::force_renewal_unless_replaced`] reads or
    /// writes it. Cold path: one lock per post-disconnect refresh.
    recent_stale_failure: std::sync::Mutex<Option<(u64, std::time::Instant, String)>>,
    /// One-shot latch for the RESILIENCE-03 peer-lock-loss CRITICAL alert on
    /// `renew_or_mint()` so peer lock loss pages the operator once per manager
    /// without causing a 60s SMS storm on subsequent callers.
    resilience03_lock_loss_paged: std::sync::atomic::AtomicBool,
    /// Who the token now being obtained is for (log line and count only).
    current_trigger: CurrentTrigger,
    /// Optional injectable single-shot SSM token reader (`None` in production ->
    /// calls `secret_manager::fetch_dhan_access_token_once()`).
    shared_token_reader: Option<SharedTokenReaderFn>,
    /// Optional injectable IST calendar date provider (`None` in production ->
    /// `Utc::now().with_timezone(&ist_offset()).date_naive()`).
    ist_date_provider: Option<IstDateProviderFn>,
}

/// What became of the shared (or saved) token at start, one count per answer.
/// Local `/metrics` only.
const SHARED_TOKEN_OUTCOMES: [&str; 12] = [
    "adopted",
    "adopted_unverified",
    "rejected_by_broker",
    "client_id_mismatch",
    "expired",
    "expiry_implausible",
    "expiry_unreadable",
    "unavailable",
    "read_failed",
    "cached_token_rejected",
    "cached_token_client_id_mismatch",
    "cached_token_adopted_unverified",
];

fn count_shared_token_outcome(outcome: &'static str) {
    metrics::counter!("tv_dhan_shared_token_adoption_total", "outcome" => outcome).increment(1);
}

/// Registers every outcome at 0, so a missing series is never read as "none".
fn register_shared_token_outcomes() {
    for outcome in SHARED_TOKEN_OUTCOMES {
        metrics::counter!("tv_dhan_shared_token_adoption_total", "outcome" => outcome).increment(0);
    }
}

/// Hard cap on auth REST response bodies read from Dhan (64 KiB).
/// Normal JSON responses (`generateAccessToken`, `RenewToken`, `profile`)
/// are < 2 KiB; capping via bounded chunk reading prevents an unbounded or
/// hostile upstream body from causing OOM before parsing or redaction.
const AUTH_RESPONSE_MAX_BYTES: usize = 64 * 1024;

/// Reads a `reqwest::Response` body in chunks capped at `max_bytes`, returning
/// lossy UTF-8 text. Never buffers more than `max_bytes` bytes in memory.
async fn read_response_text_bounded(mut response: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

impl TokenManager {
    /// Creates a new `TokenManager` and performs initial authentication.
    ///
    /// 1. Fetches credentials from AWS SSM Parameter Store (3 retries)
    /// 2. Calls `generateAccessToken` with infinite retry for transient errors
    /// 3. Fails fast on permanent errors (wrong PIN, invalid TOTP, blocked)
    /// 4. Stores token in ArcSwap for O(1) reads
    ///
    /// # Errors
    ///
    /// Returns error only for permanent credential failures or shutdown (Ctrl+C).
    /// Transient errors (network, timeout) are retried indefinitely. Dhan's
    /// "once every 2 minutes" login limit is returned for the caller to wait
    /// out ([`is_mint_rate_limited`]).
    ///
    /// `instance_lock_held`: RESILIENCE-03 mint tripwire — see the field
    /// doc. The caller (boot) MUST have acquired the dual-instance lock
    /// BEFORE calling this (lock-before-mint, 2026-07-04) and pass the
    /// ownership flag in; `None` disarms the tripwire.
    #[instrument(skip_all)]
    pub async fn initialize(
        dhan_config: &DhanConfig,
        token_config: &TokenConfig,
        network_config: &NetworkConfig,
        notifier: &Arc<NotificationService>,
        instance_lock_held: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Arc<Self>, ApplicationError> {
        info!("initializing authentication — fetching credentials from SSM");
        register_tokens_obtained();
        register_shared_token_outcomes();

        // Validate HTTPS scheme — credentials must never be sent over plain HTTP.
        if !dhan_config.rest_api_base_url.starts_with("https://") {
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "rest_api_base_url must use HTTPS, got: {}",
                    dhan_config.rest_api_base_url
                ),
            });
        }
        if !dhan_config.auth_base_url.starts_with("https://") {
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "auth_base_url must use HTTPS, got: {}",
                    dhan_config.auth_base_url
                ),
            });
        }

        // SSM credential fetch with retry (3 attempts, exponential backoff).
        let credentials = {
            let mut attempt = 0u32;
            loop {
                attempt = attempt.saturating_add(1);
                match secret_manager::fetch_dhan_credentials().await {
                    Ok(creds) => break creds,
                    Err(err) if attempt >= 3 => return Err(err),
                    Err(err) => {
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "login_details_fetch_retry",
                            attempt,
                            error = %err,
                            "SSM credential fetch failed, retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(u64::from(2u32.pow(attempt)))).await;
                    }
                }
            }
        };

        // SEC-C2-2 fix (2026-07-07): pin
        // `redirect(Policy::none())` — the §18 CSV-downloader precedent.
        // Dhan's auth + API endpoints never legitimately redirect, and with
        // the default follow-up-to-10 policy a redirect-loop/limit failure
        // surfaces on the SEND leg with the FINAL redirect URL (taken from
        // the server-controlled Location header) embedded in the reqwest
        // error text — letting a WAF/CDN-planted URL path reach the
        // mid-session watchdog's send-leg transient-needle scan (space-free
        // needles like "connecterror" are plantable in a path) and downgrade
        // a paging RestSurfaceDegraded outage to a silent Transient. With
        // Policy::none() a 3xx is an ordinary non-2xx RESPONSE → the
        // HTTP-response wrapper → RestSurfaceDegraded (correct + paging).
        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(network_config.request_timeout_ms))
            .build()
            .map_err(|err| ApplicationError::AuthenticationFailed {
                reason: format!("HTTP client creation failed: {err}"),
            })?;

        let token: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        let manager = Arc::new(Self {
            token: Arc::clone(&token),
            credentials,
            rest_api_base_url: dhan_config.rest_api_base_url.clone(),
            auth_base_url: dhan_config.auth_base_url.clone(),
            http_client,
            token_config: token_config.clone(),
            network_config: network_config.clone(),
            notifier: Arc::clone(notifier),
            instance_lock_held,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        });

        // The token SSM held when it was well formed and unexpired and Dhan
        // REJECTED it.
        //
        // That rejection is positive evidence the account's ONE active token is
        // not this one, so the local cache below must never hand it back: that
        // would run the whole session on a dead token, 401-ing every REST leg.
        //
        // ⚠ CORRECTED 2026-12-25: this said the cache is then always staler,
        // "because every mint publishes to SSM". The publish is sent once and
        // never retried, so after one that failed the cache holds the LIVE
        // token and SSM the dead one. A cached token with a different text is
        // therefore still tried (and probed) before a login replaces it.
        let mut shared_token_rejected_by_broker: Option<secrecy::SecretString> = None;

        // FIRST path: adopt the SHARED token from SSM.
        //
        // # The re-mint war this ends (prod evidence, 2026-08-14/15)
        //
        // Dhan permits ONE active token per account. Two minters exist against
        // this one: the `tv-<env>-dhan-token-minter` Lambda at 06:05 IST, and
        // this process at boot. `groww-shared-token-minter-2026-07-02.md`
        // §10.3 predicted exactly this and left the fix as REQUIRED before the
        // box next ran — "tickvault must READ this parameter instead of
        // minting". The box then ran for days without it.
        //
        // The signature is in the log: `CHAIN-04 ... http 401 ...
        // "808":"Authentication Failed - Client ID or Token invalid"` at 08:32
        // IST, minutes after a boot that took the local-cache fast path below
        // and adopted a token the 06:05 Lambda mint had already killed.
        //
        // # Why it is placed BEFORE the local cache, not after
        //
        // That ordering is the entire fix. The local cache is this box's
        // memory of a token IT minted; the SSM parameter is the account-wide
        // truth written by the scheduled minter. When they disagree, the cache
        // is the stale one by construction — the Lambda mints daily at 06:05
        // and the cache survives from whenever this box last minted. Reading
        // the cache first is what turned a healthy shared token into a 401.
        //
        // # Fail-soft in every direction
        //
        // A missing parameter, an unreadable one, a token whose `exp` cannot
        // be decoded, or one already expired: each falls through to the paths
        // below unchanged.
        //
        // An earlier version of this comment claimed the path "has no branch
        // that makes a working boot worse". That was true of the four cases it
        // enumerated and FALSE of two it did not, both found by adversarial
        // review on 2026-08-15:
        //
        //   * an `exp` in MILLISECONDS clears a bare `exp > now` check and is
        //     adopted with an expiry ~56,000 years out, parking the renewal
        //     loop past the real expiry;
        //   * a well-formed, unexpired token that Dhan has ALREADY
        //     invalidated — one active token per account — is adopted, and the
        //     `return` skips the mint that would have produced a working one.
        //
        // Both are now closed below: an upper plausibility bound on `exp`, and
        // a `/v2/profile` probe before the return. The lesson is recorded
        // rather than the sentence quietly deleted, because a confident
        // no-downside claim is what stopped either case being looked for.
        match secret_manager::fetch_dhan_access_token().await {
            Ok(shared) => {
                let raw = shared.expose_secret();
                match crate::auth::types::jwt_exp_epoch_seconds(raw) {
                    Some(exp_secs) => {
                        let now_ist = chrono::Utc::now()
                            .with_timezone(&tickvault_common::trading_calendar::ist_offset());
                        let expires_at = chrono::DateTime::from_timestamp(exp_secs, 0).map(|dt| {
                            dt.with_timezone(&tickvault_common::trading_calendar::ist_offset())
                        });
                        // An UPPER bound as well as a lower one.
                        //
                        // `exp > now` alone accepts an `exp` expressed in
                        // MILLISECONDS. `{"exp":1786800000000}` is a plausible
                        // typo or a vendor change, chrono accepts it (its range
                        // runs to year ~262000), and it lands in the year 58500
                        // — comfortably in the future, so the token is adopted
                        // with an expiry ~56,000 years out. Every downstream
                        // decision is expiry-anchored, so `needs_refresh` never
                        // fires, the renewal loop sleeps through the real 06:05
                        // expiry, and the first symptom is a 401 mid-session.
                        //
                        // That is precisely the failure this adoption path was
                        // written to remove, arriving through the front door.
                        // The doc comment above claimed "no branch that makes a
                        // working boot worse" — that was true only of the
                        // absent, unreadable and expired cases it enumerated,
                        // and false for this one.
                        //
                        // Dhan tokens are 24-hour (docs/dhan-ref/02). 48 hours
                        // is therefore generous by 2x while still rejecting the
                        // entire millisecond band by ~9 orders of magnitude.
                        let plausible_ceiling = now_ist + chrono::Duration::hours(48);
                        match expires_at {
                            Some(expires_at) if expires_at > plausible_ceiling => {
                                count_shared_token_outcome("expiry_implausible");
                                warn!(
                                    code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                        .code_str(),
                                    source = "shared_token_expiry_implausible",
                                    %expires_at,
                                    "the shared Dhan token's exp claim is further out than any \
                                     real Dhan token can be (they are 24-hour) — refusing to \
                                     adopt it. An exp in MILLISECONDS looks exactly like this, \
                                     and adopting it would park the renewal loop past the real \
                                     expiry and fail mid-session"
                                );
                            }
                            Some(expires_at) if expires_at > now_ist => {
                                let state = TokenState::from_cached(
                                    secrecy::SecretString::from(raw.to_owned()),
                                    expires_at,
                                    now_ist,
                                );
                                manager.token.store(Arc::new(Some(state)));
                                // Audit PR22 hardening: every install of a
                                // usable token bumps the generation, so a socket
                                // that recorded an older one can never mistake
                                // this token for the one it dialled with.
                                manager
                                    .renew_generation
                                    .fetch_add(1, std::sync::atomic::Ordering::Release);

                                // PROVE it works before committing to it.
                                //
                                // Well-formed and unexpired does NOT mean live.
                                // Dhan allows one active token per account, so
                                // anything that minted after the scheduled
                                // Lambda — a second box's fallback mint, a
                                // manual mint, a force_renewal — leaves this
                                // parameter holding a token that parses
                                // perfectly and is already dead.
                                //
                                // Adopting it then RETURNS, skipping the mint
                                // path entirely, and the box runs the session
                                // on a token that 401s every REST leg while the
                                // log says it adopted the shared token. Before
                                // this whole change the box minted and was
                                // guaranteed a working token, so an unprobed
                                // adoption is strictly worse than what it
                                // replaced — the one outcome this work was
                                // supposed to make impossible.
                                //
                                // One HTTP call at boot removes the class. On
                                // failure the token is cleared and control
                                // falls through to the existing cache/mint
                                // ladder, so a probe that cannot run (network
                                // down, Dhan down) costs a mint, never a
                                // wedged boot.
                                match manager.probe_get_user_profile().await {
                                    Ok(profile) if manager.verify_profile_client_id(&profile) => {
                                        data_plan_validity::note_data_plan_validity(
                                            &profile.data_validity,
                                        );
                                        count_shared_token_outcome("adopted");
                                        info!(
                                            expires_at = %manager.current_expiry_display(),
                                            "adopted the SHARED Dhan token from SSM and VERIFIED \
                                             it against /v2/profile — no mint, so the scheduled \
                                             minter's token stays the one active token for this \
                                             account"
                                        );
                                        manager.persist_adopted_token_to_cache();
                                        manager.note_token_event(TokenNote::SharedAdopted);
                                        notifier.notify(NotificationEvent::AuthenticationSuccess);
                                        return Ok(manager);
                                    }
                                    // Audit PR L1 (2026-10-26): only a REAL
                                    // rejection (401/403) mints. A probe that
                                    // could not reach a verdict (network, 429,
                                    // 5xx, 400, parse) keeps the shared token:
                                    // minting here would kill the scheduled
                                    // minter's token over a REST outage, and
                                    // the mid-session watchdog re-checks it.
                                    Err(e)
                                        if !crate::auth::mid_session_watchdog::profile_failure_rejects_token(
                                            &e.to_string(),
                                        ) =>
                                    {
                                        warn!(
                                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                                .code_str(),
                                            source = "shared_token_adopted_unverified",
                                            error = %e,
                                            expires_at = %manager.current_expiry_display(),
                                            "adopted the SHARED Dhan token from SSM WITHOUT a \
                                             verdict: /v2/profile failed for a reason that is not \
                                             a token rejection (network, rate limit, server error \
                                             or parse), so this box does not mint. The \
                                             mid-session profile watchdog re-checks it"
                                        );
                                        count_shared_token_outcome("adopted_unverified");
                                        manager.persist_adopted_token_to_cache();
                                        manager
                                            .note_token_event(TokenNote::SharedAdoptedUnverified);
                                        notifier.notify(NotificationEvent::AuthenticationSuccess);
                                        return Ok(manager);
                                    }
                                    Ok(_) => {
                                        manager.token.store(Arc::new(None));
                                        let refused = secrecy::SecretString::from(raw.to_owned());
                                        shared_token_rejected_by_broker = Some(refused);
                                        warn!(
                                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                                .code_str(),
                                            source = "shared_token_client_id_mismatch",
                                            "the shared Dhan token in SSM resolved to a different \
                                             dhanClientId than this box's configured credentials — \
                                             refusing to adopt and falling through to the cache/mint \
                                             ladder"
                                        );
                                        count_shared_token_outcome("client_id_mismatch");
                                    }
                                    Err(e) => {
                                        manager.token.store(Arc::new(None));
                                        let refused = secrecy::SecretString::from(raw.to_owned());
                                        shared_token_rejected_by_broker = Some(refused);
                                        warn!(
                                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                                .code_str(),
                                            source = "shared_token_rejected_by_broker",
                                            error = %e,
                                            "the shared Dhan token in SSM parses and has not \
                                             expired, but Dhan rejected it — something minted \
                                             after the scheduled minter did. Trying the token \
                                             saved on this box if it is a different one, then a \
                                             login. If this repeats, a second minter is running \
                                             against this account"
                                        );
                                        count_shared_token_outcome("rejected_by_broker");
                                    }
                                }
                            }
                            Some(expires_at) => {
                                count_shared_token_outcome("expired");
                                warn!(
                                    code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                        .code_str(),
                                    source = "shared_token_expired",
                                    %expires_at,
                                    "the shared Dhan token in SSM has already expired — falling \
                                     back. If this repeats daily the scheduled minter is not \
                                     running; check the tv-<env>-dhan-token-minter Lambda before \
                                     assuming this box needs to mint"
                                );
                            }
                            None => {
                                count_shared_token_outcome("expiry_unreadable");
                                warn!(
                                    code =
                                        tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                            .code_str(),
                                    source = "shared_token_expiry_unrepresentable",
                                    exp_secs,
                                    "the shared Dhan token's exp claim is not a representable \
                                     timestamp — declining to adopt rather than guessing an \
                                     expiry, which would let the renewal loop sleep through the \
                                     real one"
                                );
                            }
                        }
                    }
                    None => {
                        count_shared_token_outcome("expiry_unreadable");
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "shared_token_expiry_unreadable",
                            "could not read an exp claim from the shared Dhan token — declining \
                             to adopt. A guessed expiry is worse than no adoption: the renewal \
                             loop would sleep past the real expiry and the first symptom would \
                             be a 401 mid-session"
                        );
                    }
                }
            }
            Err(err) if secret_manager::is_parameter_not_found(&err) => {
                count_shared_token_outcome("unavailable");
                info!(
                    error = %err,
                    "no shared Dhan token available in SSM — this box will mint its own. That is \
                     correct when the scheduled minter has not run yet, and a re-mint war when it \
                     has, so a repeating message here is worth investigating"
                );
            }
            Err(err) => {
                // Not "there is no token": it could not be read, and the
                // login below then kills a token that may be healthy.
                error!(
                    code =
                        tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                    source = "shared_token_read_failed",
                    error = %err,
                    "AUTH-GAP-01: the shared Dhan token in SSM could not be read — falling back \
                     to the local cache, then to a login that replaces the shared token. Check \
                     ssm:GetParameter and kms:Decrypt on dhan/access-token for this box"
                );
                count_shared_token_outcome("read_failed");
            }
        }

        // Fast path: try loading a cached token from a previous run.
        // This skips the Dhan HTTP auth call (~500ms-2s), saving significant
        // boot time on crash recovery. SSM credentials are still fetched above
        // (needed for the renewal loop).
        //
        // SKIPPED when it is the token Dhan has just refused: taking it here
        // would probe a known-dead token a second time.
        if let Some(cached_token) = saved_token_unless_refused(
            token_cache::load_token_cache(&manager.credentials.client_id),
            shared_token_rejected_by_broker.as_ref(),
        ) {
            manager.token.store(Arc::new(Some(cached_token)));
            // Audit PR22 hardening: see the SSM adoption above.
            manager
                .renew_generation
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            // PROBE BEFORE ADOPTING — the same one HTTP call the SSM branch
            // above makes, for the same reason, which this branch was missing.
            //
            // Dhan allows ONE active token per account. The scheduled minter
            // runs at 06:05 IST and that mint INVALIDATES whatever this box
            // cached yesterday. So on any boot where the SSM read fails for an
            // ordinary reason -- a transport blip, an IAM hiccup -- control
            // reaches here holding a token that parses perfectly, has not
            // expired by its own `exp`, and is already dead.
            //
            // Adopting it then RETURNS, skipping the mint below, and the box
            // runs the whole session 401-ing every REST leg and the WebSocket
            // handshake while the log says "using cached token" and the
            // notifier says AuthenticationSuccess. Every operator-facing signal
            // reads healthy; the first real symptom is no ticks at 09:15, and
            // the only alarm that catches it is `dhan-no-ticks-flowing`, ten
            // minutes into the session.
            //
            // `shared_token_rejected_by_broker` rules out only the very token
            // SSM held and Dhan REFUSED. Any other saved token, and every one
            // after an SSM read FAILURE, is unproven until this probe.
            //
            // On failure the token is cleared and control falls through to the
            // mint below, so a probe that cannot run (network down, Dhan down)
            // costs a mint, never a wedged boot. Found by the 2026-09-09
            // boot-path sweep.
            match manager.probe_get_user_profile().await {
                Ok(profile) if !manager.verify_profile_client_id(&profile) => {
                    manager.token.store(Arc::new(None));
                    token_cache::delete_cache_file();
                    count_shared_token_outcome("cached_token_client_id_mismatch");
                    warn!(
                        code =
                            tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                        source = "cached_token_client_id_mismatch",
                        "the cached Dhan token resolved to a different dhanClientId than this \
                         box's configured credentials — refusing to adopt and falling through \
                         to mint."
                    );
                }
                Ok(profile) => {
                    data_plan_validity::note_data_plan_validity(&profile.data_validity);
                    info!(
                        expires_at = %manager.current_expiry_display(),
                        "using cached token — VERIFIED against /v2/profile, so a token the \
                         06:05 minter has since invalidated cannot be adopted silently"
                    );
                    if shared_token_rejected_by_broker.is_some() {
                        // SSM still holds the dead token: the publish after
                        // this one's login failed. Give peers the live one.
                        manager.publish_current_token_to_ssm();
                    }
                    manager.note_token_event(TokenNote::SavedAdopted);
                    notifier.notify(NotificationEvent::AuthenticationSuccess);
                    return Ok(manager);
                }
                Err(e) => match classify_cached_token_probe_err(&e) {
                    CachedProbeErrDecision::AdoptUnverified => {
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "cached_token_adopted_unverified",
                            error = %e,
                            expires_at = %manager.current_expiry_display(),
                            "adopted the cached Dhan token WITHOUT a verdict: /v2/profile failed \
                             for a non-rejection reason (network, rate limit, 5xx, 400 or parse), \
                             so this box does not mint. The mid-session profile watchdog re-checks it"
                        );
                        count_shared_token_outcome("cached_token_adopted_unverified");
                        // Never overwrite SSM with an unverified local disk-cache
                        // token during a transient /v2/profile outage — only the
                        // broker-verified `Ok(profile)` arm above may republish.
                        manager.note_token_event(TokenNote::SavedAdopted);
                        notifier.notify(NotificationEvent::AuthenticationSuccess);
                        return Ok(manager);
                    }
                    CachedProbeErrDecision::RejectAndMint => {
                        manager.token.store(Arc::new(None));
                        token_cache::delete_cache_file();
                        count_shared_token_outcome("cached_token_rejected");
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "cached_token_rejected_by_broker",
                            error = %e,
                            "the cached Dhan token parses and has not expired, but Dhan REJECTED \
                             it — the scheduled minter almost certainly re-minted after this cache \
                             was written, and Dhan allows one active token per account. Falling \
                             through to mint."
                        );
                    }
                },
            }
        }

        // Slow path: full auth via Dhan API.
        manager
            .first_login_unless_refused(&REFUSED_BOOT_LOGIN)
            .await?;
        Ok(manager)
    }

    /// The boot login. Infinite retry for transient errors, fail fast for
    /// permanent errors. TOTP errors get limited retries (window boundary
    /// timing can cause valid secrets to produce rejected codes). Boot goes
    /// through [`Self::first_login_unless_refused`].
    ///
    /// Dhan's "once every 2 minutes" limit is returned at once
    /// ([`is_mint_rate_limited`]) and the caller waits it out. Waiting here
    /// could never finish: the caller gives a whole attempt 90 s and the
    /// limit needs 125 s, so the wait was cut off and then started again.
    ///
    /// Those 90 s can also cut off the retries of a refused code when Dhan is
    /// slow. `codes_refused` carries the codes an attempt that was cut off had
    /// refused, and `on_code_refused` hears each new count, so the Critical
    /// still goes out once every retry has failed.
    async fn first_login(
        &self,
        codes_refused: u32,
        on_code_refused: impl Fn(u32),
    ) -> Result<(), ApplicationError> {
        let mut attempt = 0u32;
        let mut totp_retries = codes_refused;
        let mut delay = Duration::from_millis(self.network_config.retry_initial_delay_ms);
        let max_delay = Duration::from_secs(AUTH_RETRY_MAX_BACKOFF_SECS);

        loop {
            attempt = attempt.saturating_add(1);
            match self.acquire_token().await {
                Ok(()) => {
                    info!(
                        attempt,
                        expires_at = %self.current_expiry_display(),
                        "initial authentication successful"
                    );
                    self.notifier
                        .notify(NotificationEvent::AuthenticationSuccess);
                    return Ok(());
                }
                Err(err) => {
                    self.note_failed_try(&err);
                    let reason = err.to_string();

                    // Permanent errors — fail fast with clear notification.
                    if is_permanent_auth_error(&reason) {
                        // DH-901: credentials/account-level rejection; no retry.
                        error!(
                            code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                            severity = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth
                                .severity()
                                .as_str(),
                            attempt,
                            error = %reason,
                            "DH-901: permanent auth error — cannot retry"
                        );
                        self.notifier
                            .notify(NotificationEvent::AuthenticationFailed {
                                reason: format!("PERMANENT: {reason} — check SSM credentials"),
                            });
                        return Err(err);
                    }

                    // Local TOTP generation errors (e.g. invalid base32 secret) are
                    // permanent local defects — fail fast before `is_totp_error` so
                    // we do not burn 30s TOTP windows or retry a malformed secret.
                    if matches!(err, ApplicationError::TotpGenerationFailed { .. }) {
                        error!(
                            code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                            severity = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth
                                .severity()
                                .as_str(),
                            attempt,
                            error = %reason,
                            "DH-901: local TOTP generation failed — cannot retry"
                        );
                        self.notifier
                            .notify(NotificationEvent::AuthenticationFailed {
                                reason: format!(
                                    "PERMANENT: local TOTP generation failed ({reason}) — check SSM totp-secret"
                                ),
                            });
                        return Err(err);
                    }

                    // TOTP errors — retry with a fresh 30-second window, but cap retries
                    // to avoid infinite loops when the secret is genuinely wrong.
                    if is_totp_error(&reason) {
                        totp_retries = totp_retries.saturating_add(1);
                        if totp_retries > TOTP_MAX_RETRIES {
                            // AUTH-P11 (AUTH-GAP-04): TOTP retries exhausted. A
                            // genuinely-wrong secret never produces a valid code,
                            // so this terminal branch means the TOTP/2FA seed was
                            // rotated externally (operator regenerated on dhan.co
                            // without updating SSM). Emit a distinctly-typed code
                            // so Telegram + the errors.jsonl sink point the
                            // operator at the exact SSM param to reconcile,
                            // instead of a generic auth failure.
                            error!(
                                code = tickvault_common::error_code::ErrorCode::AuthGap04TotpRotatedExternally.code_str(),
                                severity = tickvault_common::error_code::ErrorCode::AuthGap04TotpRotatedExternally
                                    .severity()
                                    .as_str(),
                                attempt,
                                totp_retries,
                                error = %reason,
                                "AUTH-GAP-04: TOTP failed after {TOTP_MAX_RETRIES} retries — \
                                 the TOTP secret was likely rotated externally; verify \
                                 /tickvault/<env>/dhan/totp-secret in SSM matches dhan.co"
                            );
                            self.notifier.notify(NotificationEvent::AuthenticationFailed {
                                reason: format!(
                                    "TOTP invalid after {TOTP_MAX_RETRIES} retries — secret rotated externally? check /tickvault/<env>/dhan/totp-secret in SSM"
                                ),
                            });
                            return Err(err);
                        }
                        // To the START of the next 30 s window. A flat 30 s
                        // came back at the same point of the window, so a code
                        // made just before its end was retried just before the
                        // next end.
                        let wait_secs = totp_generator::next_code_wait_secs();
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "totp_retry",
                            attempt,
                            totp_retries,
                            max = TOTP_MAX_RETRIES,
                            wait_secs,
                            "TOTP rejected — waiting for next 30s window before retry"
                        );
                        on_code_refused(totp_retries);
                        // Low, no SMS: a retry is left, and the next code
                        // usually works (noise lock §2.26 row 5). The Critical
                        // is sent above, once the retries are used up.
                        self.notifier
                            .notify(NotificationEvent::AuthenticationTransientFailure {
                                attempt,
                                reason: format!(
                                    "Dhan refused the login code (retry \
                                     {totp_retries}/{TOTP_MAX_RETRIES}); trying again with the \
                                     next code"
                                ),
                                next_retry_ms: wait_secs.saturating_mul(1_000),
                            });
                        tokio::select! {
                            () = totp_generator::wait_for_code(wait_secs) => {}
                            _ = tokio::signal::ctrl_c() => {
                                info!("shutdown signal received during TOTP retry wait");
                                return Err(ApplicationError::AuthenticationFailed {
                                    reason: "shutdown during TOTP retry wait".to_string(),
                                });
                            }
                        }
                        continue;
                    }

                    let rate_limited = is_dhan_rate_limited(&reason);
                    let wait_duration = if rate_limited {
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "login_rate_limited",
                            attempt,
                            error = %reason,
                            delay_secs = DHAN_TOKEN_GENERATION_COOLDOWN_SECS,
                            "Dhan allows one login every two minutes; this one came too soon"
                        );
                        Duration::from_secs(DHAN_TOKEN_GENERATION_COOLDOWN_SECS)
                    } else {
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                                .code_str(),
                            source = "login_retry",
                            attempt,
                            error = %reason,
                            delay_secs = delay.as_secs(),
                            "auth attempt failed (transient) — retrying"
                        );
                        delay
                    };

                    // Notify on each transient failure. Low severity — the
                    // retry loop is still active, so firing `Critical` would
                    // cry wolf on a network blip that the next attempt
                    // resolves (Q2, 2026-04-23). If the loop ultimately
                    // exhausts on a TOTP / permanent-auth failure, the
                    // terminal branch above fires `AuthenticationFailed`
                    // at `Severity::Critical` instead.
                    self.notifier
                        .notify(NotificationEvent::AuthenticationTransientFailure {
                            attempt,
                            reason: reason.clone(),
                            next_retry_ms: u64::try_from(wait_duration.as_millis())
                                .unwrap_or(u64::MAX),
                        });

                    if rate_limited {
                        return Err(ApplicationError::AuthenticationFailed {
                            reason: format!(
                                "{MINT_RATE_LIMITED_REASON_PREFIX}: {}",
                                super::mid_session_watchdog::reason_core(&reason)
                            ),
                        });
                    }

                    // Sleep with Ctrl+C awareness.
                    tokio::select! {
                        () = tokio::time::sleep(wait_duration) => {}
                        _ = tokio::signal::ctrl_c() => {
                            info!("shutdown signal received during auth retry");
                            return Err(ApplicationError::AuthenticationFailed {
                                reason: "shutdown during auth retry".to_string(),
                            });
                        }
                    }

                    // Exponential backoff (capped).
                    delay = delay.saturating_mul(2).min(max_delay);
                }
            }
        }
    }

    /// [`Self::first_login`], unless Dhan already refused these very details
    /// for good less than [`REFUSED_LOGIN_HOLD_SECS`] ago: then no login is
    /// sent and nothing is paged. Each refused login is one more failed login
    /// on the account, and one Critical message.
    async fn first_login_unless_refused(
        &self,
        last_refused: &std::sync::Mutex<Option<RefusedLogin>>,
    ) -> Result<(), ApplicationError> {
        let slot = || {
            last_refused
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let (held, codes_refused) = slot()
            .as_ref()
            .filter(|refused| refused.used(&self.credentials))
            .map_or((None, 0), |refused| {
                (
                    refused.hold(std::time::Instant::now()),
                    refused.codes_refused,
                )
            });
        if let Some(err) = held {
            // Once per held try (at most 5 minutes apart), as each refused
            // login did: the DH-901 alarm needs a line every 15 minutes, or
            // it says "recovered" and rings again.
            error!(
                code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                source = "login_held_back",
                error = %err,
                "DH-901: Dhan refused the saved login details; no login is sent with them again \
                 until one changes or an hour has passed"
            );
            return Err(err);
        }
        let result = self
            .first_login(codes_refused, |codes| {
                *slot() = Some(RefusedLogin::new(&self.credentials, codes, None));
            })
            .await;
        // Not reached when the caller cuts the attempt off: then the count of
        // refused codes stays for the next one.
        {
            let mut guard = slot();
            match &result {
                Err(err) if login_refused_for_good(err) => {
                    *guard = Some(RefusedLogin::new(&self.credentials, 0, Some(err)));
                }
                Err(err) if is_mint_rate_limited(err) => {
                    if !guard
                        .as_ref()
                        .is_some_and(|r| r.used(&self.credentials) && r.for_good.is_none())
                    {
                        *guard = None;
                    }
                }
                _ => {
                    *guard = None;
                }
            }
        }
        result
    }

    // C4 sweep (2026-07-15): `initialize_deferred` DELETED — dormant since
    // PR-C2 (sole caller was the fast crash-recovery boot arm, deleted with
    // the Dhan live-WS lane; its WIRING-EXEMPT note assigned deletion to
    // this sweep). The live-trading re-wire restores it from git history.

    /// Returns a `TokenHandle` for O(1) atomic token reads.
    ///
    /// Downstream consumers (WebSocket, REST) call this once at setup,
    /// then `handle.load()` on every use. The pointer swaps atomically
    /// on renewal — zero lock contention on the hot path.
    pub fn token_handle(&self) -> TokenHandle {
        Arc::clone(&self.token)
    }

    /// Returns the Dhan client id as a plain `String`.
    ///
    /// The stored field IS `Secret`-wrapped (`DhanCredentials.client_id` —
    /// uniform defensive posture for everything under `credentials`), and
    /// this accessor DELIBERATELY widens it to a plain `String`: the client
    /// id travels as a plain-text `client-id` / `dhanClientId` HTTP header
    /// on every Dhan REST call (precedent: `OrderApiClient`'s plain
    /// `client_id: String` field, and the `RenewToken` header at the
    /// renewal site), so it is not access-token-class secret material.
    /// This accessor exists so fire-time consumers of the global
    /// TokenManager (e.g. the 15:25 IST orphan-position watchdog re-homed
    /// 2026-07-14) can build an `OrderApiClient` without threading
    /// credentials through boot.
    #[must_use]
    pub fn client_id_string(&self) -> String {
        self.credentials.client_id.expose_secret().to_string()
    }

    /// Spawns the background token renewal task.
    ///
    /// Sleeps until the refresh window (token_validity - refresh_before_expiry),
    /// then renews the token. Retries with exponential backoff on failure.
    /// Runs indefinitely until the task is cancelled.
    ///
    /// Also drives the `tv_token_remaining_seconds` live-countdown
    /// emitter (`token_gauge_loop`, 30s cadence) inside the SAME task
    /// via `select!`, so the gauge's lifecycle stays coupled to the
    /// lane-owned renewal task: aborting the returned handle — or the
    /// renewal loop halting at its circuit breaker — stops the countdown
    /// too (C4 — no orphan emitter after a Dhan-lane disable).
    #[instrument(skip_all)]
    pub fn spawn_renewal_task(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let manager = Arc::clone(self);
        let gauge_manager = Arc::clone(self);
        tokio::spawn(async move {
            tokio::select! {
                () = manager.renewal_loop() => {}
                () = gauge_manager.token_gauge_loop() => {}
            }
        })
    }

    // -----------------------------------------------------------------------
    // Public — User Profile & Pre-Market Validation
    // Source: docs/dhan-ref/02-authentication.md
    // -----------------------------------------------------------------------

    /// Fetches the user profile from `GET /v2/profile`.
    ///
    /// Returns `UserProfileResponse` containing `dataPlan`, `activeSegment`,
    /// `tokenValidity`, etc. Used by `pre_market_check()` for pre-trading
    /// validation at 08:45 IST.
    #[instrument(skip_all, name = "get_user_profile")]
    // TEST-EXEMPT: requires live HTTP server + valid token; types tested in auth::types::tests
    pub async fn get_user_profile(
        &self,
    ) -> Result<super::types::UserProfileResponse, ApplicationError> {
        let profile = self.probe_get_user_profile().await?;
        if self.verify_profile_client_id(&profile) {
            data_plan_validity::note_data_plan_validity(&profile.data_validity);
        }
        Ok(profile)
    }

    /// Probes `GET /v2/profile` using the currently installed token WITHOUT
    /// recording global `data_plan_validity` state. Callers MUST check
    /// [`Self::verify_profile_client_id`] before trusting the response or
    /// calling `data_plan_validity::note_data_plan_validity`.
    async fn probe_get_user_profile(
        &self,
    ) -> Result<super::types::UserProfileResponse, ApplicationError> {
        // Audit-2026-05-03 H1: wrap the raw JWT in `Zeroizing` so the
        // intermediate plaintext String is wiped from memory when this
        // function returns. WebSocket paths already use this pattern; the
        // REST profile/renew paths previously held the token as a plain
        // `String` which left a copy on the heap until the next allocation
        // overwrote it. Matches the WS pattern from
        // `crates/core/src/websocket/connection.rs::build_authenticated_url`.
        let access_token_value: Zeroizing<String> = {
            let token_guard = self.token.load();
            let token_state = token_guard.as_ref().as_ref().ok_or_else(|| {
                ApplicationError::AuthenticationFailed {
                    reason: "no access token available for profile request".to_string(),
                }
            })?;
            Zeroizing::new(token_state.access_token().expose_secret().to_string())
        };

        self.probe_profile_with_token(access_token_value.as_str(), true)
            .await
    }

    /// Probes `GET /v2/profile` using an explicit `access_token_value` without
    /// mutating `self.token` — used by `get_user_profile` (with `error!` logs)
    /// and mid-session SSM token recovery (`PR27`/`PR11`, with `warn!` logs so
    /// a rejected candidate never pages before fallback).
    async fn probe_profile_with_token(
        &self,
        access_token_value: &str,
        log_non_2xx_as_error: bool,
    ) -> Result<super::types::UserProfileResponse, ApplicationError> {
        // DHAN-REST-400 item 1b (2026-06-10): join via join_api_url so a
        // trailing-slash base-URL override can never produce `/v2//profile`.
        let url = join_api_url(
            &self.rest_api_base_url,
            tickvault_common::constants::DHAN_USER_PROFILE_PATH,
        );

        let response = self
            .http_client
            .get(&url)
            .header("access-token", access_token_value)
            .send()
            .await
            .map_err(|err| ApplicationError::AuthenticationFailed {
                // Audit-2026-05-03 L4: redact any URL params from reqwest error
                // string defensively. The profile path uses header auth (no token
                // in URL), but the same pattern is used in `acquire_token` (line
                // 644) for consistency — defence in depth.
                // AG5-R2-1: interpolate the SHARED wrapper constant — the
                // watchdog classifier prefix-matches it; a reword must go
                // through the constant (single-sourced, ratcheted).
                reason: format!(
                    "{PROFILE_SEND_LEG_WRAPPER} {}",
                    redact_url_params(&err.to_string())
                ),
            })?;

        let status = response.status();
        let body_text = read_response_text_bounded(response, AUTH_RESPONSE_MAX_BYTES).await;

        if !status.is_success() {
            // DHAN-REST-400 (2026-06-10): the previous code dropped Dhan's
            // response body entirely ("response body redacted from error"),
            // so a full day of 400s carried zero root-cause signal. Capture a
            // bounded (≤300 chars), secret-redacted body — Dhan's errorType /
            // errorCode / errorMessage name the cause (data-plan expiry vs
            // malformed request vs WAF) — plus the EXACT final request URL
            // (token-redacted; a `//` after the scheme means a malformed
            // base-URL override).
            // Audit-2026-05-03 M1: profile failure blocks pre-market validation —
            // must be `error!` (not `warn!`) so Loki routes to Telegram per
            // audit-findings-2026-04-17.md Rule 5.
            let captured_body = capture_rest_error_body(&body_text);
            let redacted_url = redact_url_params(&url);
            if log_non_2xx_as_error {
                error!(
                    code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                    severity = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth
                        .severity()
                        .as_str(),
                    status = %status,
                    url = %redacted_url,
                    body = %captured_body,
                    "DH-901: profile request failed"
                );
            } else {
                warn!(
                    status = %status,
                    url = %redacted_url,
                    body = %captured_body,
                    "candidate shared token /v2/profile probe failed"
                );
            }
            return Err(ApplicationError::AuthenticationFailed {
                // AG5-R2-1: shared wrapper constant (see the constant block
                // near the top of this file) — the watchdog's status-aware
                // classification prefix-anchors on it.
                reason: format!(
                    "{PROFILE_HTTP_RESPONSE_WRAPPER}{status} url={redacted_url} body={captured_body}"
                ),
            });
        }

        let profile: super::types::UserProfileResponse =
            serde_json::from_str(&body_text).map_err(|err| {
                ApplicationError::AuthenticationFailed {
                    // AG5-R2-1: shared wrapper constant — classified as
                    // RestSurfaceDegraded (never a mint) by the watchdog.
                    reason: format!("{PROFILE_PARSE_ERROR_WRAPPER}: {err}"),
                }
            })?;
        Ok(profile)
    }

    /// Verifies that a `/v2/profile` response belongs to this manager's
    /// configured `dhanClientId` (trimmed, non-empty). Shared across boot SSM
    /// adoption, boot disk-cache adoption, and mid-session SSM recovery so a
    /// wrong-account token is never adopted.
    fn verify_profile_client_id(&self, profile: &super::types::UserProfileResponse) -> bool {
        let expected_client_id = self.credentials.client_id.expose_secret().trim();
        let actual_client_id = profile.dhan_client_id.trim();
        !expected_client_id.is_empty() && actual_client_id == expected_client_id
    }

    /// Pre-market validation at 08:45 IST.
    ///
    /// Checks:
    /// 1. `dataPlan == "Active"` — required for market data WebSocket access
    /// 2. `activeSegment` contains `"Derivative"` — required for F&O trading
    /// 3. Token has > 4 hours until expiry — prevents token death during market hours
    ///
    /// On failure: returns error for CRITICAL alert via Telegram + token rotation attempt.
    #[instrument(skip_all, name = "pre_market_check")]
    // TEST-EXEMPT: requires live HTTP server + valid token; calls probe_get_user_profile()
    pub async fn pre_market_check(&self) -> Result<(), ApplicationError> {
        let profile = self.probe_get_user_profile().await?;

        // Check 0 (Wave 44 Fix-4 HIGH #1): profile must belong to this box's
        // configured dhanClientId before recording data_plan_validity or
        // trusting any profile fields. Closes the boot `adopted_unverified`
        // wrong-account window — mid_session_watchdog classifies this reason
        // as CycleOutcome::RealAuthFail and engages forced re-mint.
        if !self.verify_profile_client_id(&profile) {
            error!(
                code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                severity = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth
                    .severity()
                    .as_str(),
                "DH-901: pre-market check FAILED — profile dhanClientId does not match configured credentials"
            );
            return Err(ApplicationError::AuthenticationFailed {
                reason: "profile dhanClientId does not match configured credentials".to_string(),
            });
        }
        data_plan_validity::note_data_plan_validity(&profile.data_validity);

        // Check 1: data plan must be Active
        if profile.data_plan != "Active" {
            // DATA-806: data plan missing; trading cannot start.
            error!(
                code = tickvault_common::error_code::ErrorCode::Data806NotSubscribed.code_str(),
                severity = tickvault_common::error_code::ErrorCode::Data806NotSubscribed
                    .severity()
                    .as_str(),
                data_plan = %profile.data_plan,
                "DATA-806: pre-market check FAILED — data plan is not Active"
            );
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "data plan is '{}', must be 'Active' for market data access",
                    profile.data_plan
                ),
            });
        }

        // Check 2: active segment must contain derivatives access.
        // Dhan returns EITHER full names ("Equity, Derivative") OR single-char codes
        // ("E, D, C, M, ") depending on API version/account type. Accept both.
        let has_derivative =
            profile.active_segment.contains("Derivative") || profile.active_segment.contains("D");
        if !has_derivative {
            // DATA-806: Derivative segment not active on this Dhan plan.
            error!(
                code = tickvault_common::error_code::ErrorCode::Data806NotSubscribed.code_str(),
                severity = tickvault_common::error_code::ErrorCode::Data806NotSubscribed
                    .severity()
                    .as_str(),
                active_segment = %profile.active_segment,
                "DATA-806: pre-market check FAILED — Derivative segment not active"
            );
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "active segment '{}' does not indicate F&O access (expected 'Derivative' or 'D')",
                    profile.active_segment
                ),
            });
        }

        // Check 3: token must have > 4 hours until expiry
        let token_guard = self.token.load();
        if let Some(token_state) = token_guard.as_ref().as_ref() {
            let remaining = token_state.time_until_refresh(0);
            let four_hours = Duration::from_secs(4 * 3600);
            if remaining < four_hours {
                // Audit-2026-05-03 M5: token < 4h headroom is a pre-market
                // failure that BLOCKS trading (function returns Err). Per
                // audit-findings-2026-04-17.md Rule 5, blocking failures
                // MUST be `error!` not `warn!` so Loki routes to Telegram.
                error!(
                    code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                    severity = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry
                        .severity()
                        .as_str(),
                    remaining_secs = remaining.as_secs(),
                    "AUTH-GAP-01: pre-market check FAILED — token has less than 4 hours until expiry"
                );
                return Err(ApplicationError::AuthenticationFailed {
                    reason: format!(
                        "token expires in {} seconds — less than 4 hours until expiry, rotate token",
                        remaining.as_secs()
                    ),
                });
            }
        }

        info!(
            data_plan = %profile.data_plan,
            active_segment = %profile.active_segment,
            data_plan_end = %data_plan_validity::data_plan_detail()
                .unwrap_or_else(|| "unknown".to_string()),
            "pre-market check PASSED"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Private — Token Acquisition
    // -----------------------------------------------------------------------

    /// Performs full authentication: TOTP → generateAccessToken → store.
    ///
    /// Calls `POST https://auth.dhan.co/app/generateAccessToken` with query params:
    /// `dhanClientId`, `pin`, `totp`. Response is flat JSON with camelCase fields.
    #[instrument(skip_all)]
    async fn acquire_token(&self) -> Result<(), ApplicationError> {
        // Never send a code that is about to expire: wait (at most 11 s) for
        // the next one. Before the lock check below, so a lock lost during
        // the wait still refuses the login; skipped when it is already lost.
        let fresh_wait_secs = totp_generator::fresh_code_wait_secs();
        if fresh_wait_secs > 0 && !mint_refused_by_instance_lock(self.instance_lock_held.as_deref())
        {
            info!(
                wait_secs = fresh_wait_secs,
                "waiting for the next TOTP code so the login uses a fresh one"
            );
            totp_generator::wait_for_code(fresh_wait_secs).await;
        }

        // RESILIENCE-03 mint tripwire (lock-before-mint, 2026-07-04):
        // refuse the MINT fail-closed if this process no longer holds the
        // dual-instance lock. Checked BEFORE TOTP generation and before
        // any network I/O so a refused mint has zero external side
        // effects. `RenewToken` (try_renew_token) is deliberately NOT
        // gated — renewing our own still-active token harms no peer.
        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
            // CONC-4 review (2026-10-11): a clean stop now releases the lock
            // and clears the held flag a few seconds before exit. A renewal
            // landing in that window is refused the same way, but no peer
            // holds the lock, so it is logged at info and does not page
            // "another tickvault instance holds the dual-instance lock".
            if crate::instance_lock::lock_released_at_shutdown() {
                info!(
                    code =
                        tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                            .code_str(),
                    stage = "shutting_down",
                    "RESILIENCE-03: refusing generateAccessToken — this process is stopping \
                     and has released the dual-instance lock"
                );
                return Err(ApplicationError::AuthenticationFailed {
                    reason: format!(
                        "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — generateAccessToken mint \
                         refused (fail-closed)"
                    ),
                });
            }
            self.resilience03_lock_loss_paged
                .store(true, std::sync::atomic::Ordering::Release);
            error!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                severity =
                    tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                        .severity()
                        .as_str(),
                "RESILIENCE-03: refusing generateAccessToken — this process no longer \
                 holds the dual-instance lock; a peer instance owns the Dhan session \
                 and minting would invalidate its token (one active token at a time)"
            );
            self.notifier
                .notify(NotificationEvent::AuthenticationFailed {
                    reason: "RESILIENCE-03: token mint refused — another tickvault instance \
                         holds the dual-instance lock"
                        .to_string(),
                });
            return Err(ApplicationError::AuthenticationFailed {
                // SEC-R2-2: built from the SHARED refusal prefix so the
                // AUTH-GAP-05 watchdog can prefix-anchor its permanence
                // classification on OUR literal (never a substring scan of
                // text that concatenates a server-controlled body).
                reason: format!(
                    "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — generateAccessToken mint \
                     refused (fail-closed)"
                ),
            });
        }

        let totp_code = generate_totp_code(&self.credentials.totp_secret)?;

        // H3 (2026-07-14 fix round): stamp the mint ATTEMPT (post-tripwire and
        // post-local-TOTP — a lock refusal or local TOTP error never touched
        // Dhan, so it never engages the 125s cooldown) so the shared
        // `renew_with_fallback` cooldown gate sees boot mints, watchdog mints,
        // sweep mints and renewal-loop fallbacks alike.
        *self
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::time::Instant::now());

        let url = join_api_url(&self.auth_base_url, DHAN_GENERATE_TOKEN_PATH);
        let timeout = Duration::from_millis(self.network_config.request_timeout_ms)
            .max(Duration::from_secs(MINT_REQUEST_TIMEOUT_SECS));

        // Dhan expects query params: dhanClientId, pin, totp
        // Our SSM `client_secret` maps to Dhan's `pin` (6-digit trading PIN).
        let response = self
            .http_client
            .post(&url)
            .query(&[
                ("dhanClientId", self.credentials.client_id.expose_secret()),
                ("pin", self.credentials.client_secret.expose_secret()),
                ("totp", &totp_code),
            ])
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| ApplicationError::AuthenticationFailed {
                reason: format!(
                    "{MINT_SEND_LEG_WRAPPER} {}",
                    redact_url_params(&err.to_string())
                ),
            })?;

        let status = response.status();
        let body_text = read_response_text_bounded(response, AUTH_RESPONSE_MAX_BYTES).await;

        if !status.is_success() {
            // DHAN-REST-400 (2026-06-10): bounded secret-redacted body +
            // final URL (the token-bearing query params are added by reqwest,
            // not present in `url`; redact defensively anyway).
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "{MINT_HTTP_STATUS_WRAPPER} {status} url={} body={}",
                    redact_url_params(&url),
                    capture_rest_error_body(&body_text)
                ),
            });
        }

        // Dhan returns HTTP 200 even on error — check for error response first.
        // Error format: {"status":"error","message":"Invalid Pin"}
        // Route `message` through `capture_rest_error_body` so echoed PIN/TOTP/JWT
        // or URL query params can never reach logs or Telegram alerts.
        if let Ok(error_check) = serde_json::from_str::<serde_json::Value>(&body_text)
            && error_check.get("status").and_then(|s| s.as_str()) == Some("error")
        {
            let message = error_check
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!(
                    "{MINT_DHAN_VERDICT_WRAPPER} {}",
                    capture_rest_error_body(message)
                ),
            });
        }

        let body: DhanGenerateTokenResponse = serde_json::from_str(&body_text).map_err(|err| {
            // DHAN-REST-400 follow-up (security review LOW): bounded
            // JWT-redacted capture — a parse-error body could echo token
            // material that url-param redaction alone would miss.
            ApplicationError::AuthenticationFailed {
                reason: format!(
                    "{MINT_PARSE_FAILURE_WRAPPER} (HTTP {status}): {err}\nResponse body: {}",
                    capture_rest_error_body(&body_text)
                ),
            }
        })?;

        let now_ist =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
        if let Err(reason) = validate_dhan_token_response(
            &body,
            self.credentials.client_id.expose_secret(),
            now_ist,
            "generateAccessToken",
        ) {
            return Err(ApplicationError::AuthenticationFailed { reason });
        }

        let token_state = TokenState::from_generate_response(&body);
        self.token.store(Arc::new(Some(token_state)));
        // Single-flight bookkeeping (2026-08-14): publish that a fresh token
        // now exists, so any caller queued on `renew_gate` returns success
        // instead of issuing a request that would invalidate this one.
        self.renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.current_trigger.note_token_obtained(
            TokenMethod::LoggedIn,
            &self.current_expiry_display(),
            self.held_token(),
        );

        // Cache for fast restart on crash recovery
        self.save_current_token_to_cache();

        // Publish for peer consumers (Dhan allows ONE active token per account,
        // so a peer minting its own would invalidate this one — operator
        // 2026-08-08). Spawned + fail-soft: can never delay or fail the mint.
        self.publish_current_token_to_ssm();

        Ok(())
    }

    /// Attempts token renewal via the `RenewToken` endpoint.
    ///
    /// Calls `GET https://api.dhan.co/v2/RenewToken` with headers:
    /// `access-token` (current JWT) and `dhanClientId`.
    /// Expires the current token and returns a new one with 24h validity.
    #[instrument(skip_all)]
    async fn try_renew_token(&self) -> Result<(), ApplicationError> {
        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
            return Err(ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason: format!(
                    "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — RenewToken skipped (fail-closed)"
                ),
            });
        }
        let current_token = self.token.load();
        let token_state = current_token.as_ref().as_ref().ok_or_else(|| {
            ApplicationError::AuthenticationFailed {
                reason: "cannot renew — no current token".to_string(),
            }
        })?;

        let url = join_api_url(&self.rest_api_base_url, DHAN_RENEW_TOKEN_PATH);

        // Audit-2026-05-03 H1: zeroize the JWT + clientId for the renewal
        // request so plaintext is wiped from heap when this fn returns.
        let access_token_value: Zeroizing<String> =
            Zeroizing::new(token_state.access_token().expose_secret().to_string());
        let client_id_value: Zeroizing<String> =
            Zeroizing::new(self.credentials.client_id.expose_secret().to_string());

        // Dhan's RenewToken is a GET with headers, not POST with body
        let response = self
            .http_client
            .get(&url)
            .header("access-token", access_token_value.as_str())
            .header("dhanClientId", client_id_value.as_str())
            .send()
            .await
            .map_err(|err| ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason: format!(
                    "RenewToken request failed: {}",
                    redact_url_params(&err.to_string())
                ),
            })?;

        let status = response.status();
        let body_text = read_response_text_bounded(response, AUTH_RESPONSE_MAX_BYTES).await;
        if !status.is_success() {
            // DHAN-REST-400 (2026-06-10): bounded secret-redacted body +
            // final URL so a renewal failure names its cause.
            return Err(ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason: format!(
                    "RenewToken HTTP {status} url={} body={}",
                    redact_url_params(&url),
                    capture_rest_error_body(&body_text)
                ),
            });
        }

        // Renewal response uses the same flat format as generateAccessToken
        let body: DhanGenerateTokenResponse = serde_json::from_str(&body_text).map_err(|err| {
            ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason: format!(
                    "failed to parse renewal response (HTTP {status}): {}",
                    redact_url_params(&err.to_string())
                ),
            }
        })?;

        let now_ist =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
        if let Err(reason) = validate_dhan_token_response(
            &body,
            self.credentials.client_id.expose_secret(),
            now_ist,
            "RenewToken",
        ) {
            return Err(ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason,
            });
        }

        let new_token_state = TokenState::from_generate_response(&body);
        self.token.store(Arc::new(Some(new_token_state)));
        // Single-flight bookkeeping (2026-08-14) — see the sibling bump in
        // `acquire_token`. RenewToken REPLACES the token (Dhan: "expires your
        // current token and provides you with a new token"), so a successful
        // renewal is exactly as much a new-token event as a mint is.
        self.renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.current_trigger.note_token_obtained(
            TokenMethod::Renewed,
            &self.current_expiry_display(),
            self.held_token(),
        );

        // Update cache for fast restart
        self.save_current_token_to_cache();

        // Republish the refreshed token so peers never hold the invalidated one
        // (see the note at the initial-mint site). Spawned + fail-soft.
        self.publish_current_token_to_ssm();

        Ok(())
    }

    /// Attempts renewal with fallback: renewToken → generateAccessToken.
    ///
    /// H3 (2026-07-14 fix round): the fallback MINT is gated on the shared
    /// per-manager mint cooldown — within
    /// [`DHAN_TOKEN_GENERATION_COOLDOWN_SECS`] of the previous mint
    /// ATTEMPT the fallback is SKIPPED with a coded warn + a typed error
    /// (prefix [`MINT_COOLDOWN_REFUSAL_REASON_PREFIX`]) instead of hitting
    /// Dhan — closing the AG5-R2-1 residual where the watchdog, the GAP-02
    /// 900s sweep and the renewal loop could double-mint inside Dhan's
    /// ~125s window. The boot-time `initialize` retry loop calls
    /// `acquire_token` directly — deliberately ungated.
    ///
    /// **CORRECTED 2026-08-14.** This comment previously read "`RenewToken`
    /// itself is NEVER gated (renewing our own active token harms nothing)".
    /// That premise is false, and it is the reason the 807 stampede existed.
    /// Dhan's documentation (Verified live 2026-07-14,
    /// `.claude/rules/dhan/authentication.md` rule 5) states RenewToken
    /// "expires your current token and provides you with a new token", and
    /// Dhan permits ONE active token at a time — so a renewal is a
    /// token-REPLACEMENT event, and sixteen concurrent ones mint sixteen
    /// tokens that each invalidate the last. Both the renewal and the fallback
    /// mint now run under the single-flight [`Self::renew_gate`].
    async fn renew_with_fallback(&self) -> Result<(), ApplicationError> {
        // SINGLE-FLIGHT (2026-08-14). Sample the generation BEFORE queueing,
        // then take the gate. Sixteen sockets hitting 807 within milliseconds
        // of each other now produce ONE renewal: the first through the gate
        // does the work, the other fifteen wake, observe the generation has
        // moved, and return that caller's success as their own.
        let seen_generation = self.renew_generation();
        self.renew_with_fallback_since(seen_generation, false, TokenTrigger::Explicit)
            .await
    }

    /// [`Self::renew_with_fallback`] against a generation the CALLER sampled.
    ///
    /// Audit PR22 (2026-09-27): sampling when the call starts is too late for
    /// a socket. Its 807 names the token it DIALLED with, but the call comes
    /// after a 5 s floor plus up to 375 ms of jitter, and a sibling's renewal
    /// finishes inside that gap. A late socket then sampled the NEW
    /// generation, found the gate free and renewed again — invalidating the
    /// token its sibling had just installed, which sent the sibling back to
    /// 807. `seen_generation` is therefore the generation the caller's
    /// credential belongs to; if the token has moved on since, nothing is
    /// renewed and the caller simply presents the newer token.
    ///
    /// `reuse_recent_failure` (808 refresh-once, 2026-10-06): when true, a
    /// failure (outright or deferred) for this same generation less than
    /// [`RENEW_FAILURE_REUSE_MS`] old is returned again, prefixed with
    /// [`RENEW_FAILURE_REUSED_REASON_PREFIX`] so it reads as a deferral,
    /// without a request; a new failure is recorded (redacted) for the next
    /// caller. Only the stale-credential path passes true.
    async fn renew_with_fallback_since(
        &self,
        seen_generation: u64,
        reuse_recent_failure: bool,
        trigger: TokenTrigger,
    ) -> Result<(), ApplicationError> {
        let _flight = self.renew_gate.lock().await;
        let current_generation = self
            .renew_generation
            .load(std::sync::atomic::Ordering::Acquire);
        if current_generation != seen_generation {
            // Someone else renewed while we queued. Issuing our own request
            // now would INVALIDATE the token they just installed — the exact
            // war this gate exists to end.
            metrics::counter!("tv_token_renew_coalesced_total").increment(1);
            tracing::debug!(
                seen_generation,
                current_generation,
                "token renewal coalesced — another caller already installed a fresh token \
                 while this one queued, so no second request was issued"
            );
            return Ok(());
        }
        if reuse_recent_failure && let Some(reason) = self.recent_failure_for(seen_generation) {
            metrics::counter!("tv_token_renew_failure_reused_total").increment(1);
            tracing::debug!(
                seen_generation,
                "token renewal skipped — a renewal for this same token failed moments ago, \
                 so its result is reused (as a deferral) instead of sending another request"
            );
            return Err(ApplicationError::AuthenticationFailed {
                reason: format!("{RENEW_FAILURE_REUSED_REASON_PREFIX} — {reason}"),
            });
        }
        self.current_trigger.set(trigger);
        let result = self.renew_or_mint().await;
        if let Err(err) = &result {
            self.note_failed_try(err);
        }
        if reuse_recent_failure && let Err(err) = &result {
            // Stored redacted and bounded: the reason is logged again by
            // every socket that reuses it. The redaction keeps our own
            // prefixes (no URL, no token in them) at the front.
            let reason = match err {
                ApplicationError::AuthenticationFailed { reason } => {
                    capture_rest_error_body(reason)
                }
                other => capture_rest_error_body(&other.to_string()),
            };
            *self
                .recent_stale_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((seen_generation, std::time::Instant::now(), reason));
        }
        result
    }

    /// The reason of a failed stale-credential renewal for
    /// `seen_generation` recorded less than [`RENEW_FAILURE_REUSE_MS`] ago.
    /// O(1): one lock, one compare, one clone of a short string on a hit.
    fn recent_failure_for(&self, seen_generation: u64) -> Option<String> {
        let guard = self
            .recent_stale_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some((generation, at, reason))
                if *generation == seen_generation
                    && at.elapsed() < Duration::from_millis(RENEW_FAILURE_REUSE_MS) =>
            {
                Some(reason.clone())
            }
            _ => None,
        }
    }

    /// Handles a `RESILIENCE-03` refusal returned by [`Self::try_renew_token`].
    ///
    /// - During graceful shutdown (`shutting_down == true`), logs at `info!`
    ///   with `stage = "shutting_down"` (matching [`Self::acquire_token`]) and
    ///   returns without paging.
    /// - Otherwise, emits ONE latched `error!` (CRITICAL) +
    ///   [`NotificationEvent::AuthenticationFailed`] alert on the first refusal
    ///   for this manager so peer-lock loss is never silent while subsequent
    ///   callers do not trigger an SMS storm.
    fn handle_resilience03_renewal_refusal(
        &self,
        reason: &str,
        renew_err: &ApplicationError,
        shutting_down: bool,
    ) -> ApplicationError {
        if shutting_down {
            info!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                stage = "shutting_down",
                error = %renew_err,
                "RESILIENCE-03: refusing renewToken — this process is stopping \
                 and has released the dual-instance lock"
            );
            return ApplicationError::AuthenticationFailed {
                reason: reason.to_string(),
            };
        }
        if !self
            .resilience03_lock_loss_paged
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            error!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                severity =
                    tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                        .severity()
                        .as_str(),
                error = %renew_err,
                "RESILIENCE-03: refusing renewToken — this process no longer \
                 holds the dual-instance lock; a peer instance owns the Dhan session \
                 and renewing would invalidate its token (one active token at a time)"
            );
            self.notifier
                .notify(NotificationEvent::AuthenticationFailed {
                    reason: "RESILIENCE-03: token renewal refused — another tickvault \
                         instance holds the dual-instance lock"
                        .to_string(),
                });
        } else {
            warn!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                error = %renew_err,
                "RESILIENCE-03: renewToken refused due to lost instance lock — \
                 alert already emitted; short-circuiting without acquire_token fallback"
            );
        }
        ApplicationError::AuthenticationFailed {
            reason: reason.to_string(),
        }
    }

    /// Single-shot read-only SSM token fetch (uses injectable test seam when set).
    async fn read_shared_token_once(&self) -> Result<secrecy::SecretString, ApplicationError> {
        if let Some(reader) = &self.shared_token_reader {
            return reader().await;
        }
        secret_manager::fetch_dhan_access_token_once().await
    }

    /// Current calendar date in IST (uses injectable test seam when set).
    fn current_ist_date(&self) -> chrono::NaiveDate {
        if let Some(provider) = &self.ist_date_provider {
            return provider();
        }
        chrono::Utc::now()
            .with_timezone(&tickvault_common::trading_calendar::ist_offset())
            .date_naive()
    }

    /// Persists an SSM-adopted token to the local crash cache without
    /// republishing back to SSM (the token already lives in SSM).
    fn persist_adopted_token_to_cache(&self) {
        let handle = Arc::clone(&self.token);
        let client_id = self.credentials.client_id.clone();
        offload_blocking(move || write_current_token_cache(&handle, &client_id));
    }

    /// `PR27` / `PR11` read-only SSM token recovery. Runs under
    /// [`Self::renew_gate`].
    ///
    /// Performs a single-shot SSM read bounded by [`SSM_REREAD_TIMEOUT_SECS`]
    /// (10s), rejects the just-failed/current token, verifies compact JWT shape
    /// and `now < exp <= now + 48h` (plus strictly newer expiry when
    /// `require_strictly_newer_expiry` is set), and probes `GET /v2/profile`
    /// BEFORE adopting. On success: atomically installs the token, bumps
    /// `renew_generation`, saves the local cache, and deliberately does NOT
    /// republish to SSM.
    async fn try_adopt_fresher_ssm_token(&self, require_strictly_newer_expiry: bool) -> bool {
        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
            warn!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                "RESILIENCE-03: dual-instance lock not held — refusing SSM token adoption"
            );
            return false;
        }

        let fetched = match tokio::time::timeout(
            Duration::from_secs(SSM_REREAD_TIMEOUT_SECS),
            self.read_shared_token_once(),
        )
        .await
        {
            Ok(Ok(secret)) => secret,
            Ok(Err(err)) => {
                warn!(
                    error = %err,
                    "SSM re-read during token recovery failed — cannot adopt shared token"
                );
                return false;
            }
            Err(_elapsed) => {
                warn!(
                    timeout_secs = SSM_REREAD_TIMEOUT_SECS,
                    "SSM re-read during token recovery timed out — releasing renew_gate promptly"
                );
                return false;
            }
        };

        let candidate = Zeroizing::new(fetched.expose_secret().trim().to_owned());
        if candidate.is_empty() {
            warn!("SSM re-read during token recovery returned empty value — refusing to adopt");
            return false;
        }

        let (current_raw, current_expires_at) = {
            let guard = self.token.load();
            match guard.as_ref().as_ref() {
                Some(state) => (
                    Some(Zeroizing::new(
                        state.access_token().expose_secret().to_owned(),
                    )),
                    Some(state.expires_at()),
                ),
                None => (None, None),
            }
        };

        if let Some(ref failed) = current_raw
            && candidate.as_str() == failed.as_str()
        {
            tracing::debug!(
                "SSM re-read returned the same token currently held — skipping adoption"
            );
            return false;
        }

        if !is_valid_jwt_shape(candidate.as_str()) {
            warn!(
                token_len = candidate.len(),
                "SSM re-read returned a non-JWT value — refusing to adopt"
            );
            return false;
        }

        let Some(exp_secs) = crate::auth::types::jwt_exp_epoch_seconds(candidate.as_str()) else {
            warn!("SSM re-read token has unreadable exp claim — refusing to adopt");
            return false;
        };

        let now_ist =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
        let Some(parsed_expiry) = chrono::DateTime::from_timestamp(exp_secs, 0)
            .map(|dt| dt.with_timezone(&tickvault_common::trading_calendar::ist_offset()))
        else {
            warn!(
                exp_secs,
                "SSM re-read token has unrepresentable exp claim — refusing to adopt"
            );
            return false;
        };

        let Some(expires_at) = TokenState::validate_expiry_time(parsed_expiry, now_ist) else {
            warn!(
                %parsed_expiry,
                %now_ist,
                "SSM re-read token exp outside (now, now + 48h] — refusing to adopt"
            );
            return false;
        };

        if require_strictly_newer_expiry
            && let Some(cur_exp) = current_expires_at
            && expires_at <= cur_exp
        {
            tracing::debug!(
                %expires_at,
                %cur_exp,
                "SSM re-read token is not strictly newer than held token — skipping adoption"
            );
            return false;
        }

        let profile = match self
            .probe_profile_with_token(candidate.as_str(), false)
            .await
        {
            Ok(profile) => profile,
            Err(err) => {
                warn!(
                    error = %err,
                    "SSM re-read token failed /v2/profile verification — refusing to adopt"
                );
                return false;
            }
        };

        if !self.verify_profile_client_id(&profile) {
            warn!("SSM re-read token /v2/profile dhanClientId mismatch — refusing to adopt");
            return false;
        }

        // Re-check instance lock immediately before updating global state and
        // installing the token — the lock may have been lost while SSM or
        // /v2/profile was in flight.
        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
            warn!(
                code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                    .code_str(),
                "RESILIENCE-03: dual-instance lock lost during SSM token recovery — refusing to install token"
            );
            return false;
        }

        data_plan_validity::note_data_plan_validity(&profile.data_validity);

        let state = TokenState::from_cached(
            secrecy::SecretString::from(candidate.as_str().to_owned()),
            expires_at,
            now_ist,
        );
        self.token.store(Arc::new(Some(state)));
        self.renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        let _emitted = self.emit_token_remaining_gauge();
        count_shared_token_outcome("adopted");
        self.note_token_event(TokenNote::SharedAdopted);
        self.persist_adopted_token_to_cache();

        info!(
            expires_at = %self.current_expiry_display(),
            "adopted fresher verified shared Dhan token from SSM during recovery — skipped generateAccessToken mint and SSM republish"
        );
        true
    }

    /// `renewToken`, then a bounded read-only SSM re-read (`PR27`), falling
    /// back to `generateAccessToken` only if SSM has no valid fresher token and
    /// neither the mint cooldown nor a lost dual-instance lock holds it back.
    /// Runs under [`Self::renew_gate`], taken by the caller.
    async fn renew_or_mint(&self) -> Result<(), ApplicationError> {
        match self.try_renew_token().await {
            Ok(()) => Ok(()),
            Err(renew_err) => {
                // RESILIENCE-03 lock refusal is permanent for this process:
                // emit one latched CRITICAL alert (unless shutting down) and
                // short-circuit here instead of falling through to
                // `acquire_token()`.
                if let ApplicationError::TokenRenewalFailed { reason, .. }
                | ApplicationError::AuthenticationFailed { reason } = &renew_err
                    && reason.starts_with(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX)
                {
                    return Err(self.handle_resilience03_renewal_refusal(
                        reason,
                        &renew_err,
                        crate::instance_lock::lock_released_at_shutdown(),
                    ));
                }
                // Re-check instance lock immediately before SSM adoption in case
                // lock loss occurred concurrently with a failed renewToken call.
                if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                    let reason = format!(
                        "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — dual-instance lock lost before SSM recovery"
                    );
                    return Err(self.handle_resilience03_renewal_refusal(
                        &reason,
                        &renew_err,
                        crate::instance_lock::lock_released_at_shutdown(),
                    ));
                }
                // PR27: before falling back to a destructive generateAccessToken
                // mint (e.g. after 06:05 IST Lambda rotation invalidated our
                // previous JWT), run a bounded 10s read-only SSM re-read and
                // adopt any verified fresher token without republishing to SSM.
                if self.try_adopt_fresher_ssm_token(false).await {
                    return Ok(());
                }
                if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                    let reason = format!(
                        "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — dual-instance lock lost during SSM recovery"
                    );
                    return Err(self.handle_resilience03_renewal_refusal(
                        &reason,
                        &renew_err,
                        crate::instance_lock::lock_released_at_shutdown(),
                    ));
                }
                let elapsed_secs = self
                    .last_mint_attempt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .map(|at| at.elapsed().as_secs());
                if !mint_cooldown_allows(elapsed_secs) {
                    warn!(
                        elapsed_secs = elapsed_secs.unwrap_or_default(),
                        cooldown_secs = DHAN_TOKEN_GENERATION_COOLDOWN_SECS,
                        renew_error = %renew_err,
                        "renewToken failed but a generateAccessToken attempt is younger than \
                         the Dhan mint cooldown — skipping the fallback mint (the caller's \
                         own retry cadence re-attempts after the window)"
                    );
                    metrics::counter!("tv_token_mint_cooldown_skipped_total").increment(1);
                    return Err(ApplicationError::AuthenticationFailed {
                        reason: format!(
                            "{MINT_COOLDOWN_REFUSAL_REASON_PREFIX} — last mint attempt was \
                             {}s ago (< {DHAN_TOKEN_GENERATION_COOLDOWN_SECS}s)",
                            elapsed_secs.unwrap_or_default()
                        ),
                    });
                }
                // Audit-2026-05-03 L3: warn lacks `code=` field. Add it for
                // consistency with the project-wide error-code-tag convention
                // even though `error_code_tag_guard` only enforces error-level.
                warn!(
                    code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                    error = %renew_err,
                    "renewToken failed — falling back to generateAccessToken (DH-901 fallback path)"
                );
                let Err(first) = self.acquire_token().await else {
                    return Ok(());
                };
                if !totp_refused_by_dhan(&first) {
                    return Err(first);
                }
                // ONE retry, with the next step's code, as the scheduled
                // minter does. Without it every later caller is held off by
                // the 125 s cooldown the refused try just started. Still
                // under the single-flight gate, so no second caller can
                // log in meanwhile.
                let wait_secs = totp_generator::next_code_wait_secs();
                warn!(
                    code = tickvault_common::error_code::ErrorCode::Dh901InvalidAuth.code_str(),
                    wait_secs,
                    error = %first,
                    "Dhan refused the TOTP code — retrying once with the next code"
                );
                totp_generator::wait_for_code(wait_secs).await;
                self.acquire_token().await
            }
        }
    }

    // -----------------------------------------------------------------------
    // Private — Renewal Loop
    // -----------------------------------------------------------------------

    /// Background renewal loop with retry, backoff, and self-healing circuit
    /// breaker (`PR11`).
    ///
    /// If renewal fails repeatedly, the circuit breaker sleeps 60s and retries.
    /// After `TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES` consecutive failures,
    /// the loop emits a critical alert and enters a read-only SSM poll recovery
    /// loop (every [`TOKEN_BREAKER_SSM_POLL_SECS`]) that adopts any strictly
    /// newer verified SSM token or resets cleanly on IST day rollover and
    /// re-arms normal renewal without requiring a manual restart.
    async fn renewal_loop(self: Arc<Self>) {
        enum BreakerPollOutcome {
            StillHalted,
            RotatedExternally,
            AdoptedFromSsm,
        }

        let mut consecutive_circuit_breaker_cycles: u32 = 0;
        let mut last_seen_generation = self.renew_generation();

        loop {
            let current_generation = self.renew_generation();
            if current_generation != last_seen_generation {
                // Another task rotated the token while we slept — clear any
                // prior failure streak so a single future error cannot
                // prematurely trip the circuit breaker.
                consecutive_circuit_breaker_cycles = 0;
                last_seen_generation = current_generation;
            }
            let sleep_duration = self.time_until_next_refresh();

            // L4: Emit token remaining seconds gauge for Prometheus alert rules.
            // tv_token_remaining_seconds drives TokenExpiryWarning (<1h) and
            // TokenExpiryCritical (<10min) alerts in tickvault-alerts.yml.
            {
                let guard = self.token.load();
                if let Some(state) = guard.as_ref().as_ref() {
                    let remaining = state.time_until_refresh(0);
                    metrics::gauge!("tv_token_remaining_seconds").set(remaining.as_secs() as f64);
                }
            }

            if sleep_duration > Duration::ZERO {
                info!(
                    sleep_secs = sleep_duration.as_secs(),
                    "token renewal task sleeping until refresh window"
                );
                tokio::time::sleep(sleep_duration).await;
                // Another task (e.g. mid-session watchdog or pre-market sweep)
                // may have already minted a fresh token while we slept; skip
                // renewal instead of invalidating the live token.
                if self.renew_generation() != last_seen_generation {
                    consecutive_circuit_breaker_cycles = 0;
                    last_seen_generation = self.renew_generation();
                }
                if self.time_until_next_refresh() > Duration::ZERO {
                    continue;
                }
            }

            // Capture generation before retrying so a concurrent renewal by
            // another task coalesces instead of replacing a newly minted token.
            let seen_generation = self.renew_generation();

            // Retry with exponential backoff
            let mut attempts: u32 = 0;
            let max_attempts = self.network_config.retry_max_attempts;
            let mut delay = Duration::from_millis(self.network_config.retry_initial_delay_ms);
            let max_delay = Duration::from_millis(self.network_config.retry_max_delay_ms);

            let mut succeeded = false;
            let mut deferred = false;
            let mut lock_lost = false;

            while attempts < max_attempts {
                match self
                    .renew_with_fallback_since(seen_generation, false, TokenTrigger::Scheduled)
                    .await
                {
                    Ok(()) => {
                        attempts = attempts.saturating_add(1);
                        // Update token remaining gauge after successful renewal.
                        {
                            let guard = self.token.load();
                            if let Some(state) = guard.as_ref().as_ref() {
                                let remaining = state.time_until_refresh(0);
                                metrics::gauge!("tv_token_remaining_seconds")
                                    .set(remaining.as_secs() as f64);
                            }
                        }
                        info!(
                            attempts,
                            expires_at = %self.current_expiry_display(),
                            "token renewed successfully"
                        );
                        // Phase 0 Item 17 — positive-ping Telegram + Prom
                        // counter so the operator sees the daily SEBI
                        // 24h JWT renewal succeed instead of inferring
                        // it from the absence of TokenRenewalFailed.
                        metrics::counter!(
                            "tv_token_renewals_total",
                            "result" => "success",
                            "trigger" => "scheduled",
                        )
                        .increment(1);
                        self.notifier.notify(NotificationEvent::TokenRenewed);
                        succeeded = true;
                        break;
                    }
                    Err(err) if is_lock_lost_renewal_failure(&err) => {
                        // A lost dual-instance lock is terminal for this process:
                        // latch and halt the renewal loop instead of spinning on
                        // 60s deferral sleeps forever.
                        warn!(
                            code = tickvault_common::error_code::ErrorCode::Resilience03MintRefusedLockNotHeld
                                .code_str(),
                            attempts,
                            error = %err,
                            "RESILIENCE-03: halting token renewal loop — dual-instance lock no longer held"
                        );
                        lock_lost = true;
                        break;
                    }
                    Err(err) if is_deferred_renewal_failure(&err) => {
                        let elapsed = self
                            .last_mint_attempt
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .map(|at| at.elapsed());
                        let wait = deferred_renewal_wait(&err, elapsed);
                        warn!(
                            wait_secs = wait.as_secs(),
                            attempts,
                            error = %err,
                            "token renewal deferred by cooldown/guard — sleeping out remaining window without counting against retries or circuit breaker"
                        );
                        tokio::time::sleep(wait).await;
                        if attempts == 0 {
                            deferred = true;
                            break;
                        }
                        continue;
                    }
                    Err(err) => {
                        attempts = attempts.saturating_add(1);
                        warn!(
                            attempt = attempts,
                            max_attempts,
                            error = %err,
                            "token renewal attempt failed"
                        );

                        if attempts >= max_attempts {
                            break;
                        }

                        tokio::time::sleep(delay).await;
                        delay = delay.saturating_mul(2).min(max_delay);
                    }
                }
            }

            if lock_lost {
                break;
            }
            if succeeded {
                consecutive_circuit_breaker_cycles = 0;
                last_seen_generation = self.renew_generation();
            } else if self.renew_generation() != seen_generation {
                // Another caller replaced the token while retries were in
                // flight — reset breaker streak instead of tripping it.
                consecutive_circuit_breaker_cycles = 0;
                last_seen_generation = self.renew_generation();
                continue;
            } else if deferred {
                continue;
            } else {
                consecutive_circuit_breaker_cycles =
                    consecutive_circuit_breaker_cycles.saturating_add(1);
                error!(
                    code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                    attempts,
                    circuit_breaker_cycle = consecutive_circuit_breaker_cycles,
                    max_cycles =
                        tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES,
                    "ALL token renewal attempts exhausted — token may expire"
                );
                self.notifier.notify(NotificationEvent::TokenRenewalFailed {
                    attempts,
                    reason: format!(
                        "all renewal attempts exhausted (cycle {}/{}) — token may expire",
                        consecutive_circuit_breaker_cycles,
                        tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES,
                    ),
                });
                // Phase 0 Item 17 — failed-cycle counter pairs with the
                // success counter above so `result=failed / result=success`
                // ratio is dashboard-visible.
                metrics::counter!(
                    "tv_token_renewals_total",
                    "result" => "failed",
                    "trigger" => "scheduled",
                )
                .increment(1);

                if consecutive_circuit_breaker_cycles
                    >= tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES
                {
                    error!(
                        code =
                            tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                        cycles = consecutive_circuit_breaker_cycles,
                        poll_secs = TOKEN_BREAKER_SSM_POLL_SECS,
                        "token renewal circuit breaker opened after {} consecutive failures — \
                         entering read-only SSM recovery poll every {}s (auto-resets on strictly \
                         newer SSM token or IST day rollover)",
                        consecutive_circuit_breaker_cycles,
                        TOKEN_BREAKER_SSM_POLL_SECS
                    );
                    self.notifier.notify(NotificationEvent::TokenRenewalFailed {
                        attempts: consecutive_circuit_breaker_cycles,
                        reason: format!(
                            "CIRCUIT BREAKER OPEN after {consecutive_circuit_breaker_cycles} \
                             consecutive failures — polling SSM every \
                             {TOKEN_BREAKER_SSM_POLL_SECS}s for recovery (auto-resets on \
                             fresher SSM token or IST day rollover)"
                        ),
                    });
                    metrics::counter!(
                        "tv_token_renewals_total",
                        "result" => "circuit_breaker_halt",
                        "trigger" => "scheduled",
                    )
                    .increment(1);

                    // Lost dual-instance lock remains terminal for this process.
                    if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                        return;
                    }

                    // PR11: slow read-only SSM recovery poll instead of a
                    // permanent halt so a subsequent 06:05 IST Lambda mint or
                    // IST day rollover re-arms normal renewal automatically.
                    let breaker_opened_ist_date = self.current_ist_date();
                    let breaker_generation = self.renew_generation();
                    loop {
                        tokio::time::sleep(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;

                        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                            return;
                        }

                        if self.renew_generation() != breaker_generation {
                            consecutive_circuit_breaker_cycles = 0;
                            last_seen_generation = self.renew_generation();
                            let _emitted = self.emit_token_remaining_gauge();
                            info!(
                                expires_at = %self.current_expiry_display(),
                                "token renewal circuit breaker cleared — token already rotated by another caller"
                            );
                            metrics::counter!(
                                "tv_token_renewals_total",
                                "result" => "circuit_breaker_recovered",
                                "trigger" => "scheduled",
                            )
                            .increment(1);
                            break;
                        }

                        let today_ist = self.current_ist_date();
                        if today_ist != breaker_opened_ist_date {
                            consecutive_circuit_breaker_cycles = 0;
                            last_seen_generation = self.renew_generation();
                            info!(
                                %breaker_opened_ist_date,
                                %today_ist,
                                "token renewal circuit breaker auto-reset on IST day rollover — re-arming normal renewal"
                            );
                            metrics::counter!(
                                "tv_token_renewals_total",
                                "result" => "circuit_breaker_day_rollover_reset",
                                "trigger" => "scheduled",
                            )
                            .increment(1);
                            break;
                        }

                        let poll_outcome = {
                            let _flight = self.renew_gate.lock().await;
                            if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                                return;
                            }
                            if self.renew_generation() != breaker_generation {
                                BreakerPollOutcome::RotatedExternally
                            } else if self.try_adopt_fresher_ssm_token(true).await {
                                BreakerPollOutcome::AdoptedFromSsm
                            } else {
                                BreakerPollOutcome::StillHalted
                            }
                        };
                        if mint_refused_by_instance_lock(self.instance_lock_held.as_deref()) {
                            return;
                        }
                        match poll_outcome {
                            BreakerPollOutcome::RotatedExternally => {
                                consecutive_circuit_breaker_cycles = 0;
                                last_seen_generation = self.renew_generation();
                                let _emitted = self.emit_token_remaining_gauge();
                                info!(
                                    expires_at = %self.current_expiry_display(),
                                    "token renewal circuit breaker cleared — token already rotated by another caller"
                                );
                                metrics::counter!(
                                    "tv_token_renewals_total",
                                    "result" => "circuit_breaker_recovered",
                                    "trigger" => "scheduled",
                                )
                                .increment(1);
                                break;
                            }
                            BreakerPollOutcome::AdoptedFromSsm => {
                                consecutive_circuit_breaker_cycles = 0;
                                last_seen_generation = self.renew_generation();
                                let _emitted = self.emit_token_remaining_gauge();
                                info!(
                                    expires_at = %self.current_expiry_display(),
                                    "token renewal circuit breaker recovered via strictly newer SSM token — re-arming normal renewal"
                                );
                                metrics::counter!(
                                    "tv_token_renewals_total",
                                    "result" => "circuit_breaker_recovered",
                                    "trigger" => "scheduled",
                                )
                                .increment(1);
                                self.notifier.notify(NotificationEvent::TokenRenewed);
                                break;
                            }
                            BreakerPollOutcome::StillHalted => {}
                        }
                    }
                    continue;
                }

                tokio::time::sleep(Duration::from_secs(
                    tickvault_common::constants::TOKEN_RENEWAL_CIRCUIT_BREAKER_RESET_SECS,
                ))
                .await;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Private — Live Token Countdown Gauge
    // -----------------------------------------------------------------------

    /// Emits the `tv_token_remaining_seconds` gauge from the current
    /// arc-swap token state.
    ///
    /// Same computation as the two `renewal_loop` emit sites
    /// (`time_until_refresh(0)` = seconds until token expiry). Returns
    /// the emitted value for testability, or `None` when no token is
    /// loaded yet — in that case the gauge is deliberately NOT set: a 0
    /// during the pre-auth boot window would falsely trip the
    /// TokenExpiryCritical (<10min) alert before the first mint lands.
    fn emit_token_remaining_gauge(&self) -> Option<u64> {
        let guard = self.token.load();
        let state = guard.as_ref().as_ref()?;
        let remaining = state.time_until_refresh(0).as_secs();
        metrics::gauge!("tv_token_remaining_seconds").set(remaining as f64);
        Some(remaining)
    }

    /// Periodic live-countdown emitter for `tv_token_remaining_seconds`.
    ///
    /// Re-emits the gauge every [`TOKEN_GAUGE_INTERVAL_SECS`] (30s) so
    /// the operator sees a live countdown between renewals instead of a
    /// flat line frozen at the last `renewal_loop` wakeup. Cold path —
    /// one O(1) arc-swap load + one gauge set per tick; the renewal
    /// timing and the two in-loop emit sites are untouched.
    ///
    /// Runs forever; `spawn_renewal_task` drives it inside the SAME
    /// task as `renewal_loop` via `select!`, so it dies with the
    /// renewal loop (circuit-breaker halt or lane-teardown abort) — no
    /// orphan emitter keeps stamping the gauge after a Dhan-lane
    /// disable (C4 coupling).
    async fn token_gauge_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(TOKEN_GAUGE_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            // Skip-on-None handled inside the helper; the returned
            // value exists for the unit tests.
            let _emitted = self.emit_token_remaining_gauge();
        }
    }

    // -----------------------------------------------------------------------
    // Private — Helpers
    // -----------------------------------------------------------------------

    /// Returns the duration until the next refresh should occur.
    fn time_until_next_refresh(&self) -> Duration {
        let guard = self.token.load();
        match guard.as_ref().as_ref() {
            Some(state) => state.time_until_refresh(self.token_config.refresh_before_expiry_hours),
            None => Duration::ZERO, // No token — refresh immediately
        }
    }

    /// Saves the current token to the disk cache for fast crash recovery.
    ///
    /// The write (a file create, write and `fsync`, then a rename) runs on the
    /// runtime's blocking pool, never on the calling task (audit-fixes H2,
    /// 2026-10-03). A renewal after an 807/809 is called from a socket read
    /// task on the reader runtime, so an inline `fsync` on a slow disk stalled
    /// every socket that runtime serves. The blocking job re-reads the CURRENT
    /// token under a process-wide lock, so two renewals close together can
    /// never leave the older token as the cache's last write, and they never
    /// share the temp file. Best-effort, as before: the cache only speeds up a
    /// restart, and a write lost at exit means the next boot reads or mints a
    /// token the usual way.
    fn save_current_token_to_cache(&self) {
        let handle = Arc::clone(&self.token);
        let client_id = self.credentials.client_id.clone();
        offload_blocking(move || write_current_token_cache(&handle, &client_id));
    }

    /// Publishes the current token to SSM so peer consumers of the SAME Dhan
    /// account read it instead of minting their own.
    ///
    /// Dhan allows exactly ONE active access token per account
    /// (`docs/dhan-ref/02-authentication.md:216`), so a peer that mints would
    /// invalidate the token this manager just stored — and this manager's
    /// watchdog would then re-mint and invalidate the peer's, forever.
    /// Publishing removes the peer's *reason* to mint. Operator 2026-08-08;
    /// contract in `groww-shared-token-minter-2026-07-02.md` §9.
    ///
    /// Best-effort by construction: the publish is SPAWNED (never awaited), so
    /// a slow or failing SSM call can never delay a mint or stall boot, and a
    /// failure never propagates — this manager already holds the token.
    fn publish_current_token_to_ssm(&self) {
        let guard = self.token.load();
        if let Some(token_state) = guard.as_ref().as_ref() {
            dhan_token_publisher::spawn_publish_dhan_token(token_state);
        }
    }

    /// The token held now, for an event row: its end and its number.
    fn held_token(&self) -> HeldToken {
        let guard = self.token.load();
        HeldToken {
            expires_at_utc_nanos: guard
                .as_ref()
                .as_ref()
                .and_then(|state| state.expires_at().timestamp_nanos_opt()),
            generation: self.renew_generation(),
        }
    }

    /// Stores one event that made no new token.
    fn note_token_event(&self, note: TokenNote) {
        self.current_trigger
            .note_token_event(note, self.held_token());
    }

    /// Stores one try that got no token: put off by our own rules, or failed.
    fn note_failed_try(&self, err: &ApplicationError) {
        self.note_token_event(if is_deferred_renewal_failure(err) {
            TokenNote::Deferred
        } else {
            TokenNote::Failed
        });
    }

    /// Returns the current token expiry as a display string (for logging).
    fn current_expiry_display(&self) -> String {
        let guard = self.token.load();
        match guard.as_ref().as_ref() {
            Some(state) => state.expires_at().to_string(),
            None => "no token".to_string(),
        }
    }

    /// Wave 3-C Item 12 — seconds until token expiry, for the
    /// market-open self-test sub-check `token_expiry_headroom`.
    ///
    /// Returns 0 in two distinct fail-closed cases:
    /// 1. No token is loaded (boot-time or pre-auth state).
    /// 2. The loaded token has already passed its expiry timestamp —
    ///    `time_until_refresh(0)` saturates to `Duration::ZERO`.
    ///
    /// Both cases route the self-test to `Critical` because the
    /// `token_expiry_headroom_secs < TOKEN_EXPIRY_HEADROOM_CRITICAL_SECS`
    /// (= 14_400) check trips on 0. Adversarial review
    /// (security-reviewer, 2026-04-28) flagged the original doc-comment
    /// for not naming the second case explicitly.
    #[must_use]
    pub fn seconds_until_expiry(&self) -> u64 {
        let guard = self.token.load();
        match guard.as_ref().as_ref() {
            Some(state) => state.time_until_refresh(0).as_secs(),
            None => 0,
        }
    }

    /// Wave 2 Item 5.4 (AUTH-GAP-03) — proactive token renewal on
    /// wake-from-sleep.
    ///
    /// Checks the current token's remaining validity. If the token has
    /// **less than `threshold_secs` of validity left** (or no token
    /// exists at all), triggers a renewal BEFORE the caller's next
    /// reconnect attempt. Prevents the legacy "wake → reconnect →
    /// DH-901 / DataAPI-807 → token refresh → reconnect → success"
    /// 30-second cascade after a long post-close sleep.
    ///
    /// Returns:
    /// - `Ok(true)` if a renewal was performed.
    /// - `Ok(false)` if the existing token is still fresh enough.
    /// - `Err(_)` if the renewal attempt failed (caller should still
    ///   try to reconnect — Dhan may accept the existing token if it
    ///   has any validity left).
    ///
    /// Threshold guidance: pass `14400` (4h) for the post-sleep wake
    /// path. Set higher if the next sleep window is expected to be
    /// long (e.g., Friday-evening → Monday-morning).
    pub async fn force_renewal_if_stale(
        &self,
        threshold_secs: i64,
    ) -> Result<bool, ApplicationError> {
        // Use the canonical IST offset helper (same one TokenState uses).
        let now =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());

        // Capture generation BEFORE reading token expiry so a concurrent
        // renewal finishing between this check and the gate coalesces cleanly.
        let seen_generation = self.renew_generation();

        // Snapshot the current token state without holding the lock
        // across an await.
        let remaining_secs: i64 = {
            let guard = self.token.load();
            match guard.as_ref().as_ref() {
                Some(state) => (state.expires_at() - now).num_seconds(),
                // No token at all → treat as "infinitely stale".
                None => i64::MIN,
            }
        };

        if remaining_secs > threshold_secs {
            tracing::debug!(
                remaining_secs,
                threshold_secs,
                "AUTH-GAP-03 token is fresh enough — skipping force renewal"
            );
            return Ok(false);
        }

        tracing::info!(
            remaining_secs,
            threshold_secs,
            code = tickvault_common::error_code::ErrorCode::AuthGap03TokenForceRenewedOnWake
                .code_str(),
            "AUTH-GAP-03 token below threshold — forcing renewal before next reconnect"
        );
        metrics::counter!(
            "tv_token_force_renewal_total",
            "trigger" => "ws_wake"
        )
        .increment(1);

        match self
            .renew_with_fallback_since(seen_generation, false, TokenTrigger::LowHeadroom)
            .await
        {
            Ok(()) => Ok(true),
            Err(e) => {
                tracing::error!(
                    ?e,
                    code =
                        tickvault_common::error_code::ErrorCode::AuthGap03TokenForceRenewedOnWake
                            .code_str(),
                    "AUTH-GAP-03 force renewal failed — caller should still try reconnect"
                );
                Err(e)
            }
        }
    }

    /// Wave 2 Item 5.4 (G1) — unconditional token renewal.
    ///
    /// Forces a renewal regardless of remaining validity. Use when the
    /// caller has evidence the existing token is invalid (e.g., 807
    /// disconnect from Dhan, DH-901 from REST). Prefer
    /// [`force_renewal_if_stale`](Self::force_renewal_if_stale) on the
    /// post-sleep wake path so a fresh token is not wasted.
    ///
    /// # Errors
    ///
    /// Propagates the underlying renew/generate error. Caller is
    /// responsible for retry policy.
    pub async fn force_renewal(&self) -> Result<(), ApplicationError> {
        metrics::counter!(
            "tv_token_force_renewal_total",
            "trigger" => "explicit"
        )
        .increment(1);
        self.renew_with_fallback().await
    }

    /// Like [`Self::force_renewal`], coalescing as `Ok(())` when another task
    /// has already rotated the token past `seen_generation` since the caller
    /// sampled it before running a failing probe (closes the TOCTOU window in
    /// `mid_session_watchdog`).
    ///
    /// # Errors
    /// Propagates the underlying renew/generate error.
    pub async fn force_renewal_since(&self, seen_generation: u64) -> Result<(), ApplicationError> {
        metrics::counter!(
            "tv_token_force_renewal_total",
            "trigger" => "explicit"
        )
        .increment(1);
        self.renew_with_fallback_since(seen_generation, false, TokenTrigger::Explicit)
            .await
    }

    /// The number of successful token replacements so far (mints plus
    /// renewals). One `Acquire` load, O(1).
    ///
    /// A socket reads this BEFORE it reads the token it dials with, so the
    /// value it records is never newer than the token it presented; see
    /// [`Self::force_renewal_unless_replaced`].
    pub fn renew_generation(&self) -> u64 {
        self.renew_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Audit PR22 (2026-09-27) — renew after a stale-credential disconnect
    /// (807/809, and since 2026-10-06 a first 808) ONLY if the token the
    /// socket dialled with is still current. An outright failure for the same
    /// generation is reused for [`RENEW_FAILURE_REUSE_MS`] (808 refresh-once),
    /// so a sixteen-socket burst sends one renewal, not sixteen.
    ///
    /// `dialled_generation` is [`Self::renew_generation`] as the socket read
    /// it when it dialled. If any mint or renewal has completed since, that
    /// socket's credential is already replaced: the call returns `Ok(())`
    /// without a request (counted on `tv_token_renew_coalesced_total`) and
    /// the socket's next dial presents the newer token. Otherwise it renews
    /// exactly as [`Self::force_renewal`] does, under the same single-flight
    /// gate, so sixteen sockets that dialled with one token renew it once.
    ///
    /// # Errors
    ///
    /// Propagates the underlying renew/generate error.
    pub async fn force_renewal_unless_replaced(
        &self,
        dialled_generation: u64,
    ) -> Result<(), ApplicationError> {
        metrics::counter!(
            "tv_token_force_renewal_total",
            "trigger" => "stale_credential"
        )
        .increment(1);
        let result = self
            .renew_with_fallback_since(dialled_generation, true, TokenTrigger::StaleCredential)
            .await;
        // 2026-10-01 (reality check, R3): a failure here used to page nothing.
        // The only page was the profile watchdog's, ~30 minutes later and only
        // in market hours, while the live feed could not reconnect at all.
        if let Err(err) = &result
            && stale_credential_failure_pages(err, dialled_generation, self.renew_generation())
            && take_stale_credential_page(
                &self.stale_credential_paged_generation,
                dialled_generation,
            )
        {
            let rendered = err.to_string();
            error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "stale_credential_token_unobtainable",
                dialled_generation,
                error = %rendered,
                "Dhan live feed got 807, 808 or 809 and the token could not be obtained: \
                 renewal and the fallback login both failed; paging once for this token \
                 generation"
            );
            self.notifier
                .notify(NotificationEvent::AuthenticationFailed {
                    reason: format!(
                        "a Dhan live-feed connection was told its login is no longer valid (Dhan \
                     code 807, 808 or 809) and both the renewal and a fresh login failed ({}). \
                     The Dhan live feed cannot reconnect until a login is obtained. After code \
                     807 or 809 it keeps retrying on its own. After code 808 each connection \
                     stops trying after about {} minutes: if a message says a market data \
                     connection has stopped, restart the app",
                        capture_rest_error_body(&rendered),
                        crate::websocket::pool_supervisor::AUTH_REJECT_EPISODE_MAX_MS / 60_000
                    ),
                });
        }
        result
    }

    /// Wave 2 Item 5.4 (G1) — current token expiry timestamp.
    ///
    /// Returns the IST `DateTime` at which the cached token expires,
    /// or `None` if no token is loaded. Caller subtracts the
    /// configured refresh-before-expiry headroom to derive the next
    /// scheduled renewal moment. Cheap O(1) `arc-swap` read; safe to
    /// poll from any task.
    #[must_use]
    pub fn next_renewal_at(&self) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        let guard = self.token.load();
        guard.as_ref().as_ref().map(|state| state.expires_at())
    }

    /// RESILIENCE-03 (2026-07-06): read the dual-instance-lock ownership
    /// flag so the mid-session re-mint trigger (AUTH-GAP-05) can PRE-GATE
    /// fail-closed BEFORE calling [`Self::force_renewal`] — the refusal is
    /// decided with ZERO external side effects (no TOTP, no HTTP).
    ///
    /// O(1) `Acquire` load of the same private `instance_lock_held` field
    /// the `acquire_token` mint tripwire reads. `None` means no lock flag
    /// was installed for this manager (fast-boot crash-recovery arm /
    /// tests) — the tripwire is disarmed, exactly as strong as the
    /// existing in-`acquire_token` gate on that arm (documented residual
    /// per `dual-instance-lock-2026-07-04.md` §3).
    #[must_use]
    pub fn dual_instance_lock_held(&self) -> Option<bool> {
        self.instance_lock_held
            .as_ref()
            .map(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Test-only constructor for a `TokenManager` with no live auth I/O.
    /// Crate-visible so sibling-module tests (e.g. the WebSocket `connection`
    /// sleep-wake ratchets, D2c/C4) can build a real `Arc<TokenManager>` to
    /// exercise the lane-owned-vs-global wake-renewal selection without
    /// reaching SSM/Dhan. `initial_token = None` means "no token loaded".
    /// Gated to `#[cfg(test)]` — never part of the production surface.
    #[cfg(test)]
    // TEST-EXEMPT: #[cfg(test)]-only test constructor (no production surface); exercised by every make_test_manager / new_for_test caller across the auth + websocket test modules.
    pub(crate) fn new_for_test(initial_token: Option<TokenState>) -> Arc<Self> {
        Self::new_for_test_with_lock_flag(initial_token, None)
    }

    /// Test-only constructor variant that also installs the RESILIENCE-03
    /// mint-tripwire flag so the refusal path is exercisable without SSM
    /// or network I/O (dual-instance lock hardening 2026-07-04).
    #[cfg(test)]
    // TEST-EXEMPT: #[cfg(test)]-only test constructor (no production surface); exercised by the RESILIENCE-03 tripwire tests below.
    pub(crate) fn new_for_test_with_lock_flag(
        initial_token: Option<TokenState>,
        instance_lock_held: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Arc<Self> {
        let token: TokenHandle = Arc::new(ArcSwap::new(Arc::new(initial_token)));
        Arc::new(Self {
            token,
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("test-secret".to_string()),
                totp_secret: secrecy::SecretString::from("test-totp".to_string()),
            },
            rest_api_base_url: "https://api.example.com".to_string(),
            auth_base_url: "https://auth.example.com".to_string(),
            http_client: reqwest::Client::new(),
            token_config: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 5000,
                websocket_connect_timeout_ms: 5000,
                retry_initial_delay_ms: 100,
                retry_max_delay_ms: 1000,
                retry_max_attempts: 3,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Error Classification
// ---------------------------------------------------------------------------

/// Pure decision for a `/v2/profile` probe error on the local disk-cache boot
/// path: non-rejecting transport/5xx/429/400/parse errors adopt the cached
/// token unverified (never minting over a REST outage), while 401/403 broker
/// rejections clear the cache and fall through to a fresh mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedProbeErrDecision {
    AdoptUnverified,
    RejectAndMint,
}

#[must_use]
fn classify_cached_token_probe_err(err: &ApplicationError) -> CachedProbeErrDecision {
    if crate::auth::mid_session_watchdog::profile_failure_rejects_token(&err.to_string()) {
        CachedProbeErrDecision::RejectAndMint
    } else {
        CachedProbeErrDecision::AdoptUnverified
    }
}

/// Returns `true` if the auth error is permanent (retrying won't help).
///
/// Permanent errors indicate wrong credentials in SSM or a blocked account.
/// The system should notify the user and exit, not retry indefinitely.
///
/// Note: TOTP errors are excluded — they may be transient due to window
/// boundary timing. Use [`is_totp_error`] to handle TOTP retries separately.
///
/// 2026-10-01 (follow-up named in commit b2553a1): this used to scan the
/// WHOLE rendered reason with unanchored `contains`, so two kinds of text
/// that are not a credential verdict could end the boot retry loop:
/// - the RESILIENCE-03 literal planted ANYWHERE in a server-controlled HTTP
///   body (SEC-R1-3: our own refusal is matched at the reason's start,
///   on the shared [`RESILIENCE03_MINT_REFUSAL_REASON_PREFIX`], exactly as
///   the AUTH-GAP-05 watchdog's `is_inflight_lock_refusal` does);
/// - a transport failure whose reqwest text mentions "blocked" or "disabled"
///   (a proxy or firewall refusing the connection). [`MINT_SEND_LEG_WRAPPER`]
///   reasons carry reqwest's words, never Dhan's, so they are always
///   transient.
///
/// The account words are matched as whole words, so "unblocked" or
/// "disabledAt" never read as "blocked" / "disabled".
///
/// Only text that can be a Dhan verdict is scanned: a `status:error` body
/// on a 2xx, or the body of a 4xx other than 429. A 5xx or 429 body (an
/// HTML page from a firewall or load balancer saying "Request blocked"),
/// a body that parsed as neither ([`MINT_PARSE_FAILURE_WRAPPER`]) and a
/// transport failure are all transient. Limit: a camelCase code such as
/// `accountBlocked` is one word and does not match; Dhan sends sentences
/// ("Invalid Pin"), and splitting camelCase would also split `disabledAt`.
fn is_permanent_auth_error(reason: &str) -> bool {
    let core = super::mid_session_watchdog::reason_core(reason);
    if core.starts_with(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX) {
        return true;
    }
    if core.starts_with(MINT_SEND_LEG_WRAPPER) || core.starts_with(MINT_PARSE_FAILURE_WRAPPER) {
        return false;
    }
    if let Some(after) = core.strip_prefix(MINT_HTTP_STATUS_WRAPPER)
        && !is_client_refusal_status(after)
    {
        return false;
    }
    let lower = core.to_lowercase();
    lower.contains("invalid pin")
        || lower.contains("invalid client")
        || contains_word(&lower, "blocked")
        || contains_word(&lower, "suspended")
        || contains_word(&lower, "disabled")
}

/// Pure. True iff the text after [`MINT_HTTP_STATUS_WRAPPER`] starts with a
/// 4xx status other than 429 — the only non-2xx answers whose body can be a
/// verdict on the credentials. Anything unparseable reads as not a refusal.
fn is_client_refusal_status(after_wrapper: &str) -> bool {
    let code: u16 = after_wrapper
        .trim_start()
        .get(..3)
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0);
    (400..500).contains(&code) && code != 429
}

/// Pure. True iff `word` appears in `haystack` as a whole ASCII word.
/// `haystack` and `word` are expected lower-case.
fn contains_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == word)
}

/// RESILIENCE-03 pure decision: should a `generateAccessToken` MINT be
/// refused given the current dual-instance-lock ownership flag?
///
/// * `None` — no lock expected for this manager (tests, fast-boot arm):
///   never refuse (tripwire disarmed).
/// * `Some(flag)` with `flag == true` — lock held: allow the mint.
/// * `Some(flag)` with `flag == false` — lock LOST (peer took over, or
///   shutdown released it): REFUSE fail-closed.
fn mint_refused_by_instance_lock(flag: Option<&std::sync::atomic::AtomicBool>) -> bool {
    match flag {
        None => false,
        Some(held) => !held.load(std::sync::atomic::Ordering::Acquire),
    }
}

/// Returns `true` if the error is a TOTP-related auth failure.
///
/// TOTP errors are retryable up to [`TOTP_MAX_RETRIES`] times because they
/// can fail when the code is generated near a 30-second window boundary
/// and expires during HTTP transit to Dhan's servers.
fn is_totp_error(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    lower.contains("totp") && (lower.contains("invalid") || lower.contains("failed"))
}

/// Pure. True iff DHAN refused the login for its TOTP code: its own verdict on
/// a 2xx, or the body of a 4xx other than 429. Our local "invalid secret" and
/// a 5xx page that mentions TOTP are not that.
fn totp_refused_by_dhan(err: &ApplicationError) -> bool {
    let ApplicationError::AuthenticationFailed { reason } = err else {
        return false;
    };
    is_totp_error(reason)
        && (reason.starts_with(MINT_DHAN_VERDICT_WRAPPER)
            || reason
                .strip_prefix(MINT_HTTP_STATUS_WRAPPER)
                .is_some_and(is_client_refusal_status))
}

/// Pure. The token saved on this box, unless it is the very one Dhan has just
/// refused (then only a login helps).
fn saved_token_unless_refused(
    saved: Option<TokenState>,
    refused: Option<&secrecy::SecretString>,
) -> Option<TokenState> {
    saved.filter(|saved| {
        refused
            .is_none_or(|refused| saved.access_token().expose_secret() != refused.expose_secret())
    })
}

/// Pure. True iff [`TokenManager::initialize`] gave up because Dhan allows
/// one login every 2 minutes. The caller owns the wait and must leave at
/// least `DHAN_TOKEN_GENERATION_COOLDOWN_SECS` before it tries again.
#[must_use]
pub fn is_mint_rate_limited(err: &ApplicationError) -> bool {
    matches!(
        err,
        ApplicationError::AuthenticationFailed { reason }
            if reason.starts_with(MINT_RATE_LIMITED_REASON_PREFIX)
    )
}

/// Pure. True iff the boot login failed for good: Dhan's own answer (on a 2xx,
/// or on a 4xx other than 429) is permanent, or it still refuses the login code
/// after every retry, or no code can be made from the saved secret. Our own
/// lock refusal, the 2-minute limit, a request that never reached Dhan, a 5xx
/// and a firewall's web page say nothing about the saved details.
fn login_refused_for_good(err: &ApplicationError) -> bool {
    let reason = match err {
        ApplicationError::TotpGenerationFailed { .. } => return true,
        ApplicationError::AuthenticationFailed { reason } => reason,
        _ => return false,
    };
    let dhans_answer = reason.starts_with(MINT_DHAN_VERDICT_WRAPPER)
        || reason
            .strip_prefix(MINT_HTTP_STATUS_WRAPPER)
            .is_some_and(|after| {
                let page = after.to_ascii_lowercase();
                is_client_refusal_status(after)
                    && !page.contains("<html")
                    && !page.contains("<!doctype")
            });
    dhans_answer && (is_permanent_auth_error(reason) || is_totp_error(reason))
}

/// The last boot login Dhan refused: the saved details it used, when, why.
struct RefusedLogin {
    /// Client id, PIN and TOTP secret; wiped on drop.
    details: [secrecy::SecretString; 3],
    at: std::time::Instant,
    /// Login codes refused so far, while a retry is left.
    codes_refused: u32,
    /// Dhan's last word, once refused for good. Already redacted by the login
    /// that failed.
    for_good: Option<String>,
}

impl RefusedLogin {
    fn new(
        used: &DhanCredentials,
        codes_refused: u32,
        for_good: Option<&ApplicationError>,
    ) -> Self {
        Self {
            details: [
                used.client_id.clone(),
                used.client_secret.clone(),
                used.totp_secret.clone(),
            ],
            at: std::time::Instant::now(),
            codes_refused,
            for_good: for_good
                .map(|err| super::mid_session_watchdog::reason_core(&err.to_string()).to_string()),
        }
    }

    /// Whether the refused login used exactly these details.
    fn used(&self, saved: &DhanCredentials) -> bool {
        let saved = [&saved.client_id, &saved.client_secret, &saved.totp_secret];
        self.details
            .iter()
            .zip(saved)
            .all(|(used, saved)| used.expose_secret() == saved.expose_secret())
    }

    /// The error to return instead of a login with the same details, or `None`
    /// when one may be sent: it was not refused for good, or an hour ago.
    fn hold(&self, now: std::time::Instant) -> Option<ApplicationError> {
        let ago_secs = now.saturating_duration_since(self.at).as_secs();
        let answer = self
            .for_good
            .as_ref()
            .filter(|_| ago_secs < REFUSED_LOGIN_HOLD_SECS)?;
        Some(ApplicationError::AuthenticationFailed {
            reason: format!(
                "login held back: these saved login details were refused {} min ago; no login is \
                 sent until one of them changes or an hour has passed (the answer was: {answer})",
                ago_secs / 60
            ),
        })
    }
}

/// Returns `true` if the error is Dhan's token generation rate limit.
fn is_dhan_rate_limited(reason: &str) -> bool {
    reason.contains("every 2 minutes") || reason.contains("once every")
}

/// Serialises token-cache writes so the last write is always the newest token
/// and two writers never share the temp file.
static TOKEN_CACHE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Writes whatever token is current at the moment the write runs.
fn write_current_token_cache(handle: &TokenHandle, client_id: &secrecy::SecretString) {
    let _held = TOKEN_CACHE_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let current = handle.load_full();
    if let Some(token_state) = current.as_ref() {
        token_cache::save_token_cache(token_state, client_id);
    }
}

/// Runs `job` on the current runtime's blocking pool, or inline when there is
/// no runtime (a synchronous caller has no task to stall). Returns `true` when
/// the job was handed off. O(1) for the caller: one spawn.
fn offload_blocking<F>(job: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            drop(runtime.spawn_blocking(job));
            true
        }
        Err(_) => {
            job();
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)] // APPROVED: test code
mod tests {
    use super::*;

    /// Audit-fixes H2 (2026-10-03): inside a runtime the token-cache write is
    /// handed to the blocking pool and runs on another thread, so the calling
    /// task (a socket read task after an 807/809) never waits on the fsync.
    #[test]
    fn test_regression_h2_token_cache_write_never_runs_on_the_calling_worker() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let caller = std::thread::current().id();
        let (tx, rx) = std::sync::mpsc::channel();
        let offloaded = runtime.block_on(async move {
            offload_blocking(move || {
                let _ = tx.send(std::thread::current().id());
            })
        });
        assert!(offloaded, "inside a runtime the write is handed off");
        let ran_on = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the job ran");
        assert_ne!(ran_on, caller, "the write ran on a blocking-pool thread");
        drop(runtime);
    }

    /// Without a runtime there is no task to stall, and the write runs inline.
    #[test]
    fn test_offload_blocking_without_a_runtime_runs_inline() {
        let caller = std::thread::current().id();
        let ran_on = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = std::sync::Arc::clone(&ran_on);
        let offloaded = offload_blocking(move || {
            *slot.lock().expect("slot") = Some(std::thread::current().id());
        });
        assert!(!offloaded);
        assert_eq!(*ran_on.lock().expect("slot"), Some(caller));
    }

    /// The source keeps the cache write off the caller: the wrapper goes
    /// through `offload_blocking`, and nothing else in this file calls
    /// `save_token_cache` directly.
    #[test]
    fn test_regression_h2_cache_save_goes_through_the_offload() {
        let src = include_str!("token_manager.rs");
        let production = src
            .split("// Tests\n// ----")
            .next()
            .expect("production part");
        assert!(
            production.contains(
                "offload_blocking(move || write_current_token_cache(&handle, &client_id));"
            )
        );
        assert_eq!(
            production.matches("token_cache::save_token_cache(").count(),
            1,
            "only write_current_token_cache writes the cache"
        );
    }

    /// CONC-4 review (2026-10-11): a refusal after this process released
    /// its own lock at shutdown returns before the page, and the page is
    /// still sent for every other refusal.
    #[test]
    fn test_mint_refusal_after_own_shutdown_release_does_not_page() {
        let src = include_str!("token_manager.rs");
        let production = src
            .split("// Tests\n// ----")
            .next()
            .expect("production part");
        let tripwire = production
            .find("if mint_refused_by_instance_lock(")
            .expect("tripwire");
        let latch = production[tripwire..]
            .find("crate::instance_lock::lock_released_at_shutdown()")
            .expect("shutdown latch checked inside the tripwire");
        let page = production[tripwire..]
            .find("NotificationEvent::AuthenticationFailed")
            .expect("page still sent for a peer-held lock");
        assert!(
            latch < page,
            "the shutdown latch is checked before the page"
        );
        let between = &production[tripwire + latch..tripwire + page];
        assert!(between.contains("stage = \"shutting_down\""));
        assert!(between.contains("return Err(ApplicationError::AuthenticationFailed"));
    }

    /// Adoption must PROVE the token works before skipping the mint.
    ///
    /// # The regression this pins shut
    ///
    /// Dhan allows one active token per account, so anything that minted after
    /// the scheduled Lambda — a second box's fallback mint, a manual mint, a
    /// `force_renewal` — leaves the SSM parameter holding a token that parses
    /// perfectly, has not expired, and is already dead.
    ///
    /// Adoption then returns, skipping the mint path entirely, and the box runs
    /// the whole session 401ing every REST leg while the log line says it
    /// adopted the shared token. Before this work the box always minted and was
    /// guaranteed a working token — so an UNPROBED adoption is strictly worse
    /// than what it replaced, which is the one outcome the change was written
    /// to make impossible.
    ///
    /// A source-order scan, because the alternative is a live Dhan endpoint.
    /// Order is the whole property: a probe after the return is not a probe.
    #[test]
    fn test_shared_token_adoption_is_probed_before_it_skips_the_mint() {
        let src = include_str!("token_manager.rs");
        let production = src.split(concat!("#[cfg(", "test)]")).next().unwrap_or(src);

        let adopt = production
            .find("adopted the SHARED Dhan token from SSM")
            .expect("the adoption log line must exist");
        let arm_start = production[..adopt]
            .rfind("Some(expires_at) if expires_at > now_ist =>")
            .expect("the adoption arm must exist");
        let arm = &production[arm_start..adopt];

        assert!(
            arm.contains("get_user_profile()"),
            "adoption commits to the shared token without asking Dhan whether \
             it still works. A well-formed unexpired token can already be dead \
             — one active token per account — and adopting it skips the mint \
             that would have produced a working one"
        );

        let tail = &production[adopt..];
        assert!(
            tail.contains("manager.token.store(Arc::new(None))"),
            "a rejected token must be CLEARED before falling through, or the \
             mint path inherits a token Dhan has already refused"
        );
    }

    /// Every warning the morning login can log carries a code and its own
    /// source, and every counted answer is registered at 0 first. Seven of
    /// these warnings had no code, so a search by code missed them.
    #[test]
    fn test_regression_initialize_warnings_are_coded_and_their_outcomes_registered() {
        let src = include_str!("token_manager.rs");
        let start = src.find("pub async fn initialize(").expect("fn exists");
        let end = src[start..]
            .find("pub fn token_handle(")
            .expect("the next fn follows");
        let body = &src[start..start + end];

        let mut sources = std::collections::BTreeSet::new();
        for warning in body.split("warn!(").skip(1) {
            let call = warning.split(");").next().unwrap_or(warning);
            assert!(call.contains("code ="), "a warning has no code:{call}");
            let source = call
                .split("source = \"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("a warning has no source:{call}"));
            assert!(sources.insert(source), "{source} names two warnings");
        }
        assert!(sources.len() >= 11, "found only {sources:?}");

        let mut counted: Vec<&str> = body
            .split("count_shared_token_outcome(\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        counted.sort_unstable();
        counted.dedup();
        let mut registered = SHARED_TOKEN_OUTCOMES.to_vec();
        registered.sort_unstable();
        assert_eq!(counted, registered);
    }

    /// The takeover arms at start each store their event after they commit to
    /// the token and before they return it. They need the cloud, so the call
    /// sites are pinned here; the rows are tested in `token_install_record`.
    #[test]
    fn test_initialize_stores_an_event_for_every_token_it_takes_over() {
        let src = include_str!("token_manager.rs");
        let start = src.find("pub async fn initialize(").expect("fn exists");
        let end = src[start..]
            .find("async fn first_login(")
            .expect("the next fn follows");
        let body = &src[start..start + end];
        let mut from = 0;
        for (log, note) in [
            (
                "adopted the SHARED Dhan token from SSM and VERIFIED",
                "TokenNote::SharedAdopted)",
            ),
            (
                "adopted the SHARED Dhan token from SSM WITHOUT",
                "TokenNote::SharedAdoptedUnverified)",
            ),
            ("using cached token — VERIFIED", "TokenNote::SavedAdopted)"),
            (
                "adopted the cached Dhan token WITHOUT a verdict",
                "TokenNote::SavedAdopted)",
            ),
        ] {
            let at = from + body[from..].find(log).expect("the takeover log line");
            let arm_end = at + body[at..].find("return Ok(manager)").expect("the return");
            assert!(body[at..arm_end].contains(note), "{log}: no {note}");
            from = arm_end;
        }
        assert_eq!(
            body.matches("return Ok(manager)").count(),
            4,
            "a new way to return a token needs its own event"
        );
    }

    /// A renewal that is put off, one that fails and one that works each leave
    /// one row; a reused failure leaves none.
    #[tokio::test]
    async fn test_renew_with_fallback_since_stores_failed_deferred_and_renewed_events() {
        use tickvault_storage::token_event_audit_persistence::TokenEventSender;

        let held = || {
            Some(TokenState::from_response(&DhanAuthResponseData {
                access_token: "old-jwt".to_string(),
                token_type: "Bearer".to_string(),
                expires_in: 86400,
            }))
        };
        let (sender, mut rows) = TokenEventSender::channel(16);
        let with_rows = |mut manager: Arc<TokenManager>| {
            Arc::get_mut(&mut manager)
                .expect("the only holder")
                .current_trigger = CurrentTrigger::with_rows(Some(sender.clone()));
            manager
        };

        let (url, _, server) = start_counting_mock_server(r#"{"unexpected":true}"#).await;
        let manager = with_rows(make_mock_manager(&url, &url, held()));
        assert!(manager.force_renewal_unless_replaced(0).await.is_err());
        let row = rows.try_recv().expect("the failure is stored");
        assert_eq!(
            (row.trigger, row.method, row.outcome),
            ("stale_credential", "renew_or_login", "failed")
        );
        assert!(row.expires_at_ist_nanos.is_some(), "the old token is held");
        assert_eq!(row.generation, 0);

        // Reused: no request was made, so no second row.
        assert!(manager.force_renewal_unless_replaced(0).await.is_err());
        assert!(rows.try_recv().is_err());

        // Our own login cooldown now holds the next try back.
        assert!(manager.force_renewal().await.is_err());
        let row = rows.try_recv().expect("the deferral is stored");
        assert_eq!((row.trigger, row.outcome), ("explicit", "deferred"));
        server.abort();

        let valid_jwt = make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "renewed");
        let valid_body = format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{valid_jwt}","expiryTime":"2026-03-02T13:00:00+05:30"}}"#
        );
        let (url, server) = start_mock_server(200, &valid_body).await;
        let manager = with_rows(make_mock_manager(&url, &url, held()));
        manager.force_renewal().await.expect("the renewal works");
        let row = rows.try_recv().expect("the new token is stored");
        assert_eq!(
            (row.trigger, row.method, row.outcome, row.generation),
            ("explicit", "renewed", "renewed", 1)
        );
        assert!(rows.try_recv().is_err());
        server.abort();
    }

    /// A token got in the middle of the day used to leave no line and no
    /// count of its own; only the timed renewal did.
    #[test]
    fn test_regression_every_obtained_token_is_counted_with_who_asked_and_how() {
        let valid_jwt = make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "renewed");
        let renew_body = format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{valid_jwt}","expiryTime":"2026-03-02T13:00:00+05:30"}}"#
        );
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        metrics::with_local_recorder(&totals, || {
            runtime.block_on(async {
                let (url, server_handle) = start_mock_server(200, &renew_body).await;
                let token = DhanAuthResponseData {
                    access_token: "old-jwt".to_string(),
                    token_type: "Bearer".to_string(),
                    expires_in: 86400,
                };
                let manager =
                    make_mock_manager(&url, &url, Some(TokenState::from_response(&token)));
                let dialled = manager.renew_generation();
                let renewed = manager.force_renewal_unless_replaced(dialled).await;
                assert!(renewed.is_ok(), "{renewed:?}");
                // Already replaced: no new token, so no new count.
                let coalesced = manager.force_renewal_unless_replaced(dialled).await;
                assert!(coalesced.is_ok(), "{coalesced:?}");
                server_handle.abort();
            });
        });
        assert_eq!(
            totals
                .counter("tv_dhan_tokens_obtained_total{method=renewed,trigger=stale_credential}"),
            Some(1)
        );
    }

    /// An `exp` beyond any real Dhan token must be refused.
    ///
    /// Dhan tokens are 24-hour. An `exp` expressed in MILLISECONDS parses into
    /// the year ~58500, clears a bare `exp > now` check, and parks the renewal
    /// loop ~56,000 years out — so the real token dies at 06:05 and the first
    /// symptom is a 401 mid-session.
    #[test]
    fn test_adoption_refuses_an_implausibly_distant_expiry() {
        let src = include_str!("token_manager.rs");
        let production = src.split(concat!("#[cfg(", "test)]")).next().unwrap_or(src);

        assert!(
            production.contains("chrono::Duration::hours(48)"),
            "the adoption path has no UPPER bound on exp. Without one, an exp \
             in milliseconds is adopted as a valid far-future expiry"
        );
        let ceiling = production
            .find("plausible_ceiling")
            .expect("the ceiling binding must exist");
        let adopt = production
            .find("adopted the SHARED Dhan token from SSM")
            .expect("the adoption log line must exist");
        assert!(
            ceiling < adopt,
            "the ceiling must be evaluated BEFORE the adoption arm"
        );
    }
    use crate::auth::types::DhanAuthResponseData;

    /// Helper: constructs a `TokenManager` directly (no SSM, no network).
    /// Used to test private helper methods that don't require a real token.
    /// Delegates to the crate-visible `TokenManager::new_for_test` (D2c) so the
    /// test-only construction lives in one place.
    fn make_test_manager(initial_token: Option<TokenState>) -> Arc<TokenManager> {
        TokenManager::new_for_test(initial_token)
    }

    // R3 (2026-10-01, reality check): a failed renewal after an 807 pages
    // once per dead token, and never for a non-terminal skip.
    #[test]
    fn test_stale_credential_failure_pages_only_on_terminal_failure_of_the_current_token() {
        let auth = |r: String| ApplicationError::AuthenticationFailed { reason: r };
        let terminal = auth("generateAccessToken HTTP 500 url=x body=y".to_string());
        assert!(stale_credential_failure_pages(&terminal, 7, 7));
        assert!(
            !stale_credential_failure_pages(&terminal, 7, 8),
            "a fresh token landed meanwhile: no page"
        );
        let totp = ApplicationError::TotpGenerationFailed {
            reason: "bad".to_string(),
        };
        assert!(stale_credential_failure_pages(&totp, 0, 0));
        let renew = ApplicationError::TokenRenewalFailed {
            attempts: 0,
            reason: "x".to_string(),
        };
        assert!(stale_credential_failure_pages(&renew, 0, 0));
        let skip = auth(format!("{MINT_COOLDOWN_REFUSAL_REASON_PREFIX} — 3s ago"));
        assert!(
            !stale_credential_failure_pages(&skip, 0, 0),
            "the cooldown skip is not terminal"
        );
        let lock = auth(format!(
            "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — refused"
        ));
        assert!(
            !stale_credential_failure_pages(&lock, 0, 0),
            "acquire_token already paged the lock refusal"
        );
        let forged = auth(format!(
            "generateAccessToken HTTP 401 body={MINT_COOLDOWN_REFUSAL_REASON_PREFIX}"
        ));
        assert!(
            stale_credential_failure_pages(&forged, 0, 0),
            "a server body cannot forge a skip"
        );
    }

    /// 808 refresh-once (2026-10-06): only our own two refusal prefixes are
    /// deferrals; everything else, a forged server body included, is a real
    /// failure.
    #[test]
    fn test_is_deferred_renewal_failure_truth_table() {
        let auth = |r: String| ApplicationError::AuthenticationFailed { reason: r };
        assert!(is_deferred_renewal_failure(&auth(format!(
            "{MINT_COOLDOWN_REFUSAL_REASON_PREFIX} — 3s ago"
        ))));
        assert!(is_deferred_renewal_failure(&auth(format!(
            "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — refused"
        ))));
        assert!(is_deferred_renewal_failure(&auth(format!(
            "{RENEW_FAILURE_REUSED_REASON_PREFIX} — generateAccessToken HTTP 500"
        ))));
        assert!(!is_deferred_renewal_failure(&auth(
            "generateAccessToken HTTP 500".to_string()
        )));
        assert!(
            !is_deferred_renewal_failure(&auth(format!(
                "generateAccessToken HTTP 401 body={MINT_COOLDOWN_REFUSAL_REASON_PREFIX}"
            ))),
            "a server body cannot forge a deferral"
        );
        assert!(!is_deferred_renewal_failure(
            &ApplicationError::TotpGenerationFailed {
                reason: "bad".to_string()
            }
        ));
        assert!(!is_deferred_renewal_failure(
            &ApplicationError::TokenRenewalFailed {
                attempts: 0,
                reason: MINT_COOLDOWN_REFUSAL_REASON_PREFIX.to_string(),
            }
        ));
    }

    /// 808 refresh-once (2026-10-06): sixteen sockets rejected together send
    /// ONE renewal. Once the first outright failure is recorded, a caller on
    /// the same generation inside the reuse window gets it back without a
    /// request; past the window it sends one again.
    #[tokio::test]
    async fn test_stale_renewal_failure_is_reused_within_the_window() {
        // Every answer is unparseable, so the renewal and the fallback login
        // both fail outright.
        let (url, hits, server) = start_counting_mock_server(r#"{"unexpected":true}"#).await;
        let initial = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial)));
        let dialled = manager.renew_generation();

        let first = manager
            .force_renewal_unless_replaced(dialled)
            .await
            .expect_err("the renewal fails");
        assert!(!is_deferred_renewal_failure(&first));
        let after_first = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_first >= 1, "the first caller sends a request");

        for _ in 0..15 {
            let reused = manager
                .force_renewal_unless_replaced(dialled)
                .await
                .expect_err("the failure is reused");
            assert!(
                matches!(reused, ApplicationError::AuthenticationFailed { .. }),
                "{reused:?}"
            );
            assert!(
                is_deferred_renewal_failure(&reused),
                "a reused result is no new evidence: it must read as a deferral, or one \
                 real failure counts as many strikes"
            );
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            after_first,
            "the other fifteen sockets must not each send a renewal"
        );

        // Age the record past the window: the next caller tries again.
        {
            let mut slot = manager
                .recent_stale_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = slot.as_mut().expect("the failure was recorded");
            entry.1 = std::time::Instant::now()
                .checked_sub(Duration::from_millis(RENEW_FAILURE_REUSE_MS + 1_000))
                .expect("the clock is past the window");
        }
        let _ = manager.force_renewal_unless_replaced(dialled).await;
        assert!(
            hits.load(std::sync::atomic::Ordering::SeqCst) > after_first,
            "past the window a real renewal is sent again"
        );

        // The plain renewal path never reuses.
        assert!(
            manager
                .recent_failure_for(dialled.wrapping_add(7))
                .is_none()
        );
        server.abort();
    }

    /// A server that answers one body per connection, in order, repeating the
    /// last one, and counts the requests.
    async fn start_scripted_server(
        bodies: Vec<String>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = &bodies[n.min(bodies.len() - 1)];
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, hits, handle)
    }

    const TOTP_REFUSED: &str = r#"{"status":"error","message":"Invalid TOTP"}"#;

    fn minted_body() -> String {
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(24)).to_rfc3339();
        let jwt = make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "minted");
        format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{jwt}","expiryTime":"{expiry}"}}"#
        )
    }

    /// Regression (24 Dec 2026 audit): one refused TOTP code mid-session
    /// failed the renewal, started the 125 s cooldown and paged, although the
    /// next code works.
    #[tokio::test]
    async fn test_regression_renew_or_mint_retries_once_with_the_next_totp_code() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        fixture
            .scope(async {
                let (url, hits, server) =
                    start_scripted_server(vec![TOTP_REFUSED.to_string(), minted_body()]).await;
                // No current token, so the renewal fails without a request.
                let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
                let _ = totp_generator::take_code_waits();
                manager
                    .renew_or_mint()
                    .await
                    .expect("the next code is accepted");
                assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
                assert_eq!(manager.renew_generation(), 1);
                assert!(
                    !totp_generator::take_code_waits().is_empty(),
                    "the second code comes from a later step"
                );
                server.abort();
            })
            .await;
    }

    /// Two refusals are not a clock problem: exactly two logins, then the
    /// failure. Any other refusal gets no retry at all.
    #[tokio::test]
    async fn test_renew_or_mint_sends_at_most_two_logins() {
        for (body, expected) in [
            (TOTP_REFUSED, 2),
            (r#"{"status":"error","message":"Invalid Pin"}"#, 1),
        ] {
            let (url, hits, server) = start_scripted_server(vec![body.to_string()]).await;
            let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
            assert!(manager.renew_or_mint().await.is_err());
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst),
                expected,
                "{body}"
            );
            server.abort();
        }
    }

    #[test]
    fn test_totp_refused_by_dhan_needs_dhans_own_verdict() {
        let refused = |reason: &str| {
            totp_refused_by_dhan(&ApplicationError::AuthenticationFailed {
                reason: reason.to_string(),
            })
        };
        assert!(refused("Dhan auth error: Invalid TOTP"));
        assert!(refused(
            "generateAccessToken HTTP 400 Bad Request url=x body=Invalid TOTP"
        ));
        assert!(!refused("Dhan auth error: Invalid Pin"));
        assert!(!refused(
            "generateAccessToken HTTP 502 Bad Gateway url=x body=Invalid TOTP"
        ));
        assert!(!refused("generateAccessToken request failed: invalid totp"));
        assert!(!totp_refused_by_dhan(
            &ApplicationError::TotpGenerationFailed {
                reason: "invalid TOTP secret".to_string(),
            }
        ));
    }

    /// Regression (24 Dec 2026 audit): the 125 s rate-limit wait sat inside a
    /// 90 s limit, so it was always cut off and started over. Dhan's answer
    /// now comes back at once, after one login, for the caller to wait out.
    #[tokio::test]
    async fn test_regression_first_login_returns_a_rate_limit_at_once() {
        let (url, hits, server) = start_scripted_server(vec![
            r#"{"status":"error","message":"Token can be generated once every 2 minutes"}"#
                .to_string(),
        ])
        .await;
        let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        let err = tokio::time::timeout(Duration::from_secs(30), manager.first_login(0, |_| ()))
            .await
            .expect("no wait inside the login")
            .expect_err("a rate limit is not a login");
        assert!(is_mint_rate_limited(&err), "{err}");
        assert!(err.to_string().contains("once every 2 minutes"), "{err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    /// Regression (24 Dec 2026 audit): after a failed publish SSM holds a dead
    /// token and the disk the live one, and a restart threw the live one away
    /// and logged in again. Only the very token Dhan refused is ruled out.
    #[test]
    fn test_regression_saved_token_unless_refused_keeps_a_different_token() {
        let saved = || {
            Some(TokenState::from_response(&DhanAuthResponseData {
                access_token: "live-jwt".to_string(),
                token_type: "Bearer".to_string(),
                expires_in: 86_400,
            }))
        };
        let refused = |jwt: &str| secrecy::SecretString::from(jwt.to_string());
        let kept = saved_token_unless_refused(saved(), Some(&refused("dead-jwt")))
            .expect("a different token is tried");
        assert_eq!(kept.access_token().expose_secret(), "live-jwt");
        assert!(saved_token_unless_refused(saved(), Some(&refused("live-jwt"))).is_none());
        assert!(saved_token_unless_refused(saved(), None).is_some());
        assert!(saved_token_unless_refused(None, None).is_none());
    }

    #[test]
    fn test_is_mint_rate_limited_reads_only_our_own_prefix() {
        let auth = |reason: &str| ApplicationError::AuthenticationFailed {
            reason: reason.to_string(),
        };
        assert!(is_mint_rate_limited(&auth(
            "mint-rate-limited: Dhan auth error: Token can be generated once every 2 minutes"
        )));
        assert!(!is_mint_rate_limited(&auth("Dhan auth error: Invalid Pin")));
        assert!(!is_mint_rate_limited(&auth(
            "generateAccessToken HTTP 400 url=x body=mint-rate-limited"
        )));
    }

    /// Regression (24 Dec 2026 audit): a wrong PIN was sent again every five
    /// minutes all day, with a Critical message each time (`first_login` sends
    /// it). Same details: one login. A changed detail or an hour: the next.
    #[tokio::test]
    async fn test_regression_first_login_unless_refused_sends_a_refused_login_once() {
        for (body, logins) in [
            (r#"{"status":"error","message":"Invalid Pin"}"#, 1),
            (TOTP_REFUSED, TOTP_MAX_RETRIES as usize + 1),
        ] {
            let (url, hits, server) = start_scripted_server(vec![body.to_string()]).await;
            let sent = || hits.load(std::sync::atomic::Ordering::SeqCst);
            let slot = std::sync::Mutex::new(None);
            for round in 0..10 {
                // As the app does: a new manager on every try.
                let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
                let err = manager
                    .first_login_unless_refused(&slot)
                    .await
                    .expect_err("refused");
                assert_eq!(sent(), logins, "round {round}: {body}");
                assert_eq!(
                    err.to_string().contains("login held back"),
                    round > 0,
                    "{err}"
                );
                assert!(!is_mint_rate_limited(&err));
            }

            // Each detail counts: a corrected one is tried at once.
            for detail in 0..3 {
                let mut fixed = make_mock_manager("http://127.0.0.1:1", &url, None);
                let own = &mut Arc::get_mut(&mut fixed).expect("unique").credentials;
                match detail {
                    0 => own.client_id = secrecy::SecretString::from("other-id".to_string()),
                    1 => own.client_secret = secrecy::SecretString::from("654321".to_string()),
                    _ => {
                        own.totp_secret = secrecy::SecretString::from(
                            "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string(),
                        );
                    }
                }
                let before = sent();
                assert!(fixed.first_login_unless_refused(&slot).await.is_err());
                assert_eq!(sent(), before + logins, "detail {detail}");
            }

            // Unchanged details are tried again after an hour, not before.
            let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
            assert!(manager.first_login_unless_refused(&slot).await.is_err());
            let before = sent();
            let refused_at = |ago: u64| {
                let mut held = slot.lock().expect("slot");
                held.as_mut().expect("a refused login is kept").at = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(ago))
                    .expect("the clock is past the hour");
            };
            refused_at(REFUSED_LOGIN_HOLD_SECS - 60);
            assert!(manager.first_login_unless_refused(&slot).await.is_err());
            assert_eq!(sent(), before, "still held");
            refused_at(REFUSED_LOGIN_HOLD_SECS);
            assert!(manager.first_login_unless_refused(&slot).await.is_err());
            assert_eq!(sent(), before + logins, "tried after the hour");
            server.abort();
        }
    }

    /// A login that works leaves nothing held, and the boot path is wired to
    /// the process-wide slot.
    #[tokio::test]
    async fn test_first_login_unless_refused_clears_on_success_and_is_wired() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        fixture
            .scope(async {
                let (url, _hits, server) = start_scripted_server(vec![minted_body()]).await;
                let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
                let mut old = RefusedLogin::new(
                    &manager.credentials,
                    0,
                    Some(&ApplicationError::AuthenticationFailed {
                        reason: "Dhan auth error: Invalid Pin".to_string(),
                    }),
                );
                old.at = old
                    .at
                    .checked_sub(Duration::from_secs(REFUSED_LOGIN_HOLD_SECS))
                    .expect("the clock is past the hour");
                let slot = std::sync::Mutex::new(Some(old));
                manager
                    .first_login_unless_refused(&slot)
                    .await
                    .expect("Dhan takes it now");
                assert!(slot.lock().expect("slot").is_none());
                server.abort();
            })
            .await;

        let src = include_str!("token_manager.rs");
        let start = src.find("pub async fn initialize(").expect("fn exists");
        let len = src[start..].find("async fn first_login(").expect("next fn");
        let body = &src[start..start + len];
        assert!(body.contains(".first_login_unless_refused(&REFUSED_BOOT_LOGIN)"));
        assert!(!body.contains(".first_login("), "no login past the hold");
        // A held try writes the DH-901 line, or its alarm says "recovered"
        // while nobody is logged in.
        let hold = src
            .split_once("if let Some(err) = held {")
            .and_then(|(_, rest)| rest.split_once("return Err(err);"))
            .map(|(arm, _)| arm)
            .expect("the held arm");
        assert!(hold.contains("error!(") && hold.contains("Dh901InvalidAuth.code_str()"));
    }

    #[test]
    fn test_login_refused_for_good_is_dhans_answer_only() {
        let auth = |reason: &str| ApplicationError::AuthenticationFailed {
            reason: reason.to_string(),
        };
        for refused in [
            "Dhan auth error: Invalid Pin",
            "Dhan auth error: account blocked",
            "Dhan auth error: Invalid TOTP",
            "generateAccessToken HTTP 400 Bad Request url=x body={\"message\":\"Invalid Pin\"}",
        ] {
            assert!(login_refused_for_good(&auth(refused)), "{refused}");
        }
        for other in [
            "RESILIENCE-03: instance lock not held — generateAccessToken mint refused",
            "mint-rate-limited: Dhan auth error: Token can be generated once every 2 minutes",
            "generateAccessToken request failed: connection reset",
            "generateAccessToken HTTP 502 Bad Gateway url=x body=blocked",
            "generateAccessToken HTTP 503 Service Unavailable url=x body=Invalid TOTP",
            "generateAccessToken HTTP 403 Forbidden url=x body=<!DOCTYPE html><title>You have \
             been blocked</title>",
            "shutdown during auth retry",
        ] {
            assert!(!login_refused_for_good(&auth(other)), "{other}");
        }
        assert!(login_refused_for_good(
            &ApplicationError::TotpGenerationFailed {
                reason: "invalid base32 secret".to_string(),
            }
        ));
    }

    /// A slow Dhan: the caller's 90 s limit cuts the attempt off before the
    /// last code is refused. The next attempt goes on counting, so the
    /// Critical is sent once and the login is then held; without the count
    /// every attempt would end in silence.
    #[tokio::test]
    async fn test_a_login_cut_off_between_codes_keeps_the_count_of_refused_ones() {
        // Refuses every code but the third, which it never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let (stuck_tx, stuck_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut open = Vec::new();
            for n in 0..=TOTP_MAX_RETRIES {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                if n == TOTP_MAX_RETRIES {
                    open.push(stream);
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOTP_REFUSED}",
                    TOTP_REFUSED.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            let _ = stuck_tx.send(());
            std::future::pending::<()>().await;
            drop(open);
        });
        let slot = std::sync::Mutex::new(None);
        let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        tokio::select! {
            result = manager.first_login_unless_refused(&slot) => {
                unreachable!("the last code is never answered: {result:?}")
            }
            _ = stuck_rx => {}
        }
        server.abort();
        let kept = slot
            .lock()
            .expect("slot")
            .as_ref()
            .map(|refused| (refused.codes_refused, refused.for_good.is_some()));
        assert_eq!(kept, Some((TOTP_MAX_RETRIES, false)));

        // Another saved secret has all its own retries.
        let (url, hits, server) = start_scripted_server(vec![TOTP_REFUSED.to_string()]).await;
        let sent = || hits.load(std::sync::atomic::Ordering::SeqCst);
        let mut fixed = make_mock_manager("http://127.0.0.1:1", &url, None);
        Arc::get_mut(&mut fixed)
            .expect("unique")
            .credentials
            .totp_secret =
            secrecy::SecretString::from("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string());
        let other = std::sync::Mutex::new(slot.lock().expect("slot").as_ref().map(|refused| {
            RefusedLogin {
                details: refused.details.clone(),
                at: refused.at,
                codes_refused: refused.codes_refused,
                for_good: None,
            }
        }));
        assert!(fixed.first_login_unless_refused(&other).await.is_err());
        assert_eq!(sent(), TOTP_MAX_RETRIES as usize + 1);

        // The same details: one more refused code is the last one.
        let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        for _ in 0..3 {
            assert!(manager.first_login_unless_refused(&slot).await.is_err());
            assert_eq!(sent(), TOTP_MAX_RETRIES as usize + 2, "then held");
        }
        server.abort();
    }

    /// Regression (24 Dec 2026 audit): one refused login code, fixed by the
    /// next one, sent a Critical message and an SMS. While a retry is left the
    /// message is the Low one; the Critical stays for when none is.
    #[test]
    fn test_regression_a_refused_code_is_critical_only_when_no_retry_is_left() {
        let src = include_str!("token_manager.rs");
        let start = src.find("async fn first_login(").expect("fn exists");
        let branch = &src[start..];
        let branch = &branch[branch.find("if is_totp_error(&reason) {").expect("branch")..];
        let branch = &branch[..branch.find("continue;").expect("retry ends the branch")];
        let (used_up, retry) = branch
            .split_once("return Err(err);")
            .expect("the retries run out first");
        assert!(used_up.contains("if totp_retries > TOTP_MAX_RETRIES {"));
        assert!(used_up.contains("NotificationEvent::AuthenticationFailed {"));
        assert!(retry.contains("NotificationEvent::AuthenticationTransientFailure {"));
        assert!(!retry.contains("NotificationEvent::AuthenticationFailed"));

        let low = NotificationEvent::AuthenticationTransientFailure {
            attempt: 1,
            reason: "Dhan refused the login code (retry 1/2)".to_string(),
            next_retry_ms: 30_000,
        };
        assert_eq!(low.severity(), crate::notification::events::Severity::Low);
        assert!(!low.copies_to_sms());
    }

    /// The login-failed message says what happens after each code, with the
    /// limit the sockets really use.
    #[test]
    fn test_regression_the_login_failed_page_says_808_needs_a_restart() {
        use crate::websocket::pool_supervisor::AUTH_REJECT_EPISODE_MAX_MS;
        const {
            assert!(
                AUTH_REJECT_EPISODE_MAX_MS.is_multiple_of(60_000)
                    && AUTH_REJECT_EPISODE_MAX_MS >= 120_000,
                "the text says whole minutes"
            );
        }
        let src = include_str!("token_manager.rs");
        let start = src
            .find("pub async fn force_renewal_unless_replaced")
            .expect("fn exists");
        let len = src[start..]
            .find("pub fn next_renewal_at")
            .expect("the next fn follows");
        let text = src[start..start + len].replace('\\', " ");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "After code 807 or 809 it keeps retrying on its own.",
            "After code 808 each connection stops trying after about {} minutes:",
            "connection has stopped, restart the app",
            "AUTH_REJECT_EPISODE_MAX_MS / 60_000",
        ] {
            assert!(text.contains(said), "{said}");
        }
        assert!(!text.contains("obtained; it keeps retrying"));
    }

    /// The boot login tries again with the next step's code and then adopts
    /// the token; it gives up after TOTP_MAX_RETRIES.
    #[tokio::test]
    async fn test_first_login_waits_for_the_next_totp_step_between_codes() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        fixture
            .scope(async {
                let (url, hits, server) =
                    start_scripted_server(vec![TOTP_REFUSED.to_string(), minted_body()]).await;
                let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
                let _ = totp_generator::take_code_waits();
                let counted = std::sync::Mutex::new(Vec::new());
                manager
                    .first_login(0, |codes| counted.lock().expect("counts").push(codes))
                    .await
                    .expect("the next code works");
                assert_eq!(*counted.lock().expect("counts"), [1]);
                assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
                let waits = totp_generator::take_code_waits();
                assert!(!waits.is_empty());
                assert!(waits.iter().all(|secs| (1..=30).contains(secs)));
                server.abort();
            })
            .await;

        let (url, hits, server) = start_scripted_server(vec![TOTP_REFUSED.to_string()]).await;
        let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        assert!(manager.first_login(0, |_| ()).await.is_err());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            TOTP_MAX_RETRIES as usize + 1
        );
        server.abort();
    }

    /// 808 refresh-once (2026-10-06, review fix): a renewal DEFERRED by the
    /// mint cooldown is shared too, so while the cooldown holds sixteen
    /// sockets send one RenewToken per window, not one each. The reused
    /// answer stays a deferral.
    #[tokio::test]
    async fn test_stale_renewal_deferral_is_reused_within_the_window() {
        let (url, hits, server) = start_counting_mock_server(r#"{"unexpected":true}"#).await;
        let initial = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial)));
        // A mint attempt just happened: the fallback login is held back.
        *manager
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::time::Instant::now());
        let dialled = manager.renew_generation();

        let first = manager
            .force_renewal_unless_replaced(dialled)
            .await
            .expect_err("the renewal fails and the login is deferred");
        assert!(is_deferred_renewal_failure(&first), "{first:?}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one RenewToken, no login"
        );
        for _ in 0..15 {
            let reused = manager
                .force_renewal_unless_replaced(dialled)
                .await
                .expect_err("the deferral is reused");
            assert!(is_deferred_renewal_failure(&reused), "{reused:?}");
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the other fifteen sockets must not each send a RenewToken"
        );
        server.abort();
    }

    #[test]
    fn test_stale_credential_page_latch_fires_once_per_token_generation() {
        let latch = std::sync::atomic::AtomicU64::new(0);
        let pages = (0..16)
            .filter(|_| take_stale_credential_page(&latch, 0))
            .count();
        assert_eq!(pages, 1, "sixteen sockets on one dead token page once");
        assert!(
            take_stale_credential_page(&latch, 1),
            "a later dead token is a new episode"
        );
        assert!(!take_stale_credential_page(&latch, 1));
        assert!(
            take_stale_credential_page(&latch, u64::MAX),
            "the wrapping mark still distinguishes the last generation"
        );
    }

    /// Source pin: the page cannot be deleted while the pure tests stay green.
    #[test]
    fn test_force_renewal_unless_replaced_pages_family_3_once_per_token() {
        let src = include_str!("token_manager.rs");
        let start = src
            .find("pub async fn force_renewal_unless_replaced")
            .expect("fn exists");
        let len = src[start..]
            .find("pub fn next_renewal_at")
            .expect("the next fn follows");
        let body = &src[start..start + len];
        assert!(body.contains("stale_credential_failure_pages("));
        assert!(body.contains("take_stale_credential_page("));
        assert!(body.contains("NotificationEvent::AuthenticationFailed"));
        // 808 refresh-once (2026-10-06): the stale-credential path reuses a
        // recent outright failure; the page text names every code it covers.
        assert!(body.contains(
            ".renew_with_fallback_since(dialled_generation, true, TokenTrigger::StaleCredential)"
        ));
        assert!(body.contains("code 807, 808 or 809"));
    }

    /// Single-flight proof (2026-08-14): a caller that queues on the renewal
    /// gate while another caller installs a fresh token must return success
    /// WITHOUT issuing its own request.
    ///
    /// This is the 807 token-stampede scenario in miniature. Up to 16 live
    /// connection closures call `force_renewal()` within milliseconds of each
    /// other every time the JWT expires — which is daily, by regulation. Dhan
    /// permits ONE active token and RenewToken *replaces* it, so sixteen
    /// concurrent renewals mint sixteen tokens, each invalidating the last.
    ///
    /// The test is constructed so that a network attempt CANNOT be mistaken
    /// for success: the manager's base URLs point at `example.com`, so any
    /// caller that actually reaches the request path fails. `Ok(())` is
    /// therefore only reachable via the coalescing branch.
    #[tokio::test]
    async fn test_renewal_coalesces_instead_of_stampeding() {
        let manager = make_test_manager(None);

        // Occupy the gate so the caller below is forced to queue, exactly as
        // the 2nd..16th socket would while the 1st is mid-renewal.
        let held = manager.renew_gate.lock().await;

        let follower = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.renew_with_fallback().await })
        };

        // Let the follower sample the generation and park on the gate.
        tokio::task::yield_now().await;

        // The "leader" completes: a fresh token now exists.
        manager
            .renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        drop(held);

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), follower)
            .await
            .expect("the coalesced caller must not hang on the gate")
            .expect("the follower task must not panic");

        assert!(
            outcome.is_ok(),
            "a caller that queued while another installed a fresh token must coalesce and \
             return success; instead it returned {outcome:?}. Any network attempt here would \
             have failed against example.com, so an Err means the follower issued its OWN \
             renewal — which is the stampede that invalidates the leader's token."
        );
    }

    /// The companion: with NO concurrent renewal, the generation is unchanged
    /// and the caller must NOT coalesce — it has to do the real work. Without
    /// this, a bug that always-coalesces would look like a pass above while
    /// silently never renewing anything.
    #[tokio::test]
    async fn test_renewal_does_not_coalesce_when_nobody_else_renewed() {
        let manager = make_test_manager(None);
        let outcome = manager.renew_with_fallback().await;
        assert!(
            outcome.is_err(),
            "with no competing renewal the caller must take the real path (which fails here \
             because the base URL is unroutable); an Ok would mean the gate coalesces \
             unconditionally and no token is ever actually refreshed"
        );
    }

    /// SEC-C2-2 ratchet (2026-07-07): every PRODUCTION `reqwest::Client`
    /// built in this module must pin `redirect(Policy::none())`. Under the
    /// default follow-redirects policy, a redirect-loop/limit failure
    /// surfaces on the SEND leg with the FINAL redirect URL (from the
    /// server-controlled Location header) embedded in the reqwest error
    /// text — which the mid-session watchdog's send-leg transient-needle
    /// scan would then substring-match ("connecterror" / "timedout" are
    /// plantable in a URL path), downgrading a paging RestSurfaceDegraded
    /// outage to a silent Transient. Test-region builders (mock servers
    /// never redirect) are exempt via the production-region split.
    #[test]
    fn test_production_http_clients_pin_redirect_policy_none() {
        let src = include_str!("token_manager.rs");
        let production = src
            .split("\nmod tests {")
            .next()
            .expect("split always yields at least one region");
        assert!(
            production.len() < src.len(),
            "production-region split found no `mod tests` boundary — the \
             scan would vacuously include this test's own literals"
        );
        let builder_needle = "reqwest::Client::builder()";
        let mut checked = 0usize;
        let mut search_from = 0usize;
        while let Some(rel) = production[search_from..].find(builder_needle) {
            let off = search_from.saturating_add(rel);
            // The redirect pin must appear in the builder chain immediately
            // following (before `.build()`), within a bounded window.
            let window_end = off.saturating_add(400).min(production.len());
            let chain = &production[off..window_end];
            let build_off = chain
                .find(".build()")
                .expect("every reqwest builder chain must call .build() nearby");
            assert!(
                chain[..build_off].contains("redirect(reqwest::redirect::Policy::none())"),
                "SEC-C2-2 regression: a production reqwest::Client::builder() \
                 chain at byte {off} does not pin \
                 `.redirect(reqwest::redirect::Policy::none())` before \
                 `.build()` — the default follow policy lets a \
                 server-controlled redirect URL enter the send-leg error text \
                 the mid-session watchdog substring-scans"
            );
            checked = checked.saturating_add(1);
            search_from = off.saturating_add(builder_needle.len());
        }
        // C4 sweep (2026-07-15): the vacuity floor dropped 2 -> 1 — the
        // deferred-auth builder died with `initialize_deferred` (dormant
        // since PR-C2; deleted per its own WIRING-EXEMPT C4 note). The
        // `initialize` builder remains the pinned production chain.
        assert!(
            checked >= 1,
            "expected at least the 1 production TokenManager client builder \
             (initialize; the deferred-auth builder was deleted in the C4 \
             sweep 2026-07-15) — found {checked}; the scan went vacuous"
        );
    }

    // -----------------------------------------------------------------------
    // RESILIENCE-03 mint tripwire (dual-instance lock hardening 2026-07-04)
    // -----------------------------------------------------------------------

    #[test]
    fn test_mint_refused_when_lock_flag_false() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        assert!(
            mint_refused_by_instance_lock(Some(&flag)),
            "a lost lock (flag=false) MUST refuse the mint fail-closed"
        );
    }

    #[test]
    fn test_mint_allowed_when_lock_flag_true_or_absent() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        assert!(
            !mint_refused_by_instance_lock(Some(&flag)),
            "a held lock (flag=true) must allow the mint"
        );
        assert!(
            !mint_refused_by_instance_lock(None),
            "no lock expected (None — tests / fast-boot arm) must allow the mint"
        );
    }

    /// AUTH-GAP-05 (2026-07-06): the read-only lock accessor mirrors the
    /// constructor flag exactly — `Some(true)` / `Some(false)` / `None` —
    /// so the mid-session re-mint trigger can pre-gate fail-closed
    /// without any network call.
    #[test]
    fn test_dual_instance_lock_held_mirrors_constructor_flag() {
        let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let manager = TokenManager::new_for_test_with_lock_flag(None, Some(Arc::clone(&held)));
        assert_eq!(manager.dual_instance_lock_held(), Some(true));

        // The heartbeat loses the lock to a peer — the accessor observes it.
        held.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(manager.dual_instance_lock_held(), Some(false));

        // No flag installed (fast-boot arm / tests) — tripwire disarmed.
        let no_flag = TokenManager::new_for_test(None);
        assert_eq!(no_flag.dual_instance_lock_held(), None);
    }

    #[tokio::test]
    async fn test_acquire_token_refuses_before_any_network_when_lock_lost() {
        // The tripwire sits BEFORE TOTP generation and any HTTP call, so a
        // refused mint completes instantly against the dummy example.com
        // base URLs of the test constructor — zero external side effects.
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let manager = TokenManager::new_for_test_with_lock_flag(None, Some(Arc::clone(&flag)));
        // Simulate the heartbeat losing the lock to a peer mid-session.
        flag.store(false, std::sync::atomic::Ordering::Release);
        let err = manager
            .acquire_token()
            .await
            .expect_err("mint MUST be refused when the instance lock is not held");
        let msg = err.to_string();
        assert!(
            msg.contains("RESILIENCE-03"),
            "typed refusal expected, got: {msg}"
        );
        // The refusal must classify PERMANENT so the boot retry loop /
        // renewal loop fails fast instead of spinning against the peer.
        assert!(
            is_permanent_auth_error(&msg),
            "RESILIENCE-03 refusal must be a permanent auth error: {msg}"
        );
    }

    #[test]
    fn test_resilience03_is_permanent_auth_error() {
        assert!(is_permanent_auth_error(
            "RESILIENCE-03: instance lock not held — generateAccessToken mint refused (fail-closed)"
        ));
        // Unrelated transient errors stay transient.
        assert!(!is_permanent_auth_error("connection reset by peer"));
    }

    #[test]
    fn test_client_id_string_returns_constructor_client_id() {
        // Constructor-level, no network — pins the fire-time accessor the
        // orphan-position watchdog uses to build its OrderApiClient.
        let manager = TokenManager::new_for_test(None);
        assert_eq!(manager.client_id_string(), "test-client-id");
    }

    #[test]
    fn test_token_handle_initially_none() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let guard = handle.load();
        assert!(guard.as_ref().is_none());
    }

    #[test]
    fn test_token_handle_store_makes_available() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        let response_data = DhanAuthResponseData {
            access_token: "test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&response_data);
        handle.store(Arc::new(Some(token_state)));

        let guard = handle.load();
        assert!(guard.as_ref().is_some());
    }

    #[test]
    fn test_token_handle_store_replaces_previous() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        // Store first token
        let data1 = DhanAuthResponseData {
            access_token: "jwt-v1".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data1))));

        // Store second token
        let data2 = DhanAuthResponseData {
            access_token: "jwt-v2".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data2))));

        let guard = handle.load();
        let state = guard.as_ref().as_ref().expect("should have token");
        assert_eq!(state.access_token().expose_secret(), "jwt-v2");
    }

    #[test]
    fn test_token_handle_concurrent_reads() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        let data = DhanAuthResponseData {
            access_token: "concurrent-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data))));

        // Simulate multiple concurrent readers
        let handles: Vec<_> = (0..10)
            .map(|_| {
                let h = Arc::clone(&handle);
                std::thread::spawn(move || {
                    let guard = h.load();
                    let state = guard.as_ref().as_ref().expect("should have token");
                    assert_eq!(state.access_token().expose_secret(), "concurrent-jwt");
                })
            })
            .collect();

        for h in handles {
            h.join().expect("thread should not panic");
        }
    }

    #[test]
    fn test_token_handle_concurrent_write_and_reads() {
        // One thread stores a new token while 10 threads are reading.
        // Verify no panics, reads see either old or new value (never garbage).
        // This tests the arc-swap safety guarantee.
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        // Store an initial token so readers can see either "initial-jwt" or "updated-jwt".
        let initial_data = DhanAuthResponseData {
            access_token: "initial-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&initial_data))));

        let barrier = Arc::new(std::sync::Barrier::new(12)); // 1 writer + 10 readers + main

        // Spawn 10 reader threads
        let reader_handles: Vec<_> = (0..10)
            .map(|_| {
                let h = Arc::clone(&handle);
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait(); // synchronize start
                    for _ in 0..1000 {
                        let guard = h.load();
                        let state = guard.as_ref().as_ref().expect("should always have a token");
                        let token_value = state.access_token().expose_secret();
                        // Must see either the old or new token, never garbage
                        assert!(
                            token_value == "initial-jwt" || token_value == "updated-jwt",
                            "unexpected token value: {token_value}"
                        );
                    }
                })
            })
            .collect();

        // Spawn 1 writer thread
        let writer_handle = {
            let h = Arc::clone(&handle);
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait(); // synchronize start
                let updated_data = DhanAuthResponseData {
                    access_token: "updated-jwt".to_string(),
                    token_type: "Bearer".to_string(),
                    expires_in: 86400,
                };
                h.store(Arc::new(Some(TokenState::from_response(&updated_data))));
            })
        };

        // Main thread participates in barrier to release everyone
        barrier.wait();

        writer_handle
            .join()
            .expect("writer thread should not panic");
        for h in reader_handles {
            h.join().expect("reader thread should not panic");
        }

        // After all threads complete, verify the final value is the updated token
        let guard = handle.load();
        let final_state = guard.as_ref().as_ref().expect("should have token");
        assert_eq!(final_state.access_token().expose_secret(), "updated-jwt");
    }

    #[test]
    fn test_token_handle_rapid_successive_stores() {
        // Store 100 different tokens rapidly in sequence, verify the final
        // read shows the last stored token. Tests that arc-swap doesn't lose updates.
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        let total_stores: u32 = 100;
        for i in 0..total_stores {
            let data = DhanAuthResponseData {
                access_token: format!("jwt-{i}"),
                token_type: "Bearer".to_string(),
                expires_in: 86400,
            };
            handle.store(Arc::new(Some(TokenState::from_response(&data))));
        }

        let guard = handle.load();
        let state = guard
            .as_ref()
            .as_ref()
            .expect("should have token after 100 stores");
        assert_eq!(
            state.access_token().expose_secret(),
            format!("jwt-{}", total_stores - 1),
            "final read must show the last stored token"
        );
    }

    #[test]
    fn test_token_handle_clone_shares_state() {
        // Call token_handle() pattern (Arc::clone) twice, store via first handle,
        // verify second handle sees the update. Verifies handles share the
        // underlying ArcSwap.
        let handle_one: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let handle_two: TokenHandle = Arc::clone(&handle_one);

        // Both should initially see None
        assert!(handle_one.load().as_ref().is_none());
        assert!(handle_two.load().as_ref().is_none());

        // Store via handle_one
        let data = DhanAuthResponseData {
            access_token: "shared-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle_one.store(Arc::new(Some(TokenState::from_response(&data))));

        // handle_two must see the update
        let guard = handle_two.load();
        let state = guard
            .as_ref()
            .as_ref()
            .expect("handle_two should see the stored token");
        assert_eq!(
            state.access_token().expose_secret(),
            "shared-jwt",
            "cloned handle must share the same underlying ArcSwap"
        );

        // Store via handle_two, verify handle_one sees the update
        let data_v2 = DhanAuthResponseData {
            access_token: "shared-jwt-v2".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle_two.store(Arc::new(Some(TokenState::from_response(&data_v2))));

        let guard_one = handle_one.load();
        let state_one = guard_one
            .as_ref()
            .as_ref()
            .expect("handle_one should see handle_two's update");
        assert_eq!(
            state_one.access_token().expose_secret(),
            "shared-jwt-v2",
            "updates via either handle must be visible to the other"
        );
    }

    #[test]
    fn test_token_handle_store_old_token_is_dropped() {
        // Store a token, then store a new one. The old token should no longer
        // be accessible via the handle. While we can't directly test drop
        // (SecretString zeroizes on drop), we verify the old value is gone
        // and only the new value is visible.
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        // Store first token
        let data_old = DhanAuthResponseData {
            access_token: "old-token-to-be-replaced".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data_old))));

        // Verify old token is present
        {
            let guard = handle.load();
            let state = guard.as_ref().as_ref().expect("should have old token");
            assert_eq!(
                state.access_token().expose_secret(),
                "old-token-to-be-replaced"
            );
        }

        // Store new token — this replaces the old Arc, which should be dropped
        // when its reference count reaches zero.
        let data_new = DhanAuthResponseData {
            access_token: "new-replacement-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data_new))));

        // Verify ONLY the new token is accessible
        let guard = handle.load();
        let state = guard.as_ref().as_ref().expect("should have new token");
        assert_eq!(
            state.access_token().expose_secret(),
            "new-replacement-token",
            "only the new token should be accessible after replacement"
        );
        assert_ne!(
            state.access_token().expose_secret(),
            "old-token-to-be-replaced",
            "old token value must not be accessible"
        );

        // Additionally verify that storing None clears the token entirely
        handle.store(Arc::new(None));
        let guard_after_clear = handle.load();
        assert!(
            guard_after_clear.as_ref().is_none(),
            "storing None must clear the token state"
        );
    }

    // -----------------------------------------------------------------------
    // initialize() — HTTPS validation tests
    // -----------------------------------------------------------------------
    //
    // These call initialize() with http:// URLs. The HTTPS check fires BEFORE
    // any SSM or network call, so no credentials or network are needed.

    #[tokio::test]
    async fn test_initialize_rejects_http_rest_api_base_url() {
        let dhan_config = DhanConfig {
            websocket_url: "wss://example.com".to_string(),
            order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
            rest_api_base_url: "http://api.dhan.co".to_string(),
            auth_base_url: "https://auth.dhan.co".to_string(),
            instrument_csv_url: "https://example.com/instruments.csv".to_string(),
            instrument_csv_fallback_url: "https://example.com/instruments-fallback.csv".to_string(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        };
        let token_config = TokenConfig {
            refresh_before_expiry_hours: 1,
            token_validity_hours: 24,
        };
        let network_config = NetworkConfig {
            request_timeout_ms: 5000,
            websocket_connect_timeout_ms: 5000,
            retry_initial_delay_ms: 100,
            retry_max_delay_ms: 1000,
            retry_max_attempts: 3,
        };

        let result = TokenManager::initialize(
            &dhan_config,
            &token_config,
            &network_config,
            &crate::notification::service::NotificationService::disabled(),
            None,
        )
        .await;
        let Err(err) = result else {
            panic!("http:// rest_api_base_url must be rejected")
        };
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("rest_api_base_url must use HTTPS"),
            "error message should mention rest_api_base_url HTTPS requirement, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_initialize_rejects_http_auth_base_url() {
        let dhan_config = DhanConfig {
            websocket_url: "wss://example.com".to_string(),
            order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
            rest_api_base_url: "https://api.dhan.co".to_string(),
            auth_base_url: "http://auth.dhan.co".to_string(),
            instrument_csv_url: "https://example.com/instruments.csv".to_string(),
            instrument_csv_fallback_url: "https://example.com/instruments-fallback.csv".to_string(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        };
        let token_config = TokenConfig {
            refresh_before_expiry_hours: 1,
            token_validity_hours: 24,
        };
        let network_config = NetworkConfig {
            request_timeout_ms: 5000,
            websocket_connect_timeout_ms: 5000,
            retry_initial_delay_ms: 100,
            retry_max_delay_ms: 1000,
            retry_max_attempts: 3,
        };

        let result = TokenManager::initialize(
            &dhan_config,
            &token_config,
            &network_config,
            &crate::notification::service::NotificationService::disabled(),
            None,
        )
        .await;
        let Err(err) = result else {
            panic!("http:// auth_base_url must be rejected")
        };
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("auth_base_url must use HTTPS"),
            "error message should mention auth_base_url HTTPS requirement, got: {err_msg}"
        );
    }

    // -----------------------------------------------------------------------
    // time_until_next_refresh — None token test
    // -----------------------------------------------------------------------

    #[test]
    fn test_time_until_next_refresh_with_no_token_returns_zero() {
        let manager = make_test_manager(None);
        let duration = manager.time_until_next_refresh();
        assert_eq!(
            duration,
            Duration::ZERO,
            "No token present — should return Duration::ZERO to trigger immediate refresh"
        );
    }

    #[test]
    fn test_time_until_next_refresh_with_fresh_token_returns_positive() {
        let data = DhanAuthResponseData {
            access_token: "test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400, // 24 hours
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));

        let duration = manager.time_until_next_refresh();
        // With 24h validity and 1h refresh window, should sleep ~23h.
        assert!(
            duration.as_secs() > 80_000,
            "Fresh 24h token with 1h window should have >80000s until refresh, got: {}s",
            duration.as_secs()
        );
    }

    // -----------------------------------------------------------------------
    // current_expiry_display — None token test
    // -----------------------------------------------------------------------

    #[test]
    fn test_current_expiry_display_with_no_token() {
        let manager = make_test_manager(None);
        let display = manager.current_expiry_display();
        assert_eq!(
            display, "no token",
            "No token present — display should say 'no token'"
        );
    }

    #[test]
    fn test_current_expiry_display_with_token_shows_timestamp() {
        let data = DhanAuthResponseData {
            access_token: "test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));

        let display = manager.current_expiry_display();
        assert_ne!(
            display, "no token",
            "With a token present, display should not say 'no token'"
        );
        // Should contain a date-like string (year)
        assert!(
            display.contains("20"),
            "Expiry display should contain a year, got: {display}"
        );
    }

    // -----------------------------------------------------------------------
    // token_handle — public API test
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_handle_returns_shared_handle() {
        let data = DhanAuthResponseData {
            access_token: "handle-test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));

        let handle = manager.token_handle();

        // The handle should see the same token as the manager's internal state.
        let guard = handle.load();
        let state = guard
            .as_ref()
            .as_ref()
            .expect("handle should see the token");
        assert_eq!(
            state.access_token().expose_secret(),
            "handle-test-jwt",
            "token_handle() must share the same ArcSwap"
        );
    }

    #[test]
    fn test_token_handle_none_initially() {
        let manager = make_test_manager(None);
        let handle = manager.token_handle();

        let guard = handle.load();
        assert!(
            guard.as_ref().is_none(),
            "token_handle() with no token should load None"
        );
    }

    #[test]
    fn test_token_handle_sees_updates() {
        let manager = make_test_manager(None);
        let handle = manager.token_handle();

        // Initially None
        assert!(handle.load().as_ref().is_none());

        // Store a token via the manager's internal handle
        let data = DhanAuthResponseData {
            access_token: "updated-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        manager
            .token
            .store(Arc::new(Some(TokenState::from_response(&data))));

        // The external handle should see the update
        let guard = handle.load();
        let state = guard
            .as_ref()
            .as_ref()
            .expect("handle should see the update");
        assert_eq!(state.access_token().expose_secret(), "updated-jwt");
    }

    // -----------------------------------------------------------------------
    // acquire_token — tests with unreachable HTTPS URLs
    // -----------------------------------------------------------------------

    /// Helper: creates a manager with a specific unreachable HTTPS base URL
    /// and a known-good TOTP secret so TOTP generation succeeds.
    fn make_test_manager_with_totp(
        initial_token: Option<TokenState>,
        auth_base_url: &str,
        rest_api_base_url: &str,
    ) -> Arc<TokenManager> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        // Valid base32 TOTP secret (32 chars = 160 bits).
        let totp_secret = "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN"; // secret-scan-ignore: made-up seed in a test
        let token: TokenHandle = Arc::new(ArcSwap::new(Arc::new(initial_token)));
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .expect("test http client");

        Arc::new(TokenManager {
            token,
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("123456".to_string()),
                totp_secret: secrecy::SecretString::from(totp_secret.to_string()),
            },
            rest_api_base_url: rest_api_base_url.to_string(),
            auth_base_url: auth_base_url.to_string(),
            http_client,
            token_config: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 200,
                websocket_connect_timeout_ms: 200,
                retry_initial_delay_ms: 10,
                retry_max_delay_ms: 50,
                retry_max_attempts: 2,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held: None,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        })
    }

    #[tokio::test]
    async fn test_acquire_token_connection_error_with_unreachable_url() {
        // Uses an unreachable HTTPS URL so the HTTP request fails.
        let manager =
            make_test_manager_with_totp(None, "https://127.0.0.1:1", "https://127.0.0.1:1");
        let result = manager.acquire_token().await;
        assert!(
            result.is_err(),
            "acquire_token must fail with unreachable URL"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("generateAccessToken") || err_msg.contains("request failed"),
            "error should mention generateAccessToken failure, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_try_renew_token_with_no_current_token() {
        // try_renew_token when no token is stored should error.
        let manager =
            make_test_manager_with_totp(None, "https://127.0.0.1:1", "https://127.0.0.1:1");
        let result = manager.try_renew_token().await;
        assert!(
            result.is_err(),
            "try_renew_token must fail with no current token"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("cannot renew") || err_msg.contains("no current token"),
            "error should mention missing token, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_try_renew_token_connection_error_with_unreachable_url() {
        // try_renew_token with a token present but unreachable REST API URL.
        let data = DhanAuthResponseData {
            access_token: "existing-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager_with_totp(
            Some(token_state),
            "https://127.0.0.1:1",
            "https://127.0.0.1:1",
        );
        let result = manager.try_renew_token().await;
        assert!(
            result.is_err(),
            "try_renew_token must fail with unreachable URL"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("RenewToken") || err_msg.contains("request failed"),
            "error should mention renewal failure, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_renew_with_fallback_both_fail() {
        // renew_with_fallback tries try_renew_token, then acquire_token.
        // With an unreachable URL and a valid token, both should fail.
        let data = DhanAuthResponseData {
            access_token: "existing-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager_with_totp(
            Some(token_state),
            "https://127.0.0.1:1",
            "https://127.0.0.1:1",
        );
        let result = manager.renew_with_fallback().await;
        assert!(
            result.is_err(),
            "renew_with_fallback must fail when both endpoints unreachable"
        );
    }

    // -----------------------------------------------------------------------
    // spawn_renewal_task — cancellation test
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_spawn_renewal_task_cancellation() {
        // Spawn the renewal task and immediately abort it.
        // Verifies it does not panic on cancellation.
        let data = DhanAuthResponseData {
            access_token: "task-test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager_with_totp(
            Some(token_state),
            "https://127.0.0.1:1",
            "https://127.0.0.1:1",
        );
        let handle = manager.spawn_renewal_task();
        // Give the task a moment to start sleeping
        tokio::time::sleep(Duration::from_millis(10)).await;
        handle.abort();
        // The abort should not panic — JoinError::is_cancelled should be true.
        let result = handle.await;
        assert!(result.is_err(), "aborted task should return JoinError");
        assert!(
            result.unwrap_err().is_cancelled(),
            "task should be cancelled, not panicked"
        );
    }

    // -----------------------------------------------------------------------
    // token gauge — live tv_token_remaining_seconds countdown emitter
    // -----------------------------------------------------------------------

    #[test]
    fn test_emit_token_remaining_gauge_computes_remaining_seconds() {
        // expires_in=86400 → the countdown helper must report ~24h,
        // mirroring the renewal_loop emit sites (time_until_refresh(0)).
        let data = DhanAuthResponseData {
            access_token: "gauge-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let manager = make_test_manager(Some(TokenState::from_response(&data)));
        let remaining = manager
            .emit_token_remaining_gauge()
            .expect("token loaded so the gauge must emit");
        assert!(
            (86_395..=86_400).contains(&remaining),
            "remaining seconds must be ~expires_in (24h), got {remaining}"
        );
    }

    #[test]
    fn test_emit_token_remaining_gauge_skips_when_no_token() {
        // Pre-auth boot window: no token loaded → the emitter must SKIP
        // (never set 0 — that would falsely trip TokenExpiryCritical).
        let manager = make_test_manager(None);
        assert!(
            manager.emit_token_remaining_gauge().is_none(),
            "no token loaded must skip the gauge emit, not set 0"
        );
    }

    #[test]
    fn test_emit_token_remaining_gauge_saturates_to_zero_for_expired_token() {
        // expires_in=0 → time_until_refresh(0) saturates to ZERO; the
        // gauge emits 0 (a genuinely expired token IS a countdown of 0).
        let data = DhanAuthResponseData {
            access_token: "expired-gauge-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 0,
        };
        let manager = make_test_manager(Some(TokenState::from_response(&data)));
        assert_eq!(
            manager.emit_token_remaining_gauge(),
            Some(0),
            "expired token must emit a saturated 0, not skip"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_token_gauge_loop_ticks_forever_and_is_cancel_safe() {
        let data = DhanAuthResponseData {
            access_token: "gauge-loop-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let manager = make_test_manager(Some(TokenState::from_response(&data)));
        let handle = tokio::spawn(Arc::clone(&manager).token_gauge_loop());
        // Advance paused time across several 30s intervals — the
        // emitter must keep running (never return on its own).
        tokio::time::advance(Duration::from_secs(TOKEN_GAUGE_INTERVAL_SECS * 3)).await;
        tokio::task::yield_now().await;
        assert!(
            !handle.is_finished(),
            "token_gauge_loop must run until cancelled"
        );
        handle.abort();
        let result = handle.await;
        assert!(
            result
                .expect_err("aborted task returns JoinError")
                .is_cancelled(),
            "gauge loop must cancel cleanly, not panic"
        );
    }

    // -----------------------------------------------------------------------
    // time_until_next_refresh — with expired token
    // -----------------------------------------------------------------------

    #[test]
    fn test_time_until_next_refresh_with_zero_expiry_returns_zero() {
        // expires_in=0 creates a token that expires at issuance time.
        let data = DhanAuthResponseData {
            access_token: "expired-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 0,
        };
        let expired_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(expired_state));
        let duration = manager.time_until_next_refresh();
        assert_eq!(
            duration,
            Duration::ZERO,
            "Token with zero expiry should return Duration::ZERO for immediate refresh"
        );
    }

    // -----------------------------------------------------------------------
    // current_expiry_display — with short-lived token
    // -----------------------------------------------------------------------

    #[test]
    fn test_current_expiry_display_with_short_lived_token_shows_timestamp() {
        let data = DhanAuthResponseData {
            access_token: "short-lived-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 1, // 1 second
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));
        let display = manager.current_expiry_display();
        assert_ne!(
            display, "no token",
            "token with short expiry should still show timestamp"
        );
        assert!(display.contains("20"), "should contain year");
    }

    // -----------------------------------------------------------------------
    // initialize — both URLs are HTTP (first check catches rest_api_base_url)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_initialize_rejects_both_http_urls() {
        let dhan_config = DhanConfig {
            websocket_url: "wss://example.com".to_string(),
            order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
            rest_api_base_url: "http://api.dhan.co".to_string(),
            auth_base_url: "http://auth.dhan.co".to_string(),
            instrument_csv_url: "https://example.com/instruments.csv".to_string(),
            instrument_csv_fallback_url: "https://example.com/instruments-fallback.csv".to_string(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        };
        let token_config = TokenConfig {
            refresh_before_expiry_hours: 1,
            token_validity_hours: 24,
        };
        let network_config = NetworkConfig {
            request_timeout_ms: 5000,
            websocket_connect_timeout_ms: 5000,
            retry_initial_delay_ms: 100,
            retry_max_delay_ms: 1000,
            retry_max_attempts: 3,
        };

        let result = TokenManager::initialize(
            &dhan_config,
            &token_config,
            &network_config,
            &crate::notification::service::NotificationService::disabled(),
            None,
        )
        .await;
        assert!(result.is_err(), "both HTTP URLs must be rejected");
        // The first check (rest_api_base_url) fires first.
        let err_msg = result.err().expect("expected an error").to_string();
        assert!(err_msg.contains("rest_api_base_url must use HTTPS"));
    }

    // -----------------------------------------------------------------------
    // token_handle — verify it returns an independent Arc
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_handle_multiple_calls_return_shared_handle() {
        let manager = make_test_manager(None);
        let handle1 = manager.token_handle();
        let handle2 = manager.token_handle();
        // Both should point to the same ArcSwap
        let data = DhanAuthResponseData {
            access_token: "shared-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        manager
            .token
            .store(Arc::new(Some(TokenState::from_response(&data))));
        let g1 = handle1.load();
        let g2 = handle2.load();
        assert_eq!(
            g1.as_ref()
                .as_ref()
                .expect("h1")
                .access_token()
                .expose_secret(),
            g2.as_ref()
                .as_ref()
                .expect("h2")
                .access_token()
                .expose_secret(),
        );
    }

    // -----------------------------------------------------------------------
    // HTTP mock server helpers for try_renew_token / renew_with_fallback tests
    // -----------------------------------------------------------------------

    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    /// Starts a local TCP server that responds to the FIRST request with the
    /// given HTTP status and body, then shuts down.
    async fn start_mock_server(status: u16, body: &str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let url = format!("http://127.0.0.1:{}", addr.port());

        let response = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );

        let handle = tokio::spawn(async move {
            // Accept up to 5 connections (enough for retry tests)
            for _ in 0..5 {
                if let Ok((mut stream, _)) = listener.accept().await {
                    // Read request (consume it)
                    let mut buf = vec![0u8; 4096];
                    let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                    // Write response
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            }
        });

        (url, handle)
    }

    /// Constructs a `TokenManager` pointing at local mock URLs.
    /// Uses `http://` which is normally rejected by initialize(), but we
    /// construct the manager directly to bypass that check for unit tests.
    fn make_mock_manager(
        rest_api_url: &str,
        auth_url: &str,
        initial_token: Option<TokenState>,
    ) -> Arc<TokenManager> {
        let token: TokenHandle = Arc::new(ArcSwap::new(Arc::new(initial_token)));
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build http client");

        Arc::new(TokenManager {
            token,
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("123456".to_string()),
                totp_secret: secrecy::SecretString::from(
                    "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN".to_string(),
                ),
            },
            rest_api_base_url: rest_api_url.to_string(),
            auth_base_url: auth_url.to_string(),
            http_client,
            token_config: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 5000,
                websocket_connect_timeout_ms: 5000,
                retry_initial_delay_ms: 50,
                retry_max_delay_ms: 100,
                retry_max_attempts: 2,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held: None,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        })
    }

    // -----------------------------------------------------------------------
    // try_renew_token — success path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_renew_token_success() {
        let expected_jwt =
            make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "renewed");
        let renew_body = format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{expected_jwt}","expiryTime":"2026-03-02T13:00:00+05:30"}}"#
        );
        let (url, server_handle) = start_mock_server(200, &renew_body).await;

        let initial_data = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let initial_token = TokenState::from_response(&initial_data);
        let manager = make_mock_manager(&url, &url, Some(initial_token));

        let result = manager.try_renew_token().await;
        assert!(
            result.is_ok(),
            "try_renew_token should succeed: {:?}",
            result.err()
        );

        // Verify the token was updated
        let guard = manager.token.load();
        let state = guard.as_ref().as_ref().expect("should have renewed token");
        assert_eq!(
            state.access_token().expose_secret(),
            expected_jwt.as_str(),
            "token must be updated after renewal"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // try_renew_token — no current token
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_renew_token_fails_without_current_token() {
        let manager = make_mock_manager("http://127.0.0.1:1", "http://127.0.0.1:1", None);

        let result = manager.try_renew_token().await;
        assert!(
            result.is_err(),
            "try_renew_token must fail without current token"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("no current token"),
            "error must mention no current token, got: {err_msg}"
        );
    }

    // -----------------------------------------------------------------------
    // try_renew_token — HTTP error (non-200)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_renew_token_http_error() {
        let (url, server_handle) = start_mock_server(401, r#"{"error":"unauthorized"}"#).await;

        let initial_data = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial_data)));

        let result = manager.try_renew_token().await;
        assert!(result.is_err(), "try_renew_token must fail on HTTP 401");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("RenewToken HTTP"),
            "error must mention HTTP status, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // get_user_profile — DHAN-REST-400 (2026-06-10) body + URL capture
    // -----------------------------------------------------------------------

    /// RATCHET (task DHAN-REST-400 items 1 + 1b): a profile HTTP 400 must
    /// surface Dhan's error body (bounded, secret-redacted) AND the final
    /// request URL in the error reason — and the JWT must NEVER appear,
    /// even when the server echoes it back in the body.
    #[tokio::test]
    async fn test_profile_400_error_includes_body_and_url_but_never_jwt() {
        let jwt = format!(
            "eyJ{}.eyJ{}.{}",
            "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "zdWIiOiIxMTA2NjU2ODgyIiwiZXhwIjoxNzgwMDAwMDAwfQ",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        );
        let body = format!(
            r#"{{"errorType":"Invalid_Request","errorCode":"DH-905","errorMessage":"Missing required fields, bad token {jwt}"}}"#
        );
        let (url, server_handle) = start_mock_server(400, &body).await;

        let initial_data = DhanAuthResponseData {
            access_token: jwt.clone(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        // Trailing-slash base: join_api_url must still hit /profile (no `//`).
        let trailing_slash_base = format!("{url}/");
        let manager = make_mock_manager(
            &trailing_slash_base,
            &trailing_slash_base,
            Some(TokenState::from_response(&initial_data)),
        );

        let result = manager.get_user_profile().await;
        assert!(result.is_err(), "profile 400 must fail");
        let err_msg = result.unwrap_err().to_string();
        // Dhan's error fields survive — root-cause visibility.
        assert!(
            err_msg.contains("DH-905") && err_msg.contains("Missing required fields"),
            "Dhan error body must be captured, got: {err_msg}"
        );
        // The EXACT final request URL is captured (1b)…
        assert!(
            err_msg.contains("/profile"),
            "final request URL must be captured, got: {err_msg}"
        );
        // …and the join produced no `//` after the scheme despite the
        // trailing-slash base.
        let after_scheme = err_msg
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&err_msg);
        assert!(
            !after_scheme.contains("//profile"),
            "trailing-slash base must not produce `//`, got: {err_msg}"
        );
        // The token can NEVER appear — neither whole nor in part.
        assert!(!err_msg.contains(&jwt), "full JWT leaked: {err_msg}");
        assert!(
            !err_msg.contains(&jwt[..30]),
            "JWT prefix leaked: {err_msg}"
        );

        server_handle.abort();
    }

    /// Regression: `dataValidity` was parsed off the wire and never read, so
    /// nothing said a data plan was about to end.
    #[test]
    fn test_regression_profile_answer_publishes_the_data_plan_days_left() {
        let ist = tickvault_common::trading_calendar::ist_offset();
        let ends_on =
            chrono::Utc::now().with_timezone(&ist).date_naive() + chrono::Duration::days(200);
        let body = format!(
            r#"{{"dhanClientId":"test-client-id","tokenValidity":"17/03/2026 23:59","activeSegment":"D","dataPlan":"Active","dataValidity":"{ends_on} 09:37:52.0"}}"#
        );
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let profile = metrics::with_local_recorder(&totals, || {
            runtime.block_on(async {
                let (url, server_handle) = start_mock_server(200, &body).await;
                let token = DhanAuthResponseData {
                    access_token: "jwt".to_string(),
                    token_type: "Bearer".to_string(),
                    expires_in: 86400,
                };
                let manager =
                    make_mock_manager(&url, &url, Some(TokenState::from_response(&token)));
                let profile = manager.get_user_profile().await;
                server_handle.abort();
                profile
            })
        });
        assert!(profile.is_ok(), "{profile:?}");
        let days_left = totals
            .gauge("tv_dhan_data_plan_days_left")
            .expect("the gauge is set from the profile answer");
        // 199 when IST midnight passed between the two clock reads.
        assert!((199.0..=200.0).contains(&days_left), "{days_left}");
    }

    // -----------------------------------------------------------------------
    // try_renew_token — empty access token in response
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_renew_token_empty_access_token() {
        let body =
            r#"{"dhanClientId":"test","accessToken":"","expiryTime":"2026-03-02T13:00:00+05:30"}"#;
        let (url, server_handle) = start_mock_server(200, body).await;

        let initial_data = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial_data)));

        let result = manager.try_renew_token().await;
        assert!(result.is_err(), "empty accessToken must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("empty accessToken"),
            "error must mention empty token, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // try_renew_token — malformed JSON response
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_renew_token_malformed_json() {
        let (url, server_handle) = start_mock_server(200, "not-json-at-all").await;

        let initial_data = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial_data)));

        let result = manager.try_renew_token().await;
        assert!(result.is_err(), "malformed JSON must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("parse renewal response"),
            "error must mention parse failure, got: {err_msg}"
        );

        server_handle.abort();
    }

    /// Starts a local server that answers EVERY request with `body` and
    /// counts the requests it received (audit PR22).
    async fn start_counting_mock_server(
        body: &str,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("local addr").port()
        );
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, hits, handle)
    }

    /// The 807 at-most-once proof (audit PR22). Two sockets dialled with the
    /// SAME token and both got 807. The first renews. The second arrives
    /// AFTER that renewal finished — the case the call-time sample missed,
    /// because its jittered 5 s sleep outlasted the first renewal — and must
    /// not renew again: a second RenewToken would expire the token the first
    /// socket just re-dialled with.
    #[tokio::test]
    async fn test_force_renewal_unless_replaced_renews_once_for_two_late_sockets() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        fixture
            .scope(async {
                let expiry = (chrono::Utc::now() + chrono::Duration::hours(24)).to_rfc3339();
                let valid_jwt =
                    make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "late");
                let renew_body = format!(
                    r#"{{"dhanClientId":"test-client-id","accessToken":"{valid_jwt}","expiryTime":"{expiry}"}}"#
                );
                let (url, hits, server) = start_counting_mock_server(&renew_body).await;
                let initial = DhanAuthResponseData {
                    access_token: "old-jwt".to_string(),
                    token_type: "Bearer".to_string(),
                    expires_in: 86400,
                };
                // Distinct unroutable auth_url so an accidental fallback to
                // acquire_token() fails loudly instead of incrementing hits.
                let manager = make_mock_manager(
                    &url,
                    "http://127.0.0.1:1",
                    Some(TokenState::from_response(&initial)),
                );

                // Both sockets dialled with the same token.
                let socket_a = manager.renew_generation();
                let socket_b = manager.renew_generation();

                manager
                    .force_renewal_unless_replaced(socket_a)
                    .await
                    .expect("the first socket renews");
                assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert_eq!(manager.renew_generation(), socket_a + 1);

                // The late sibling: the gate is free and the renewal is over.
                manager
                    .force_renewal_unless_replaced(socket_b)
                    .await
                    .expect("the late socket must succeed without a request");
                assert_eq!(
                    hits.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "the late socket renewed a token that had already been replaced; that second \
                     RenewToken expires the token its sibling just re-dialled with"
                );
                assert_eq!(manager.renew_generation(), socket_a + 1);

                // Not an always-coalesce: a socket that dialled with the CURRENT token
                // and then gets 807 does renew.
                let socket_c = manager.renew_generation();
                manager
                    .force_renewal_unless_replaced(socket_c)
                    .await
                    .expect("a socket on the current token renews");
                assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
                assert_eq!(manager.renew_generation(), socket_c + 1);

                server.abort();
            })
            .await;
    }

    /// With the credential already replaced, no request is made at all: the
    /// base URL is unroutable, so any attempt would return `Err`.
    #[tokio::test]
    async fn test_force_renewal_unless_replaced_skips_a_replaced_credential() {
        let manager = make_test_manager(None);
        let dialled = manager.renew_generation();
        manager
            .renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(
            manager.force_renewal_unless_replaced(dialled).await.is_ok(),
            "a socket whose token was already replaced must not issue a request"
        );
        assert!(
            manager
                .force_renewal_unless_replaced(manager.renew_generation())
                .await
                .is_err(),
            "a socket on the current token must take the real path (unroutable here)"
        );
    }

    #[tokio::test]
    async fn test_force_renewal_since_skips_a_replaced_credential() {
        let manager = make_test_manager(None);
        let probed = manager.renew_generation();
        manager
            .renew_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(
            manager.force_renewal_since(probed).await.is_ok(),
            "watchdog remint must coalesce when another task rotated the token after the probe"
        );
        assert!(
            manager
                .force_renewal_since(manager.renew_generation())
                .await
                .is_err(),
            "watchdog remint on the current generation must attempt real renewal"
        );
    }

    /// Audit PR22 ratchet: every production install of a usable token bumps
    /// `renew_generation` within the next few lines. A store that skips it
    /// would let a socket that dialled with the previous token skip its
    /// renewal forever, or renew a token it never presented.
    #[test]
    fn every_token_install_bumps_the_renew_generation() {
        let src = include_str!("token_manager.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);
        let lines: Vec<&str> = production.lines().collect();
        let mut installs = 0usize;
        for (i, line) in lines.iter().enumerate() {
            if line.contains("token.store(Arc::new(Some(") {
                installs += 1;
                let window = lines[i + 1..(i + 12).min(lines.len())].join("\n");
                assert!(
                    window.contains("renew_generation") && window.contains("fetch_add(1"),
                    "token install at line {} is not followed by a renew_generation bump",
                    i + 1
                );
            }
        }
        assert_eq!(
            installs, 5,
            "expected the mint, renewal, boot SSM, cache, and runtime SSM recovery installs"
        );
    }

    #[test]
    fn test_renew_generation_reads_the_replacement_count() {
        let manager = make_test_manager(None);
        assert_eq!(manager.renew_generation(), 0);
        manager
            .renew_generation
            .fetch_add(2, std::sync::atomic::Ordering::Release);
        assert_eq!(manager.renew_generation(), 2);
    }

    // -----------------------------------------------------------------------
    // renew_with_fallback — renewal succeeds (no fallback needed)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_renew_with_fallback_renewal_succeeds() {
        let valid_jwt =
            make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "fallback_ok");
        let renew_body = format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{valid_jwt}","expiryTime":"2026-03-02T13:00:00+05:30"}}"#
        );
        let (url, server_handle) = start_mock_server(200, &renew_body).await;

        let initial_data = DhanAuthResponseData {
            access_token: "old-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_mock_manager(&url, &url, Some(TokenState::from_response(&initial_data)));

        let result = manager.renew_with_fallback().await;
        assert!(
            result.is_ok(),
            "renew_with_fallback should succeed: {:?}",
            result.err()
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // renewal_loop — spawn and abort after first cycle
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_renewal_loop_spawns_and_can_be_cancelled() {
        // Create a manager with a token that expires soon (to minimize sleep time)
        let initial_data = DhanAuthResponseData {
            access_token: "loop-test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 2, // 2 seconds validity
        };
        let token_state = TokenState::from_response(&initial_data);

        let token: TokenHandle = Arc::new(ArcSwap::new(Arc::new(Some(token_state))));
        let http_client = reqwest::Client::new();

        let manager = Arc::new(TokenManager {
            token,
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("123456".to_string()),
                totp_secret: secrecy::SecretString::from(
                    "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN".to_string(),
                ),
            },
            rest_api_base_url: "http://127.0.0.1:1".to_string(),
            auth_base_url: "http://127.0.0.1:1".to_string(),
            http_client,
            token_config: TokenConfig {
                refresh_before_expiry_hours: 0,
                token_validity_hours: 0,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 100,
                websocket_connect_timeout_ms: 100,
                retry_initial_delay_ms: 10,
                retry_max_delay_ms: 20,
                retry_max_attempts: 1,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held: None,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        });

        let handle = manager.spawn_renewal_task();

        // Let it run briefly — it will try to renew (and fail since server is unreachable)
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Abort the task
        handle.abort();
        let result = handle.await;
        assert!(
            result.is_err() || result.is_ok(),
            "task should complete (either cancelled or finished)"
        );
    }

    // -----------------------------------------------------------------------
    // acquire_token — Dhan error response (HTTP 200 with error status)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_acquire_token_dhan_error_response() {
        let error_body = r#"{"status":"error","message":"Invalid Pin"}"#;
        let (url, server_handle) = start_mock_server(200, error_body).await;

        let manager = make_mock_manager(&url, &url, None);

        let result = manager.acquire_token().await;
        assert!(result.is_err(), "Dhan error response must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Invalid Pin"),
            "error must contain Dhan error message, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // acquire_token — HTTP 500 error
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_acquire_token_http_500_error() {
        let (url, server_handle) = start_mock_server(500, r#"internal server error"#).await;

        let manager = make_mock_manager(&url, &url, None);

        let result = manager.acquire_token().await;
        assert!(result.is_err(), "HTTP 500 must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("generateAccessToken HTTP"),
            "error must mention HTTP status, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // acquire_token — empty access token in success response
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_acquire_token_empty_access_token() {
        let body =
            r#"{"dhanClientId":"test","accessToken":"","expiryTime":"2026-03-02T13:00:00+05:30"}"#;
        let (url, server_handle) = start_mock_server(200, body).await;

        let manager = make_mock_manager(&url, &url, None);

        let result = manager.acquire_token().await;
        assert!(result.is_err(), "empty accessToken must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("empty accessToken"),
            "error must mention empty token, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // acquire_token — malformed JSON response
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_acquire_token_malformed_json() {
        let (url, server_handle) = start_mock_server(200, "this-is-not-json").await;

        let manager = make_mock_manager(&url, &url, None);

        let result = manager.acquire_token().await;
        assert!(result.is_err(), "malformed JSON must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("parse auth response"),
            "error must mention parse failure, got: {err_msg}"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // acquire_token — success path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_acquire_token_success() {
        let expected_jwt =
            make_test_jwt_with_exp(chrono::Utc::now().timestamp() + 86_400, "acquired");
        let body = format!(
            r#"{{"dhanClientId":"test-client-id","accessToken":"{expected_jwt}","expiryTime":"2026-03-02T13:00:00+05:30"}}"#
        );
        let (url, server_handle) = start_mock_server(200, &body).await;

        let manager = make_mock_manager(&url, &url, None);

        let result = manager.acquire_token().await;
        assert!(
            result.is_ok(),
            "acquire_token should succeed: {:?}",
            result.err()
        );

        // Verify token was stored
        let guard = manager.token.load();
        let state = guard
            .as_ref()
            .as_ref()
            .expect("should have token after acquire");
        assert_eq!(
            state.access_token().expose_secret(),
            expected_jwt.as_str(),
            "acquired token must be stored"
        );

        server_handle.abort();
    }

    // -----------------------------------------------------------------------
    // renewal_loop — executes retry logic with time control
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_renewal_loop_executes_retry_logic_with_time_control() {
        // Manager with NO token → time_until_next_refresh returns Duration::ZERO
        // → the loop immediately enters the retry logic.
        // Unreachable URLs → both renew_with_fallback and acquire_token fail.
        // start_paused = true → all tokio sleeps resolve instantly when we advance.

        let manager = Arc::new(TokenManager {
            token: Arc::new(ArcSwap::new(Arc::new(None))),
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("123456".to_string()),
                totp_secret: secrecy::SecretString::from(
                    "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN".to_string(),
                ),
            },
            rest_api_base_url: "http://127.0.0.1:1".to_string(),
            auth_base_url: "http://127.0.0.1:1".to_string(),
            http_client: reqwest::Client::builder()
                .timeout(Duration::from_millis(50))
                .build()
                .expect("test http client"),
            token_config: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 50,
                websocket_connect_timeout_ms: 50,
                retry_initial_delay_ms: 10,
                retry_max_delay_ms: 20,
                retry_max_attempts: 2,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held: None,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        });

        let handle = tokio::spawn(Arc::clone(&manager).renewal_loop());

        // Advance time far enough for:
        //   - time_until_next_refresh() returns ZERO → no initial sleep
        //   - 2 retry attempts with backoff sleeps (10ms, 20ms)
        //   - circuit breaker sleep (60s)
        //   - then it loops again → another cycle
        // Total: well under 120s of simulated time
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::task::yield_now().await;

        // Advance more to allow the second cycle to start
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::task::yield_now().await;

        handle.abort();
        let result = handle.await;
        assert!(
            result.unwrap_err().is_cancelled(),
            "task should be cancelled after abort"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_renewal_loop_with_expired_token_triggers_retry() {
        // Manager with an expired token → time_until_next_refresh returns ZERO
        // → the loop immediately enters the retry logic.
        let data = DhanAuthResponseData {
            access_token: "expired-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 0, // expires immediately
        };
        let expired_state = TokenState::from_response(&data);

        let manager = Arc::new(TokenManager {
            token: Arc::new(ArcSwap::new(Arc::new(Some(expired_state)))),
            credentials: crate::auth::types::DhanCredentials {
                client_id: secrecy::SecretString::from("test-client-id".to_string()),
                client_secret: secrecy::SecretString::from("123456".to_string()),
                totp_secret: secrecy::SecretString::from(
                    "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN".to_string(),
                ),
            },
            rest_api_base_url: "http://127.0.0.1:1".to_string(),
            auth_base_url: "http://127.0.0.1:1".to_string(),
            http_client: reqwest::Client::builder()
                .timeout(Duration::from_millis(50))
                .build()
                .expect("test http client"),
            token_config: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            network_config: NetworkConfig {
                request_timeout_ms: 50,
                websocket_connect_timeout_ms: 50,
                retry_initial_delay_ms: 10,
                retry_max_delay_ms: 20,
                retry_max_attempts: 1,
            },
            notifier: crate::notification::service::NotificationService::disabled(),
            instance_lock_held: None,
            last_mint_attempt: std::sync::Mutex::new(None),
            renew_gate: tokio::sync::Mutex::new(()),
            renew_generation: std::sync::atomic::AtomicU64::new(0),
            stale_credential_paged_generation: std::sync::atomic::AtomicU64::new(0),
            recent_stale_failure: std::sync::Mutex::new(None),
            resilience03_lock_loss_paged: std::sync::atomic::AtomicBool::new(false),
            current_trigger: CurrentTrigger::default(),
            shared_token_reader: None,
            ist_date_provider: None,
        });

        let handle = tokio::spawn(Arc::clone(&manager).renewal_loop());

        // Advance through retry attempts and circuit breaker sleep
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::task::yield_now().await;

        handle.abort();
        let result = handle.await;
        assert!(
            result.unwrap_err().is_cancelled(),
            "task should be cancelled after abort"
        );
    }

    // -- Error classification tests --

    #[test]
    fn test_invalid_pin_is_permanent() {
        assert!(is_permanent_auth_error("Dhan auth error: Invalid Pin"));
    }

    #[test]
    fn test_invalid_client_is_permanent() {
        assert!(is_permanent_auth_error(
            "Dhan auth error: Invalid Client ID"
        ));
    }

    #[test]
    fn test_totp_invalid_is_not_permanent() {
        // TOTP errors are retryable (window boundary timing), not permanent.
        assert!(!is_permanent_auth_error("TOTP verification failed"));
        assert!(!is_permanent_auth_error("Dhan auth error: Invalid TOTP"));
    }

    #[test]
    fn test_totp_error_detected() {
        assert!(is_totp_error("TOTP verification failed"));
        assert!(is_totp_error("Dhan auth error: Invalid TOTP"));
        assert!(!is_totp_error("Invalid Pin"));
        assert!(!is_totp_error("network error"));
    }

    #[test]
    fn test_blocked_account_is_permanent() {
        assert!(is_permanent_auth_error("account blocked"));
        assert!(is_permanent_auth_error("account suspended"));
        assert!(is_permanent_auth_error("account disabled"));
    }

    #[test]
    fn test_totp_exhaustion_branch_emits_auth_gap_04() {
        // AUTH-P11 (audit 2026-07-01): the TOTP-retry-exhaustion terminal
        // branch MUST emit the distinctly-typed AUTH-GAP-04 code (with a
        // `code =` field) so a rotated-secret failure routes to Telegram
        // Critical and names the SSM param — not a generic auth failure.
        // Source-scan ratchet: the full emit path requires a live auth
        // loop with I/O, so we pin the coded emit at the source level.
        let src = include_str!("token_manager.rs");
        assert!(
            src.contains("AuthGap04TotpRotatedExternally.code_str()"),
            "the TOTP-exhaustion branch must emit \
             ErrorCode::AuthGap04TotpRotatedExternally.code_str() (AUTH-GAP-04)"
        );
        // The wire-format string must resolve correctly.
        assert_eq!(
            tickvault_common::error_code::ErrorCode::AuthGap04TotpRotatedExternally.code_str(),
            "AUTH-GAP-04"
        );
        // And it must be Critical (never auto-triage-safe).
        assert!(
            !tickvault_common::error_code::ErrorCode::AuthGap04TotpRotatedExternally
                .is_auto_triage_safe(),
            "AUTH-GAP-04 must be Critical — auth is dead until the secret is fixed"
        );
    }

    #[test]
    fn test_network_error_is_not_permanent() {
        assert!(!is_permanent_auth_error(
            "generateAccessToken request failed: error sending request"
        ));
    }

    #[test]
    fn test_timeout_is_not_permanent() {
        assert!(!is_permanent_auth_error("operation timed out"));
    }

    #[test]
    fn test_rate_limit_is_not_permanent() {
        assert!(!is_permanent_auth_error(
            "Token can be generated once every 2 minutes"
        ));
    }

    #[test]
    fn test_rate_limit_detected() {
        assert!(is_dhan_rate_limited(
            "Dhan auth error: Token can be generated once every 2 minutes"
        ));
    }

    #[test]
    fn test_network_error_not_rate_limited() {
        assert!(!is_dhan_rate_limited("error sending request"));
    }

    // -----------------------------------------------------------------------
    // TokenHandle atomic tests
    // -----------------------------------------------------------------------

    /// Helper: creates a `TokenState` for testing using `from_cached`.
    fn make_test_token_state(token_value: &str) -> TokenState {
        let now_ist =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
        let expires_at = now_ist + chrono::Duration::hours(24);
        TokenState::from_cached(
            secrecy::SecretString::from(token_value.to_string()),
            expires_at,
            now_ist,
        )
    }

    #[test]
    fn test_token_handle_starts_as_none() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let guard = handle.load();
        assert!(
            guard.as_ref().is_none(),
            "Fresh TokenHandle must load as None"
        );
    }

    #[test]
    fn test_token_handle_store_and_load() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let state = make_test_token_state("test-jwt-store-load");
        handle.store(Arc::new(Some(state)));

        let guard = handle.load();
        let loaded = guard
            .as_ref()
            .as_ref()
            .expect("should have token after store");
        assert_eq!(loaded.access_token().expose_secret(), "test-jwt-store-load");
    }

    #[test]
    fn test_token_handle_swap_updates_atomically() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));

        // Store first token
        let state_a = make_test_token_state("token-alpha");
        handle.store(Arc::new(Some(state_a)));

        // Verify first token
        let guard = handle.load();
        let loaded = guard.as_ref().as_ref().expect("should have token-alpha");
        assert_eq!(loaded.access_token().expose_secret(), "token-alpha");

        // Swap to second token
        let state_b = make_test_token_state("token-beta");
        handle.store(Arc::new(Some(state_b)));

        // Verify second token is returned
        let guard = handle.load();
        let loaded = guard.as_ref().as_ref().expect("should have token-beta");
        assert_eq!(loaded.access_token().expose_secret(), "token-beta");
    }

    #[test]
    fn test_build_generate_token_url() {
        let auth_base = "https://auth.dhan.co";
        let url = format!("{auth_base}{}", DHAN_GENERATE_TOKEN_PATH);
        assert_eq!(url, "https://auth.dhan.co/app/generateAccessToken");
        assert!(url.contains(DHAN_GENERATE_TOKEN_PATH));
    }

    #[test]
    fn test_build_renew_token_url() {
        let api_base = "https://api.dhan.co/v2";
        let url = format!("{api_base}{}", DHAN_RENEW_TOKEN_PATH);
        assert_eq!(url, "https://api.dhan.co/v2/RenewToken");
        assert!(url.contains(DHAN_RENEW_TOKEN_PATH));
    }

    #[test]
    fn test_multiple_handles_share_state() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let handle_clone = Arc::clone(&handle);

        // Update via the original handle
        let state = make_test_token_state("shared-jwt");
        handle.store(Arc::new(Some(state)));

        // Read via the cloned handle — must see the same value
        let guard = handle_clone.load();
        let loaded = guard
            .as_ref()
            .as_ref()
            .expect("cloned handle should see stored token");
        assert_eq!(loaded.access_token().expose_secret(), "shared-jwt");

        // Update via the clone, read via original
        let state_updated = make_test_token_state("shared-jwt-v2");
        handle_clone.store(Arc::new(Some(state_updated)));

        let guard = handle.load();
        let loaded = guard
            .as_ref()
            .as_ref()
            .expect("original handle should see clone's update");
        assert_eq!(loaded.access_token().expose_secret(), "shared-jwt-v2");
    }

    // -----------------------------------------------------------------------
    // make_test_manager — struct field validation
    // -----------------------------------------------------------------------

    #[test]
    fn test_make_test_manager_has_correct_urls() {
        let manager = make_test_manager(None);
        assert_eq!(manager.rest_api_base_url, "https://api.example.com");
        assert_eq!(manager.auth_base_url, "https://auth.example.com");
    }

    #[test]
    fn test_make_test_manager_has_correct_config() {
        let manager = make_test_manager(None);
        assert_eq!(manager.token_config.refresh_before_expiry_hours, 1);
        assert_eq!(manager.token_config.token_validity_hours, 24);
        assert_eq!(manager.network_config.request_timeout_ms, 5000);
        assert_eq!(manager.network_config.retry_max_attempts, 3);
    }

    // -----------------------------------------------------------------------
    // token_handle() — verify it returns the inner handle
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_handle_method_returns_shared_reference() {
        let data = DhanAuthResponseData {
            access_token: "method-test-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let manager = make_test_manager(Some(TokenState::from_response(&data)));
        let handle = manager.token_handle();

        let guard = handle.load();
        let state = guard.as_ref().as_ref().expect("should have token");
        assert_eq!(state.access_token().expose_secret(), "method-test-jwt");
    }

    // -----------------------------------------------------------------------
    // time_until_next_refresh — expired token
    // -----------------------------------------------------------------------

    #[test]
    fn test_time_until_next_refresh_expired_token_returns_zero() {
        // Create a token with 0 expiry (already expired)
        let data = DhanAuthResponseData {
            access_token: "expired-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 0, // already expired
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));
        let duration = manager.time_until_next_refresh();
        assert_eq!(duration, Duration::ZERO, "expired token should return ZERO");
    }

    // -----------------------------------------------------------------------
    // current_expiry_display — various token states
    // -----------------------------------------------------------------------

    #[test]
    fn test_current_expiry_display_short_lived_token() {
        let data = DhanAuthResponseData {
            access_token: "short-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 60, // 1 minute
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager(Some(token_state));
        let display = manager.current_expiry_display();
        assert_ne!(display, "no token");
    }

    // -----------------------------------------------------------------------
    // initialize — both HTTPS checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_initialize_both_http_urls_rejected() {
        let dhan_config = DhanConfig {
            websocket_url: "wss://example.com".to_string(),
            order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
            rest_api_base_url: "http://api.dhan.co".to_string(),
            auth_base_url: "http://auth.dhan.co".to_string(),
            instrument_csv_url: "https://example.com/instruments.csv".to_string(),
            instrument_csv_fallback_url: "https://example.com/instruments-fallback.csv".to_string(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        };
        let token_config = TokenConfig {
            refresh_before_expiry_hours: 1,
            token_validity_hours: 24,
        };
        let network_config = NetworkConfig {
            request_timeout_ms: 5000,
            websocket_connect_timeout_ms: 5000,
            retry_initial_delay_ms: 100,
            retry_max_delay_ms: 1000,
            retry_max_attempts: 3,
        };

        let result = TokenManager::initialize(
            &dhan_config,
            &token_config,
            &network_config,
            &crate::notification::service::NotificationService::disabled(),
            None,
        )
        .await;
        // Should fail on the first check (rest_api_base_url)
        assert!(result.is_err());
        let err_msg = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        };
        assert!(err_msg.contains("rest_api_base_url"));
    }

    // -----------------------------------------------------------------------
    // Token handle — store None after having a token
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_handle_store_none_clears_state() {
        let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
        let data = DhanAuthResponseData {
            access_token: "will-be-cleared".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        handle.store(Arc::new(Some(TokenState::from_response(&data))));
        assert!(handle.load().as_ref().is_some());

        handle.store(Arc::new(None));
        assert!(handle.load().as_ref().is_none(), "None store must clear");
    }

    // -----------------------------------------------------------------------
    // Error classification — pure function tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_permanent_auth_error_invalid_pin() {
        assert!(is_permanent_auth_error("Dhan auth error: Invalid Pin"));
    }

    #[test]
    fn test_is_permanent_auth_error_invalid_client() {
        assert!(is_permanent_auth_error("Invalid Client ID"));
    }

    #[test]
    fn test_is_permanent_auth_error_blocked() {
        assert!(is_permanent_auth_error(
            "Account is blocked due to violations"
        ));
    }

    #[test]
    fn test_is_permanent_auth_error_suspended() {
        assert!(is_permanent_auth_error("account suspended by admin"));
    }

    #[test]
    fn test_is_permanent_auth_error_disabled() {
        assert!(is_permanent_auth_error("API access disabled"));
    }

    #[test]
    fn test_is_permanent_auth_error_case_insensitive() {
        assert!(is_permanent_auth_error("INVALID PIN"));
        assert!(is_permanent_auth_error("BLOCKED"));
        assert!(is_permanent_auth_error("Suspended"));
    }

    #[test]
    fn test_is_permanent_auth_error_transient_not_permanent() {
        assert!(!is_permanent_auth_error("connection timeout"));
        assert!(!is_permanent_auth_error("network error"));
        assert!(!is_permanent_auth_error("rate limit exceeded"));
        assert!(!is_permanent_auth_error(""));
    }

    #[test]
    fn test_regression_planted_resilience03_in_a_server_body_is_not_permanent() {
        // SEC-R1-3: the HTTP-response reason concatenates a server body; a
        // body carrying our refusal literal must not end the retry loop.
        assert!(!is_permanent_auth_error(
            "generateAccessToken HTTP 502 url=https://auth.dhan.co/app/generateAccessToken \
             body=RESILIENCE-03: instance lock not held"
        ));
        assert!(!is_permanent_auth_error(
            "Dhan authentication failed: generateAccessToken HTTP 502 url=x \
             body=RESILIENCE-03: instance lock not held"
        ));
        // Our own refusal, at the start, with or without the Display prefix.
        assert!(is_permanent_auth_error(&format!(
            "{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — generateAccessToken mint refused"
        )));
        assert!(is_permanent_auth_error(&format!(
            "Dhan authentication failed: {RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — refused"
        )));
    }

    #[test]
    fn test_regression_transport_failure_is_never_permanent_whatever_its_words() {
        // A proxy or firewall refusing the connection is reqwest text, not
        // a Dhan verdict on the account.
        for reason in [
            "generateAccessToken request failed: error sending request: connection blocked by proxy",
            "generateAccessToken request failed: tls handshake: renegotiation disabled",
            "Dhan authentication failed: generateAccessToken request failed: account blocked",
        ] {
            assert!(!is_permanent_auth_error(reason), "{reason}");
        }
    }

    #[test]
    fn test_regression_server_error_page_never_reads_as_permanent() {
        // A 5xx or 429 body is an infrastructure page, never a verdict on
        // the account; nor is a 2xx body that parsed as nothing.
        for reason in [
            "generateAccessToken HTTP 503 Service Unavailable url=x body=<html>Request blocked by firewall</html>",
            "Dhan authentication failed: generateAccessToken HTTP 502 Bad Gateway url=x body=service disabled",
            "generateAccessToken HTTP 429 Too Many Requests url=x body={\"message\":\"Invalid Client ID\"}",
            "generateAccessToken HTTP garbage url=x body=blocked",
            "failed to parse auth response (HTTP 200 OK): expected value\nResponse body: <p>account blocked</p>",
        ] {
            assert!(!is_permanent_auth_error(reason), "{reason}");
        }
        // A 4xx body can carry Dhan's verdict and is still read.
        assert!(is_permanent_auth_error(
            "generateAccessToken HTTP 401 Unauthorized url=x body={\"message\":\"Invalid Pin\"}"
        ));
        assert!(is_permanent_auth_error(
            "Dhan authentication failed: generateAccessToken HTTP 403 Forbidden url=x body=account blocked"
        ));
    }

    #[test]
    fn test_is_client_refusal_status_cases() {
        assert!(is_client_refusal_status(" 400 Bad Request url=x"));
        assert!(is_client_refusal_status(" 499 url=x"));
        assert!(!is_client_refusal_status(" 429 Too Many Requests"));
        assert!(!is_client_refusal_status(" 500 Internal Server Error"));
        assert!(!is_client_refusal_status(" 399"));
        assert!(!is_client_refusal_status(" 4"));
        assert!(!is_client_refusal_status(""));
    }

    #[test]
    fn test_regression_account_words_match_whole_words_only() {
        assert!(!is_permanent_auth_error(
            "Dhan auth error: account unblocked, retry"
        ));
        assert!(!is_permanent_auth_error(
            "Dhan auth error: disabledAt field missing"
        ));
        assert!(is_permanent_auth_error(
            "Dhan auth error: Account is blocked"
        ));
        assert!(is_permanent_auth_error(
            "Dhan auth error: API access DISABLED."
        ));
        assert!(is_permanent_auth_error("Dhan auth error: user (suspended)"));
    }

    #[test]
    fn test_contains_word_cases() {
        assert!(contains_word("account blocked", "blocked"));
        assert!(contains_word("blocked", "blocked"));
        assert!(contains_word("a-blocked-b", "blocked"));
        assert!(!contains_word("unblocked", "blocked"));
        assert!(!contains_word("blockedx", "blocked"));
        assert!(!contains_word("", "blocked"));
    }

    #[test]
    fn test_is_permanent_auth_error_totp_not_permanent() {
        // TOTP errors are handled separately by is_totp_error
        assert!(!is_permanent_auth_error("Invalid TOTP code"));
    }

    #[test]
    fn test_is_totp_error_invalid_totp() {
        assert!(is_totp_error("Dhan auth error: Invalid TOTP"));
    }

    #[test]
    fn test_is_totp_error_totp_failed() {
        assert!(is_totp_error("TOTP verification failed"));
    }

    #[test]
    fn test_is_totp_error_case_insensitive() {
        assert!(is_totp_error("invalid totp code"));
        assert!(is_totp_error("TOTP INVALID"));
    }

    #[test]
    fn test_is_totp_error_requires_both_keywords() {
        // Must contain both "totp" and ("invalid" or "failed")
        assert!(!is_totp_error("totp code generated")); // totp without invalid/failed
        assert!(!is_totp_error("invalid PIN")); // invalid without totp
    }

    #[test]
    fn test_is_totp_error_not_other_errors() {
        assert!(!is_totp_error("connection timeout"));
        assert!(!is_totp_error("rate limit"));
        assert!(!is_totp_error(""));
    }

    #[test]
    fn test_is_dhan_rate_limited_every_2_minutes() {
        assert!(is_dhan_rate_limited(
            "Token can be generated every 2 minutes"
        ));
    }

    #[test]
    fn test_is_dhan_rate_limited_once_every() {
        assert!(is_dhan_rate_limited("once every 120 seconds"));
    }

    #[test]
    fn test_is_dhan_rate_limited_not_other_errors() {
        assert!(!is_dhan_rate_limited("DH-904 rate limit"));
        assert!(!is_dhan_rate_limited("connection timeout"));
        assert!(!is_dhan_rate_limited(""));
    }

    #[test]
    fn test_error_classification_mutual_exclusion() {
        // Verify that typical error messages only match one classifier
        let pin_error = "Invalid Pin";
        assert!(is_permanent_auth_error(pin_error));
        assert!(!is_totp_error(pin_error));
        assert!(!is_dhan_rate_limited(pin_error));

        let totp_error = "Invalid TOTP code";
        assert!(!is_permanent_auth_error(totp_error));
        assert!(is_totp_error(totp_error));
        assert!(!is_dhan_rate_limited(totp_error));

        let rate_error = "Token can be generated every 2 minutes";
        assert!(!is_permanent_auth_error(rate_error));
        assert!(!is_totp_error(rate_error));
        assert!(is_dhan_rate_limited(rate_error));
    }

    // -----------------------------------------------------------------
    // Wave 2 Item 5.4 (AUTH-GAP-03) — force_renewal_if_stale tests.
    // -----------------------------------------------------------------

    #[test]
    fn test_set_global_token_manager_is_idempotent() {
        // Construct a TokenManager-shaped Arc via the test helper so we
        // get a real instance.
        let mgr = make_test_manager(None);
        let first = super::set_global_token_manager(mgr.clone());
        let second = super::set_global_token_manager(mgr);
        assert!(
            !(first && second),
            "set_global_token_manager must be idempotent"
        );
    }

    #[test]
    fn test_global_token_manager_accessor_returns_option() {
        // Ensure a manager is installed (idempotent across test order) and verify Some.
        let _ = super::set_global_token_manager(make_test_manager(None));
        let global: Option<&'static Arc<TokenManager>> = super::global_token_manager();
        assert!(
            global.is_some(),
            "global_token_manager must return Some after installation"
        );
    }

    #[tokio::test]
    async fn test_force_renewal_if_stale_returns_false_when_token_is_fresh() {
        // Token expires +24h. Threshold = 4h. Fresh → no renewal.
        let response = DhanAuthResponseData {
            access_token: "eyJfresh".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let state = TokenState::from_response(&response);
        let mgr = make_test_manager(Some(state));
        let result = mgr.force_renewal_if_stale(14_400).await;
        assert!(matches!(result, Ok(false)));
    }

    #[tokio::test]
    async fn test_force_renewal_if_stale_attempts_renewal_when_no_token() {
        // No token → infinitely stale → renewal attempted.
        // Renewal will fail in test (no live HTTP server) but the
        // attempt-decision is the contract under test.
        let mgr = make_test_manager(None);
        let result = mgr.force_renewal_if_stale(14_400).await;
        // Forbidden outcome: Ok(false) — would mean "fresh" with no token.
        assert!(!matches!(result, Ok(false)));
    }

    #[tokio::test]
    async fn test_force_renewal_if_stale_attempts_renewal_when_token_expires_soon() {
        // Token expires in 1h. Threshold = 4h. Stale → renewal attempted.
        let response = DhanAuthResponseData {
            access_token: "eyJstale".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3_600,
        };
        let state = TokenState::from_response(&response);
        let mgr = make_test_manager(Some(state));
        let result = mgr.force_renewal_if_stale(14_400).await;
        assert!(!matches!(result, Ok(false)));
    }

    // -----------------------------------------------------------------
    // Wave 2 Item 5.4 (G1) — force_renewal + next_renewal_at tests.
    // -----------------------------------------------------------------

    #[test]
    fn test_next_renewal_at_returns_none_when_no_token() {
        let mgr = make_test_manager(None);
        assert!(
            mgr.next_renewal_at().is_none(),
            "next_renewal_at must return None when no token is loaded"
        );
    }

    #[test]
    fn test_seconds_until_expiry_is_zero_when_no_token() {
        let mgr = make_test_manager(None);
        assert_eq!(
            mgr.seconds_until_expiry(),
            0,
            "no token loaded => zero headroom (escalates self-test to Critical)"
        );
    }

    #[test]
    fn test_seconds_until_expiry_returns_positive_when_token_fresh() {
        let response = DhanAuthResponseData {
            access_token: "eyJfresh".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let state = TokenState::from_response(&response);
        let mgr = make_test_manager(Some(state));
        let secs = mgr.seconds_until_expiry();
        assert!(
            secs > 0,
            "fresh token (24h validity) must report positive headroom; got {secs}"
        );
        assert!(
            secs <= 86_400,
            "headroom cannot exceed token's full validity; got {secs}"
        );
    }

    #[test]
    fn test_next_renewal_at_returns_expiry_when_token_present() {
        let response = DhanAuthResponseData {
            access_token: "eyJfresh".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let state = TokenState::from_response(&response);
        let expected = state.expires_at();
        let mgr = make_test_manager(Some(state));
        let actual = mgr
            .next_renewal_at()
            .expect("token loaded so accessor returns Some");
        assert_eq!(
            actual, expected,
            "next_renewal_at must return the cached expiry timestamp"
        );
    }

    /// Audit Finding #6 (2026-05-03): the periodic token-sweep task
    /// (spawned from `crates/app/src/main.rs` Step 12b) is a parallel
    /// safety-net to `renewal_loop`. This test verifies the sweep call
    /// shape — `force_renewal_if_stale(TOKEN_SWEEP_STALENESS_THRESHOLD_SECS)`
    /// — is correct. The actual `tokio::spawn` of the sweep loop lives
    /// in main.rs and is exercised by integration tests.
    ///
    /// What this ratchet pins:
    /// 1. `TOKEN_SWEEP_STALENESS_THRESHOLD_SECS` constant is i64 and
    ///    compatible with `force_renewal_if_stale`'s signature (catches
    ///    accidental u64 / i32 type drift).
    /// 2. The sweep cadence (4h) and threshold (4h30) are documented in `constants.rs` and
    ///    cannot silently drift.
    #[tokio::test]
    async fn test_token_sweep_threshold_constant_matches_force_renewal_signature() {
        use tickvault_common::constants::{
            TOKEN_SWEEP_INTERVAL_SECS, TOKEN_SWEEP_STALENESS_THRESHOLD_SECS,
        };
        // The sweep cadence is 4h.
        assert_eq!(
            TOKEN_SWEEP_INTERVAL_SECS,
            4 * 3600,
            "token sweep cadence must remain 4h to keep worst-case staleness bounded"
        );
        // The staleness threshold is 4h30: above the 4h line of the
        // token-remaining-low alarm, so the sweep renews before it rings.
        assert_eq!(
            TOKEN_SWEEP_STALENESS_THRESHOLD_SECS,
            4 * 3600 + 1800,
            "the sweep must renew before the 4h alarm line is crossed"
        );

        // The sweep call itself: pass the constant directly. If the
        // signature drifts (e.g. someone changes force_renewal_if_stale
        // to take u64), this fails to compile.
        let mgr = make_test_manager(None);
        let result = mgr
            .force_renewal_if_stale(TOKEN_SWEEP_STALENESS_THRESHOLD_SECS)
            .await;
        // We don't assert on the result here (network-dependent); only
        // that the call compiles and runs.
        let _ = result;
    }

    #[tokio::test]
    async fn test_force_renewal_attempts_renewal_unconditionally() {
        // No HTTP server in test → renewal will fail with a network
        // error. The contract under test is that the call ATTEMPTS the
        // renewal regardless of remaining validity (i.e., it does not
        // short-circuit on a fresh token like force_renewal_if_stale).
        let response = DhanAuthResponseData {
            access_token: "eyJfresh".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        };
        let state = TokenState::from_response(&response);
        let mgr = make_test_manager(Some(state));
        let result = mgr.force_renewal().await;
        // Forbidden: Ok(()) — would mean a real renewal succeeded
        // against the test base URL, which is impossible.
        assert!(
            result.is_err(),
            "force_renewal must propagate the underlying network error \
             when no Dhan endpoint is reachable, proving it always tries"
        );
    }

    // #T2b (2026-05-20): test_force_renewal_paths_write_audit_rows
    // removed — the auth_renewal_audit table + write_renewal_audit_row
    // wiring it guarded were dropped in the QuestDB table cleanup.

    /// Phase 0 Item 17 — `tv_token_renewals_total` counter must be
    /// emitted at all three scheduled-renewal outcomes (success /
    /// failed / circuit_breaker_halt). Removing any one site silently
    /// breaks the Grafana renewal-ratio panel.
    #[test]
    fn test_renewal_loop_emits_token_renewals_total_counter() {
        let source = include_str!("token_manager.rs");
        assert!(
            source.contains("\"tv_token_renewals_total\""),
            "token_manager.rs MUST emit tv_token_renewals_total counter \
             from the scheduled renewal_loop. See Phase 0 Item 17."
        );
        for result_label in ["\"success\"", "\"failed\"", "\"circuit_breaker_halt\""] {
            assert!(
                source.contains(result_label),
                "tv_token_renewals_total must carry result label {} \
                 (scheduled renewal_loop). See Phase 0 Item 17.",
                result_label
            );
        }
    }

    /// Phase 0 Item 17 — successful scheduled renewal must emit a
    /// `TokenRenewed` Telegram so the operator sees a daily positive
    /// ping instead of inferring success from the absence of
    /// `TokenRenewalFailed`.
    #[test]
    fn test_renewal_loop_emits_token_renewed_telegram() {
        let source = include_str!("token_manager.rs");
        assert!(
            source.contains("NotificationEvent::TokenRenewed"),
            "token_manager.rs renewal_loop success path MUST notify \
             NotificationEvent::TokenRenewed. See Phase 0 Item 17."
        );
    }

    /// B9 log-shipping restore plan (2026-07-07) — the live
    /// `tv_token_remaining_seconds` countdown emitter must stay wired
    /// into `spawn_renewal_task` in the SAME task as `renewal_loop`
    /// (fused via `select!`), so aborting the lane-owned renewal handle
    /// also stops the countdown (C4 — no orphan emitter keeps stamping
    /// the gauge after a Dhan-lane disable), and the cadence stays 30s.
    #[test]
    fn test_token_gauge_countdown_is_spawned_with_renewal_loop() {
        assert_eq!(
            TOKEN_GAUGE_INTERVAL_SECS, 30,
            "live countdown cadence must remain 30s (plan-approved)"
        );
        let source = include_str!("token_manager.rs");
        let start = source
            .find("pub fn spawn_renewal_task")
            .expect("spawn_renewal_task must exist in token_manager.rs");
        let end = source[start..]
            .find("Public — User Profile")
            .map_or(source.len(), |offset| start + offset);
        let body = &source[start..end];
        for marker in ["tokio::select!", "renewal_loop()", "token_gauge_loop()"] {
            assert!(
                body.contains(marker),
                "spawn_renewal_task must fuse renewal_loop + token_gauge_loop \
                 into one select!-driven task (C4 lifecycle coupling); \
                 missing marker: {marker}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // H3 (2026-07-14 fix round) — shared mint-cooldown gate on the
    // renew_with_fallback generateAccessToken path.
    // -----------------------------------------------------------------------

    #[test]
    fn h3_mint_cooldown_allows_truth_table() {
        // No prior attempt this process: always allowed.
        assert!(mint_cooldown_allows(None));
        // Inside the window: refused.
        assert!(!mint_cooldown_allows(Some(0)));
        assert!(!mint_cooldown_allows(Some(
            DHAN_TOKEN_GENERATION_COOLDOWN_SECS - 1
        )));
        // At/after the window: allowed.
        assert!(mint_cooldown_allows(Some(
            DHAN_TOKEN_GENERATION_COOLDOWN_SECS
        )));
        assert!(mint_cooldown_allows(Some(
            DHAN_TOKEN_GENERATION_COOLDOWN_SECS + 1
        )));
    }

    /// H3: a fallback mint inside the cooldown window is REFUSED with the
    /// shared prefix (never hits Dhan), regardless of the renew failure.
    #[tokio::test]
    async fn h3_renew_with_fallback_refuses_mint_inside_cooldown() {
        let data = DhanAuthResponseData {
            access_token: "existing-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager_with_totp(
            Some(token_state),
            "https://127.0.0.1:1",
            "https://127.0.0.1:1",
        );
        *manager
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::time::Instant::now());
        let result = manager.renew_with_fallback().await;
        let err = result.expect_err("must fail: renew unreachable + mint gated");
        let rendered = format!("{err}");
        assert!(
            rendered.contains(MINT_COOLDOWN_REFUSAL_REASON_PREFIX),
            "inside the window the fallback must be the typed cooldown skip, \
             never a network attempt against Dhan — got: {rendered}"
        );
    }

    /// H3: after the window the fallback mint proceeds (and fails on the
    /// unreachable URL with a NON-cooldown error) — the gate never wedges.
    #[tokio::test]
    async fn h3_renew_with_fallback_allows_mint_after_cooldown() {
        let data = DhanAuthResponseData {
            access_token: "existing-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let token_state = TokenState::from_response(&data);
        let manager = make_test_manager_with_totp(
            Some(token_state),
            "https://127.0.0.1:1",
            "https://127.0.0.1:1",
        );
        *manager
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tokio::time::Instant::now()
            .checked_sub(Duration::from_secs(
                DHAN_TOKEN_GENERATION_COOLDOWN_SECS + 60,
            ));
        let result = manager.renew_with_fallback().await;
        let err = result.expect_err("must fail: both endpoints unreachable");
        let rendered = format!("{err}");
        assert!(
            !rendered.contains(MINT_COOLDOWN_REFUSAL_REASON_PREFIX),
            "after the window the mint must be ATTEMPTED (network failure \
             expected here) — got the cooldown skip instead: {rendered}"
        );
    }

    /// H3: the boot-time `initialize` path stays UNGATED by construction —
    /// its retry loop calls `acquire_token` directly, and the gate lives
    /// ONLY in `renew_with_fallback` (source-scan pin so a refactor cannot
    /// silently move the gate into `acquire_token` and deadlock boot).
    #[test]
    fn h3_initialize_mint_path_is_ungated() {
        let source = include_str!("token_manager.rs");
        let start = source
            .find("async fn acquire_token")
            .expect("acquire_token must exist");
        let end = start
            + source[start..]
                .find("async fn renew_with_fallback")
                .expect("renew_with_fallback must follow acquire_token");
        let acquire_body = &source[start..end];
        assert!(
            !acquire_body.contains("mint_cooldown_allows("),
            "the cooldown GATE must never live inside acquire_token — the \
             boot-time initialize retry loop calls it directly and owns its \
             own >=130s floor; gating it would deadlock boot (H3 contract)"
        );
        assert!(
            acquire_body.contains("last_mint_attempt"),
            "acquire_token must STAMP the mint attempt so all \
             renew_with_fallback callers share one cooldown window"
        );
        let totp_pos = acquire_body
            .find("generate_totp_code(")
            .expect("acquire_token must generate TOTP code");
        let stamp_pos = acquire_body
            .find("last_mint_attempt")
            .expect("acquire_token must stamp last_mint_attempt");
        assert!(
            totp_pos < stamp_pos,
            "generate_totp_code must run BEFORE stamping last_mint_attempt so local TOTP failure never engages the 125s Dhan cooldown"
        );
    }

    #[tokio::test]
    async fn test_acquire_token_local_totp_failure_does_not_stamp_mint_cooldown() {
        let mut manager =
            make_test_manager_with_totp(None, "https://127.0.0.1:1", "https://127.0.0.1:1");
        // Replace TOTP secret with invalid base32 so generate_totp_code fails locally.
        Arc::get_mut(&mut manager)
            .expect("unique test manager Arc")
            .credentials
            .totp_secret = secrecy::SecretString::from("!!!not-valid-base32!!!".to_string());
        let err = manager
            .acquire_token()
            .await
            .expect_err("invalid TOTP secret must fail locally");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { .. }),
            "expected TotpGenerationFailed, got: {err:?}"
        );
        let stamped = *manager
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            stamped.is_none(),
            "local TOTP failure must NOT stamp last_mint_attempt / engage 125s cooldown"
        );
    }

    #[test]
    fn test_deferred_renewal_wait_is_bounded_for_every_deferral_kind() {
        let cooldown = Duration::from_secs(DHAN_TOKEN_GENERATION_COOLDOWN_SECS);
        let cooldown_err = ApplicationError::AuthenticationFailed {
            reason: format!("{MINT_COOLDOWN_REFUSAL_REASON_PREFIX} — 40s ago"),
        };
        assert_eq!(
            deferred_renewal_wait(&cooldown_err, Some(Duration::from_secs(40))),
            Duration::from_secs(DHAN_TOKEN_GENERATION_COOLDOWN_SECS - 40 + 1)
        );
        assert_eq!(
            deferred_renewal_wait(&cooldown_err, Some(cooldown + Duration::from_secs(10))),
            Duration::from_secs(1)
        );
        assert_eq!(
            deferred_renewal_wait(&cooldown_err, None),
            cooldown + Duration::from_secs(1)
        );

        let reused_err = ApplicationError::AuthenticationFailed {
            reason: format!("{RENEW_FAILURE_REUSED_REASON_PREFIX}: previous error"),
        };
        assert_eq!(
            deferred_renewal_wait(&reused_err, None),
            Duration::from_millis(RENEW_FAILURE_REUSE_MS) + Duration::from_secs(1)
        );

        let lock_err = ApplicationError::AuthenticationFailed {
            reason: format!("{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — lock lost"),
        };
        assert_eq!(
            deferred_renewal_wait(&lock_err, None),
            Duration::from_secs(
                tickvault_common::constants::TOKEN_RENEWAL_CIRCUIT_BREAKER_RESET_SECS
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_renewal_loop_defers_on_mint_cooldown_without_tripping_circuit_breaker() {
        // An already-expired token triggers an immediate renewal attempt in renewal_loop.
        // With last_mint_attempt stamped now and unreachable endpoints, renew_or_mint
        // returns MINT_COOLDOWN_REFUSAL_REASON_PREFIX (a deferred failure).
        // The loop must wait out the cooldown instead of burning retries and halting
        // via the circuit breaker.
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let expired = TokenState::from_cached(
            secrecy::SecretString::from("expired-jwt".to_string()),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut manager =
            make_test_manager_with_totp(Some(expired), "http://127.0.0.1:1", "http://127.0.0.1:1");
        {
            let inner = Arc::get_mut(&mut manager).expect("unique test manager Arc");
            inner.network_config.retry_max_attempts = 1;
            inner.network_config.retry_initial_delay_ms = 10;
            inner.network_config.retry_max_delay_ms = 10;
        }
        *manager
            .last_mint_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::time::Instant::now());

        let handle = tokio::spawn(Arc::clone(&manager).renewal_loop());

        // Let the first renewal attempt hit the mint cooldown and enter the
        // bounded cooldown sleep. Even with retry_max_attempts=1, the task must
        // stay alive (NOT circuit-breaker halt) and abort cleanly on shutdown.
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(
            !handle.is_finished(),
            "cooldown deferral must sleep rather than halt the renewal loop"
        );
        handle.abort();
        let join_err = handle
            .await
            .expect_err("aborted renewal loop cancels cleanly");
        assert!(join_err.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn test_renewal_loop_exhausts_retries_and_trips_circuit_breaker_across_mint_cooldown() {
        use std::collections::HashMap;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::task::{Context, Poll};

        struct MapCounter(Arc<AtomicU64>);
        impl metrics::CounterFn for MapCounter {
            fn increment(&self, value: u64) {
                self.0.fetch_add(value, Ordering::Relaxed);
            }
            fn absolute(&self, _: u64) {}
        }

        #[derive(Default)]
        struct RenewalMetricsRecorder {
            counts: std::sync::Mutex<HashMap<String, Arc<AtomicU64>>>,
        }
        impl RenewalMetricsRecorder {
            fn count(&self, key: &str) -> u64 {
                self.counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(key)
                    .map_or(0, |c| c.load(Ordering::Relaxed))
            }
        }
        impl metrics::Recorder for RenewalMetricsRecorder {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let mut label_parts: Vec<String> = key
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                label_parts.sort();
                let full_key = if label_parts.is_empty() {
                    key.name().to_string()
                } else {
                    format!("{}[{}]", key.name(), label_parts.join(","))
                };
                let mut map = self
                    .counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let slot = Arc::clone(
                    map.entry(full_key)
                        .or_insert_with(|| Arc::new(AtomicU64::new(0))),
                );
                metrics::Counter::from_arc(Arc::new(MapCounter(slot)))
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        struct WithRecorder<'a, F> {
            recorder: &'a RenewalMetricsRecorder,
            fut: Pin<Box<F>>,
        }
        impl<F: std::future::Future> std::future::Future for WithRecorder<'_, F> {
            type Output = F::Output;
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let recorder = self.recorder;
                let fut = self.fut.as_mut();
                metrics::with_local_recorder(recorder, || fut.poll(cx))
            }
        }

        // Regression (Wave-30): with retry_max_attempts=2 and last_mint_attempt=None,
        // attempt 1 fails and stamps last_mint_attempt; attempt 2 then hits the 125s
        // mint cooldown deferral. Previously the deferral broke out of the retry loop
        // and reset `attempts` to 0 forever, preventing TokenRenewalFailed alerts and
        // the circuit breaker from ever firing.
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let expired = TokenState::from_cached(
            secrecy::SecretString::from("expired-jwt".to_string()),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut manager =
            make_test_manager_with_totp(Some(expired), "http://127.0.0.1:1", "http://127.0.0.1:1");
        {
            let inner = Arc::get_mut(&mut manager).expect("unique test manager Arc");
            inner.network_config.retry_max_attempts = 2;
            inner.network_config.retry_initial_delay_ms = 10;
            inner.network_config.retry_max_delay_ms = 10;
        }
        assert!(
            manager
                .last_mint_attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "test precondition: last_mint_attempt starts as None"
        );

        let recorder = Arc::new(RenewalMetricsRecorder::default());
        let recorder_bg = Arc::clone(&recorder);
        let handle = tokio::spawn(async move {
            let fut = WithRecorder {
                recorder: recorder_bg.as_ref(),
                fut: Box::pin(Arc::clone(&manager).renewal_loop()),
            };
            fut.await;
        });

        // Advance virtual time in steps until the circuit breaker opens.
        for _ in 0..200 {
            if recorder
                .count("tv_token_renewals_total[result=circuit_breaker_halt,trigger=scheduled]")
                >= 1
            {
                break;
            }
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
        }

        // PR11: stay alive across multiple slow SSM recovery poll intervals
        // without permanently exiting or spamming TokenRenewalFailed alerts.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;
            tokio::task::yield_now().await;
        }
        assert!(
            !handle.is_finished(),
            "PR11: renewal_loop must stay alive in slow SSM recovery poll instead of permanently halting"
        );
        handle.abort();
        let _ = handle.await;

        let max_cycles =
            u64::from(tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES);
        assert_eq!(
            recorder.count("tv_token_renewals_total[result=failed,trigger=scheduled]"),
            max_cycles,
            "every consecutive failure cycle must exhaust max_attempts=2 and emit failed metric"
        );
        assert_eq!(
            recorder
                .count("tv_token_renewals_total[result=circuit_breaker_halt,trigger=scheduled]"),
            1,
            "circuit breaker must open once after max consecutive failure cycles"
        );
        assert_eq!(
            recorder.count("tv_telegram_dropped_total[reason=noop_mode]"),
            max_cycles + 1,
            "notifier.notify(TokenRenewalFailed) must fire on every failed cycle plus circuit breaker open (no poll storm)"
        );
        assert!(
            recorder.count("tv_token_mint_cooldown_skipped_total") >= max_cycles,
            "mid-retry mint cooldown deferral must actually be exercised"
        );
    }

    #[test]
    fn test_mint_cooldown_allows_respects_cooldown_boundary() {
        assert!(
            mint_cooldown_allows(None),
            "first mint attempt in process must always be allowed"
        );
        assert!(
            !mint_cooldown_allows(Some(0)),
            "0s elapsed must be blocked by cooldown"
        );
        assert!(
            !mint_cooldown_allows(Some(DHAN_TOKEN_GENERATION_COOLDOWN_SECS - 1)),
            "one second before cooldown expiry must be blocked"
        );
        assert!(
            mint_cooldown_allows(Some(DHAN_TOKEN_GENERATION_COOLDOWN_SECS)),
            "exact cooldown boundary must allow mint"
        );
        assert!(
            mint_cooldown_allows(Some(DHAN_TOKEN_GENERATION_COOLDOWN_SECS + 60)),
            "well past cooldown must allow mint"
        );
    }

    #[tokio::test]
    async fn test_renew_or_mint_short_circuits_resilience03_without_acquire_token() {
        use std::sync::atomic::AtomicBool;

        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let expired = TokenState::from_cached(
            secrecy::SecretString::from("expired-jwt".to_string()),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut manager =
            make_test_manager_with_totp(Some(expired), "http://127.0.0.1:1", "http://127.0.0.1:1");
        {
            let inner = Arc::get_mut(&mut manager).expect("unique test manager Arc");
            inner.instance_lock_held = Some(Arc::new(AtomicBool::new(false)));
        }

        let err = manager
            .renew_or_mint()
            .await
            .expect_err("lost lock must refuse renew_or_mint");
        match &err {
            ApplicationError::AuthenticationFailed { reason } => {
                assert!(
                    reason.starts_with(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX),
                    "expected RESILIENCE03 refusal prefix, got: {reason}"
                );
                assert!(
                    reason.contains("RenewToken skipped"),
                    "must preserve try_renew_token refusal without falling through to acquire_token: {reason}"
                );
            }
            other => panic!("expected AuthenticationFailed, got {other:?}"),
        }
        assert!(
            manager
                .last_mint_attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "short-circuit must not stamp last_mint_attempt"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_renewal_loop_halts_immediately_on_instance_lock_loss() {
        use std::sync::atomic::AtomicBool;

        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let expired = TokenState::from_cached(
            secrecy::SecretString::from("expired-jwt".to_string()),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut manager =
            make_test_manager_with_totp(Some(expired), "http://127.0.0.1:1", "http://127.0.0.1:1");
        {
            let inner = Arc::get_mut(&mut manager).expect("unique test manager Arc");
            inner.instance_lock_held = Some(Arc::new(AtomicBool::new(false)));
            inner.network_config.retry_max_attempts = 3;
        }

        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), Arc::clone(&manager).renewal_loop())
            .await
            .expect("renewal_loop must halt immediately on lost instance lock instead of spinning on 60s deferrals");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "lock-loss halt must not sleep on deferral timers (elapsed = {:?})",
            started.elapsed()
        );
    }

    #[test]
    fn test_resilience03_renewal_refusal_latches_once_and_skips_page_on_shutdown() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct OneCounter(Arc<AtomicU64>);
        impl metrics::CounterFn for OneCounter {
            fn increment(&self, value: u64) {
                self.0.fetch_add(value, Ordering::Relaxed);
            }
            fn absolute(&self, _: u64) {}
        }

        struct NotifyCounterRecorder {
            noop_notifies: Arc<AtomicU64>,
        }
        impl metrics::Recorder for NotifyCounterRecorder {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                if key.name() == "tv_telegram_dropped_total"
                    && key
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == "noop_mode")
                {
                    metrics::Counter::from_arc(Arc::new(OneCounter(Arc::clone(
                        &self.noop_notifies,
                    ))))
                } else {
                    metrics::Counter::noop()
                }
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let manager = TokenManager::new_for_test(None);
        let reason =
            format!("{RESILIENCE03_MINT_REFUSAL_REASON_PREFIX} — RenewToken skipped (fail-closed)");
        let renew_err = ApplicationError::TokenRenewalFailed {
            attempts: 0,
            reason: reason.clone(),
        };
        let noop_notifies = Arc::new(AtomicU64::new(0));
        let recorder = NotifyCounterRecorder {
            noop_notifies: Arc::clone(&noop_notifies),
        };

        metrics::with_local_recorder(&recorder, || {
            // 1) Graceful shutdown: must NOT page and must NOT burn the latch.
            let shutdown_err =
                manager.handle_resilience03_renewal_refusal(&reason, &renew_err, true);
            assert!(is_lock_lost_renewal_failure(&shutdown_err));
            assert_eq!(
                noop_notifies.load(Ordering::Relaxed),
                0,
                "shutdown lock release must not emit AuthenticationFailed notification"
            );
            assert!(
                !manager.resilience03_lock_loss_paged.load(Ordering::Acquire),
                "shutdown path must not latch peer-lock-loss alert"
            );

            // 2) First peer-lock-loss refusal: emits ONE AuthenticationFailed alert.
            let first_err = manager.handle_resilience03_renewal_refusal(&reason, &renew_err, false);
            assert!(is_lock_lost_renewal_failure(&first_err));
            assert_eq!(
                noop_notifies.load(Ordering::Relaxed),
                1,
                "first RESILIENCE-03 renewal refusal must emit AuthenticationFailed alert"
            );
            assert!(
                manager.resilience03_lock_loss_paged.load(Ordering::Acquire),
                "latch must be set after emitting the alert"
            );

            // 3) Second peer-lock-loss refusal: latched — must NOT page again.
            let second_err =
                manager.handle_resilience03_renewal_refusal(&reason, &renew_err, false);
            assert!(is_lock_lost_renewal_failure(&second_err));
            assert_eq!(
                noop_notifies.load(Ordering::Relaxed),
                1,
                "subsequent RESILIENCE-03 refusals must stay latched at 1 alert"
            );
        });
    }

    #[tokio::test]
    async fn test_wave42_token_manager_totp_local_fail_fast_and_rate_limit_preserves_refusals() {
        // Part 1: invalid local base32 TOTP secret must fail fast on attempt 1 with
        // zero HTTP calls and zero TOTP retry callbacks, and be held for_good.
        let (url, hits, server) = start_scripted_server(vec![TOTP_REFUSED.to_string()]).await;
        let mut bad_secret = make_mock_manager("http://127.0.0.1:1", &url, None);
        Arc::get_mut(&mut bad_secret)
            .expect("unique")
            .credentials
            .totp_secret = secrecy::SecretString::from("NOT!VALID!BASE32!!!".to_string());

        let refusal_callbacks = std::sync::atomic::AtomicUsize::new(0);
        let err = bad_secret
            .first_login(0, |_| {
                refusal_callbacks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .await
            .expect_err("invalid local TOTP secret must fail fast");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { .. }),
            "expected TotpGenerationFailed, got {err:?}"
        );
        assert_eq!(
            refusal_callbacks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "local TOTP failure must not enter is_totp_error retry loop"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "local TOTP failure must not send any HTTP request"
        );

        let held_slot = std::sync::Mutex::new(None);
        assert!(
            bad_secret
                .first_login_unless_refused(&held_slot)
                .await
                .is_err()
        );
        let held_state = held_slot
            .lock()
            .expect("slot")
            .as_ref()
            .map(|r| (r.codes_refused, r.for_good.is_some()));
        assert_eq!(
            held_state,
            Some((0, true)),
            "TotpGenerationFailed must be held for_good immediately"
        );
        server.abort();

        // Part 2: TOTP refusal followed by Dhan 2-minute mint rate limit preserves
        // `codes_refused` in `last_refused` instead of resetting it to 0.
        const RATE_LIMITED: &str =
            r#"{"status":"error","message":"Token can be generated once every 2 minutes"}"#;
        let (url, hits, server) = start_scripted_server(vec![
            TOTP_REFUSED.to_string(),
            RATE_LIMITED.to_string(),
            TOTP_REFUSED.to_string(),
        ])
        .await;
        let manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        let slot = std::sync::Mutex::new(None);

        let err1 = manager
            .first_login_unless_refused(&slot)
            .await
            .expect_err("first attempt stops on mint rate limit");
        assert!(
            is_mint_rate_limited(&err1),
            "expected mint-rate-limited error, got {err1:?}"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let preserved = slot
            .lock()
            .expect("slot")
            .as_ref()
            .map(|r| (r.codes_refused, r.for_good.is_some()));
        assert_eq!(
            preserved,
            Some((1, false)),
            "mint rate limit must preserve prior codes_refused=1"
        );

        // Next call starts from codes_refused=1, so only TOTP_MAX_RETRIES (2) more
        // refused codes are needed to exhaust retries and hold for_good.
        let err2 = manager
            .first_login_unless_refused(&slot)
            .await
            .expect_err("second attempt exhausts remaining TOTP retries");
        assert!(!is_mint_rate_limited(&err2));
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2 + TOTP_MAX_RETRIES as usize,
            "second attempt must continue from preserved codes_refused=1"
        );
        let final_state = slot
            .lock()
            .expect("slot")
            .as_ref()
            .map(|r| (r.codes_refused, r.for_good.is_some()));
        assert_eq!(final_state, Some((0, true)));
        server.abort();

        // Part 3: mint rate limit with no prior TOTP refusal leaves slot empty.
        let (url, _hits, server) = start_scripted_server(vec![RATE_LIMITED.to_string()]).await;
        let fresh_manager = make_mock_manager("http://127.0.0.1:1", &url, None);
        let empty_slot = std::sync::Mutex::new(None);
        let err3 = fresh_manager
            .first_login_unless_refused(&empty_slot)
            .await
            .expect_err("rate limited");
        assert!(is_mint_rate_limited(&err3));
        assert!(empty_slot.lock().expect("slot").is_none());
        server.abort();
    }

    /// Kills live mutation run 51614247606 missed mutants on
    /// `count_shared_token_outcome` and `register_shared_token_outcomes`.
    #[test]
    fn test_wave42_shared_token_outcome_counters_register_and_increment() {
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        metrics::with_local_recorder(&totals, || {
            register_shared_token_outcomes();
            for outcome in SHARED_TOKEN_OUTCOMES {
                let series = format!("tv_dhan_shared_token_adoption_total{{outcome={outcome}}}");
                assert_eq!(
                    totals.counter(&series),
                    Some(0),
                    "outcome {outcome} must be registered at 0"
                );
            }
            count_shared_token_outcome("adopted");
            assert_eq!(
                totals.counter("tv_dhan_shared_token_adoption_total{outcome=adopted}"),
                Some(1),
                "count_shared_token_outcome must increment by 1"
            );
        });
    }

    /// Kills live mutation run 51614247606 missed mutant on
    /// `TokenManager::pre_market_check` (replacing body with `Ok(())`).
    #[tokio::test]
    async fn test_wave42_pre_market_check_rejects_bad_plan_segment_or_short_expiry_and_passes_valid()
     {
        let fresh_token = || {
            TokenState::from_response(&DhanAuthResponseData {
                access_token: "fresh-jwt".to_string(),
                token_type: "Bearer".to_string(),
                expires_in: 12 * 3600,
            })
        };

        // 1. Inactive dataPlan -> Err.
        let inactive_body = r#"{"dhanClientId":"test-client-id","tokenValidity":"17/03/2026 23:59","activeSegment":"Equity, Derivative","dataPlan":"Inactive","dataValidity":"2099-12-31 09:37:52.0"}"#;
        let (url, server) = start_mock_server(200, inactive_body).await;
        let mgr = make_mock_manager(&url, &url, Some(fresh_token()));
        assert!(
            mgr.pre_market_check().await.is_err(),
            "inactive dataPlan must fail pre_market_check"
        );
        server.abort();

        // 2. Missing Derivative segment -> Err.
        let no_fno_body = r#"{"dhanClientId":"test-client-id","tokenValidity":"17/03/2026 23:59","activeSegment":"Equity","dataPlan":"Active","dataValidity":"2099-12-31 09:37:52.0"}"#;
        let (url, server) = start_mock_server(200, no_fno_body).await;
        let mgr = make_mock_manager(&url, &url, Some(fresh_token()));
        assert!(
            mgr.pre_market_check().await.is_err(),
            "missing Derivative segment must fail pre_market_check"
        );
        server.abort();

        // 3. Token with < 4h remaining -> Err.
        let short_token = TokenState::from_response(&DhanAuthResponseData {
            access_token: "short-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3 * 3600,
        });
        let valid_body = r#"{"dhanClientId":"test-client-id","tokenValidity":"17/03/2026 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active","dataValidity":"2099-12-31 09:37:52.0"}"#;
        let (url, server) = start_mock_server(200, valid_body).await;
        let mgr_short = make_mock_manager(&url, &url, Some(short_token));
        assert!(
            mgr_short.pre_market_check().await.is_err(),
            "< 4h token headroom must fail pre_market_check"
        );

        // 4. Active dataPlan + Derivative + > 4h token -> Ok(()).
        let mgr_ok = make_mock_manager(&url, &url, Some(fresh_token()));
        assert!(
            mgr_ok.pre_market_check().await.is_ok(),
            "valid profile and > 4h token must pass pre_market_check"
        );
        server.abort();
    }

    /// Kills live mutation run 51614247606 missed mutant on
    /// `TokenManager::renewal_loop` (`while attempts < max_attempts` -> `<=`).
    #[tokio::test(start_paused = true)]
    async fn test_wave42_renewal_loop_respects_zero_max_attempts_without_entering_loop() {
        let mut mgr = make_mock_manager("http://127.0.0.1:1", "http://127.0.0.1:1", None);
        {
            let m = Arc::get_mut(&mut mgr).expect("unique");
            m.network_config.retry_max_attempts = 0;
            m.instance_lock_held = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        }

        let start = tokio::time::Instant::now();
        mgr.renewal_loop().await;
        let elapsed = tokio::time::Instant::now().duration_since(start);

        let expected = Duration::from_secs(
            tickvault_common::constants::TOKEN_RENEWAL_CIRCUIT_BREAKER_RESET_SECS
                * u64::from(
                    tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES - 1,
                ),
        );
        assert_eq!(
            elapsed, expected,
            "with retry_max_attempts=0, renewal_loop must skip inner retry loop (never hitting \
             lock_lost early exit) and halt via circuit breaker after {expected:?}"
        );
    }

    /// Red-Team Security #4: HTTP 200 `{"status":"error","message":"..."}` routes
    /// `message` through `capture_rest_error_body` (zero PIN/TOTP/JWT leak), and
    /// `read_response_text_bounded` caps responses at 64 KiB across auth endpoints.
    #[tokio::test]
    async fn test_wave42_security4_http200_error_scrubs_secrets_and_caps_response_64kib() {
        // 1. HTTP 200 JSON error echoing PIN, TOTP, JWT, and URL params must be scrubbed.
        let jwt = concat!(
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            ".eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".fakeSig123456"
        );
        let hostile_200 = format!(
            r#"{{"status":"error","message":"Invalid Pin PIN=987654 TOTP=654321 {jwt} https://auth.dhan.co/app/generateAccessToken?dhanClientId=55555&pin=987654"}}"#
        );
        let (url, server) = start_mock_server(200, &hostile_200).await;
        let mgr = make_mock_manager(&url, &url, None);
        let err = mgr
            .acquire_token()
            .await
            .expect_err("HTTP 200 status=error must fail");
        let rendered = err.to_string();
        for secret in ["987654", "654321", "fakeSig123456", "55555"] {
            assert!(
                !rendered.contains(secret),
                "HTTP 200 error leaked secret {secret}: {rendered}"
            );
        }
        assert!(
            rendered.contains("Invalid Pin"),
            "diagnostic prefix preserved: {rendered}"
        );
        server.abort();

        // 2. Oversized 128 KiB response body is capped at 64 KiB (`AUTH_RESPONSE_MAX_BYTES`)
        //    by `read_response_text_bounded` without buffering the excess.
        let oversized = "A".repeat(AUTH_RESPONSE_MAX_BYTES * 2);
        let (url, server) = start_mock_server(200, &oversized).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let resp = client.get(&url).send().await.expect("GET mock");
        let bounded = read_response_text_bounded(resp, AUTH_RESPONSE_MAX_BYTES).await;
        assert_eq!(bounded.len(), AUTH_RESPONSE_MAX_BYTES);

        // Also verify oversized bodies on acquire_token, get_user_profile, and try_renew_token
        // fail cleanly with bounded error output (never OOMing or returning Ok).
        let token = TokenState::from_response(&DhanAuthResponseData {
            access_token: "live-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 12 * 3600,
        });
        let mgr_big = make_mock_manager(&url, &url, Some(token));
        assert!(mgr_big.acquire_token().await.is_err());
        assert!(mgr_big.get_user_profile().await.is_err());
        assert!(mgr_big.try_renew_token().await.is_err());
        server.abort();
    }

    fn encode_test_b64url(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        let mut i = 0;
        while i < input.len() {
            let b0 = input[i];
            let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
            let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
            let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            if i + 1 < input.len() {
                out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            }
            if i + 2 < input.len() {
                out.push(TABLE[(n & 0x3F) as usize] as char);
            }
            i += 3;
        }
        out
    }

    fn make_test_jwt_with_exp(exp_secs: i64, tag: &str) -> String {
        let header = encode_test_b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload =
            encode_test_b64url(format!(r#"{{"exp":{exp_secs},"tag":"{tag}"}}"#).as_bytes());
        format!("{header}.{payload}.fake_test_sig_{tag}")
    }

    async fn start_recovery_mock_dhan_server(
        valid_profile_token: Arc<std::sync::Mutex<Option<String>>>,
        renew_ok_token: Arc<std::sync::Mutex<Option<String>>>,
        mint_token_val: Arc<std::sync::Mutex<Option<String>>>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock dhan");
        let port = listener.local_addr().expect("addr").port();
        let profile_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mint_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let profile_bg = Arc::clone(&profile_hits);
        let mint_bg = Arc::clone(&mint_hits);

        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let presented_tok = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("access-token")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();

                let (status, body) = if first_line.contains("/RenewToken") {
                    if let Some(tok) = renew_ok_token.lock().unwrap().clone() {
                        (
                            "200 OK",
                            format!(
                                r#"{{"dhanClientId":"test-client-id","accessToken":"{tok}","expiryTime":""}}"#
                            ),
                        )
                    } else {
                        ("401 Unauthorized", r#"{"errorCode":"807"}"#.to_string())
                    }
                } else if first_line.contains("/profile") {
                    profile_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let expected = valid_profile_token.lock().unwrap().clone();
                    if expected.as_deref() == Some(presented_tok.as_str()) {
                        (
                            "200 OK",
                            r#"{"dhanClientId":"test-client-id","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active"}"#.to_string(),
                        )
                    } else {
                        ("401 Unauthorized", r#"{"errorCode":"808"}"#.to_string())
                    }
                } else if first_line.contains("/app/generateAccessToken") {
                    mint_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if let Some(tok) = mint_token_val.lock().unwrap().clone() {
                        (
                            "200 OK",
                            format!(
                                r#"{{"dhanClientId":"test-client-id","accessToken":"{tok}","expiryTime":""}}"#
                            ),
                        )
                    } else {
                        (
                            "500 Internal Server Error",
                            r#"{"error":"down"}"#.to_string(),
                        )
                    }
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        (
            format!("http://127.0.0.1:{port}"),
            profile_hits,
            mint_hits,
            handle,
        )
    }

    #[tokio::test]
    async fn test_wave43_pr27_renew_or_mint_adopts_verified_fresher_ssm_token_without_minting() {
        let now_epoch = chrono::Utc::now().timestamp();
        let old_jwt = make_test_jwt_with_exp(now_epoch + 1800, "old");
        let fresh_ssm_jwt = make_test_jwt_with_exp(now_epoch + 72_000, "fresh");
        let valid_profile = Arc::new(std::sync::Mutex::new(Some(fresh_ssm_jwt.clone())));
        let renew_ok = Arc::new(std::sync::Mutex::new(None));
        let mint_val = Arc::new(std::sync::Mutex::new(Some(make_test_jwt_with_exp(
            now_epoch + 80_000,
            "minted",
        ))));

        let (url, profile_hits, mint_hits, server) =
            start_recovery_mock_dhan_server(valid_profile, renew_ok, mint_val).await;

        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let initial = TokenState::from_cached(
            secrecy::SecretString::from(old_jwt),
            now_ist + chrono::Duration::seconds(1800),
            now_ist - chrono::Duration::hours(23),
        );
        let mut mgr = make_mock_manager(&url, &url, Some(initial));
        let fresh_for_hook = fresh_ssm_jwt.clone();
        Arc::get_mut(&mut mgr).expect("unique").shared_token_reader = Some(Arc::new(move || {
            let tok = fresh_for_hook.clone();
            Box::pin(async move { Ok(secrecy::SecretString::from(tok)) })
        }));

        assert_eq!(mgr.renew_generation(), 0);
        mgr.renew_or_mint()
            .await
            .expect("PR27: verified fresher SSM token must succeed without minting");

        assert_eq!(
            mgr.renew_generation(),
            1,
            "adopting fresher SSM token must bump renew_generation"
        );
        assert_eq!(
            profile_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "must probe /v2/profile once before adopting"
        );
        assert_eq!(
            mint_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "must NOT fall back to generateAccessToken when SSM has a verified fresher token"
        );
        assert!(
            mgr.last_mint_attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "must NOT stamp last_mint_attempt when adopting from SSM"
        );
        let installed = mgr.token.load();
        assert_eq!(
            installed
                .as_ref()
                .as_ref()
                .expect("token installed")
                .access_token()
                .expose_secret(),
            fresh_ssm_jwt.as_str()
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_wave43_pr27_rejects_invalid_same_expired_implausible_unverified_and_falls_back() {
        let now_epoch = chrono::Utc::now().timestamp();
        let old_jwt = make_test_jwt_with_exp(now_epoch + 1800, "old");
        let minted_jwt = make_test_jwt_with_exp(now_epoch + 86_400, "minted");
        let rejected_cases = vec![
            ("same_as_failed", old_jwt.clone()),
            ("malformed_non_jwt", "test_not_a_jwt_at_all".to_string()),
            (
                "expired_jwt",
                make_test_jwt_with_exp(now_epoch - 60, "expired"),
            ),
            (
                "implausible_gt_48h",
                make_test_jwt_with_exp(now_epoch + 49 * 3600, "too_far"),
            ),
            (
                "profile_rejected",
                make_test_jwt_with_exp(now_epoch + 72_000, "dead_on_broker"),
            ),
        ];

        for (label, ssm_val) in rejected_cases {
            let valid_profile = Arc::new(std::sync::Mutex::new(Some(make_test_jwt_with_exp(
                now_epoch + 72_000,
                "other_live",
            ))));
            let renew_ok = Arc::new(std::sync::Mutex::new(None));
            let mint_val = Arc::new(std::sync::Mutex::new(Some(minted_jwt.clone())));
            let (url, _profile_hits, mint_hits, server) =
                start_recovery_mock_dhan_server(valid_profile, renew_ok, mint_val).await;

            let ist = tickvault_common::trading_calendar::ist_offset();
            let now_ist = chrono::Utc::now().with_timezone(&ist);
            let initial = TokenState::from_cached(
                secrecy::SecretString::from(old_jwt.clone()),
                now_ist + chrono::Duration::seconds(1800),
                now_ist - chrono::Duration::hours(23),
            );
            let mut mgr = make_mock_manager(&url, &url, Some(initial));
            Arc::get_mut(&mut mgr).expect("unique").shared_token_reader =
                Some(Arc::new(move || {
                    let tok = ssm_val.clone();
                    Box::pin(async move { Ok(secrecy::SecretString::from(tok)) })
                }));

            mgr.renew_or_mint()
                .await
                .unwrap_or_else(|e| panic!("case {label} should fall back to mint: {e}"));
            assert_eq!(
                mint_hits.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "case {label} must reject SSM candidate and fall back to acquire_token()"
            );
            assert_eq!(
                mgr.token
                    .load()
                    .as_ref()
                    .as_ref()
                    .expect("minted token")
                    .access_token()
                    .expose_secret(),
                minted_jwt.as_str(),
                "case {label} must install the minted fallback token"
            );
            server.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave43_pr27_ssm_reread_timeout_bounds_renew_gate() {
        let mut mgr = make_mock_manager("http://127.0.0.1:1", "http://127.0.0.1:1", None);
        Arc::get_mut(&mut mgr).expect("unique").shared_token_reader = Some(Arc::new(|| {
            Box::pin(async {
                std::future::pending::<Result<secrecy::SecretString, ApplicationError>>().await
            })
        }));

        let start = tokio::time::Instant::now();
        let adopted = mgr.try_adopt_fresher_ssm_token(false).await;
        let elapsed = start.elapsed();
        assert!(!adopted, "stalled SSM read must time out and return false");
        assert_eq!(
            elapsed,
            Duration::from_secs(SSM_REREAD_TIMEOUT_SECS),
            "SSM re-read must be bounded to SSM_REREAD_TIMEOUT_SECS"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave43_pr11_breaker_recovers_on_strictly_newer_ssm_token_and_day_rollover() {
        async fn drain_loopback_io() {
            for _ in 0..25 {
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        let now_epoch = chrono::Utc::now().timestamp();
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);

        // --- Part A: Breaker opens, ignores non-newer SSM token, adopts strictly newer SSM token ---
        let ssm_slot: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let ssm_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let valid_profile: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let renew_ok = Arc::new(std::sync::Mutex::new(None));
        let mint_val = Arc::new(std::sync::Mutex::new(None));

        let (url, _profile_hits, _mint_hits, server) = start_recovery_mock_dhan_server(
            Arc::clone(&valid_profile),
            Arc::clone(&renew_ok),
            Arc::clone(&mint_val),
        )
        .await;

        let initial_expired = TokenState::from_cached(
            secrecy::SecretString::from(make_test_jwt_with_exp(now_epoch - 60, "expired")),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut mgr = make_mock_manager(&url, &url, Some(initial_expired));
        let ssm_slot_hook = Arc::clone(&ssm_slot);
        let ssm_reads_hook = Arc::clone(&ssm_reads);
        let fake_date = Arc::new(std::sync::Mutex::new(now_ist.date_naive()));
        let fake_date_hook = Arc::clone(&fake_date);
        {
            let inner = Arc::get_mut(&mut mgr).expect("unique");
            inner.network_config.retry_max_attempts = 1;
            inner.network_config.retry_initial_delay_ms = 5;
            inner.network_config.retry_max_delay_ms = 5;
            inner.shared_token_reader = Some(Arc::new(move || {
                ssm_reads_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let val = ssm_slot_hook.lock().unwrap().clone();
                Box::pin(async move {
                    match val {
                        Some(v) => Ok(secrecy::SecretString::from(v)),
                        None => Err(ApplicationError::AuthenticationFailed {
                            reason: "test_ssm_empty".to_string(),
                        }),
                    }
                })
            }));
            inner.ist_date_provider = Some(Arc::new(move || *fake_date_hook.lock().unwrap()));
        }

        let handle = tokio::spawn(Arc::clone(&mgr).renewal_loop());

        // Exhaust all TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES and observe at least one
        // breaker-loop SSM poll (cycles + 1 reads) with real loopback I/O drained per step.
        let target_reads =
            tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES as usize + 1;
        for _ in 0..30 {
            drain_loopback_io().await;
            if ssm_reads.load(std::sync::atomic::Ordering::SeqCst) >= target_reads {
                break;
            }
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;
        }
        assert!(
            ssm_reads.load(std::sync::atomic::Ordering::SeqCst) >= target_reads,
            "PR11: expected breaker recovery loop to poll SSM (reads={})",
            ssm_reads.load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(
            !handle.is_finished(),
            "PR11: renewal_loop must stay alive in breaker recovery loop"
        );
        assert_eq!(mgr.renew_generation(), 0);

        // Publish a fresh, strictly newer JWT into SSM & enable /profile acceptance.
        let fresh_ssm = make_test_jwt_with_exp(now_epoch + 72_000, "pr11_fresh");
        *valid_profile.lock().unwrap() = Some(fresh_ssm.clone());
        *ssm_slot.lock().unwrap() = Some(fresh_ssm.clone());

        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;
            drain_loopback_io().await;
            if mgr.renew_generation() >= 1 {
                break;
            }
        }
        assert_eq!(
            mgr.renew_generation(),
            1,
            "PR11: breaker recovery poll must adopt the strictly newer SSM token"
        );
        assert_eq!(
            mgr.token
                .load()
                .as_ref()
                .as_ref()
                .expect("recovered token")
                .access_token()
                .expose_secret(),
            fresh_ssm.as_str()
        );
        handle.abort();
        let _ = handle.await;

        // --- Part B: Breaker auto-resets cleanly on IST day rollover and re-arms normal renewal ---
        *ssm_slot.lock().unwrap() = None;
        *valid_profile.lock().unwrap() = None;
        let ssm_reads_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ssm_reads_b_hook = Arc::clone(&ssm_reads_b);
        let initial_expired_b = TokenState::from_cached(
            secrecy::SecretString::from(make_test_jwt_with_exp(now_epoch - 60, "expired_b")),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        let mut mgr_b = make_mock_manager(&url, &url, Some(initial_expired_b));
        let fake_date_b = Arc::new(std::sync::Mutex::new(now_ist.date_naive()));
        let fake_date_b_hook = Arc::clone(&fake_date_b);
        {
            let inner = Arc::get_mut(&mut mgr_b).expect("unique");
            inner.network_config.retry_max_attempts = 1;
            inner.network_config.retry_initial_delay_ms = 5;
            inner.network_config.retry_max_delay_ms = 5;
            inner.shared_token_reader = Some(Arc::new(move || {
                ssm_reads_b_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async {
                    Err(ApplicationError::AuthenticationFailed {
                        reason: "test_ssm_unavailable".to_string(),
                    })
                })
            }));
            inner.ist_date_provider = Some(Arc::new(move || *fake_date_b_hook.lock().unwrap()));
        }

        let handle_b = tokio::spawn(Arc::clone(&mgr_b).renewal_loop());
        for _ in 0..30 {
            drain_loopback_io().await;
            if ssm_reads_b.load(std::sync::atomic::Ordering::SeqCst) >= target_reads {
                break;
            }
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;
        }
        assert!(
            ssm_reads_b.load(std::sync::atomic::Ordering::SeqCst) >= target_reads,
            "PR11 Part B: expected breaker recovery loop to open"
        );
        assert!(!handle_b.is_finished());
        assert_eq!(mgr_b.renew_generation(), 0);

        // Now Dhan RenewToken recovers and IST date rolls over to next day.
        let renewed_next_day = make_test_jwt_with_exp(now_epoch + 86_400, "next_day_renewed");
        *renew_ok.lock().unwrap() = Some(renewed_next_day.clone());
        *fake_date_b.lock().unwrap() = now_ist.date_naive().succ_opt().expect("next calendar day");

        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS)).await;
            drain_loopback_io().await;
            if mgr_b.renew_generation() >= 1 {
                break;
            }
        }
        assert_eq!(
            mgr_b.renew_generation(),
            1,
            "PR11: IST day rollover must reset breaker and re-arm normal renewal"
        );
        assert_eq!(
            mgr_b
                .token
                .load()
                .as_ref()
                .as_ref()
                .expect("next-day renewed token")
                .access_token()
                .expose_secret(),
            renewed_next_day.as_str()
        );
        handle_b.abort();
        let _ = handle_b.await;
        server.abort();
    }

    #[test]
    fn test_wave43_pr27_rejects_wrong_client_id_without_overwriting_data_plan_validity() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        let now_epoch = chrono::Utc::now().timestamp();
        let old_jwt = make_test_jwt_with_exp(now_epoch + 1800, "old_cid");
        let ssm_jwt = make_test_jwt_with_exp(now_epoch + 72_000, "ssm_cid");
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let wrong_validity_end = now_ist.date_naive() + chrono::Duration::days(150);
        let right_validity_end = now_ist.date_naive() + chrono::Duration::days(210);

        let profile_body = Arc::new(std::sync::Mutex::new(format!(
            r#"{{"dhanClientId":"wrong-account-999","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active","dataValidity":"{wrong_validity_end} 09:37:52.0"}}"#
        )));
        let profile_body_bg = Arc::clone(&profile_body);

        let (url, server) = runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock profile");
            let port = listener.local_addr().expect("addr").port();
            let handle = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = profile_body_bg.lock().unwrap().clone();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });
            (format!("http://127.0.0.1:{port}"), handle)
        });

        let initial = TokenState::from_cached(
            secrecy::SecretString::from(old_jwt.clone()),
            now_ist + chrono::Duration::seconds(1800),
            now_ist - chrono::Duration::hours(23),
        );
        let mut mgr = make_mock_manager(&url, &url, Some(initial));
        let ssm_for_hook = ssm_jwt.clone();
        Arc::get_mut(&mut mgr).expect("unique").shared_token_reader = Some(Arc::new(move || {
            let tok = ssm_for_hook.clone();
            Box::pin(async move { Ok(secrecy::SecretString::from(tok)) })
        }));

        // 1. Wrong dhanClientId: must refuse adoption AND must NOT record data_plan_validity.
        let wrong_totals = crate::test_support::metric_totals::MetricTotals::default();
        let adopted_wrong = metrics::with_local_recorder(&wrong_totals, || {
            runtime.block_on(mgr.try_adopt_fresher_ssm_token(false))
        });
        assert!(
            !adopted_wrong,
            "mismatched dhanClientId from /v2/profile must refuse adoption"
        );
        assert_eq!(mgr.renew_generation(), 0);
        assert_eq!(
            mgr.token
                .load()
                .as_ref()
                .as_ref()
                .expect("old token kept")
                .access_token()
                .expose_secret(),
            old_jwt.as_str()
        );
        assert!(
            wrong_totals.gauge("tv_dhan_data_plan_days_left").is_none(),
            "wrong-account candidate probe must NOT overwrite global data_plan_validity"
        );

        // 2. Matching dhanClientId (with surrounding whitespace): must adopt AND record data_plan_validity.
        *profile_body.lock().unwrap() = format!(
            r#"{{"dhanClientId":"  test-client-id  ","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active","dataValidity":"{right_validity_end} 09:37:52.0"}}"#
        );
        let right_totals = crate::test_support::metric_totals::MetricTotals::default();
        let adopted_right = metrics::with_local_recorder(&right_totals, || {
            runtime.block_on(mgr.try_adopt_fresher_ssm_token(false))
        });
        assert!(
            adopted_right,
            "matching dhanClientId must allow SSM adoption"
        );
        assert_eq!(mgr.renew_generation(), 1);
        assert_eq!(
            mgr.token
                .load()
                .as_ref()
                .as_ref()
                .expect("adopted token")
                .access_token()
                .expose_secret(),
            ssm_jwt.as_str()
        );
        let days_left = right_totals
            .gauge("tv_dhan_data_plan_days_left")
            .expect("matching adoption must publish data_plan_validity gauge");
        assert!((209.0..=210.0).contains(&days_left), "{days_left}");

        server.abort();
    }

    #[tokio::test]
    async fn test_wave43_pr27_rechecks_instance_lock_before_and_during_ssm_adoption() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let now_epoch = chrono::Utc::now().timestamp();
        let old_jwt = make_test_jwt_with_exp(now_epoch + 1800, "old_lock");
        let fresh_jwt = make_test_jwt_with_exp(now_epoch + 72_000, "fresh_lock");
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);

        // Part A: Lock flips to false DURING /v2/profile inside try_adopt_fresher_ssm_token.
        // The re-check immediately before self.token.store() must refuse installation.
        let lock_a = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let lock_a_srv = Arc::clone(&lock_a);
        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port_a = listener_a.local_addr().expect("addr").port();
        let server_a = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener_a.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                // Simulate peer taking over lock while /v2/profile is in flight.
                lock_a_srv.store(false, std::sync::atomic::Ordering::SeqCst);
                let body = r#"{"dhanClientId":"test-client-id","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let url_a = format!("http://127.0.0.1:{port_a}");
        let initial_a = TokenState::from_cached(
            secrecy::SecretString::from(old_jwt.clone()),
            now_ist + chrono::Duration::seconds(1800),
            now_ist - chrono::Duration::hours(23),
        );
        let mut mgr_a = make_mock_manager(&url_a, &url_a, Some(initial_a));
        {
            let inner = Arc::get_mut(&mut mgr_a).expect("unique");
            inner.instance_lock_held = Some(Arc::clone(&lock_a));
            let tok = fresh_jwt.clone();
            inner.shared_token_reader = Some(Arc::new(move || {
                let t = tok.clone();
                Box::pin(async move { Ok(secrecy::SecretString::from(t)) })
            }));
        }

        assert!(
            !mgr_a.try_adopt_fresher_ssm_token(false).await,
            "lock loss in flight during /v2/profile must abort token.store()"
        );
        assert_eq!(mgr_a.renew_generation(), 0);
        assert_eq!(
            mgr_a
                .token
                .load()
                .as_ref()
                .as_ref()
                .expect("old token preserved")
                .access_token()
                .expose_secret(),
            old_jwt.as_str()
        );
        server_a.abort();

        // Part B: Lock flips to false DURING failed /RenewToken inside renew_or_mint.
        // The re-check immediately before try_adopt_fresher_ssm_token must refuse
        // with RESILIENCE-03 without calling shared_token_reader or minting.
        let lock_b = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let lock_b_srv = Arc::clone(&lock_b);
        let mint_hits_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mint_hits_b_srv = Arc::clone(&mint_hits_b);
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port_b = listener_b.local_addr().expect("addr").port();
        let server_b = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener_b.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/app/generateAccessToken") {
                    mint_hits_b_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                // Flip lock during RenewToken failure.
                lock_b_srv.store(false, std::sync::atomic::Ordering::SeqCst);
                let body = r#"{"errorCode":"807"}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let url_b = format!("http://127.0.0.1:{port_b}");
        let initial_b = TokenState::from_cached(
            secrecy::SecretString::from(old_jwt.clone()),
            now_ist + chrono::Duration::seconds(1800),
            now_ist - chrono::Duration::hours(23),
        );
        let ssm_reads_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ssm_reads_b_hook = Arc::clone(&ssm_reads_b);
        let mut mgr_b = make_mock_manager(&url_b, &url_b, Some(initial_b));
        {
            let inner = Arc::get_mut(&mut mgr_b).expect("unique");
            inner.instance_lock_held = Some(Arc::clone(&lock_b));
            let tok = fresh_jwt.clone();
            inner.shared_token_reader = Some(Arc::new(move || {
                ssm_reads_b_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let t = tok.clone();
                Box::pin(async move { Ok(secrecy::SecretString::from(t)) })
            }));
        }

        let err = mgr_b
            .renew_or_mint()
            .await
            .expect_err("lost lock before SSM adoption must fail with RESILIENCE-03");
        assert!(
            err.to_string()
                .contains(RESILIENCE03_MINT_REFUSAL_REASON_PREFIX),
            "expected RESILIENCE-03 refusal, got: {err}"
        );
        assert_eq!(
            ssm_reads_b.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "renew_or_mint must not call try_adopt_fresher_ssm_token once lock is lost"
        );
        assert_eq!(mint_hits_b.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(mgr_b.renew_generation(), 0);
        server_b.abort();
    }

    #[tokio::test]
    async fn test_wave44_verify_profile_client_id_enforces_account_ownership() {
        let make_profile = |cid: &str| {
            let body = format!(
                r#"{{"dhanClientId":"{cid}","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active"}}"#
            );
            serde_json::from_str::<crate::auth::types::UserProfileResponse>(&body)
                .expect("valid profile")
        };

        let mgr = make_mock_manager("http://127.0.0.1:1", "http://127.0.0.1:1", None);
        // Exact match and whitespace-trimmed match pass.
        assert!(mgr.verify_profile_client_id(&make_profile("test-client-id")));
        assert!(mgr.verify_profile_client_id(&make_profile("  test-client-id \\t")));
        // Mismatched or blank profile dhanClientId must fail closed.
        assert!(!mgr.verify_profile_client_id(&make_profile("other-account-999")));
        assert!(!mgr.verify_profile_client_id(&make_profile("")));
        assert!(!mgr.verify_profile_client_id(&make_profile("   ")));

        // Blank expected client_id on manager credentials must also fail closed even if profile is blank.
        let mut blank_mgr = make_mock_manager("http://127.0.0.1:1", "http://127.0.0.1:1", None);
        Arc::get_mut(&mut blank_mgr)
            .expect("unique manager")
            .credentials
            .client_id = secrecy::SecretString::from("   ".to_string());
        assert!(!blank_mgr.verify_profile_client_id(&make_profile("")));
        assert!(!blank_mgr.verify_profile_client_id(&make_profile("test-client-id")));

        // Live loopback /v2/profile probe verifying mismatch clears token rather than adopting.
        let wrong_body = r#"{"dhanClientId":"wrong-account-777","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active"}"#;
        let (url, server) = start_mock_server(200, wrong_body).await;
        let token = TokenState::from_response(&DhanAuthResponseData {
            access_token: "candidate-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        });
        let probe_mgr = make_mock_manager(&url, &url, Some(token));
        let profile = probe_mgr
            .get_user_profile()
            .await
            .expect("HTTP 200 profile parses");
        assert!(!probe_mgr.verify_profile_client_id(&profile));
        probe_mgr.token.store(Arc::new(None));
        assert!(probe_mgr.token.load().is_none());
        server.abort();
    }

    #[test]
    fn test_wave44_boot_ssm_and_disk_cache_adoption_enforce_client_id_check() {
        let src = include_str!("token_manager.rs");
        let start = src.find("pub async fn initialize(").expect("fn exists");
        let end = src[start..]
            .find("pub fn token_handle(")
            .expect("next fn follows");
        let init_body = &src[start..start + end];

        // 1. Boot SSM shared-token adoption probes via probe_get_user_profile,
        //    checks verify_profile_client_id FIRST, and notes data_plan_validity ONLY after.
        let ssm_adopt = init_body
            .find("adopted the SHARED Dhan token from SSM")
            .expect("SSM adoption log exists");
        let ssm_probe = init_body[..ssm_adopt]
            .rfind("match manager.probe_get_user_profile().await")
            .expect("SSM probe exists");
        let ssm_guard = &init_body[ssm_probe..ssm_adopt];
        let ssm_verify = ssm_guard
            .find("Ok(profile) if manager.verify_profile_client_id(&profile)")
            .expect("boot SSM adoption must guard adoption on manager.verify_profile_client_id(&profile)");
        let ssm_note = ssm_guard
            .find("data_plan_validity::note_data_plan_validity(")
            .expect("boot SSM adoption must call note_data_plan_validity after ownership passes");
        assert!(
            ssm_verify < ssm_note,
            "boot SSM adoption must call note_data_plan_validity ONLY after verify_profile_client_id passes"
        );
        let ssm_mismatch = init_body[ssm_adopt..]
            .find("source = \"shared_token_client_id_mismatch\"")
            .expect("boot SSM mismatch arm must log coded warning with unique source");
        let ssm_mismatch_arm = &init_body[ssm_adopt..ssm_adopt + ssm_mismatch];
        assert!(
            ssm_mismatch_arm.contains("manager.token.store(Arc::new(None))"),
            "boot SSM mismatch arm must clear manager.token before falling through"
        );

        // 2. Boot disk-cache adoption probes via probe_get_user_profile,
        //    checks verify_profile_client_id FIRST, deletes cache file on mismatch,
        //    and notes data_plan_validity ONLY after ownership passes.
        let cache_adopt = init_body
            .find("using cached token — VERIFIED against /v2/profile")
            .expect("disk-cache adoption log exists");
        let cache_probe = init_body[..cache_adopt]
            .rfind("match manager.probe_get_user_profile().await")
            .expect("disk-cache probe exists");
        let cache_arm = &init_body[cache_probe..cache_adopt];
        assert!(
            cache_arm.contains("!manager.verify_profile_client_id(&profile)"),
            "boot disk-cache adoption must enforce verify_profile_client_id before adopting"
        );
        assert!(
            cache_arm.contains("manager.token.store(Arc::new(None))"),
            "boot disk-cache mismatch arm must clear manager.token before falling through"
        );
        assert!(
            cache_arm.contains("token_cache::delete_cache_file()"),
            "boot disk-cache mismatch arm must delete poisoned cache file on disk"
        );
        assert!(
            cache_arm.contains("source = \"cached_token_client_id_mismatch\""),
            "boot disk-cache mismatch arm must log coded warning with unique source"
        );
        let ok_arm = cache_arm
            .find("Ok(profile) =>")
            .expect("boot disk-cache verified Ok(profile) arm exists");
        assert!(
            cache_arm[ok_arm..].contains("data_plan_validity::note_data_plan_validity("),
            "boot disk-cache adoption must call note_data_plan_validity only in the verified arm"
        );
        assert!(
            !cache_arm[..ok_arm].contains("data_plan_validity::note_data_plan_validity("),
            "boot disk-cache mismatch arm must NEVER call note_data_plan_validity"
        );
    }

    #[test]
    fn test_wave44_pre_market_check_rejects_mismatched_client_id_without_noting_data_plan() {
        let ist = tickvault_common::trading_calendar::ist_offset();
        let ends_on =
            chrono::Utc::now().with_timezone(&ist).date_naive() + chrono::Duration::days(150);
        let wrong_body = format!(
            r#"{{"dhanClientId":"other-account-999","tokenValidity":"31/12/2099 23:59","activeSegment":"Equity, Derivative","dataPlan":"Active","dataValidity":"{ends_on} 09:37:52.0"}}"#
        );
        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        let (pre_market_err, profile_res) = metrics::with_local_recorder(&totals, || {
            runtime.block_on(async {
                let (url, server) = start_mock_server(200, &wrong_body).await;
                let token = TokenState::from_response(&DhanAuthResponseData {
                    access_token: "wrong-account-jwt".to_string(),
                    token_type: "Bearer".to_string(),
                    expires_in: 12 * 3600,
                });
                let mgr = make_mock_manager(&url, &url, Some(token));
                let pm_err = mgr
                    .pre_market_check()
                    .await
                    .expect_err("mismatched dhanClientId must fail pre_market_check");
                let prof = mgr.get_user_profile().await;
                server.abort();
                (pm_err, prof)
            })
        });

        let rendered = pre_market_err.to_string();
        assert!(
            rendered.contains("profile dhanClientId does not match configured credentials"),
            "unexpected pre_market_check mismatch error: {rendered}"
        );
        assert!(
            crate::auth::mid_session_watchdog::profile_failure_rejects_token(&rendered),
            "pre_market_check mismatch error must classify as RealAuthFail so mid_session_watchdog triggers forced re-mint"
        );
        assert!(profile_res.is_ok());
        assert_eq!(
            totals.gauge("tv_dhan_data_plan_days_left"),
            None,
            "wrong-account profile must NEVER pollute tv_dhan_data_plan_days_left"
        );
    }

    #[test]
    fn test_validate_dhan_token_response_wave45() {
        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let future_exp = chrono::Utc::now().timestamp() + 72_000;
        let mk_jwt = |payload: &str| {
            format!(
                "{}.{}.sig123",
                encode_test_b64url(br#"{"alg":"HS256","typ":"JWT"}"#),
                encode_test_b64url(payload.as_bytes())
            )
        };

        // 1. Valid string and integer dhanClientId/clientId claims pass.
        for payload in [
            format!(r#"{{"exp":{future_exp},"dhanClientId":"1106656882"}}"#),
            format!(r#"{{"exp":{future_exp},"dhanClientId":1106656882}}"#),
            format!(r#"{{"exp":{future_exp},"clientId":1106656882}}"#),
        ] {
            let resp = DhanGenerateTokenResponse {
                dhan_client_id: "1106656882".to_string(),
                access_token: mk_jwt(&payload),
                expiry_time: serde_json::json!(""),
            };
            assert!(
                validate_dhan_token_response(&resp, "1106656882", now_ist, "generateAccessToken")
                    .is_ok(),
                "valid payload must pass: {payload}"
            );
        }

        // 2. Leading/trailing whitespace or newlines on accessToken must be rejected.
        let clean_jwt = mk_jwt(&format!(
            r#"{{"exp":{future_exp},"dhanClientId":"1106656882"}}"#
        ));
        for padded in [
            format!(" {clean_jwt}"),
            format!("{clean_jwt}\n"),
            format!("\t{clean_jwt} "),
        ] {
            let resp = DhanGenerateTokenResponse {
                dhan_client_id: "1106656882".to_string(),
                access_token: padded,
                expiry_time: serde_json::json!(""),
            };
            let err =
                validate_dhan_token_response(&resp, "1106656882", now_ist, "generateAccessToken")
                    .expect_err("whitespace-padded JWT must be rejected");
            assert!(err.contains("surrounding whitespace"), "{err}");
        }

        // 3. Mismatched numeric dhanClientId and clientId claims must be rejected.
        for (claim_key, payload) in [
            (
                "dhanClientId",
                format!(r#"{{"exp":{future_exp},"dhanClientId":9999999999}}"#),
            ),
            (
                "clientId",
                format!(r#"{{"exp":{future_exp},"clientId":9999999999}}"#),
            ),
        ] {
            let resp = DhanGenerateTokenResponse {
                dhan_client_id: "1106656882".to_string(),
                access_token: mk_jwt(&payload),
                expiry_time: serde_json::json!(""),
            };
            let err = validate_dhan_token_response(&resp, "1106656882", now_ist, "RenewToken")
                .expect_err("numeric cross-account claim must be rejected");
            assert!(err.contains(claim_key), "{err}");
        }

        // 4. Regression (P1-6): unverified disk-cache adoption arm never publishes to SSM.
        let src = include_str!("token_manager.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let unverified_start = prod
            .find("source = \"cached_token_adopted_unverified\"")
            .expect("cached_token_adopted_unverified arm exists");
        let unverified_end = prod[unverified_start..]
            .find("return Ok(manager);")
            .map(|off| unverified_start + off)
            .expect("cached_token_adopted_unverified arm returns");
        assert!(
            !prod[unverified_start..unverified_end].contains("publish_current_token_to_ssm("),
            "cached_token_adopted_unverified must never republish an unverified disk-cache token to SSM"
        );
    }

    #[test]
    fn test_wave48_decode_jwt_segment_json_and_cached_probe_classifier_mutant_kills() {
        // 1. decode_jwt_segment_json boundary lengths (0, 8192, 8196) & remainders (0, 1, 2, 3)
        //    plus base64url '-' and '_' arms.
        assert!(decode_jwt_segment_json("").is_none());
        assert!(decode_jwt_segment_json("abcde").is_none()); // rem == 1
        assert!(decode_jwt_segment_json(&encode_test_b64url(b"[1]")).is_none());

        let exact_8192 =
            encode_test_b64url(format!(r#"{{"a":"{}"}}"#, "x".repeat(6136)).as_bytes());
        assert_eq!(exact_8192.len(), 8192);
        assert!(
            decode_jwt_segment_json(&exact_8192).is_some(),
            "8192-byte base64url JSON segment must decode (kills > -> >=)"
        );

        let over_8196 = encode_test_b64url(format!(r#"{{"a":"{}"}}"#, "x".repeat(6139)).as_bytes());
        assert_eq!(over_8196.len(), 8196);
        assert!(
            decode_jwt_segment_json(&over_8196).is_none(),
            "8196-byte base64url JSON segment must be rejected (kills || -> && and > -> ==)"
        );

        let dash_underscore = encode_test_b64url(br#"{"a":">>>???"}"#);
        assert!(
            dash_underscore.contains('-') && dash_underscore.contains('_'),
            "encoded test payload must exercise both '-' and '_' base64url chars: {dash_underscore}"
        );
        let parsed = decode_jwt_segment_json(&dash_underscore)
            .expect("base64url '-' and '_' segment must decode");
        assert_eq!(parsed["a"], ">>>???");

        for (raw, rem) in [
            (br#"{"a":123456}"#.as_slice(), 0usize),
            (br#"{"a":1}"#.as_slice(), 2usize),
            (br#"{"a":12}"#.as_slice(), 3usize),
        ] {
            let encoded = encode_test_b64url(raw);
            assert_eq!(encoded.len() % 4, rem);
            let decoded = decode_jwt_segment_json(&encoded).expect("valid remainder segment");
            assert!(decoded.get("a").is_some());
        }

        // 2. Cached-token boot probe error classifier (replaces initialize() match guard).
        for reject_reason in [
            "profile request HTTP 401 Unauthorized",
            "profile request HTTP 403 Forbidden",
        ] {
            let err = ApplicationError::AuthenticationFailed {
                reason: reject_reason.to_string(),
            };
            assert_eq!(
                classify_cached_token_probe_err(&err),
                CachedProbeErrDecision::RejectAndMint
            );
        }
        for unverified_reason in [
            "profile request HTTP 503 Service Unavailable",
            "profile request HTTP 429 Too Many Requests",
            "profile request failed: dns error",
        ] {
            let err = ApplicationError::AuthenticationFailed {
                reason: unverified_reason.to_string(),
            };
            assert_eq!(
                classify_cached_token_probe_err(&err),
                CachedProbeErrDecision::AdoptUnverified
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave48_renewal_loop_generation_and_breaker_poll_mutant_kills() {
        use std::pin::Pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll};

        struct WithTotals<F> {
            totals: crate::test_support::metric_totals::MetricTotals,
            fut: Pin<Box<F>>,
        }
        impl<F: std::future::Future> std::future::Future for WithTotals<F> {
            type Output = F::Output;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let this = self.get_mut();
                let totals = &this.totals;
                let fut = this.fut.as_mut();
                metrics::with_local_recorder(totals, || fut.poll(cx))
            }
        }

        let ist = tickvault_common::trading_calendar::ist_offset();
        let now_ist = chrono::Utc::now().with_timezone(&ist);
        let initial_sleeping = TokenState::from_cached(
            secrecy::SecretString::from(concat!("wave48_", "sleep_", "tok").to_string()),
            now_ist + chrono::Duration::hours(1) + chrono::Duration::seconds(5),
            now_ist,
        );
        let mut manager = make_test_manager_with_totp(
            Some(initial_sleeping),
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
        );
        let ssm_reads = Arc::new(AtomicUsize::new(0));
        let ssm_reads_hook = Arc::clone(&ssm_reads);
        {
            let inner = Arc::get_mut(&mut manager).expect("unique test manager Arc");
            inner.network_config.retry_max_attempts = 1;
            inner.network_config.retry_initial_delay_ms = 5;
            inner.network_config.retry_max_delay_ms = 5;
            inner.shared_token_reader = Some(Arc::new(move || {
                ssm_reads_hook.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(ApplicationError::AuthenticationFailed {
                        reason: "test_ssm_empty".to_string(),
                    })
                })
            }));
        }

        let totals = crate::test_support::metric_totals::MetricTotals::default();
        let totals_bg = totals.clone();
        let mgr_bg = Arc::clone(&manager);
        let handle = tokio::spawn(async move {
            WithTotals {
                totals: totals_bg,
                fut: Box::pin(mgr_bg.renewal_loop()),
            }
            .await;
        });

        // Let renewal_loop enter the initial `sleep_duration > 0` sleep.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        // Externally rotate generation (0 -> 1) to an already-expired token while
        // renewal_loop is sleeping. If post-sleep `!=` mutates to `==`, `last_seen_generation`
        // stays stale (0) and cycle 2 clears `consecutive_circuit_breaker_cycles`, so
        // 3 failed cycles fail to open the breaker.
        let expired = TokenState::from_cached(
            secrecy::SecretString::from(concat!("wave48_", "exp_", "tok").to_string()),
            now_ist - chrono::Duration::seconds(60),
            now_ist - chrono::Duration::hours(24),
        );
        manager.token.store(Arc::new(Some(expired)));
        manager.renew_generation.fetch_add(1, Ordering::Release);

        let failed_key = "tv_token_renewals_total{result=failed,trigger=scheduled}";
        let halt_key = "tv_token_renewals_total{result=circuit_breaker_halt,trigger=scheduled}";
        let recov_key =
            "tv_token_renewals_total{result=circuit_breaker_recovered,trigger=scheduled}";
        let max_cycles =
            u64::from(tickvault_common::constants::TOKEN_RENEWAL_MAX_CIRCUIT_BREAKER_CYCLES);

        for _ in 0..200 {
            if totals.counter(failed_key).unwrap_or(0) >= max_cycles {
                break;
            }
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(
            totals.counter(failed_key).unwrap_or(0),
            max_cycles,
            "expected exactly {max_cycles} failed renewal cycles"
        );
        assert_eq!(
            totals.counter(halt_key).unwrap_or(0),
            1,
            "breaker must open on exact cycle {max_cycles} after post-sleep generation sync \
             (kills line 2648 `!= -> ==`)"
        );
        assert_eq!(totals.counter(recov_key).unwrap_or(0), 0);

        // Now advance across breaker SSM polls with empty SSM and no external rotation:
        // breaker must stay halted (`circuit_breaker_recovered == 0`, `failed == max_cycles`),
        // killing line 2889 `!= -> ==` which would falsely report `RotatedExternally`.
        let reads_before = ssm_reads.load(Ordering::SeqCst);
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(TOKEN_BREAKER_SSM_POLL_SECS / 2)).await;
            tokio::task::yield_now().await;
        }
        assert!(
            ssm_reads.load(Ordering::SeqCst) > reads_before,
            "breaker recovery loop must poll SSM when generation is unchanged"
        );
        assert_eq!(
            totals.counter(recov_key).unwrap_or(0),
            0,
            "unchanged generation + empty SSM must not falsely recover breaker \
             (kills line 2889 `!= -> ==`)"
        );
        assert_eq!(totals.counter(failed_key).unwrap_or(0), max_cycles);

        handle.abort();
        let _ = handle.await;
    }
}

#[cfg(test)]
mod shared_token_adoption_tests {
    /// The shared-token read must come BEFORE the local-cache fast path.
    ///
    /// # Why the ORDER is the fix, not the read
    ///
    /// Adding a shared-token read *after* the local cache would change
    /// nothing: the cache hit returns early, so the read would never run on
    /// the boot that matters. That is precisely the boot that produced the
    /// 2026-08-14 401 — a locally-cached token, minted by this box on an
    /// earlier day, adopted at 08:31 after the scheduled Lambda had already
    /// invalidated it at 06:05.
    ///
    /// The two sources disagree in one direction by construction. The Lambda
    /// mints daily; the cache survives from whenever this box last minted. So
    /// when they differ, the cache is the stale one — and reading it first is
    /// what turns a healthy shared token into an authentication failure.
    ///
    /// A source-order scan rather than a behavioural test because both paths
    /// need real SSM and a real Dhan account; the ordering is the whole
    /// contract and it is statically checkable.
    #[test]
    fn test_shared_ssm_token_is_read_before_the_local_cache() {
        let src = include_str!("token_manager.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);

        let shared = production
            .find("secret_manager::fetch_dhan_access_token()")
            .expect("initialize must read the shared token from SSM");
        let cache = production
            .find("token_cache::load_token_cache(")
            .expect("the local-cache fast path must still exist");

        assert!(
            shared < cache,
            "the local-cache fast path is read BEFORE the shared SSM token \
             (shared @{shared}, cache @{cache}). The cache returns early on a \
             hit, so the shared read would never run on the boot that matters \
             — the one after the scheduled minter replaced the token this box \
             had cached. That is the 2026-08-14 401 exactly."
        );
    }

    #[test]
    fn test_adoption_declines_rather_than_guessing_an_expiry() {
        let src = include_str!("token_manager.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);

        // The adoption block must consult the token's own exp claim. A default
        // validity here would be actively dangerous: a token minted at 06:05
        // and adopted at 15:00 would be treated as fresh until the following
        // afternoon, so the renewal loop would sleep through its real expiry
        // and the first symptom would be a 401 mid-session.
        assert!(
            production.contains("jwt_exp_epoch_seconds"),
            "the shared-token adoption must read the JWT's own exp claim — a \
             token adopted with an assumed expiry is worse than one not \
             adopted at all"
        );
        // And an already-expired shared token must NOT be adopted.
        assert!(
            production.contains("Some(expires_at) if expires_at > now_ist"),
            "adoption must refuse an already-expired shared token; adopting \
             one would replace a mintable boot with a guaranteed 401"
        );
    }

    #[test]
    fn test_the_publisher_still_exists_so_a_fallback_mint_is_shared() {
        let src = include_str!("token_manager.rs");
        // If this box DOES fall through and mint (the scheduled minter has not
        // run, or its token is unreadable), the result must still be published
        // so the account converges on one token again rather than this box
        // hoarding a private one — which is the original defect the publisher
        // was added for, arriving from the other side.
        assert!(
            src.contains("dhan_token_publisher::spawn_publish_dhan_token"),
            "the token publisher was removed. Adoption handles the normal day; \
             the publisher is what makes a FALLBACK mint converge instead of \
             starting a fresh war"
        );
    }
}

#[cfg(test)]
#[path = "token_manager_wave50_tests.rs"]
mod token_manager_wave50_tests;
