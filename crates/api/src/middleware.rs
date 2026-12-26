//! API middleware — authentication and authorization (GAP-SEC-01).
//!
//! Provides bearer token authentication for mutating API endpoints.
//! Read-only endpoints (health, stats, quote) remain unauthenticated.
//!
//! # Token Source — AWS SSM ONLY
//!
//! The bearer token is fetched from AWS SSM Parameter Store at
//! `/tickvault/<env>/api/bearer-token` by
//! `tickvault_core::auth::secret_manager::fetch_api_bearer_token` in
//! `crates/app/src/main.rs` and injected via [`ApiAuthConfig::from_token`].
//!
//! Per `.claude/rules/project/rust-code.md` the rule is "always real AWS,
//! never mocks". On a developer Mac, `~/.aws/credentials` points at the
//! same `ap-south-1` SSM endpoint that the prod EC2 instance reaches via
//! its IAM role — same code path everywhere, NO env-var fallback.
//!
//! [`ApiAuthConfig::from_env`] is a TEST-ONLY constructor retained for
//! the existing unit + integration tests so they can inject ad-hoc tokens
//! without spinning up SSM. Production code in main.rs MUST go through
//! [`ApiAuthConfig::from_token`].
//!
//! # Auth Behavior
//! - SSM resolved → auth enabled with that token.
//! - SSM unreachable → boot fails with CRITICAL (matches the existing
//!   `fetch_dhan_credentials` / `fetch_telegram_credentials` semantics).
//!
//! # In-memory hygiene
//! `bearer_token` is `secrecy::SecretString` — zeroize on drop, `[REDACTED]`
//! `Display`. Manual `Debug` impl provides defense-in-depth on top of
//! `secrecy`'s own Debug guard. The constant-time comparison briefly
//! exposes the inner bytes via `expose_secret()` only in
//! [`require_bearer_auth`].
//!
//! # Token rotation without restart (W2#7, 2026-07-10)
//! The expected token lives behind a shared lock-free hot-swap holder.
//! A supervised app-side task (`crates/app/src/api_token_rotation.rs`)
//! re-reads SSM every ~5 minutes (READ-ONLY GetParameter, never a write)
//! and swaps via [`ApiAuthConfig::rotate_bearer_token`]; a well-formed but
//! mismatched bearer additionally hints an out-of-band re-read, floored at
//! [`OOB_RELOAD_FLOOR_SECS`]. Honest rotation window: operator updates SSM
//! → live within ≤5 min (or ~60s under active mismatched use); the old
//! token dies at the swap instant (single-value semantics). SSM outages
//! are fail-open: the CURRENT token keeps working.
//!
//! # Authenticated Endpoints
//! - `POST /api/instruments/rebuild` — triggers instrument reload
//! - Any future mutating endpoints

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configuration for API authentication.
///
/// `bearer_token: SecretString` — the project's mandated secret type per
/// `.claude/rules/project/rust-code.md` ("Secret<T> from secrecy crate
/// enforces [REDACTED]"). `secrecy::SecretString` provides:
///   - Zeroize-on-drop of the inner heap allocation
///   - `[REDACTED]` `Debug` + `Display` impls
///   - No accidental `String` coercion
///
/// The manual `Debug` impl below adds defense-in-depth in case a future
/// derive macro on a wrapper struct circumvents secrecy's guards.
#[derive(Clone)]
pub struct ApiAuthConfig {
    /// Bearer token for authenticating mutating API requests.
    /// Empty (zero-length inner string) = auth disabled (development mode only).
    ///
    /// W2#7 (2026-07-10): the token now lives behind a SHARED lock-free
    /// hot-swap holder so the SSM re-read task can rotate it WITHOUT an app
    /// restart — every per-request `Clone` of this config shares the SAME
    /// holder, so a swap is instantly visible to in-flight middleware
    /// state. Reads are O(1) lock-free loads; the swap is a single atomic
    /// pointer store. Field is private — callers never see the inner bytes
    /// outside the constant-time comparison in [`require_bearer_auth`] and
    /// the guarded [`Self::rotate_bearer_token`] path.
    bearer_token: Arc<ArcSwap<SecretString>>,
    /// 401-triggered out-of-band reload hint (W2#7): the mismatched-bearer
    /// arm of [`require_bearer_auth`] pokes this (CAS-floored at
    /// [`OOB_RELOAD_FLOOR_SECS`]) so the app-side reload loop can re-read
    /// SSM ~60s into a rotation instead of waiting the full periodic
    /// cadence. Shared across clones like the token holder.
    reload_hint: Arc<TokenReloadHint>,
    /// Wave-30: per-failure-class 1/s auth-failure log throttles shared across
    /// per-request clones of this config so distinct failure classes never
    /// silence each other and independent configs/tests never cross-contaminate.
    auth_fail_log_throttles: Arc<AuthFailLogThrottles>,
    /// Whether authentication is enabled. Boot-time decision ONLY —
    /// rotation can never enable/disable auth ([`Self::rotate_bearer_token`]
    /// rejects empty/invalid values, so an enabled config stays enabled).
    pub enabled: bool,
}

/// Hard floor between two 401-triggered out-of-band SSM re-reads. An
/// attacker spamming well-formed-but-wrong bearers can trigger at most ONE
/// SSM read per this many seconds (DoS-amplification bound); per-request
/// cost is one relaxed atomic load (+ one CAS at the floor edge).
pub const OOB_RELOAD_FLOOR_SECS: u64 = 60;

/// Upper bound accepted for a re-read token value. The real token is a
/// short opaque secret; anything larger is a mis-seeded SSM parameter and
/// is rejected rather than swapped in.
const RELOAD_TOKEN_MAX_LEN: usize = 512;

/// Lower bound accepted for the API bearer token, at boot and on rotation
/// (audit SEC-9, 2026-10-11). Port 3001 is publicly funnelled, so a short
/// token is a guessable secret. 32 matches the shape the SSM seed script
/// documents ("UUID v4 or random 32-char": 36 or 32 characters). Before
/// this floor, rotation swapped in any non-empty value and boot checked
/// only for emptiness.
pub const BEARER_TOKEN_MIN_LEN: usize = 32;

/// Shared 401→reload signalling state (see [`ApiAuthConfig::request_oob_reload`]).
struct TokenReloadHint {
    notify: Notify,
    /// Unix epoch seconds of the last accepted out-of-band trigger.
    /// `0` = never triggered.
    last_trigger_epoch_secs: AtomicU64,
}

/// Outcome of a [`ApiAuthConfig::rotate_bearer_token`] attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenReloadOutcome {
    /// A NEW valid token was swapped in — the old token is dead as of now.
    Rotated,
    /// The re-read value equals the current token (the common case).
    Unchanged,
    /// Empty / whitespace / control-char / oversized value — REJECTED;
    /// the current token keeps working (fail-open, never accept-all).
    RejectedInvalid,
}

/// Pure shape gate for a re-read token: at least [`BEARER_TOKEN_MIN_LEN`]
/// bytes, at most [`RELOAD_TOKEN_MAX_LEN`], every byte visible ASCII
/// (`!` to `~`: no whitespace, no control characters, no non-ASCII), and not
/// one character repeated. An empty, short or placeholder SSM value can
/// therefore never replace the live token (which would flip comparisons
/// toward accept-empty semantics or a guessable secret).
///
/// **⚠ CORRECTED 2026-10-11 (review of audit SEC-9):** the gate accepted
/// any non-whitespace, non-control character, so a 33-byte value of eleven
/// three-byte characters passed a floor every message calls "32
/// characters", and could never be presented: `require_bearer_auth` reads
/// the header with `HeaderValue::to_str`, which fails on anything outside
/// visible ASCII, so a rotation to such a value locked out every client
/// while the loop reported `Rotated`. Visible ASCII only also makes bytes
/// equal characters. A value of one repeated character (`"x"` × 32) is
/// refused as a placeholder.
fn is_valid_reload_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= BEARER_TOKEN_MIN_LEN
        && bytes.len() <= RELOAD_TOKEN_MAX_LEN
        && bytes.iter().all(u8::is_ascii_graphic)
        && bytes
            .first()
            .is_some_and(|first| bytes.iter().any(|b| b != first))
}

/// The one shape gate for the API bearer token, shared by the boot check in
/// `main.rs` and by [`ApiAuthConfig::rotate_bearer_token`] (audit SEC-9,
/// 2026-10-11), so a token boot accepts is exactly a token rotation accepts.
/// O(token length), cold path only (boot, and the ~5 minute re-read).
pub fn is_acceptable_bearer_token(token: &str) -> bool {
    is_valid_reload_token(token)
}

/// What boot does with the API bearer token read from SSM, given the mode
/// (review of audit SEC-9, 2026-10-11). A pure decision so every branch is
/// unit-tested; `main.rs` matches on it and acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearerTokenBootVerdict {
    /// Shape-valid token: auth enabled on it.
    Accept,
    /// Paper mode, non-empty token that fails the shape gate: auth stays
    /// ENABLED on that weak token, logged as a coded error.
    PaperWeakAuthEnabled,
    /// Empty SSM bearer token in ANY mode (paper or live): refuse to boot so
    /// the publicly funnelled API port never comes up with auth disabled.
    RefuseEmpty,
    /// Live mode, non-empty token that fails the shape gate: refuse to boot.
    RefuseLiveWeak,
}

/// Classifies the boot token. `dry_run` is `config.strategy.dry_run`.
/// O(token length), once at boot.
///
/// Empty SSM tokens are refused unconditionally in BOTH paper and live modes
/// (production runs `dry_run = true` on `0.0.0.0:3001`, so booting with auth
/// disabled exposed `/api/feeds/*` and `/api/debug/*` unauthenticated and
/// skipped spawning `api_token_rotation`).
pub fn bearer_token_boot_verdict(token: &str, dry_run: bool) -> BearerTokenBootVerdict {
    match (
        token.trim().is_empty(),
        is_acceptable_bearer_token(token),
        dry_run,
    ) {
        (true, _, _) => BearerTokenBootVerdict::RefuseEmpty,
        (false, true, _) => BearerTokenBootVerdict::Accept,
        (false, false, true) => BearerTokenBootVerdict::PaperWeakAuthEnabled,
        (false, false, false) => BearerTokenBootVerdict::RefuseLiveWeak,
    }
}

/// Pure floor decision for the 401-triggered out-of-band re-read.
/// `last_trigger_epoch_secs == 0` means "never triggered".
///
/// Degenerate-clock guard (hostile review 2026-07-10, MEDIUM): a `now` of 0
/// (pre-1970 clock / `SystemTime` error coerced via `unwrap_or_default`)
/// is DENIED outright — accepting it would CAS the sentinel 0→0 and leave
/// `last == 0` forever, permanently disabling the 60s floor (every
/// mismatched 401 would then hint an SSM read). Denying costs nothing: the
/// periodic reload loop is the backstop.
fn should_request_oob_reload(now_epoch_secs: u64, last_trigger_epoch_secs: u64) -> bool {
    now_epoch_secs != 0
        && (last_trigger_epoch_secs == 0
            || now_epoch_secs.saturating_sub(last_trigger_epoch_secs) >= OOB_RELOAD_FLOOR_SECS)
}

/// SEC-3 constant-time byte comparison (length check + byte-by-byte XOR
/// fold) — equal-time regardless of first-mismatch position, preventing
/// timing-oracle recovery of the token. Shared by the request-auth path
/// and the rotation same-value check so there is exactly ONE comparison
/// implementation to audit.
fn constant_time_token_eq(candidate: &[u8], expected: &[u8]) -> bool {
    let mut diff: usize = candidate.len() ^ expected.len();
    let max_len = candidate.len().max(expected.len());
    for i in 0..max_len {
        let a = candidate.get(i).copied().unwrap_or(0);
        let b = expected.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

impl std::fmt::Debug for ApiAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiAuthConfig")
            .field("bearer_token", &"[REDACTED]")
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl ApiAuthConfig {
    /// Creates a new config with the given `String` token (test + legacy
    /// callers). Production code paths in `crates/app/src/main.rs`
    /// MUST use [`Self::from_token`] with a `SecretString` from SSM.
    pub fn new(bearer_token: String) -> Self {
        let enabled = !bearer_token.is_empty();
        Self {
            bearer_token: Arc::new(ArcSwap::from_pointee(SecretString::from(bearer_token))),
            reload_hint: Arc::new(TokenReloadHint {
                notify: Notify::new(),
                last_trigger_epoch_secs: AtomicU64::new(0),
            }),
            auth_fail_log_throttles: Arc::new(AuthFailLogThrottles::new()),
            enabled,
        }
    }

    /// Creates a config from a pre-resolved `SecretString` (typically from
    /// AWS SSM Parameter Store via
    /// `tickvault_core::auth::secret_manager::fetch_api_bearer_token`).
    ///
    /// Empty inner string = auth disabled (caller responsibility — main.rs
    /// halts in live mode rather than silently disabling).
    pub fn from_token(bearer_token: SecretString) -> Self {
        let enabled = !bearer_token.expose_secret().is_empty();
        Self {
            bearer_token: Arc::new(ArcSwap::from_pointee(bearer_token)),
            reload_hint: Arc::new(TokenReloadHint {
                notify: Notify::new(),
                last_trigger_epoch_secs: AtomicU64::new(0),
            }),
            auth_fail_log_throttles: Arc::new(AuthFailLogThrottles::new()),
            enabled,
        }
    }

    /// Creates a disabled auth config (development/dry-run mode only).
    pub fn disabled() -> Self {
        Self {
            bearer_token: Arc::new(ArcSwap::from_pointee(SecretString::from(String::new()))),
            reload_hint: Arc::new(TokenReloadHint {
                notify: Notify::new(),
                last_trigger_epoch_secs: AtomicU64::new(0),
            }),
            auth_fail_log_throttles: Arc::new(AuthFailLogThrottles::new()),
            enabled: false,
        }
    }

    /// Loads the CURRENT token for the constant-time comparison in
    /// [`require_bearer_auth`] (lock-free O(1) — the rotation-visible read).
    /// Do NOT expose the inner bytes from any other code path — the entire
    /// point of `SecretString` is to keep the bytes inside the secrecy
    /// boundary.
    fn load_bearer_token(&self) -> arc_swap::Guard<Arc<SecretString>> {
        self.bearer_token.load()
    }

    /// W2#7 (2026-07-10): swap in a re-read token value WITHOUT a restart.
    ///
    /// Fail-open contract: an empty / whitespace / control-char / oversized
    /// value is REJECTED (`RejectedInvalid`) and the CURRENT token keeps
    /// working — an SSM mis-seed can never blank the live token or turn
    /// auth into accept-all. A value equal to the current token returns
    /// `Unchanged` (the common periodic-cycle case, so callers can stay
    /// quiet). Only a genuinely NEW valid value swaps (`Rotated`) — the old
    /// token dies at the swap instant (single-value semantics, no
    /// dual-accept window, per the coordinator-approved W2#7 design).
    ///
    /// Cold path only (periodic ~5 min cadence / ≥60s-floored OOB) — never
    /// on the request path.
    ///
    /// **⚠ CHANGED 2026-10-11 (review of audit SEC-9):** the equality check
    /// now runs BEFORE the shape gate. Paper mode can boot on a weak token
    /// (see [`bearer_token_boot_verdict`]); every re-read then returned that
    /// same value, which was counted `rejected` every cycle and logged as a
    /// swap rejected "on the previously loaded token" although it IS the
    /// loaded token. An equal value is now `Unchanged` (boot already logged
    /// the weak token once); only a differing value meets the shape gate.
    /// A weak value can still never be swapped IN.
    pub fn rotate_bearer_token(&self, new_token: SecretString) -> TokenReloadOutcome {
        let current = self.bearer_token.load();
        if constant_time_token_eq(
            new_token.expose_secret().as_bytes(),
            current.expose_secret().as_bytes(),
        ) {
            return TokenReloadOutcome::Unchanged;
        }
        if !is_valid_reload_token(new_token.expose_secret()) {
            return TokenReloadOutcome::RejectedInvalid;
        }
        self.bearer_token.store(Arc::new(new_token));
        TokenReloadOutcome::Rotated
    }

    /// W2#7: 401-triggered out-of-band reload hint. Called ONLY from the
    /// well-formed-but-mismatched bearer arm of [`require_bearer_auth`]
    /// (never the missing/malformed-header arms — the cheapest probes must
    /// not touch this path). Returns `true` when the hint was accepted
    /// (floor elapsed AND this caller won the CAS); the app-side reload
    /// loop wakes via [`Self::wait_oob_reload`]. Bounded to at most one
    /// accepted trigger per [`OOB_RELOAD_FLOOR_SECS`] regardless of 401
    /// volume — two racing requests inside the floor cannot double-trigger.
    pub fn request_oob_reload(&self) -> bool {
        let now_epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let last = self
            .reload_hint
            .last_trigger_epoch_secs
            .load(Ordering::Acquire);
        if !should_request_oob_reload(now_epoch_secs, last) {
            return false;
        }
        if self
            .reload_hint
            .last_trigger_epoch_secs
            .compare_exchange(last, now_epoch_secs, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // notify_one stores a permit when no waiter is parked, so a
            // trigger landing while the reload loop is mid-cycle is never
            // lost — the next `wait_oob_reload` returns immediately.
            self.reload_hint.notify.notify_one();
            true
        } else {
            false
        }
    }

    /// Awaits the next accepted 401-triggered reload hint (consumed by the
    /// app-side reload loop's `select!` alongside the periodic tick).
    pub async fn wait_oob_reload(&self) {
        self.reload_hint.notify.notified().await;
    }

    /// Test-only accessor for integration tests in `tests/`.
    ///
    /// Marked `#[doc(hidden)]` so it does not appear in rustdoc, and the
    /// name itself documents intent. Production code paths must NOT call
    /// this; the bearer token is meant to stay inside the secrecy boundary
    /// (zeroize on drop, redacted Display). The pre-2026-04-25 code had
    /// `bearer_token` as a public `String` field, so this accessor is a
    /// strict improvement: callers must reach for an explicitly named
    /// test-only method instead of touching a public field.
    ///
    /// Cannot be `#[cfg(test)]` because integration tests in `tests/` link
    /// against the non-test lib build.
    ///
    /// W2#7 (2026-07-10): returns an OWNED `String` (was `&str`) because the
    /// current token now lives behind the lock-free hot-swap holder — a
    /// borrowed slice cannot outlive the load guard. Test-only clone; the
    /// production path never materializes the token outside the boundary.
    #[doc(hidden)]
    pub fn token_value_for_test(&self) -> String {
        self.bearer_token.load().expose_secret().to_string()
    }

    /// **TEST-ONLY constructor.** Loads the API token from the
    /// `TV_API_TOKEN` environment variable. Retained for the existing unit
    /// and integration test suite so tests can inject ad-hoc tokens without
    /// spinning up real AWS SSM. **Production callers in
    /// `crates/app/src/main.rs` MUST NOT use this** — they go through
    /// [`Self::from_token`] with an SSM-fetched `SecretString` per
    /// `.claude/rules/project/rust-code.md` ("always real AWS, never
    /// mocks").
    ///
    /// # Behavior
    /// - Token set and non-empty: auth enabled with that token.
    /// - Token unset/empty + `dry_run = true`: auth disabled (dev passthrough).
    /// - Token unset/empty + `dry_run = false`: fail-closed — generates a
    ///   random UUID v4 token, logs CRITICAL, and enforces auth. This
    ///   prevents accidentally running live with unprotected mutating endpoints.
    // O(1) EXEMPT: begin — cold path, called once at boot
    pub fn from_env(dry_run: bool) -> Self {
        match std::env::var("TV_API_TOKEN") {
            Ok(token) if !token.is_empty() => {
                info!(
                    "GAP-SEC-01: API bearer token authentication enabled (env-var fallback path; \
                     prefer SSM /tickvault/<env>/api/bearer-token in prod)"
                );
                Self::new(token)
            }
            _ => {
                if dry_run {
                    warn!(
                        "GAP-SEC-01: TV_API_TOKEN not set — API authentication disabled (dry-run mode)"
                    );
                    Self::disabled()
                } else {
                    // Fail-closed: generate a random token so auth is still enforced.
                    let generated_token = uuid::Uuid::new_v4().to_string();
                    // SECURITY: Do NOT log the generated token — it protects
                    // the /api/instruments/rebuild endpoint. Log only the fact
                    // that one was generated.
                    error!(
                        code = tickvault_common::error_code::ErrorCode::GapSecApiAuth.code_str(),
                        severity = tickvault_common::error_code::ErrorCode::GapSecApiAuth
                            .severity()
                            .as_str(),
                        "GAP-SEC-01 CRITICAL: TV_API_TOKEN not set in LIVE mode and SSM fetch \
                         failed — auto-generated bearer token for this session (set \
                         /tickvault/<env>/api/bearer-token in SSM, or TV_API_TOKEN env var)"
                    );
                    warn!(
                        "GAP-SEC-01: Move bearer token to SSM /tickvault/<env>/api/bearer-token \
                         to suppress this warning"
                    );
                    Self::new(generated_token)
                }
            }
        }
    }
    // O(1) EXEMPT: end
}

// ---------------------------------------------------------------------------
// Middleware
// ---------------------------------------------------------------------------

/// Upper bound on the peer label taken from a forwarded header. A client IP
/// (IPv4 dotted-quad or bracketed IPv6) never legitimately exceeds this;
/// anything longer is attacker-shaped input and is rejected as a label.
const PEER_LABEL_MAX_LEN: usize = 64;

/// Fixed label when no peer identity is available (no `ConnectInfo`
/// extension wired at the serve site and no forwarded header present —
/// e.g. a direct localhost request).
const PEER_UNKNOWN: &str = "unknown";

/// Fixed label when a forwarded header was present but its first hop did
/// not look like an IP address (log-injection / garbage defence — the raw
/// header value is NEVER logged).
const PEER_INVALID_FORWARDED: &str = "invalid-forwarded";

/// Best-effort client-IP label for auth-failure logs (BUG-3 fix
/// 2026-07-05): the GAP-SEC-01 warns previously carried no context, so an
/// operator could not distinguish their own browser from a credential
/// probe on the public funnel.
///
/// Sources, in order:
///   1. `ConnectInfo<SocketAddr>` request extension (only present when the
///      serve site uses `into_make_service_with_connect_info` — not wired
///      today, checked defensively for the future).
///   2. First hop of `x-forwarded-for` (set by the funnel/reverse proxy).
///      The value is attacker-controllable, so it is sanitized: bounded
///      length + IP-address charset only; anything else degrades to
///      [`PEER_INVALID_FORWARDED`]. No header value is ever echoed.
///   3. [`PEER_UNKNOWN`].
///
/// Cold path only (auth failures) — the allocation here never touches the
/// tick hot path.
fn client_peer_label(request: &Request) -> String {
    if let Some(connect_info) = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        return connect_info.0.ip().to_string();
    }
    if let Some(forwarded) = request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
    {
        return sanitize_forwarded_peer(forwarded);
    }
    PEER_UNKNOWN.to_string()
}

/// Pure sanitizer for the first `x-forwarded-for` hop: accepts only
/// IP-shaped strings (ASCII hex digits, `.`, `:`, `[`, `]`) up to
/// [`PEER_LABEL_MAX_LEN`] bytes. Everything else maps to the fixed
/// [`PEER_INVALID_FORWARDED`] label so a hostile header can never inject
/// arbitrary bytes into the log line.
fn sanitize_forwarded_peer(forwarded: &str) -> String {
    let first_hop = forwarded.split(',').next().unwrap_or("").trim();
    let ip_shaped = !first_hop.is_empty()
        && first_hop.len() <= PEER_LABEL_MAX_LEN
        && first_hop
            .chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | ':' | '[' | ']'));
    if ip_shaped {
        first_hop.to_string()
    } else {
        PEER_INVALID_FORWARDED.to_string()
    }
}

/// O(1) lock-free 1-per-second log throttle for unauthenticated 401 bursts.
///
/// Under a credential/scanner flood, `tv_api_auth_failed_total` MUST still
/// increment on every rejection (exact alarm fidelity), while the `warn!`
/// emission (and its `client_peer_label` / `truncate_log_path` work) is capped
/// at one log line per second. Suppressed rejections are counted atomically
/// and surfaced via `suppressed` on the next emitted warning.
struct AuthFailLogThrottle {
    last_logged_epoch_secs: AtomicU64,
    suppressed: AtomicU64,
}

impl AuthFailLogThrottle {
    const fn new() -> Self {
        Self {
            last_logged_epoch_secs: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    /// Returns `Some(suppressed_count)` when this caller claims the 1-second
    /// log slot for `now_epoch_secs`, or `None` when suppressed.
    fn try_acquire(&self, now_epoch_secs: u64) -> Option<u64> {
        let slot = now_epoch_secs.max(1);
        let mut last = self.last_logged_epoch_secs.load(Ordering::Relaxed);
        while slot > last {
            match self.last_logged_epoch_secs.compare_exchange_weak(
                last,
                slot,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(self.suppressed.swap(0, Ordering::AcqRel)),
                Err(actual) => last = actual,
            }
        }
        self.suppressed.fetch_add(1, Ordering::Relaxed);
        None
    }
}

/// Per-failure-class auth-failure log throttles owned by [`ApiAuthConfig`]
/// (shared across per-request clones via `Arc`). Giving each class its own
/// throttle ensures missing/malformed probe bursts never silence invalid-bearer
/// warnings and independent configs/tests never cross-contaminate.
struct AuthFailLogThrottles {
    invalid_bearer: AuthFailLogThrottle,
    malformed_header: AuthFailLogThrottle,
    missing_header: AuthFailLogThrottle,
}

impl AuthFailLogThrottles {
    const fn new() -> Self {
        Self {
            invalid_bearer: AuthFailLogThrottle::new(),
            malformed_header: AuthFailLogThrottle::new(),
            missing_header: AuthFailLogThrottle::new(),
        }
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Movers stay closed (503) even with a config whose auth is disabled, which
/// the running app cannot have: an empty token refuses the boot in every mode
/// ([`bearer_token_boot_verdict`]). Empty configured tokens cannot authenticate
/// an empty Bearer value, even if the public enabled flag was set
/// independently.
pub(crate) async fn require_configured_bearer_auth(
    axum::extract::State(config): axum::extract::State<ApiAuthConfig>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if !config.enabled || config.load_bearer_token().expose_secret().is_empty() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    require_bearer_auth(axum::extract::State(config), request, next).await
}

/// Bearer token validation middleware for mutating endpoints.
///
/// GAP-SEC-01: Protects mutating API endpoints with bearer token auth.
/// Returns 401 Unauthorized if the token is missing or invalid.
///
/// # Usage
/// Applied via `axum::middleware::from_fn_with_state` on protected routes.
// WIRING-EXEMPT: axum middleware — passed as a VALUE to `from_fn_with_state(.., require_bearer_auth)` at crates/api/src/lib.rs:166 and :209, never called with parens, so the guard's call-site pattern cannot see it. Verified wired, not dormant.
pub async fn require_bearer_auth(
    axum::extract::State(config): axum::extract::State<ApiAuthConfig>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // If auth is disabled, pass through
    if !config.enabled {
        return Ok(next.run(request).await);
    }

    // Extract Authorization header — reject requests carrying duplicate
    // Authorization headers (RFC 9110 §11.6.2 / proxy-smuggling defense):
    // mapping >1 header to `Some("")` routes directly into the existing
    // malformed-header 401 rejection arm (no OOB reload hint, rate-limited warn).
    let mut auth_headers = request
        .headers()
        .get_all(axum::http::header::AUTHORIZATION)
        .iter();
    let auth_header = match (auth_headers.next(), auth_headers.next()) {
        (None, _) => None,
        (Some(_), Some(_)) => Some(""),
        (Some(value), None) => value.to_str().ok(),
    };

    match auth_header {
        Some(header) if header.starts_with("Bearer ") => {
            let token = &header[7..]; // Skip "Bearer "
            // SEC-3: Constant-time comparison prevents timing oracle attacks
            // (constant_time_token_eq — the single audited implementation).
            // load_bearer_token() is the rotation-visible lock-free read of
            // the CURRENT token (W2#7); the guard briefly accesses the
            // SecretString inner bytes — kept inside the secrecy boundary.
            let current_token = config.load_bearer_token();
            let expected = current_token.expose_secret().as_bytes();
            if expected.is_empty() {
                let request_path = truncate_log_path(request.uri().path());
                warn!(
                    path = %request_path,
                    peer = %client_peer_label(&request),
                    "GAP-SEC-01: API auth enabled with empty token — failing closed (503)"
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            let token_match = constant_time_token_eq(token.as_bytes(), expected);
            if token_match {
                Ok(next.run(request).await)
            } else {
                // 401-burst visibility (2026-07-10): SINGLE UNLABELED counter —
                // one increment per bearer-auth rejection; the warn itself is
                // capped at 1/s per failure class via config.auth_fail_log_throttles
                // so 401 floods cannot amplify CloudWatch logs or allocate peer
                // strings per probe.
                // Feeds tv-<env>-api-auth-failed via metrics log group delta
                // extraction (auth-failed-alarm.tf). Lockstep ratchet:
                // crates/app/tests/auth_failed_alarm_wiring_guard.rs.
                metrics::counter!("tv_api_auth_failed_total").increment(1);
                // W2#7 (2026-07-10): a WELL-FORMED but mismatched bearer may be
                // the operator's freshly rotated token arriving before the
                // periodic SSM re-read — hint the reload loop, hard-floored at
                // OOB_RELOAD_FLOOR_SECS (attacker 401 spam ⇒ ≤1 SSM read/60s).
                // The missing/malformed-header arms deliberately do NOT hint.
                // Wave-26: only hint when the candidate meets BEARER_TOKEN_MIN_LEN
                // graphic-ASCII shape so trivial 1-byte probes cannot consume the 60s slot.
                if token.len() >= BEARER_TOKEN_MIN_LEN
                    && token.bytes().all(|b| b.is_ascii_graphic())
                    && config.request_oob_reload()
                {
                    debug!("GAP-SEC-01: mismatched bearer — out-of-band token re-read hinted");
                }
                // BUG-3 fix (2026-07-05) + Wave-30 per-class 1/s throttle: compute
                // path and sanitized peer label lazily ONLY when emitting.
                if let Some(suppressed) = config
                    .auth_fail_log_throttles
                    .invalid_bearer
                    .try_acquire(now_unix_secs())
                {
                    let request_path = truncate_log_path(request.uri().path());
                    warn!(
                        path = %request_path,
                        peer = %client_peer_label(&request),
                        suppressed,
                        "GAP-SEC-01: API auth failed — invalid bearer token"
                    );
                }
                Err(StatusCode::UNAUTHORIZED)
            }
        }
        Some(_) => {
            // 401-burst counter — see the invalid-token arm comment.
            metrics::counter!("tv_api_auth_failed_total").increment(1);
            if let Some(suppressed) = config
                .auth_fail_log_throttles
                .malformed_header
                .try_acquire(now_unix_secs())
            {
                let request_path = truncate_log_path(request.uri().path());
                warn!(
                    path = %request_path,
                    peer = %client_peer_label(&request),
                    suppressed,
                    "GAP-SEC-01: API auth failed — malformed Authorization header"
                );
            }
            Err(StatusCode::UNAUTHORIZED)
        }
        None => {
            // 401-burst counter — see the invalid-token arm comment.
            metrics::counter!("tv_api_auth_failed_total").increment(1);
            if let Some(suppressed) = config
                .auth_fail_log_throttles
                .missing_header
                .try_acquire(now_unix_secs())
            {
                let request_path = truncate_log_path(request.uri().path());
                warn!(
                    path = %request_path,
                    peer = %client_peer_label(&request),
                    suppressed,
                    "GAP-SEC-01: API auth failed — missing Authorization header"
                );
            }
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

/// Cap logged URI paths at 128 UTF-8 bytes (allocation-free when within cap)
/// so unauthenticated long-path floods cannot amplify CloudWatch log ingestion
/// or saturate the non-blocking app_log buffer.
fn truncate_log_path(raw_path: &str) -> std::borrow::Cow<'_, str> {
    if raw_path.len() <= 128 {
        std::borrow::Cow::Borrowed(raw_path)
    } else {
        let mut end = 128;
        while !raw_path.is_char_boundary(end) {
            end -= 1;
        }
        std::borrow::Cow::Owned(format!("{}...", &raw_path[..end]))
    }
}

// ---------------------------------------------------------------------------
// Request Tracing Middleware (L5)
// ---------------------------------------------------------------------------

/// Maps an HTTP method to a STATIC label. Total function — an
/// attacker-controlled method can only ever produce one of ten fixed
/// `&'static str` values.
///
/// # Why this exists: unbounded, remotely-driven metric cardinality
///
/// This label was `method.to_string()`. `http::Method` accepts ANY RFC-7230
/// token as an extension method, so `curl -X ANYTHINGATALL` minted a brand-new
/// label set — and `metrics_exporter_prometheus` is configured with no
/// `idle_timeout` (`observability.rs`), so its registry NEVER evicts. Each
/// distinct method permanently allocated a histogram plus its full bucket
/// vector, at request rate.
///
/// Three things made it reachable rather than theoretical:
/// `request_tracing` is the OUTERMOST `.layer()` in `build_router_with_auth`,
/// so it records BEFORE `require_bearer_auth` rejects — unauthenticated;
/// it sits OUTSIDE `public_rate_limit`, which is a `route_layer` scoped to
/// two routes — unthrottled; and the API is publicly funnelled on 3001.
///
/// The failure shape is worse than memory: every new series enlarges the
/// `/metrics` scrape body, and a scrape that times out takes EVERY live-lane
/// alarm blind while the feed still looks healthy. Cardinality abuse of the
/// observability layer to blind the observability layer.
///
/// NORMALISATION, not eviction, and not a cap. An `idle_timeout` would
/// silently drop legitimate low-traffic series — hiding real data to bound
/// fake data. A cap would start refusing real methods once poisoned. Folding
/// to a fixed set means the attack produces exactly one extra series
/// (`other`) forever. This mirrors `public_guard::endpoint_label`, which
/// already got this right for paths.
fn method_label(method: &axum::http::Method) -> &'static str {
    match *method {
        axum::http::Method::GET => "GET",
        axum::http::Method::POST => "POST",
        axum::http::Method::PUT => "PUT",
        axum::http::Method::DELETE => "DELETE",
        axum::http::Method::HEAD => "HEAD",
        axum::http::Method::OPTIONS => "OPTIONS",
        axum::http::Method::PATCH => "PATCH",
        axum::http::Method::TRACE => "TRACE",
        axum::http::Method::CONNECT => "CONNECT",
        _ => "other",
    }
}

/// Maps a status code to a STATIC label.
///
/// Status is inherently bounded (a `u16`), so unlike the method it was never a
/// cardinality risk — but `status.to_string()` still allocated a `String` on
/// EVERY request, on a path whose own doc claimed it did not allocate.
///
/// The codes this API actually returns are enumerated exactly; anything else
/// folds to its class. That is a deliberate, stated trade: an unusual code
/// keeps its class rather than its exact value, which is strictly more useful
/// than the allocation it replaces and cannot surprise a dashboard reading the
/// enumerated set.
fn status_label(status: u16) -> &'static str {
    match status {
        200 => "200",
        201 => "201",
        202 => "202",
        204 => "204",
        304 => "304",
        400 => "400",
        401 => "401",
        403 => "403",
        404 => "404",
        405 => "405",
        408 => "408",
        409 => "409",
        413 => "413",
        429 => "429",
        500 => "500",
        502 => "502",
        503 => "503",
        504 => "504",
        100..=199 => "1xx",
        203 | 205..=299 => "2xx",
        300..=303 | 305..=399 => "3xx",
        402 | 404..=428 | 430..=499 => "4xx",
        501 | 505..=599 => "5xx",
        _ => "other",
    }
}

/// True for rejection/probe/shed statuses whose per-request completion logs are
/// downgraded to `debug` so scanner/401/429/503 storms cannot flood info logs.
#[inline]
fn is_debug_only_request_status(status: u16) -> bool {
    matches!(status, 401 | 404 | 429 | 503)
}

/// Rounds request duration in milliseconds to 2 decimal places numerically
/// without allocating a formatted `String` on every HTTP response.
#[inline]
fn round_duration_ms(duration_ms: f64) -> f64 {
    (duration_ms * 100.0).round() / 100.0
}

/// Request tracing middleware — logs every HTTP request with method, path,
/// status code, and duration. Emits `tv_api_request_duration_ms` histogram
/// for Prometheus/Grafana dashboards.
///
/// # Performance
/// O(1) per request — one `Instant::now()` + one histogram observe.
///
/// Both histogram labels are `&'static str` (see [`method_label`] and
/// [`status_label`]), so the label set is bounded by construction and the
/// emit allocates nothing. The `path` below IS still allocated, but it goes
/// only to the structured log, never to a metric label — logs are
/// rotated and size-bounded; a metric registry is not.
// WIRING-EXEMPT: axum middleware — passed as a VALUE to `from_fn(request_tracing)` at crates/api/src/lib.rs:314, never called with parens, so the guard's call-site pattern cannot see it. Verified wired, not dormant.
pub async fn request_tracing(request: Request, next: Next) -> Response {
    let start = std::time::Instant::now();
    let method = method_label(request.method());
    let path = truncate_log_path(request.uri().path()).into_owned();

    let mut response = next.run(request).await;
    if !response
        .headers()
        .contains_key(axum::http::header::CACHE_CONTROL)
    {
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    if !response
        .headers()
        .contains_key(axum::http::header::X_CONTENT_TYPE_OPTIONS)
    {
        response.headers_mut().insert(
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            axum::http::HeaderValue::from_static("nosniff"),
        );
    }
    if !response
        .headers()
        .contains_key(axum::http::header::REFERRER_POLICY)
    {
        response.headers_mut().insert(
            axum::http::header::REFERRER_POLICY,
            axum::http::HeaderValue::from_static("no-referrer"),
        );
    }

    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let status = response.status().as_u16();

    // Emit histogram for Grafana dashboards (P99 latency, throughput, etc.)
    metrics::histogram!("tv_api_request_duration_ms",
        "method" => method,
        "status" => status_label(status),
    )
    .record(duration_ms);

    let duration_ms_rounded = round_duration_ms(duration_ms);
    // Structured log for audit trail — includes all 5W fields.
    if is_debug_only_request_status(status) {
        tracing::debug!(
            http.method = method,
            http.path = %path,
            http.status = status,
            duration_ms = duration_ms_rounded,
            "API request completed"
        );
    } else {
        tracing::info!(
            http.method = method,
            http.path = %path,
            http.status = status,
            duration_ms = duration_ms_rounded,
            "API request completed"
        );
    }

    response
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes all `TV_API_TOKEN` env-var mutations across tests in
    /// this file.
    ///
    /// Rust 2024 promoted `std::env::set_var` / `remove_var` to `unsafe`
    /// because they can race with any other thread reading the env. A
    /// ThreadSanitizer run on 2026-04-20 (GitHub issue #304) detected
    /// exactly this: parallel test execution mutated `TV_API_TOKEN`
    /// from multiple threads without synchronization.
    ///
    /// Every test that calls `unsafe { std::env::set_var }` or
    /// `unsafe { std::env::remove_var }` MUST acquire this lock first:
    ///
    /// ```rust,ignore
    /// #[test]
    /// fn my_test() {
    ///     let _env_guard = lock_env();
    ///     unsafe { std::env::set_var("TV_API_TOKEN", "...") };
    ///     // ... test body ...
    ///     unsafe { std::env::remove_var("TV_API_TOKEN") };
    ///     // `_env_guard` drops at end-of-scope, releasing the mutex.
    /// }
    /// ```
    ///
    /// On poisoned lock (another test panicked while holding it) we
    /// recover the inner guard rather than propagating the poison —
    /// the env var state may be wrong, but the failing test already
    /// reported its own error, and blocking every downstream env test
    /// on one earlier failure is strictly worse for CI signal.
    static ENV_MUTATION_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
        std::sync::OnceLock::new();

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_MUTATION_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Named handler function shared by all middleware tests.
    /// Using a single named function instead of separate `|| async { "ok" }`
    /// closures ensures coverage when at least one test reaches the handler.
    async fn mock_handler() -> &'static str {
        "ok"
    }

    // -----------------------------------------------------------------------
    // ApiAuthConfig
    // -----------------------------------------------------------------------

    #[test]
    fn test_api_auth_config_new_enabled() {
        let config = ApiAuthConfig::new("my-secret-token".to_string());
        assert!(config.enabled);
        assert_eq!(
            config.bearer_token.load().expose_secret(),
            "my-secret-token"
        );
    }

    #[test]
    fn test_api_auth_config_new_empty_disabled() {
        let config = ApiAuthConfig::new(String::new());
        assert!(!config.enabled);
    }

    #[test]
    fn test_api_auth_config_disabled() {
        let config = ApiAuthConfig::disabled();
        assert!(!config.enabled);
        assert!(config.bearer_token.load().expose_secret().is_empty());
    }

    #[test]
    fn test_api_auth_config_clone() {
        let config = ApiAuthConfig::new("token123".to_string());
        let cloned = config.clone();
        assert_eq!(cloned.bearer_token.load().expose_secret(), "token123");
        assert!(cloned.enabled);
    }

    // -----------------------------------------------------------------------
    // Bearer token parsing
    // -----------------------------------------------------------------------

    #[test]
    fn test_bearer_token_extraction() {
        let header = "Bearer my-secret-token";
        assert!(header.starts_with("Bearer "));
        let token = &header[7..];
        assert_eq!(token, "my-secret-token");
    }

    #[test]
    fn test_bearer_token_empty_after_prefix() {
        let header = "Bearer ";
        let token = &header[7..];
        assert!(token.is_empty());
    }

    #[test]
    fn test_non_bearer_auth_rejected() {
        let header = "Basic dXNlcjpwYXNz";
        assert!(!header.starts_with("Bearer "));
    }

    // -----------------------------------------------------------------------
    // Integration test: middleware with axum
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_disabled_passes_through() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::disabled();

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_auth_enabled_missing_token_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_enabled_valid_token_passes() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer secret123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_auth_enabled_wrong_token_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_enabled_basic_auth_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Basic dXNlcjpwYXNz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_empty_bearer_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer ")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // -------------------------------------------------------------------
    // GAP-SEC-01: Case sensitivity — "bearer " (lowercase) rejected
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_lowercase_bearer_rejected() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret123".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // "bearer " (lowercase b) must be rejected — case-sensitive prefix
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "bearer secret123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // -------------------------------------------------------------------
    // Multiple auth headers — only first header value matters
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_multiple_headers_first_value_used() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("correct-token".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // First header is valid — should pass even if a second header
        // with wrong token were present. headers().get() returns first.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer correct-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // -------------------------------------------------------------------
    // Concurrent requests — 3 simultaneous valid requests all succeed
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_concurrent_requests_all_succeed() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("concurrent-token".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // Clone the app into a tower::Service that can handle multiple requests
        let mut service = app.into_service();

        // Send 3 concurrent requests
        let req1 = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer concurrent-token")
            .body(Body::empty())
            .unwrap();
        let req2 = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer concurrent-token")
            .body(Body::empty())
            .unwrap();
        let req3 = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer concurrent-token")
            .body(Body::empty())
            .unwrap();

        let (r1, r2, r3) = tokio::join!(
            ServiceExt::<Request<Body>>::ready(&mut service),
            async { Ok::<_, std::convert::Infallible>(()) },
            async { Ok::<_, std::convert::Infallible>(()) },
        );
        r1.expect("service ready");

        // Use oneshot-style sequential sends (tower::Service)
        // For true concurrency, clone the router into separate services
        let app1 = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                ApiAuthConfig::new("concurrent-token".to_string()),
                require_bearer_auth,
            ))
            .with_state(ApiAuthConfig::new("concurrent-token".to_string()));
        let app2 = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                ApiAuthConfig::new("concurrent-token".to_string()),
                require_bearer_auth,
            ))
            .with_state(ApiAuthConfig::new("concurrent-token".to_string()));
        let app3 = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                ApiAuthConfig::new("concurrent-token".to_string()),
                require_bearer_auth,
            ))
            .with_state(ApiAuthConfig::new("concurrent-token".to_string()));

        let (resp1, resp2, resp3) =
            tokio::join!(app1.oneshot(req1), app2.oneshot(req2), app3.oneshot(req3),);

        // Suppress unused variable warnings
        let _ = (r2, r3);

        assert_eq!(resp1.unwrap().status(), StatusCode::OK);
        assert_eq!(resp2.unwrap().status(), StatusCode::OK);
        assert_eq!(resp3.unwrap().status(), StatusCode::OK);
    }

    // -------------------------------------------------------------------
    // Token with special characters — `-`, `_`, `.` should work
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_token_with_special_chars() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let special_token = "eyJ-alg_OiJ.IUzI1NiJ9.test-token_v2.0";
        let config = ApiAuthConfig::new(special_token.to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {}", special_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // -------------------------------------------------------------------
    // Very long token — 1000 characters should work
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_very_long_token() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let long_token: String = "a".repeat(1000);
        let config = ApiAuthConfig::new(long_token.clone());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {}", long_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // -------------------------------------------------------------------
    // Config debug format — must not leak the token value
    // -------------------------------------------------------------------

    #[test]
    fn test_api_auth_config_debug_contains_field_names() {
        let config = ApiAuthConfig::new("super-secret-value".to_string());
        let debug_output = format!("{config:?}");

        // Debug should contain the field name "bearer_token"
        assert!(
            debug_output.contains("bearer_token"),
            "Debug output must contain 'bearer_token' field name"
        );
        // Debug should contain the "enabled" field
        assert!(
            debug_output.contains("enabled"),
            "Debug output must contain 'enabled' field name"
        );
    }

    // -------------------------------------------------------------------
    // from_env: dry_run vs live mode fail-closed behavior
    // -------------------------------------------------------------------

    #[test]
    fn test_from_env_dry_run_no_token_disables_auth() {
        let _env_guard = lock_env();
        // Remove TV_API_TOKEN to simulate unset
        unsafe { std::env::remove_var("TV_API_TOKEN") };
        let config = ApiAuthConfig::from_env(true);
        assert!(!config.enabled, "dry_run + no token = auth disabled");
        assert!(config.bearer_token.load().expose_secret().is_empty());
    }

    #[test]
    fn test_from_env_live_mode_no_token_generates_token() {
        let _env_guard = lock_env();
        // Remove TV_API_TOKEN to simulate unset
        unsafe { std::env::remove_var("TV_API_TOKEN") };
        let config = ApiAuthConfig::from_env(false);
        assert!(
            config.enabled,
            "live mode + no token = auth enabled with generated token"
        );
        assert!(
            !config.bearer_token.load().expose_secret().is_empty(),
            "generated token must not be empty"
        );
        // Verify it looks like a UUID v4
        assert_eq!(
            config.bearer_token.load().expose_secret().len(),
            36,
            "UUID v4 is 36 chars"
        );
    }

    #[test]
    fn test_from_env_live_mode_no_token_generates_unique_tokens() {
        let _env_guard = lock_env();
        unsafe { std::env::remove_var("TV_API_TOKEN") };
        let config1 = ApiAuthConfig::from_env(false);
        let config2 = ApiAuthConfig::from_env(false);
        assert_ne!(
            config1.bearer_token.load().expose_secret(),
            config2.bearer_token.load().expose_secret(),
            "each call must generate a unique token"
        );
    }

    #[test]
    fn test_from_env_with_token_ignores_dry_run() {
        // NOTE: env var tests are inherently racy under parallel execution.
        // We test the struct constructor directly to avoid env var races.
        let config = ApiAuthConfig::new("explicit-token".to_string());
        assert!(config.enabled);
        assert_eq!(config.bearer_token.load().expose_secret(), "explicit-token");
    }

    // =====================================================================
    // Additional coverage: whitespace-only tokens, unicode, non-UTF8 headers
    // =====================================================================

    #[test]
    fn test_api_auth_config_whitespace_token_enabled() {
        // Whitespace-only token should still be "enabled" (non-empty)
        let config = ApiAuthConfig::new("   ".to_string());
        assert!(config.enabled);
        assert_eq!(config.bearer_token.load().expose_secret(), "   ");
    }

    #[tokio::test]
    async fn test_auth_enabled_whitespace_token_exact_match_required() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("my-token".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // Token with extra whitespace should NOT match
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer my-token ")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_bearer_only_no_space_rejected() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // "Bearersecret" (no space) should be treated as non-Bearer prefix
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn test_api_auth_config_new_single_char_token() {
        let config = ApiAuthConfig::new("x".to_string());
        assert!(config.enabled);
        assert_eq!(config.bearer_token.load().expose_secret(), "x");
    }

    #[tokio::test]
    async fn test_auth_empty_authorization_header_rejected() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // -------------------------------------------------------------------
    // from_env: TV_API_TOKEN set with a non-empty value
    // -------------------------------------------------------------------

    #[test]
    fn test_from_env_with_explicit_token_set() {
        let _env_guard = lock_env();
        // Set TV_API_TOKEN so from_env() takes the Ok(token) path
        unsafe { std::env::set_var("TV_API_TOKEN", "test-explicit-token-12345") };
        let config = ApiAuthConfig::from_env(true);
        assert!(config.enabled);
        assert_eq!(
            config.bearer_token.load().expose_secret(),
            "test-explicit-token-12345"
        );

        // Also works in live mode
        let config_live = ApiAuthConfig::from_env(false);
        assert!(config_live.enabled);
        assert_eq!(
            config_live.bearer_token.load().expose_secret(),
            "test-explicit-token-12345"
        );

        // Clean up
        unsafe { std::env::remove_var("TV_API_TOKEN") };
    }

    // -------------------------------------------------------------------
    // from_env: TV_API_TOKEN set to empty string
    // -------------------------------------------------------------------

    #[test]
    fn test_from_env_empty_token_string_dry_run_disables_auth() {
        let _env_guard = lock_env();
        unsafe { std::env::set_var("TV_API_TOKEN", "") };
        let config = ApiAuthConfig::from_env(true);
        assert!(!config.enabled, "empty token + dry_run = disabled");
        assert!(config.bearer_token.load().expose_secret().is_empty());
        unsafe { std::env::remove_var("TV_API_TOKEN") };
    }

    #[test]
    fn test_from_env_empty_token_string_live_generates_token() {
        let _env_guard = lock_env();
        unsafe { std::env::set_var("TV_API_TOKEN", "") };
        let config = ApiAuthConfig::from_env(false);
        assert!(
            config.enabled,
            "empty token + live = enabled with generated"
        );
        assert!(!config.bearer_token.load().expose_secret().is_empty());
        assert_eq!(
            config.bearer_token.load().expose_secret().len(),
            36,
            "generated UUID v4 is 36 chars"
        );
        unsafe { std::env::remove_var("TV_API_TOKEN") };
    }

    // -------------------------------------------------------------------
    // Non-UTF8 Authorization header: to_str().ok() returns None → 401
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_non_utf8_header_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::{HeaderValue, Request};
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("secret".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // Build a request with a non-UTF8 Authorization header value
        let mut request = Request::builder()
            .uri("/protected")
            .body(Body::empty())
            .unwrap();
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_bytes(&[0x80, 0x81, 0x82]).unwrap(),
        );

        let response = app.oneshot(request).await.unwrap();
        // to_str().ok() returns None → falls through to None match arm → 401
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // -------------------------------------------------------------------
    // Token exactly matching "Bearer " prefix with no token part
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn test_auth_bearer_prefix_only_returns_401() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("nonempty".to_string());

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // "Bearer " (with trailing space but no token) — token is "" which != "nonempty"
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer ")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // -----------------------------------------------------------------------
    // Request tracing middleware (L5)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_request_tracing_returns_response_and_preserves_status() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let app = Router::new()
            .route("/health", axum::routing::get(mock_handler))
            .layer(axum::middleware::from_fn(super::request_tracing));

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_request_tracing_404_for_unknown_route() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let app = Router::new()
            .route("/health", axum::routing::get(mock_handler))
            .layer(axum::middleware::from_fn(super::request_tracing));

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // =========================================================================
    // 2026-04-25 security audit (PR #357) — SecretString migration regressions
    // =========================================================================

    /// SEC-1 (HIGH→FIXED): bearer_token field MUST be SecretString.
    /// Source-scan ratchet: any future regression to `String` is caught at
    /// compile time because SecretString does not coerce to String.
    /// This test documents the type and pins the secrecy-crate semantics.
    #[test]
    fn test_bearer_token_field_is_secret_string() {
        let config = ApiAuthConfig::new("test-token".to_string());
        // SecretString::expose_secret() returns &str — coerces from
        // SecretString only via the secrecy crate API, NEVER via Deref.
        // (W2#7: bind the hot-swap load guard first so the borrow outlives
        // the temporary.)
        let guard = config.bearer_token.load();
        let exposed: &str = guard.expose_secret();
        assert_eq!(exposed, "test-token");
    }

    /// SEC-2 (HIGH→FIXED): from_token constructor accepts a pre-resolved
    /// SecretString (typically from SSM). Verifies the auth-enable bit
    /// flips correctly based on the inner string's emptiness.
    #[test]
    fn test_from_token_with_non_empty_secret_enables_auth() {
        let token = SecretString::from("ssm-fetched-token".to_string());
        let config = ApiAuthConfig::from_token(token);
        assert!(config.enabled, "non-empty SecretString must enable auth");
        assert_eq!(
            config.bearer_token.load().expose_secret(),
            "ssm-fetched-token",
            "token roundtrip"
        );
    }

    #[test]
    fn test_from_token_with_empty_secret_disables_auth() {
        let token = SecretString::from(String::new());
        let config = ApiAuthConfig::from_token(token);
        assert!(!config.enabled, "empty SecretString must disable auth");
    }

    /// SEC-3: Debug impl never leaks the token bytes.
    /// Even after migrating to SecretString, the manual Debug impl stays as
    /// defense-in-depth. This test verifies the secret never appears in the
    /// Debug output regardless of which constructor was used.
    #[test]
    fn test_from_token_debug_does_not_leak_secret() {
        let token = SecretString::from("super-secret-ssm-value-12345".to_string());
        let config = ApiAuthConfig::from_token(token);
        let debug_output = format!("{config:?}");
        assert!(
            !debug_output.contains("super-secret-ssm-value-12345"),
            "Debug must NOT contain the token bytes; got: {debug_output}"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "Debug must contain [REDACTED] marker"
        );
    }

    /// SEC-4: Constant-time comparison still works after the SecretString
    /// migration. load_bearer_token() exposes the raw bytes only inside
    /// the auth middleware boundary.
    #[tokio::test]
    async fn test_from_token_full_auth_round_trip() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let token = SecretString::from("ssm-style-token-abc".to_string());
        let config = ApiAuthConfig::from_token(token);
        assert!(config.enabled);

        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // Valid token via from_token → 200 OK
        let response_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer ssm-style-token-abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response_ok.status(), StatusCode::OK);

        // Wrong token → 401
        let response_bad = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response_bad.status(), StatusCode::UNAUTHORIZED);
    }

    /// SEC-5 (MED→FIXED): Clone preserves the SecretString without leaking
    /// the inner bytes — secrecy::SecretString is Clone and the inner heap
    /// allocation is a fresh allocation per clone (separate Drop lifecycle).
    #[test]
    fn test_clone_preserves_secret_token_value() {
        let original = ApiAuthConfig::new("clone-me".to_string());
        let cloned = original.clone();
        assert_eq!(original.bearer_token.load().expose_secret(), "clone-me");
        assert_eq!(cloned.bearer_token.load().expose_secret(), "clone-me");
        assert_eq!(original.enabled, cloned.enabled);
    }

    /// SEC-6: bearer_token field is private. External callers must use
    /// `token_value_for_test()` (test-only accessor) or the public
    /// constructors. This test verifies the accessor returns the expected
    /// inner value and that production code paths cannot bypass it.
    #[test]
    fn test_token_value_for_test_accessor_round_trip() {
        let config = ApiAuthConfig::new("private-field-test".to_string());
        // In-module access — verify accessor matches direct field access.
        assert_eq!(
            config.token_value_for_test(),
            config.bearer_token.load().expose_secret()
        );
        assert_eq!(config.token_value_for_test(), "private-field-test");
    }

    /// SEC-7 (HIGH→FIXED, hardened): `crates/app/src/main.rs` must source
    /// the API bearer token from SSM ONLY — no env-var fallback. This
    /// source-scan ratchet reads the literal main.rs file and verifies:
    ///
    /// 1. Both boot paths call `fetch_api_bearer_token().await.context(...)`
    ///    with a `?` propagator (hard-fail on SSM error).
    /// 2. NEITHER boot path calls `ApiAuthConfig::from_env(...)` —
    ///    that constructor is reserved for the test suite.
    ///
    /// The 2026-04-25 audit (PR #357) initially shipped with an env-var
    /// fallback for local dev; Parthiban then asked whether everything
    /// already reads from real AWS SSM (yes — `~/.aws/credentials` on Mac
    /// points to the same endpoint as the EC2 IAM role). The fallback was
    /// removed to match `fetch_dhan_credentials` / `fetch_telegram_*`
    /// boot semantics. This test blocks any silent regression that
    /// re-introduces the fallback.
    #[test]
    fn test_main_rs_uses_ssm_only_no_env_fallback() {
        let main_rs = std::fs::read_to_string("../app/src/main.rs")
            .or_else(|_| std::fs::read_to_string("crates/app/src/main.rs"))
            .expect("main.rs must be readable from middleware test working dir");

        // The boot path must hard-fail on SSM error via `.await.context(...)?`.
        // PR-C2 (2026-07-13): the FAST crash-recovery boot arm was deleted
        // with the Dhan live-WS lane, so the single surviving boot path
        // (build_shared_infra) carries the one required call — the ratchet
        // moves from >=2 (slow + fast) to >=1 without weakening the
        // no-env-fallback contract (the negative ratchet below is unchanged).
        let ssm_calls = main_rs
            .matches("fetch_api_bearer_token()\n            .await\n            .context")
            .count()
            + main_rs
                .matches("fetch_api_bearer_token()\n        .await\n        .context")
                .count();
        assert!(
            ssm_calls >= 1,
            "main.rs MUST call fetch_api_bearer_token().await.context(...) in the \
             boot path; found {ssm_calls} occurrence(s). Regressing this \
             re-introduces an env-var fallback that violates project rule \
             'always real AWS, never mocks'."
        );

        // Negative ratchet: from_env(config.strategy.dry_run) must NOT appear.
        // That call signature is the SSM-fallback pattern that the audit removed.
        assert!(
            !main_rs.contains("ApiAuthConfig::from_env(config.strategy.dry_run)"),
            "main.rs MUST NOT call ApiAuthConfig::from_env(config.strategy.dry_run). \
             That construction was the env-var fallback removed in PR #357. \
             Production paths must use ApiAuthConfig::from_token(SecretString) only."
        );

        // Sanity: from_token call exists in main.rs.
        assert!(
            main_rs.contains("ApiAuthConfig::from_token("),
            "main.rs MUST construct the config via ApiAuthConfig::from_token(SecretString)."
        );
    }

    // =====================================================================
    // BUG-3 fix (2026-07-05): auth-failure warns carry path + peer context
    // =====================================================================

    #[test]
    fn test_sanitize_forwarded_peer_accepts_ipv4_first_hop() {
        assert_eq!(
            sanitize_forwarded_peer("203.0.113.7, 10.0.0.1"),
            "203.0.113.7",
            "first hop of a comma-separated x-forwarded-for chain is the client"
        );
    }

    #[test]
    fn test_sanitize_forwarded_peer_accepts_ipv6() {
        assert_eq!(sanitize_forwarded_peer("2001:db8::1"), "2001:db8::1");
        assert_eq!(sanitize_forwarded_peer("[2001:db8::1]"), "[2001:db8::1]");
    }

    #[test]
    fn test_sanitize_forwarded_peer_rejects_log_injection() {
        // Hostile header values must map to the fixed label — never echoed.
        assert_eq!(
            sanitize_forwarded_peer("1.2.3.4 evil\ninjected=line"),
            PEER_INVALID_FORWARDED
        );
        assert_eq!(sanitize_forwarded_peer(""), PEER_INVALID_FORWARDED);
        assert_eq!(
            sanitize_forwarded_peer("<script>alert(1)</script>"),
            PEER_INVALID_FORWARDED
        );
        // Over-long "address" is attacker-shaped input.
        let long = "1".repeat(PEER_LABEL_MAX_LEN + 1);
        assert_eq!(sanitize_forwarded_peer(&long), PEER_INVALID_FORWARDED);
    }

    #[test]
    fn test_client_peer_label_unknown_without_any_source() {
        // No ConnectInfo extension, no forwarded header → the fixed
        // "unknown" label (direct localhost request shape).
        let request = axum::extract::Request::builder()
            .uri("/api/feeds/dhan")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(client_peer_label(&request), PEER_UNKNOWN);
    }

    #[test]
    fn test_client_peer_label_prefers_connect_info_over_header() {
        let mut request = axum::extract::Request::builder()
            .uri("/api/feeds/dhan")
            .header("x-forwarded-for", "203.0.113.7")
            .body(axum::body::Body::empty())
            .unwrap();
        let addr: std::net::SocketAddr = "192.0.2.10:55555".parse().unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        assert_eq!(
            client_peer_label(&request),
            "192.0.2.10",
            "a real socket address (when the serve site wires ConnectInfo) \
             beats the attacker-controllable forwarded header"
        );
    }

    #[test]
    fn test_client_peer_label_falls_back_to_forwarded_header() {
        let request = axum::extract::Request::builder()
            .uri("/api/feeds/dhan")
            .header("x-forwarded-for", "203.0.113.7")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(client_peer_label(&request), "203.0.113.7");
    }

    /// Source-scan ratchet: every GAP-SEC-01 auth-failure warn must carry
    /// the `path` + `peer` structured fields (BUG-3, 2026-07-05) — and must
    /// never log the Authorization header value.
    #[test]
    fn test_auth_failure_warns_carry_path_and_peer_fields() {
        let src = include_str!("middleware.rs");
        for needle in [
            "API auth failed — invalid bearer token",
            "API auth failed — malformed Authorization header",
            "API auth failed — missing Authorization header",
        ] {
            let pos = src.find(needle).unwrap_or_else(|| {
                panic!("auth-failure warn message not found in middleware.rs: {needle}")
            });
            // The warn! block immediately preceding the message must carry
            // the structured fields.
            let window = &src[pos.saturating_sub(200)..pos];
            assert!(
                window.contains("path = %request_path")
                    && window.contains("peer = %client_peer_label(&request)"),
                "the warn for '{needle}' must carry `path` + `peer` structured fields"
            );
        }
        // The failure arms must never interpolate the header value itself.
        // (Needles assembled at runtime so this test's own source never
        // self-matches the banned literals.)
        let banned_header_field = format!("header = %{}", "header");
        let banned_auth_field = format!("auth_header = {}", "%");
        assert!(
            !src.contains(&banned_header_field) && !src.contains(&banned_auth_field),
            "auth-failure warns must NEVER log Authorization header values"
        );
    }
    // -----------------------------------------------------------------------
    // W2#7 — token rotation without restart + 401-triggered OOB reload hint
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_valid_reload_token_shape_gate() {
        assert!(is_valid_reload_token("fresh-token-0123456789abcdef0123456"));
        assert!(!is_valid_reload_token(""), "empty must be rejected");
        assert!(
            !is_valid_reload_token("has space"),
            "whitespace must be rejected"
        );
        assert!(
            !is_valid_reload_token("ctl\u{7}chr"),
            "control chars must be rejected"
        );
        assert!(
            !is_valid_reload_token("tok\nnewline"),
            "newline must be rejected"
        );
        let oversized = "x".repeat(RELOAD_TOKEN_MAX_LEN + 1);
        assert!(
            !is_valid_reload_token(&oversized),
            "oversized must be rejected"
        );
        let at_cap = format!("y{}", "x".repeat(RELOAD_TOKEN_MAX_LEN - 1));
        assert!(is_valid_reload_token(&at_cap), "exactly at cap is valid");
    }

    // Rotated fixtures are at least `BEARER_TOKEN_MIN_LEN` (32) bytes, since
    // audit SEC-9 (2026-10-11) refuses shorter values.
    const NEW_TOKEN_32: &str = "new-token-0123456789abcdef0123456";
    const SAME_TOKEN_32: &str = "same-token-0123456789abcdef012345";
    const ROTATED_TOKEN_32: &str = "rotated-token-0123456789abcdef012";
    const ROTATED_SECRET_32: &str = "rotated-secret-0123456789abcdef01";

    #[test]
    fn test_is_valid_reload_token_rejects_below_min_len() {
        let below = format!("y{}", "x".repeat(BEARER_TOKEN_MIN_LEN - 2));
        assert!(
            !is_valid_reload_token(&below),
            "a token one byte under the floor must be rejected"
        );
        let at_floor = format!("y{}", "x".repeat(BEARER_TOKEN_MIN_LEN - 1));
        assert!(
            is_valid_reload_token(&at_floor),
            "a token exactly at the floor is valid"
        );
        assert_eq!(BEARER_TOKEN_MIN_LEN, 32);
    }

    #[test]
    fn test_rotate_bearer_token_rejects_short_value_and_keeps_current() {
        let config = ApiAuthConfig::new(SAME_TOKEN_32.to_string());
        let outcome = config.rotate_bearer_token(SecretString::from("short-token".to_string()));
        assert_eq!(outcome, TokenReloadOutcome::RejectedInvalid);
        assert_eq!(
            config.token_value_for_test(),
            SAME_TOKEN_32,
            "a short SSM value must never replace the current token"
        );
    }

    #[test]
    fn test_is_acceptable_bearer_token_matches_rotation_gate() {
        let uuid = "3f2b8c1e-9a4d-4e6f-b7c2-1d0e5a9f8b34";
        assert_eq!(uuid.len(), 36);
        assert!(is_acceptable_bearer_token(uuid), "a UUID v4 is accepted");
        assert!(!is_acceptable_bearer_token(""), "empty is refused");
        assert!(!is_acceptable_bearer_token("abc"), "short is refused");
        assert!(
            !is_acceptable_bearer_token("3f2b8c1e 9a4d 4e6f b7c2 1d0e5a9f8b34"),
            "whitespace is refused"
        );
        let oversized = "x".repeat(RELOAD_TOKEN_MAX_LEN + 1);
        assert!(!is_acceptable_bearer_token(&oversized), "513 bytes refused");
        for candidate in ["", "abc", uuid, oversized.as_str()] {
            assert_eq!(
                is_acceptable_bearer_token(candidate),
                is_valid_reload_token(candidate),
                "boot and rotation must share one shape gate"
            );
        }
    }

    /// Review of audit SEC-9 (2026-10-11): the gate is visible ASCII only.
    /// A multi-byte token that reaches 32 BYTES but is not visible ASCII is
    /// refused, because `HeaderValue::to_str` could never present it.
    #[test]
    fn test_is_valid_reload_token_refuses_non_ascii_and_repeated_char() {
        let multibyte = "\u{20ac}".repeat(11);
        assert_eq!(multibyte.len(), 33, "eleven three-byte characters");
        assert!(
            !is_valid_reload_token(&multibyte),
            "a non-ASCII token must be refused even past the byte floor"
        );
        let mixed = format!("{}\u{e9}", "a1".repeat(16));
        assert!(
            !is_valid_reload_token(&mixed),
            "one non-ASCII character anywhere must be refused"
        );
        assert!(
            !is_valid_reload_token(&"x".repeat(BEARER_TOKEN_MIN_LEN)),
            "one repeated character is a placeholder, refused"
        );
        assert!(
            !is_valid_reload_token(&format!("{}\u{7f}", "ab".repeat(16))),
            "DEL (0x7f) is not visible ASCII"
        );
        assert!(is_valid_reload_token(NEW_TOKEN_32));
    }

    /// Every boot outcome of `bearer_token_boot_verdict`, both modes.
    #[test]
    fn test_bearer_token_boot_verdict_all_outcomes() {
        let uuid = "3f2b8c1e-9a4d-4e6f-b7c2-1d0e5a9f8b34";
        assert_eq!(
            bearer_token_boot_verdict(uuid, true),
            BearerTokenBootVerdict::Accept
        );
        assert_eq!(
            bearer_token_boot_verdict(uuid, false),
            BearerTokenBootVerdict::Accept
        );
        assert_eq!(
            bearer_token_boot_verdict("", true),
            BearerTokenBootVerdict::RefuseEmpty
        );
        assert_eq!(
            bearer_token_boot_verdict("", false),
            BearerTokenBootVerdict::RefuseEmpty
        );
        assert_eq!(
            bearer_token_boot_verdict("   ", true),
            BearerTokenBootVerdict::RefuseEmpty
        );
        assert_eq!(
            bearer_token_boot_verdict("\t\n", false),
            BearerTokenBootVerdict::RefuseEmpty
        );
        assert_eq!(
            bearer_token_boot_verdict("abc", true),
            BearerTokenBootVerdict::PaperWeakAuthEnabled
        );
        assert_eq!(
            bearer_token_boot_verdict("abc", false),
            BearerTokenBootVerdict::RefuseLiveWeak
        );
        let repeated = "x".repeat(BEARER_TOKEN_MIN_LEN);
        assert_eq!(
            bearer_token_boot_verdict(&repeated, false),
            BearerTokenBootVerdict::RefuseLiveWeak
        );
    }

    /// Boot must decide through `bearer_token_boot_verdict` before building
    /// the auth config, refusing empty tokens unconditionally and weak tokens
    /// in live mode.
    #[test]
    fn test_main_rs_refuses_weak_bearer_token_in_live_mode() {
        // The closing brace of a match arm, spelled as an escape so the
        // pre-commit scanner's brace counter stays balanced in this module.
        const ARM_CLOSE: char = '\u{7d}';
        let main_rs = std::fs::read_to_string("../app/src/main.rs")
            .or_else(|_| std::fs::read_to_string("crates/app/src/main.rs"))
            .expect("main.rs must be readable from middleware test working dir");
        let gate = main_rs
            .find("middleware::bearer_token_boot_verdict(")
            .expect("main.rs must classify the bearer token with bearer_token_boot_verdict(");
        let from_token = main_rs
            .find("ApiAuthConfig::from_token(api_bearer_token)")
            .expect("main.rs must build the auth config from the SSM token");
        assert!(
            gate < from_token,
            "the boot verdict must run before ApiAuthConfig::from_token"
        );
        let window = &main_rs[gate..from_token];
        assert!(
            !window.contains("PaperEmptyAuthDisabled"),
            "empty SSM bearer tokens must refuse to boot in all modes"
        );
        let call_end = window.find(')').unwrap_or(0);
        assert!(
            window[..window[call_end + 1..]
                .find(')')
                .map_or(0, |e| call_end + 1 + e)]
                .contains("config.strategy.dry_run"),
            "the verdict must be computed from config.strategy.dry_run"
        );
        for refuse in [
            "BearerTokenBootVerdict::RefuseEmpty",
            "BearerTokenBootVerdict::RefuseLiveWeak",
        ] {
            let at = window
                .find(refuse)
                .unwrap_or_else(|| panic!("main.rs must handle {refuse}"));
            let arm_end = window[at..]
                .find(ARM_CLOSE)
                .map_or(window.len(), |e| at + e);
            assert!(
                window[at..arm_end].contains("anyhow::bail!("),
                "{refuse} must refuse to boot with anyhow::bail!"
            );
        }
        let paper = "BearerTokenBootVerdict::PaperWeakAuthEnabled";
        let at = window
            .find(paper)
            .unwrap_or_else(|| panic!("main.rs must handle {paper}"));
        let arm_end = window[at..]
            .find(ARM_CLOSE)
            .map_or(window.len(), |e| at + e);
        let arm = &window[at..arm_end];
        assert!(
            arm.contains("ErrorCode::GapSecApiAuth.code_str()") && !arm.contains("bail!"),
            "{paper} must log a coded GAP-SEC-01 error and keep booting"
        );
    }

    /// Review of audit SEC-9 (2026-10-11): a weak token paper mode booted on
    /// must read `Unchanged` on every re-read, not `RejectedInvalid`.
    #[test]
    fn test_rotate_bearer_token_same_weak_value_is_unchanged() {
        let config = ApiAuthConfig::new("short".to_string());
        let outcome = config.rotate_bearer_token(SecretString::from("short".to_string()));
        assert_eq!(outcome, TokenReloadOutcome::Unchanged);
        let outcome = config.rotate_bearer_token(SecretString::from("other".to_string()));
        assert_eq!(
            outcome,
            TokenReloadOutcome::RejectedInvalid,
            "a DIFFERENT weak value is still refused"
        );
        assert_eq!(config.token_value_for_test(), "short");
    }

    #[test]
    fn test_rotate_bearer_token_swaps_valid_value() {
        let config = ApiAuthConfig::new("old-token".to_string());
        let outcome = config.rotate_bearer_token(SecretString::from(NEW_TOKEN_32.to_string()));
        assert_eq!(outcome, TokenReloadOutcome::Rotated);
        assert_eq!(config.token_value_for_test(), NEW_TOKEN_32);
        assert!(config.enabled, "rotation never flips the enabled bit");
    }

    #[test]
    fn test_rotate_bearer_token_rejects_empty() {
        let config = ApiAuthConfig::new("old-token".to_string());
        let outcome = config.rotate_bearer_token(SecretString::from(String::new()));
        assert_eq!(outcome, TokenReloadOutcome::RejectedInvalid);
        assert_eq!(
            config.token_value_for_test(),
            "old-token",
            "fail-open: the current token must keep working"
        );
    }

    #[test]
    fn test_rotate_bearer_token_unchanged_on_same_value() {
        let config = ApiAuthConfig::new(SAME_TOKEN_32.to_string());
        let outcome = config.rotate_bearer_token(SecretString::from(SAME_TOKEN_32.to_string()));
        assert_eq!(outcome, TokenReloadOutcome::Unchanged);
        assert_eq!(config.token_value_for_test(), SAME_TOKEN_32);
    }

    /// The rotation-visibility core: every per-request Clone shares the SAME
    /// holder, so a swap through one handle is instantly visible via all
    /// clones (the middleware's per-request State clone included).
    #[test]
    fn test_rotate_bearer_token_visible_across_clones() {
        let config = ApiAuthConfig::new("boot-token".to_string());
        let request_side_clone = config.clone();
        let outcome = config.rotate_bearer_token(SecretString::from(ROTATED_TOKEN_32.to_string()));
        assert_eq!(outcome, TokenReloadOutcome::Rotated);
        assert_eq!(request_side_clone.token_value_for_test(), ROTATED_TOKEN_32);
    }

    #[test]
    fn test_should_request_oob_reload_floor() {
        // Degenerate clock (now == 0, pre-1970/SystemTime-error) → denied:
        // permitting it would CAS the 0→0 sentinel and permanently disable
        // the floor (2026-07-10 hostile review MEDIUM #1).
        assert!(!should_request_oob_reload(0, 0));
        // Never triggered (sentinel 0) with a sane clock → allowed.
        assert!(should_request_oob_reload(1_000, 0));
        // Inside the floor → denied.
        assert!(!should_request_oob_reload(1_000, 1_000));
        assert!(!should_request_oob_reload(
            1_000 + OOB_RELOAD_FLOOR_SECS - 1,
            1_000
        ));
        // At/after the floor → allowed.
        assert!(should_request_oob_reload(
            1_000 + OOB_RELOAD_FLOOR_SECS,
            1_000
        ));
        assert!(should_request_oob_reload(
            1_000 + OOB_RELOAD_FLOOR_SECS + 1,
            1_000
        ));
        // Clock regression (now < last) saturates to 0 elapsed → denied.
        assert!(!should_request_oob_reload(900, 1_000));
    }

    #[tokio::test]
    async fn test_request_oob_reload_floor_and_wait_oob_reload_wakeup() {
        let config = ApiAuthConfig::new("token".to_string());
        // First trigger is accepted and stores a permit even with no waiter.
        assert!(config.request_oob_reload());
        // Second trigger inside the 60s floor is denied.
        assert!(
            !config.request_oob_reload(),
            "second trigger inside the floor must be denied"
        );
        // The stored permit wakes wait_oob_reload immediately (no lost hint).
        tokio::time::timeout(std::time::Duration::from_secs(1), config.wait_oob_reload())
            .await
            .expect("stored notify permit must wake the waiter immediately");
    }

    #[test]
    fn test_constant_time_token_eq() {
        assert!(constant_time_token_eq(b"abc", b"abc"));
        assert!(!constant_time_token_eq(b"abc", b"abd"));
        assert!(!constant_time_token_eq(b"abc", b"abcd"), "length mismatch");
        assert!(constant_time_token_eq(b"", b""), "empty == empty");
    }

    /// End-to-end rotation through the middleware: old token 401s after the
    /// swap, new token is accepted — no restart, same router instance.
    #[tokio::test]
    async fn test_rotation_old_token_rejected_new_token_accepted() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("boot-secret".to_string());
        let rotator = config.clone();
        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        // Boot token works.
        let ok_before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer boot-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_before.status(), StatusCode::OK);

        // Rotate (as the SSM re-read task would).
        assert_eq!(
            rotator.rotate_bearer_token(SecretString::from(ROTATED_SECRET_32.to_string())),
            TokenReloadOutcome::Rotated
        );

        // Old token dies at the swap instant.
        let old_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer boot-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_after.status(), StatusCode::UNAUTHORIZED);

        // New token accepted — no restart, same router.
        let new_after = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", format!("Bearer {ROTATED_SECRET_32}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(new_after.status(), StatusCode::OK);
    }

    /// Fail-open: a rejected (empty) swap leaves the current token serving.
    #[tokio::test]
    async fn test_rejected_swap_keeps_current_token_serving() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::get;
        use tower::ServiceExt;

        let config = ApiAuthConfig::new("live-secret".to_string());
        let rotator = config.clone();
        let app = Router::new()
            .route("/protected", get(mock_handler))
            .layer(axum::middleware::from_fn_with_state(
                config.clone(),
                require_bearer_auth,
            ))
            .with_state(config);

        assert_eq!(
            rotator.rotate_bearer_token(SecretString::from(String::new())),
            TokenReloadOutcome::RejectedInvalid
        );

        let still_ok = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("Authorization", "Bearer live-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            still_ok.status(),
            StatusCode::OK,
            "a rejected SSM value must never lock the operator out"
        );
    }
}

#[cfg(test)]
mod metric_label_cardinality_tests {
    use super::{method_label, status_label};
    use axum::http::Method;

    /// THE ATTACK: an arbitrary extension method must not mint a new series.
    ///
    /// `http::Method` accepts any RFC-7230 token, and the recorder has no
    /// `idle_timeout`, so before the fix each of these permanently allocated a
    /// histogram plus its bucket vector — unauthenticated (the layer runs
    /// before bearer auth) and unthrottled (it sits outside the rate limiter).
    #[test]
    fn an_attacker_supplied_method_can_never_mint_a_new_label() {
        for raw in [
            "ANYTHINGATALL",
            "X",
            "BLAH",
            "PROPFIND",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "\u{1}TOKEN",
        ] {
            let Ok(method) = Method::from_bytes(raw.as_bytes()) else {
                continue; // not a legal token; hyper rejects it earlier
            };
            assert_eq!(
                method_label(&method),
                "other",
                "every non-standard method must fold to the single `other` \
                 bucket — one extra series forever, not one per attacker string"
            );
        }
    }

    /// The nine real methods keep their own identity, or the fix would have
    /// bought boundedness by destroying the metric's usefulness.
    #[test]
    fn every_standard_method_keeps_its_own_label() {
        let standard = [
            (Method::GET, "GET"),
            (Method::POST, "POST"),
            (Method::PUT, "PUT"),
            (Method::DELETE, "DELETE"),
            (Method::HEAD, "HEAD"),
            (Method::OPTIONS, "OPTIONS"),
            (Method::PATCH, "PATCH"),
            (Method::TRACE, "TRACE"),
            (Method::CONNECT, "CONNECT"),
        ];
        for (method, expected) in &standard {
            assert_eq!(method_label(method), *expected);
        }
        // Distinctness: a fold that collapsed two real methods together would
        // pass the loop above only if the table were wrong in both rows, so
        // assert the set size directly.
        let mut labels: Vec<&str> = standard.iter().map(|(m, _)| method_label(m)).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(
            labels.len(),
            9,
            "the nine standard methods must stay distinct"
        );
    }

    /// Total over the whole u16 space — no status can escape the fold.
    ///
    /// Exhaustive rather than sampled: the match has range arms that are easy
    /// to leave a hole in, and a hole would fall through to a panic-free but
    /// unlabelled path only if the wildcard were removed. This proves every
    /// one of 65,536 inputs lands on a static label.
    #[test]
    fn status_label_is_total_over_every_u16() {
        for code in 0..=u16::MAX {
            let label = status_label(code);
            assert!(!label.is_empty(), "status {code} produced an empty label");
        }
    }

    /// The label space is small and FIXED — the property that actually bounds
    /// the registry.
    #[test]
    fn the_status_label_space_is_bounded_and_small() {
        let mut seen: Vec<&str> = (0..=u16::MAX).map(status_label).collect();
        seen.sort_unstable();
        seen.dedup();
        assert!(
            seen.len() <= 32,
            "status labels must stay a small fixed set; got {} distinct values",
            seen.len()
        );
        // The codes this API actually returns keep their exact identity.
        for code in [200u16, 401, 404, 429, 500, 503] {
            assert_eq!(status_label(code), code.to_string().as_str());
        }
    }

    /// Both labels are `&'static str`, which is what makes the emit
    /// allocation-free — the property the doc comment used to claim falsely.
    #[test]
    fn both_labels_are_static_str_so_the_emit_allocates_nothing() {
        let m: &'static str = method_label(&Method::GET);
        let s: &'static str = status_label(200);
        assert_eq!((m, s), ("GET", "200"));
    }

    #[test]
    fn auth_fail_log_throttle_caps_at_once_per_second_and_reports_suppressed() {
        let throttle = super::AuthFailLogThrottle::new();
        assert_eq!(throttle.try_acquire(1_700_000_000), Some(0));
        // Same second: suppressed, counted atomically.
        assert_eq!(throttle.try_acquire(1_700_000_000), None);
        assert_eq!(throttle.try_acquire(1_700_000_000), None);
        // Backwards clock skew: also suppressed, never panics or floods.
        assert_eq!(throttle.try_acquire(1_699_999_999), None);
        // Next second: emits and drains all 3 suppressed hits.
        assert_eq!(throttle.try_acquire(1_700_000_001), Some(3));
        // Subsequent second with no intermediate drops: reports 0 suppressed.
        assert_eq!(throttle.try_acquire(1_700_000_002), Some(0));
        // Fresh throttle at epoch 0 still permits the first emit.
        let fresh = super::AuthFailLogThrottle::new();
        assert_eq!(fresh.try_acquire(0), Some(0));
        assert_eq!(fresh.try_acquire(0), None);
    }

    #[test]
    fn auth_fail_log_throttles_isolate_failure_classes_and_configs_while_sharing_clones() {
        let cfg_a = super::ApiAuthConfig::new("a-token-0123456789abcdef01234567".to_string());
        let cfg_a_clone = cfg_a.clone();
        let cfg_b = super::ApiAuthConfig::new("b-token-0123456789abcdef01234567".to_string());
        let t = 1_700_000_010;

        // Distinct failure classes on the same config do NOT silence each other.
        assert_eq!(
            cfg_a.auth_fail_log_throttles.invalid_bearer.try_acquire(t),
            Some(0)
        );
        assert_eq!(
            cfg_a
                .auth_fail_log_throttles
                .malformed_header
                .try_acquire(t),
            Some(0)
        );
        assert_eq!(
            cfg_a.auth_fail_log_throttles.missing_header.try_acquire(t),
            Some(0)
        );

        // Per-request clones of the same config SHARE the per-class throttle.
        assert_eq!(
            cfg_a_clone
                .auth_fail_log_throttles
                .invalid_bearer
                .try_acquire(t),
            None
        );
        assert_eq!(
            cfg_a_clone
                .auth_fail_log_throttles
                .malformed_header
                .try_acquire(t),
            None
        );
        assert_eq!(
            cfg_a_clone
                .auth_fail_log_throttles
                .missing_header
                .try_acquire(t),
            None
        );

        // Independent ApiAuthConfig instances never cross-contaminate.
        assert_eq!(
            cfg_b.auth_fail_log_throttles.invalid_bearer.try_acquire(t),
            Some(0)
        );
        assert_eq!(
            cfg_b
                .auth_fail_log_throttles
                .malformed_header
                .try_acquire(t),
            Some(0)
        );
        assert_eq!(
            cfg_b.auth_fail_log_throttles.missing_header.try_acquire(t),
            Some(0)
        );
    }

    #[test]
    fn request_tracing_downgrades_probe_and_shed_statuses_and_rounds_numerically() {
        for status in [401u16, 404, 429, 503] {
            assert!(
                super::is_debug_only_request_status(status),
                "status {status} must downgrade to debug"
            );
        }
        for status in [200u16, 201, 204, 400, 403, 500, 502] {
            assert!(
                !super::is_debug_only_request_status(status),
                "status {status} must stay at info"
            );
        }
        assert!((super::round_duration_ms(12.3456) - 12.35).abs() < 1e-9);
        assert!((super::round_duration_ms(0.004) - 0.0).abs() < 1e-9);

        // Cover `truncate_log_path` <= 128B fast path, > 128B ASCII, and multi-byte UTF-8 boundary.
        assert_eq!(super::truncate_log_path("/health"), "/health");
        let long_ascii = format!("/{}", "a".repeat(160));
        let trunc_ascii = super::truncate_log_path(&long_ascii);
        assert!(trunc_ascii.ends_with("...") && trunc_ascii.len() == 131);
        let long_utf8 = format!("/{}{}", "a".repeat(126), "₹₹₹");
        let trunc_utf8 = super::truncate_log_path(&long_utf8);
        assert!(trunc_utf8.ends_with("...") && trunc_utf8.len() <= 131);
    }

    #[tokio::test]
    async fn request_tracing_emits_debug_for_401_404_429_503_and_numeric_duration() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::routing::get;
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt;

        #[derive(Clone, Default)]
        struct CaptureSub {
            events: Arc<Mutex<Vec<(tracing::Level, bool)>>>,
        }
        struct DurationF64Visitor {
            saw_f64: bool,
        }
        impl tracing::field::Visit for DurationF64Visitor {
            fn record_f64(&mut self, field: &tracing::field::Field, _value: f64) {
                if field.name() == "duration_ms" {
                    self.saw_f64 = true;
                }
            }
            fn record_debug(
                &mut self,
                _field: &tracing::field::Field,
                _value: &dyn std::fmt::Debug,
            ) {
            }
        }
        impl tracing::Subscriber for CaptureSub {
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                let mut visitor = DurationF64Visitor { saw_f64: false };
                event.record(&mut visitor);
                if let Ok(mut guard) = self.events.lock() {
                    guard.push((*event.metadata().level(), visitor.saw_f64));
                }
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        struct WithDispatch<F> {
            dispatch: tracing::Dispatch,
            fut: std::pin::Pin<Box<F>>,
        }
        impl<F: std::future::Future> std::future::Future for WithDispatch<F> {
            type Output = F::Output;
            fn poll(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Self::Output> {
                let dispatch = self.dispatch.clone();
                let fut = self.fut.as_mut();
                tracing::dispatcher::with_default(&dispatch, || fut.poll(cx))
            }
        }

        let app = Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .route("/unauth", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/rl", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route(
                "/unavail",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route("/err", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .layer(axum::middleware::from_fn(super::request_tracing));

        for (uri, expected_status, expected_level) in [
            ("/ok", StatusCode::OK, tracing::Level::INFO),
            (
                "/err",
                StatusCode::INTERNAL_SERVER_ERROR,
                tracing::Level::INFO,
            ),
            ("/unauth", StatusCode::UNAUTHORIZED, tracing::Level::DEBUG),
            ("/missing", StatusCode::NOT_FOUND, tracing::Level::DEBUG),
            ("/rl", StatusCode::TOO_MANY_REQUESTS, tracing::Level::DEBUG),
            (
                "/unavail",
                StatusCode::SERVICE_UNAVAILABLE,
                tracing::Level::DEBUG,
            ),
        ] {
            let sub = CaptureSub::default();
            let events = Arc::clone(&sub.events);
            let dispatch = tracing::Dispatch::new(sub);
            let resp = WithDispatch {
                dispatch,
                fut: Box::pin(
                    app.clone().oneshot(
                        Request::builder()
                            .uri(uri)
                            .body(Body::empty())
                            .expect("build request"),
                    ),
                ),
            }
            .await
            .expect("oneshot request");
            assert_eq!(resp.status(), expected_status, "uri={uri}");
            let captured = events.lock().expect("events lock").clone();
            assert!(
                captured
                    .iter()
                    .any(|(lvl, saw_f64)| *lvl == expected_level && *saw_f64),
                "uri={uri} expected level={expected_level} with numeric f64 duration_ms, got {captured:?}"
            );
        }

        // Exercise CaptureSub span lifecycle and all three require_bearer_auth
        // failure-class WARN branches under an active subscriber.
        let sub = CaptureSub::default();
        let events = Arc::clone(&sub.events);
        let dispatch = tracing::Dispatch::new(sub);
        tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::info_span!("mw_test", k = tracing::field::Empty);
            span.record("k", 1);
            span.follows_from(span.id());
            let _entered = span.enter();
        });
        let auth_cfg = super::ApiAuthConfig::new("secret-token-for-warn-coverage".to_owned());
        let auth_app = Router::new()
            .route("/priv", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                auth_cfg,
                super::require_bearer_auth,
            ));
        for auth_hdr in [None, Some("Basic abc"), Some("Bearer wrong-token")] {
            let mut builder = Request::builder().uri("/priv");
            if let Some(hdr) = auth_hdr {
                builder = builder.header("authorization", hdr);
            }
            let resp = WithDispatch {
                dispatch: dispatch.clone(),
                fut: Box::pin(
                    auth_app
                        .clone()
                        .oneshot(builder.body(Body::empty()).expect("build auth req")),
                ),
            }
            .await
            .expect("auth oneshot");
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        let warn_count = events
            .lock()
            .expect("events lock")
            .iter()
            .filter(|(lvl, _)| *lvl == tracing::Level::WARN)
            .count();
        assert_eq!(warn_count, 3, "each failure class must emit one WARN");
    }

    #[tokio::test]
    async fn test_require_bearer_auth_allows_valid_and_rejects_missing_or_wrong_tokens() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::routing::get;
        use tower::ServiceExt;

        let token = "valid-bearer-token-with-at-least-32-chars";
        let cfg = super::ApiAuthConfig::new(token.to_owned());
        let app = Router::new()
            .route("/protected", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                cfg,
                super::require_bearer_auth,
            ));

        // Valid bearer token -> 200 OK.
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("valid request"),
            )
            .await
            .expect("oneshot");
        assert_eq!(ok_resp.status(), StatusCode::OK);

        // Missing or wrong bearer token -> 401 UNAUTHORIZED.
        for bad in [None, Some("Bearer wrong-token"), Some("Basic abc")] {
            let mut req = Request::builder().uri("/protected");
            if let Some(h) = bad {
                req = req.header("authorization", h);
            }
            let resp = app
                .clone()
                .oneshot(req.body(Body::empty()).expect("bad request"))
                .await
                .expect("oneshot");
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn test_wave43_request_tracing_sets_defense_in_depth_security_headers() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::{Request, StatusCode, header};
        use axum::response::Html;
        use axum::routing::get;
        use tower::ServiceExt;

        let app = Router::new()
            .route(
                "/api/ping",
                get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
            )
            .route("/page", get(|| async { Html("<p>ok</p>") }))
            .layer(axum::middleware::from_fn(super::request_tracing));

        for uri in ["/api/ping", "/page"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .expect("build request"),
                )
                .await
                .expect("oneshot");
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            assert_eq!(
                resp.headers()
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff"),
                "uri={uri} must carry X-Content-Type-Options: nosniff"
            );
            assert_eq!(
                resp.headers()
                    .get(header::REFERRER_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some("no-referrer"),
                "uri={uri} must carry Referrer-Policy: no-referrer"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "uri={uri} must carry Cache-Control: no-store"
            );
        }
    }
}
