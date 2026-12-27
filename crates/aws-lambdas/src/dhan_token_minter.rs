//! Dhan access-token minter — the box-independent daily minter.
//!
//! # Why this exists
//!
//! Dhan permits **exactly ONE active access token per account**
//! (`docs/dhan-ref/02-authentication.md`: "One active token at a time —
//! generating new token invalidates the old one"). Until 2026-08-08 the only
//! thing that minted a Dhan token was the tickvault app itself, running on the
//! prod EC2 box. That coupled token freshness to the box being UP.
//!
//! On 2026-08-06 the box stopped starting (`ap-south-1a` capacity exhaustion —
//! see `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 12). With the box
//! down, nothing minted, and `/tickvault/<env>/dhan/access-token` went stale —
//! its last write was 25 July. Every consumer reading that parameter got
//! `HTTP 401 / DH-901 "Client ID or user generated access token is invalid or
//! expired"` on every request.
//!
//! Groww never had this failure mode: its minter is a **Lambda**, which runs
//! whether or not the box does. This module is the Dhan mirror of that design —
//! the shape recorded in `groww-shared-token-minter-2026-07-02.md` §10.
//!
//! # The contract
//!
//! Read three credential parameters from SSM → generate a TOTP code → POST
//! `generateAccessToken` → write the resulting JWT back to
//! `/tickvault/<env>/dhan/access-token` as a `SecureString`. Consumers READ that
//! parameter; they never mint. Exactly one minter per broker means there is
//! nothing left to invalidate.
//!
//! # Safety properties
//!
//! - **The token value never reaches a log line.** Only its length and a
//!   shape verdict are ever logged.
//! - **The PIN and TOTP secret never reach a log line**, and the mint URL is
//!   logged without its query string (which carries both).
//! - **Fail-loud, never fail-silent.** A failed mint returns `Err`, which the
//!   bin surfaces to Lambda (visible as an invocation error + alarm), rather
//!   than writing a bad value over a good one.
//! - **A bad mint never overwrites a good token.** The shape check runs BEFORE
//!   the SSM write, so an error body can never land in the parameter.
//!
//! Cold path — one invocation per day on an EventBridge cron.

use std::time::Duration;

use aws_sdk_ssm::Client as SsmClient;
use aws_sdk_ssm::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_ssm::types::ParameterType;
use secrecy::{ExposeSecret, SecretString};
use tracing::{info, warn};

/// Environment variable carrying Dhan's auth host.
///
/// Deliberately NOT defaulted in code: the house rule bans hardcoded URLs in
/// production source (`.claude/hooks/banned-pattern-scanner.sh` category 3), and
/// terraform is the config source of truth — it injects this value into the
/// function's environment. A missing value fails the mint LOUDLY (the errors
/// alarm pages) rather than silently reaching for a guessed host.
pub const DHAN_AUTH_BASE_URL_ENV: &str = "DHAN_AUTH_BASE_URL";

/// Path appended to the auth base URL to mint a token.
pub const DHAN_GENERATE_TOKEN_PATH: &str = "/app/generateAccessToken";

/// SSM service segment for the PRIMARY Dhan account's parameters.
pub const SSM_DHAN_SERVICE: &str = "dhan";

/// SSM service segment for the depth-only second Dhan account
/// (`groww-shared-token-minter-2026-07-02.md` §10.9). Its minter is a separate
/// Lambda built from THIS code; the two never share a segment, so neither can
/// read the other's credentials or overwrite the other's token.
pub const SSM_DHAN_DEPTH_SERVICE: &str = "dhan-depth";

/// Environment variable naming which account this deployment mints for.
///
/// Unset means the primary account, so the existing Lambda keeps working
/// without a terraform change. Any value outside [`ALLOWED_SSM_SERVICES`] fails
/// the mint loudly: a typo must never mint into a guessed namespace.
pub const SSM_SERVICE_ENV: &str = "SSM_SERVICE";

/// The closed set of service segments a minter may target: one per account.
pub const ALLOWED_SSM_SERVICES: [&str; 2] = [SSM_DHAN_SERVICE, SSM_DHAN_DEPTH_SERVICE];

/// The parameter this Lambda WRITES — the shared token consumers read.
pub const DHAN_ACCESS_TOKEN_SECRET: &str = "access-token";

/// The three credential parameters this Lambda READS.
pub const DHAN_CLIENT_ID_SECRET: &str = "client-id";
pub const DHAN_CLIENT_SECRET_SECRET: &str = "client-secret";
pub const DHAN_TOTP_SECRET: &str = "totp-secret";

/// Bound on the mint request. Dhan's auth endpoint answers in well under a
/// second; a hang must not burn the Lambda's whole timeout.
pub const MINT_TIMEOUT_SECS: u64 = 20;

/// Invocation-wide deadline (seconds) from `handle()` start, leaving 10s of
/// headroom inside the 120s Lambda timeout (`dhan-token-minter-lambda.tf`) so
/// failure logging and clean `Err` propagation always complete before SIGKILL.
pub const INVOCATION_DEADLINE_SECS: u64 = 110;

/// Upper bound (seconds) on the concurrent 3-parameter SSM credential fetch.
pub const CREDENTIAL_FETCH_TIMEOUT_SECS: u64 = 10;

/// Minimum wall-clock headroom (seconds) reserved for post-mint SSM
/// `PutParameter` publish inside [`INVOCATION_DEADLINE_SECS`], so a slow mint
/// can never starve publish after invalidating the previous Dhan token.
pub const MIN_PUBLISH_HEADROOM_SECS: u64 = 10;

/// Minimum remaining mint budget (seconds) required before firing destructive
/// `POST /app/generateAccessToken`, preventing sub-second attempts that could
/// invalidate the existing token right before local cancellation.
pub const MIN_POST_ATTEMPT_BUDGET_SECS: u64 = 5;

/// What went wrong, in terms an operator can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintError {
    /// A credential parameter could not be read from SSM.
    CredentialRead(String),
    /// The TOTP code could not be generated (bad base32 secret).
    TotpGeneration(String),
    /// The HTTP request itself failed (DNS, TLS, timeout).
    Transport(String),
    /// Dhan answered with a non-2xx status.
    HttpStatus { status: u16, body: String },
    /// Dhan answered 200 but the body carries `{"status":"error",...}`.
    /// Dhan does this for wrong PIN / wrong TOTP / rate limits.
    DhanError(String),
    /// The body parsed but carried no usable `accessToken`.
    NoToken(String),
    /// The returned value does not look like a JWT — refuse to publish it.
    MalformedToken(String),
    /// A required environment variable is missing (deployment error).
    Configuration(String),
    /// The SSM write failed. The token was minted but not published, so the
    /// previous token is now dead and the parameter is stale — loud failure.
    Publish(String),
}

impl std::fmt::Display for MintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(reason) => write!(f, "misconfigured: {reason}"),
            Self::CredentialRead(reason) => {
                write!(f, "could not read Dhan credentials from SSM: {reason}")
            }
            Self::TotpGeneration(reason) => write!(f, "TOTP generation failed: {reason}"),
            Self::Transport(reason) => write!(f, "generateAccessToken request failed: {reason}"),
            Self::HttpStatus { status, body } => {
                write!(f, "generateAccessToken HTTP {status}: {body}")
            }
            Self::DhanError(message) => write!(f, "Dhan rejected the mint: {message}"),
            Self::NoToken(reason) => write!(f, "mint response carried no accessToken: {reason}"),
            Self::MalformedToken(reason) => {
                write!(f, "refusing to publish a malformed token: {reason}")
            }
            Self::Publish(reason) => write!(
                f,
                "token minted but NOT published — the parameter is now stale \
                 and the previous token is dead: {reason}"
            ),
        }
    }
}

impl std::error::Error for MintError {}

// ---------------------------------------------------------------------------
// Pure helpers — no I/O, fully unit-testable
// ---------------------------------------------------------------------------

/// Builds `/tickvault/<environment>/<service>/<secret>`.
///
/// Mirrors `tickvault_core::auth::secret_manager::build_ssm_path` exactly; it
/// is re-derived here rather than imported so this Lambda stays independent of
/// the app crate (it must build and deploy even when the app does not).
#[must_use]
pub fn build_ssm_path(environment: &str, service: &str, secret_name: &str) -> String {
    format!("/tickvault/{environment}/{service}/{secret_name}")
}

/// Builds the mint URL, tolerating a base URL with or without a trailing slash.
#[must_use]
pub fn build_mint_url(auth_base_url: &str) -> String {
    format!(
        "{}{DHAN_GENERATE_TOKEN_PATH}",
        auth_base_url.trim_end_matches('/')
    )
}

/// Is this plausibly a Dhan JWT?
///
/// Dhan access tokens are JWTs — three non-empty base64url segments separated
/// by exactly two dots (no whitespace, spaces, quotes, or punctuation).
/// O(n) single-pass byte check with zero heap allocation: its job is to stop
/// an error string (even a 3-sentence error with two periods) or an empty
/// value from being written over a working token.
#[must_use]
pub fn looks_like_jwt(token: &str) -> bool {
    let token = token.trim();
    if token.len() < 40 {
        return false;
    }
    let mut dots = 0u8;
    let mut seg_len = 0usize;
    for b in token.bytes() {
        if b == b'.' {
            if seg_len == 0 || dots == 2 {
                return false;
            }
            dots += 1;
            seg_len = 0;
        } else if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            seg_len += 1;
        } else {
            return false;
        }
    }
    dots == 2 && seg_len > 0
}

/// True when `key` (ASCII case-insensitive) names a Dhan/HTTP credential field
/// whose value must never reach CloudWatch logs or Lambda errors.
fn is_dhan_secret_key(key: &str) -> bool {
    const SECRET_KEYS: &[&str] = &[
        "pin",
        "dhan_pin",
        "dhan-pin",
        "totp",
        "totp_secret",
        "totp-secret",
        "dhanclientid",
        "dhan_client_id",
        "dhan-client-id",
        "clientid",
        "client_id",
        "client-id",
        "accesstoken",
        "access_token",
        "access-token",
        "refreshtoken",
        "refresh_token",
        "refresh-token",
        "authtoken",
        "auth_token",
        "auth-token",
        "authorization",
        "proxy-authorization",
        "proxy_authorization",
        "api_key",
        "api-key",
        "apikey",
        "x-api-key",
        "x_api_key",
        "x-amz-security-token",
        "x_amz_security_token",
        "x-amz-credential",
        "x_amz_credential",
        "x-amz-signature",
        "x_amz_signature",
        "cookie",
        "set-cookie",
        "x-control-key",
        "x-telegram-bot-api-secret-token",
        "secret",
        "app_secret",
        "app-secret",
        "appsecret",
        "client_secret",
        "client-secret",
        "clientsecret",
        "token",
        "password",
    ];
    SECRET_KEYS.iter().any(|k| key.eq_ignore_ascii_case(k))
}

#[inline]
fn is_secret_delim(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | ')' | ']' | '}' | '<' | '>' | ',' | ';' | '&'
        )
}

/// Returns the byte length of a leading `[REDACTED-JWT]` or `[REDACTED]`
/// prefix regardless of what follows.
#[inline]
fn redaction_marker_prefix_len(s: &str) -> Option<usize> {
    if s.starts_with("[REDACTED-JWT]") {
        Some("[REDACTED-JWT]".len())
    } else if s.starts_with("[REDACTED]") {
        Some("[REDACTED]".len())
    } else {
        None
    }
}

/// Returns the byte length of a standalone leading redaction sentinel
/// (`[REDACTED]` or `[REDACTED-JWT]`), if present AND immediately followed by
/// EOF or a token delimiter, so redaction passes stay idempotent without
/// skipping smuggled secrets like `[REDACTED]real_secret`.
#[inline]
fn redaction_marker_len(s: &str) -> Option<usize> {
    let marker_len = redaction_marker_prefix_len(s)?;
    let next_ok = s[marker_len..].chars().next().is_none_or(is_secret_delim);
    next_ok.then_some(marker_len)
}

/// Finds the byte end (relative to `input`) of an unquoted credential token
/// starting at `start`. Skips any non-standalone leading `[REDACTED]` /
/// `[REDACTED-JWT]` prefix(es) so their own closing `]` cannot terminate
/// redaction prematurely on `[REDACTED]real_secret` or control-char-split
/// `[REDACTED]3456`.
#[inline]
fn find_unquoted_token_end(input: &str, start: usize) -> usize {
    let mut scan_from = start;
    while let Some(prefix_len) = redaction_marker_prefix_len(&input[scan_from..]) {
        scan_from += prefix_len;
    }
    input[scan_from..]
        .find(is_secret_delim)
        .map_or(input.len(), |off| scan_from + off)
}

#[inline]
fn is_dhan_auth_header_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("authorization")
        || key.eq_ignore_ascii_case("proxy-authorization")
        || key.eq_ignore_ascii_case("proxy_authorization")
}

#[inline]
fn header_continuation_after(bytes: &[u8], idx: usize) -> Option<usize> {
    let after_nl = if bytes[idx] == b'\r' && idx + 1 < bytes.len() && bytes[idx + 1] == b'\n' {
        idx + 2
    } else {
        idx + 1
    };
    (after_nl < bytes.len() && matches!(bytes[after_nl], b' ' | b'\t')).then_some(after_nl)
}

fn find_quoted_credential_end(bytes: &[u8], start: usize) -> Option<usize> {
    let b = *bytes.get(start)?;
    if matches!(b, b'"' | b'\'') {
        if bytes
            .get(start + 1)
            .is_none_or(|&n| matches!(n, b',' | b'}' | b']' | b'\r' | b'\n'))
        {
            return None;
        }
        let mut idx = start + 1;
        let mut escaped = false;
        while idx < bytes.len() {
            let cur = bytes[idx];
            if matches!(cur, b'\r' | b'\n') {
                return Some(idx);
            }
            if escaped {
                escaped = false;
            } else if cur == b'\\' {
                escaped = true;
            } else if cur == b {
                return Some(idx + 1);
            }
            idx += 1;
        }
        return Some(idx);
    }
    if bytes[start..].starts_with(b"\\\"") {
        let inner_end = find_inner_escaped_quote(bytes, start + 2);
        return Some(if bytes[inner_end..].starts_with(b"\\\"") {
            inner_end + 2
        } else {
            inner_end
        });
    }
    None
}

fn find_dhan_header_line_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut scan_from = start;
    while let Some(prefix_len) = redaction_marker_prefix_len(&input[scan_from..]) {
        scan_from += prefix_len;
    }
    let mut idx = scan_from;
    let mut escaped = false;
    let mut in_quote = false;
    let mut brace_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    while idx < bytes.len() {
        let b = bytes[idx];
        if matches!(b, b'\r' | b'\n') {
            if let Some(cont) = header_continuation_after(bytes, idx) {
                idx = cont;
                continue;
            }
            break;
        }
        if escaped {
            escaped = false;
            idx += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            idx += 1;
            continue;
        }
        if in_quote {
            if b == b'"' {
                in_quote = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => {
                let mut prev = idx;
                while prev > start && matches!(bytes[prev - 1], b' ' | b'\t') {
                    prev -= 1;
                }
                let after_quote_is_struct = bytes
                    .get(idx + 1)
                    .is_none_or(|&n| matches!(n, b',' | b'}' | b']' | b'\r' | b'\n'));
                if !after_quote_is_struct
                    && (prev == start || matches!(bytes[prev - 1], b'=' | b';' | b'\r' | b'\n'))
                {
                    in_quote = true;
                } else {
                    break;
                }
            }
            b'{' => brace_depth += 1,
            b'}' => {
                if brace_depth == 0 {
                    break;
                }
                brace_depth -= 1;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            _ => {}
        }
        idx += 1;
    }
    idx
}

fn extend_dhan_header_continuations(input: &str, mut end: usize) -> usize {
    let bytes = input.as_bytes();
    loop {
        let mut probe = end;
        while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
            probe += 1;
        }
        if probe < bytes.len()
            && matches!(bytes[probe], b'\r' | b'\n')
            && let Some(cont) = header_continuation_after(bytes, probe)
        {
            end = find_dhan_header_line_end(input, cont);
        } else {
            break;
        }
    }
    end
}

fn find_unescaped_byte(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut idx = start;
    let mut escaped = false;
    while idx < bytes.len() {
        let b = bytes[idx];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == quote {
            break;
        }
        idx += 1;
    }
    idx
}

fn find_inner_escaped_quote(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'"' {
            break;
        }
        if b == b'\\' {
            if idx + 1 >= bytes.len() {
                idx += 1;
                break;
            }
            if bytes[idx + 1] == b'"' {
                break;
            }
            if bytes[idx + 1] == b'\\'
                && idx + 3 < bytes.len()
                && bytes[idx + 2] == b'\\'
                && bytes[idx + 3] == b'"'
            {
                idx += 4;
                continue;
            }
            idx += 2;
            continue;
        }
        idx += 1;
    }
    idx
}

fn redact_dhan_urls(input: &str) -> String {
    const SCHEMES: [&str; 4] = ["https://", "http://", "wss://", "ws://"];
    let mut result = String::with_capacity(input.len());
    let mut remaining = input;
    while let Some(sep_pos) = remaining.find("://") {
        let bytes = remaining.as_bytes();
        let matched = SCHEMES.iter().find_map(|scheme| {
            let name = &scheme.as_bytes()[..scheme.len() - 3];
            if sep_pos >= name.len() {
                let start = sep_pos - name.len();
                let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
                if left_ok && bytes[start..sep_pos].eq_ignore_ascii_case(name) {
                    return Some(start);
                }
            }
            None
        });
        let Some(url_start) = matched else {
            result.push_str(&remaining[..sep_pos + 3]);
            remaining = &remaining[sep_pos + 3..];
            continue;
        };
        result.push_str(&remaining[..url_start]);
        let scheme_end = (sep_pos - url_start) + 3;
        remaining = &remaining[url_start..];
        let url_end = remaining
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '<' | '>'))
            .unwrap_or(remaining.len());
        let url = &remaining[..url_end];
        let after_scheme = &url[scheme_end..];
        let auth_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..auth_end];
        let rest_of_url = &after_scheme[auth_end..];
        result.push_str(&url[..scheme_end]);
        if let Some(at_pos) = authority.rfind('@') {
            result.push_str("[REDACTED]@");
            result.push_str(&authority[at_pos + 1..]);
        } else {
            result.push_str(authority);
        }
        if let Some(q_pos) = rest_of_url.find('?') {
            result.push_str(&rest_of_url[..q_pos]);
            result.push_str("?[REDACTED]");
        } else {
            result.push_str(rest_of_url);
        }
        remaining = &remaining[url_end..];
    }
    result.push_str(remaining);
    result
}

fn redact_dhan_query_params(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'=' {
            i += 1;
            continue;
        }
        let mut key_end = i;
        while key_end > copy_from && matches!(bytes[key_end - 1], b' ' | b'\t') {
            key_end -= 1;
        }
        let mut key_start = key_end;
        while key_start > copy_from
            && (bytes[key_start - 1].is_ascii_alphanumeric()
                || bytes[key_start - 1] == b'_'
                || bytes[key_start - 1] == b'-')
        {
            key_start -= 1;
        }
        let key = input[key_start..key_end].trim_start_matches('-');
        let left_ok = key_start == 0
            || !(bytes[key_start - 1].is_ascii_alphanumeric() || bytes[key_start - 1] == b'_');
        if key.is_empty() || !left_ok || !is_dhan_secret_key(key) {
            i += 1;
            continue;
        }
        let mut val_start = i + 1;
        while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }
        if val_start >= bytes.len() {
            break;
        }
        if matches!(bytes[val_start], b'"' | b'\'') {
            let quote = bytes[val_start];
            let inner_start = val_start + 1;
            let inner_end = find_unescaped_byte(bytes, inner_start, quote);
            let inner = &input[inner_start..inner_end];
            if !inner.is_empty() && !matches!(inner, "[REDACTED]" | "[REDACTED-JWT]") {
                out.push_str(&input[copy_from..inner_start]);
                out.push_str("[REDACTED]");
                copy_from = inner_end;
            }
            i = if inner_end < bytes.len() {
                inner_end + 1
            } else {
                bytes.len()
            };
            continue;
        }
        if val_start + 1 < bytes.len() && bytes[val_start] == b'\\' && bytes[val_start + 1] == b'"'
        {
            let inner_start = val_start + 2;
            let inner_end = find_inner_escaped_quote(bytes, inner_start);
            let inner = &input[inner_start..inner_end];
            if !inner.is_empty() && !matches!(inner, "[REDACTED]" | "[REDACTED-JWT]") {
                out.push_str(&input[copy_from..inner_start]);
                out.push_str("[REDACTED]");
                copy_from = inner_end;
            }
            i = if inner_end + 1 < bytes.len()
                && bytes[inner_end] == b'\\'
                && bytes[inner_end + 1] == b'"'
            {
                inner_end + 2
            } else {
                inner_end
            };
            continue;
        }
        if let Some(marker_len) = redaction_marker_len(&input[val_start..]) {
            i = val_start + marker_len;
            continue;
        }
        let val_end = find_unquoted_token_end(input, val_start);
        if val_end > val_start {
            out.push_str(&input[copy_from..val_start]);
            out.push_str("[REDACTED]");
            copy_from = val_end;
            i = val_end;
        } else {
            i = val_start;
        }
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_json_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let close_key = find_unescaped_byte(bytes, i + 1, b'"');
        if close_key >= bytes.len() {
            break;
        }
        let key = &input[i + 1..close_key];
        if is_dhan_secret_key(key) {
            let mut j = close_key + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    let val_start = j + 1;
                    let val_end = find_unescaped_byte(bytes, val_start, b'"');
                    out.push_str(&input[copy_from..val_start]);
                    out.push_str("[REDACTED]");
                    copy_from = val_end;
                    i = if val_end < bytes.len() {
                        val_end + 1
                    } else {
                        bytes.len()
                    };
                    continue;
                } else if j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'-') {
                    let val_start = j;
                    let val_end = find_unquoted_token_end(input, val_start);
                    out.push_str(&input[copy_from..val_start]);
                    out.push_str("[REDACTED]");
                    copy_from = val_end;
                    i = val_end;
                    continue;
                } else if j < bytes.len()
                    && redaction_marker_prefix_len(&input[j..]).is_some()
                    && redaction_marker_len(&input[j..]).is_none()
                {
                    let val_end = find_unquoted_token_end(input, j);
                    out.push_str(&input[copy_from..j]);
                    out.push_str("[REDACTED]");
                    copy_from = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        i = close_key;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_header_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b':' {
            i += 1;
            continue;
        }
        if i + 2 < bytes.len() && bytes[i + 1] == b'/' && bytes[i + 2] == b'/' {
            i += 3;
            continue;
        }
        let mut key_end = i;
        while key_end > copy_from && matches!(bytes[key_end - 1], b' ' | b'\t') {
            key_end -= 1;
        }
        if key_end == 0 || bytes[key_end - 1] == b'"' {
            i += 1;
            continue;
        }
        let mut key_start = key_end;
        while key_start > 0
            && (bytes[key_start - 1].is_ascii_alphanumeric()
                || bytes[key_start - 1] == b'-'
                || bytes[key_start - 1] == b'_')
        {
            key_start -= 1;
        }
        let key = &input[key_start..key_end];
        let left_ok = key_start == 0 || !matches!(bytes[key_start - 1], b'.' | b'/');
        if !left_ok || !is_dhan_secret_key(key) {
            i += 1;
            continue;
        }
        let mut val_start = i + 1;
        while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }
        if val_start >= bytes.len() {
            break;
        }
        // Multi-pair `Cookie:` / `Set-Cookie:` headers carry `;`- and space-separated
        // pairs (and optional obs-fold continuation lines) — redact through the
        // end of the header line / enclosing structural delimiter.
        if key.eq_ignore_ascii_case("cookie") || key.eq_ignore_ascii_case("set-cookie") {
            let line_end = find_dhan_header_line_end(input, val_start);
            if let Some(marker_len) = redaction_marker_prefix_len(&input[val_start..])
                && val_start + marker_len == line_end
            {
                i = line_end;
                continue;
            }
            if line_end > val_start {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = line_end;
                i = line_end;
                continue;
            }
            i = val_start;
            continue;
        }
        if matches!(bytes[val_start], b'"' | b'\'') {
            let quote = bytes[val_start];
            let inner_start = val_start + 1;
            let inner_end = find_unescaped_byte(bytes, inner_start, quote);
            out.push_str(&input[copy_from..inner_start]);
            out.push_str("[REDACTED]");
            if inner_end < bytes.len() {
                let ext_end = extend_dhan_header_continuations(input, inner_end + 1);
                out.push(quote as char);
                copy_from = ext_end;
                i = ext_end;
            } else {
                copy_from = bytes.len();
                i = bytes.len();
            }
            continue;
        }
        if bytes[val_start..].starts_with(b"\\\"") {
            let inner_start = val_start + 2;
            let inner_end = find_inner_escaped_quote(bytes, inner_start);
            out.push_str(&input[copy_from..inner_start]);
            out.push_str("[REDACTED]");
            if bytes[inner_end..].starts_with(b"\\\"") {
                let ext_end = extend_dhan_header_continuations(input, inner_end + 2);
                out.push_str("\\\"");
                copy_from = ext_end;
                i = ext_end;
            } else {
                copy_from = inner_end;
                i = inner_end;
            }
            continue;
        }
        if let Some(marker_len) = redaction_marker_len(&input[val_start..]) {
            let next_pos = val_start + marker_len;
            let ext_end = extend_dhan_header_continuations(input, next_pos);
            if ext_end > next_pos {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = ext_end;
                i = ext_end;
            } else {
                i = next_pos;
            }
            continue;
        }
        let first_end = find_unquoted_token_end(input, val_start);
        if first_end == val_start {
            let cont_end = extend_dhan_header_continuations(input, val_start);
            if cont_end > val_start {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = cont_end;
                i = cont_end;
            } else {
                i = val_start;
            }
            continue;
        }
        let first_tok = &input[val_start..first_end];
        if is_dhan_auth_header_key(key)
            && [
                "bearer",
                "basic",
                "token",
                "apikey",
                "digest",
                "aws4-hmac-sha256",
            ]
            .iter()
            .any(|s| first_tok.eq_ignore_ascii_case(s))
        {
            let mut cred_start = first_end;
            while cred_start < bytes.len() && matches!(bytes[cred_start], b' ' | b'\t') {
                cred_start += 1;
            }
            if cred_start < bytes.len() {
                // `Authorization: Digest ...` / `AWS4-HMAC-SHA256 ...` carry multi-pair
                // parameters and optional obs-fold continuation lines.
                if first_tok.eq_ignore_ascii_case("digest")
                    || first_tok.eq_ignore_ascii_case("aws4-hmac-sha256")
                {
                    let cred_end = find_dhan_header_line_end(input, cred_start);
                    if let Some(marker_len) = redaction_marker_prefix_len(&input[cred_start..])
                        && cred_start + marker_len == cred_end
                    {
                        i = cred_end;
                        continue;
                    }
                    if cred_end > cred_start {
                        out.push_str(&input[copy_from..cred_start]);
                        out.push_str("[REDACTED]");
                        copy_from = cred_end;
                        i = cred_end;
                        continue;
                    }
                } else {
                    if let Some(marker_len) = redaction_marker_len(&input[cred_start..]) {
                        let next_pos = cred_start + marker_len;
                        let ext_end = extend_dhan_header_continuations(input, next_pos);
                        if ext_end > next_pos {
                            out.push_str(&input[copy_from..cred_start]);
                            out.push_str("[REDACTED]");
                            copy_from = ext_end;
                            i = ext_end;
                        } else {
                            i = next_pos;
                        }
                        continue;
                    }
                    let base_end = find_quoted_credential_end(bytes, cred_start)
                        .unwrap_or_else(|| find_unquoted_token_end(input, cred_start));
                    let cred_end = extend_dhan_header_continuations(input, base_end);
                    if cred_end > cred_start {
                        out.push_str(&input[copy_from..cred_start]);
                        out.push_str("[REDACTED]");
                        copy_from = cred_end;
                        i = cred_end;
                        continue;
                    }
                }
            }
            i = cred_start;
            continue;
        }
        let full_end = extend_dhan_header_continuations(input, first_end);
        out.push_str(&input[copy_from..val_start]);
        out.push_str("[REDACTED]");
        copy_from = full_end;
        i = full_end;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_escaped_json_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != b'\\' || bytes[i + 1] != b'"' {
            i += 1;
            continue;
        }
        let key_start = i + 2;
        let close_key = find_inner_escaped_quote(bytes, key_start);
        if close_key + 1 >= bytes.len() || bytes[close_key] != b'\\' || bytes[close_key + 1] != b'"'
        {
            i = close_key;
            continue;
        }
        let key = &input[key_start..close_key];
        if is_dhan_secret_key(key) {
            let mut j = close_key + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j + 1 < bytes.len() && bytes[j] == b'\\' && bytes[j + 1] == b'"' {
                    let val_start = j + 2;
                    let val_end = find_inner_escaped_quote(bytes, val_start);
                    out.push_str(&input[copy_from..val_start]);
                    out.push_str("[REDACTED]");
                    copy_from = val_end;
                    i = if val_end + 1 < bytes.len()
                        && bytes[val_end] == b'\\'
                        && bytes[val_end + 1] == b'"'
                    {
                        val_end + 2
                    } else {
                        val_end
                    };
                    continue;
                } else if j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'-') {
                    let val_end = input[j..]
                        .find(|c: char| is_secret_delim(c) || c == '\\')
                        .map_or(input.len(), |off| j + off);
                    out.push_str(&input[copy_from..j]);
                    out.push_str("[REDACTED]");
                    copy_from = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        i = close_key;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_telegram_bot_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i + 6 < bytes.len() {
        if bytes[i] == b'/'
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"bot")
            && bytes[i + 4].is_ascii_digit()
        {
            let mut d = i + 4;
            while d < bytes.len() && bytes[d].is_ascii_digit() {
                d += 1;
            }
            if d < bytes.len() && bytes[d] == b':' {
                let tok_start = d + 1;
                let tok_end = input[tok_start..]
                    .find(|c: char| {
                        !c.is_ascii()
                            || c.is_ascii_whitespace()
                            || matches!(
                                c,
                                '/' | '?'
                                    | '#'
                                    | '"'
                                    | '\''
                                    | ')'
                                    | ']'
                                    | '}'
                                    | '<'
                                    | '>'
                                    | ','
                                    | ';'
                                    | '&'
                                    | '\\'
                            )
                    })
                    .map_or(input.len(), |off| tok_start + off);
                if tok_end > tok_start {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("/[REDACTED-BOT]");
                    copy_from = tok_end;
                    i = tok_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_aws_sigv4(input: &str) -> String {
    const PREFIX: &[u8] = b"aws4-hmac-sha256";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i + PREFIX.len() < bytes.len() {
        if matches!(bytes[i], b'a' | b'A')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes[i..i + PREFIX.len()].eq_ignore_ascii_case(PREFIX)
            && matches!(bytes[i + PREFIX.len()], b' ' | b'\t')
        {
            let mut cred_start = i + PREFIX.len() + 1;
            while cred_start < bytes.len() && matches!(bytes[cred_start], b' ' | b'\t') {
                cred_start += 1;
            }
            let cred_end = find_dhan_header_line_end(input, cred_start);
            if let Some(marker_len) = redaction_marker_prefix_len(&input[cred_start..])
                && cred_start + marker_len == cred_end
            {
                i = cred_end;
                continue;
            }
            if cred_end > cred_start {
                out.push_str(&input[copy_from..cred_start]);
                out.push_str("[REDACTED]");
                copy_from = cred_end;
                i = cred_end;
                continue;
            }
            i = cred_start;
            continue;
        }
        i += 1;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_dhan_bearer_and_jwt(input: &str) -> String {
    // Pass 1: opaque `Bearer <tok>` (idempotent on standalone markers; never
    // allows `[REDACTED]REAL_SECRET` marker-prefix smuggling).
    let bytes = input.as_bytes();
    let mut mid = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i + 6 < bytes.len() {
        if matches!(bytes[i], b'b' | b'B')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && matches!(bytes[i + 6], b' ' | b'\t')
        {
            let mut tok_start = i + 7;
            while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                tok_start += 1;
            }
            if let Some(marker_len) = redaction_marker_len(&input[tok_start..]) {
                i = tok_start + marker_len;
                continue;
            }
            let tok_end = find_quoted_credential_end(bytes, tok_start)
                .unwrap_or_else(|| find_unquoted_token_end(input, tok_start));
            if tok_end > tok_start {
                mid.push_str(&input[copy_from..tok_start]);
                mid.push_str("[REDACTED]");
                copy_from = tok_end;
                i = tok_end;
                continue;
            }
            i = tok_start;
            continue;
        }
        i += 1;
    }
    mid.push_str(&input[copy_from..]);

    // Pass 2: JWT-like tokens matching `sanitize::redact_jwt_like` (`eyJ` + >= 20
    // chars of `[A-Za-z0-9._-%]`), catching percent-encoded (`%2E`) and truncated
    // 2-segment tokens as well as full 3-segment JWTs.
    const JWT_MIN_TAIL_LEN: usize = 20;
    let mut out = String::with_capacity(mid.len());
    let mut rest = mid.as_str();
    while let Some(pos) = rest.find("eyJ") {
        let (before, candidate) = rest.split_at(pos);
        out.push_str(before);
        let tail = &candidate[3..];
        let run_len = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '%')
            })
            .unwrap_or(tail.len());
        if run_len >= JWT_MIN_TAIL_LEN {
            out.push_str("[REDACTED-JWT]");
            rest = &tail[run_len..];
        } else {
            out.push_str("eyJ");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Scrubs credentials (Dhan PIN, TOTP, clientId, JWTs, Bearer/header secrets,
/// `Proxy-Authorization`, multiline obs-fold continuations, escaped nested
/// JSON, Telegram bot paths, AWS SigV4, URL query params, and control
/// characters) before any body/message text can land in CloudWatch logs or
/// Lambda error responses.
fn sanitize_dhan_error_body(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    let pre_headers = redact_dhan_header_fields(body);
    let pre_sigv4 = redact_dhan_aws_sigv4(&pre_headers);
    let stripped: String = pre_sigv4.chars().filter(|c| !c.is_control()).collect();
    let urls = redact_dhan_urls(&stripped);
    let bot_paths = redact_dhan_telegram_bot_paths(&urls);
    let sigv4 = redact_dhan_aws_sigv4(&bot_paths);
    let params = redact_dhan_query_params(&sigv4);
    let escaped_json = redact_dhan_escaped_json_fields(&params);
    let json_redacted = redact_dhan_json_fields(&escaped_json);
    let bearer_jwt = redact_dhan_bearer_and_jwt(&json_redacted);
    redact_dhan_header_fields(&bearer_jwt)
}

/// Public O(N) secret-redaction choke point shared across `tickvault-aws-lambdas`
/// for upstream error bodies and AWS SDK error diagnostics (single-line,
/// control-char-stripped, aligned with `tickvault_common::sanitize`).
#[must_use]
pub fn sanitize_error_text(raw: &str) -> String {
    sanitize_dhan_error_body(raw)
}

/// Newline-preserving O(N) multi-vector secret scrubber for structured command
/// stdout/stderr (`operator_control_wave43_helpers::scrub_command_output`),
/// keeping non-secret query params and line breaks intact.
#[must_use]
pub(crate) fn scrub_multiline_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let headers = redact_dhan_header_fields(input);
    let bot_paths = redact_dhan_telegram_bot_paths(&headers);
    let sigv4 = redact_dhan_aws_sigv4(&bot_paths);
    let escaped_json = redact_dhan_escaped_json_fields(&sigv4);
    let json_redacted = redact_dhan_json_fields(&escaped_json);
    let params = redact_dhan_query_params(&json_redacted);
    redact_dhan_bearer_and_jwt(&params)
}

/// Scrubs credentials and truncates an upstream body so a huge or hostile
/// response cannot flood the logs or leak echoed PIN / TOTP / JWT / query
/// parameters into CloudWatch Logs or Lambda errors.
#[must_use]
pub fn capture_body(body: &str, max_len: usize) -> String {
    let sanitized = sanitize_dhan_error_body(body);
    let trimmed = sanitized.trim();
    if trimmed.len() <= max_len {
        return trimmed.to_string();
    }
    let mut cut = max_len;
    while cut > 0 && !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}… [truncated]", &trimmed[..cut])
}

/// Extracts the access token from a `generateAccessToken` response body.
///
/// Dhan returns **HTTP 200 even for failures**, signalling the real outcome in
/// the body as `{"status":"error","message":"Invalid Pin"}`. That case is
/// classified as [`MintError::DhanError`] so a wrong PIN or a skewed TOTP reads
/// as exactly that, instead of as a generic parse failure.
///
/// # Errors
///
/// Returns [`MintError::DhanError`] for Dhan's in-body error envelope,
/// [`MintError::NoToken`] when the body is unparsable or carries no
/// `accessToken`, and [`MintError::MalformedToken`] when the value present is
/// not JWT-shaped.
pub fn parse_mint_response(body: &str) -> Result<SecretString, MintError> {
    let parsed: serde_json::Value = serde_json::from_str(body).map_err(|err| {
        MintError::NoToken(format!(
            "body is not JSON: {}",
            capture_body(&err.to_string(), 300)
        ))
    })?;

    // Dhan's 200-with-error envelope. Checked FIRST — the body may carry both
    // an error status and an empty/absent token field.
    if parsed.get("status").and_then(serde_json::Value::as_str) == Some("error") {
        let raw_message = parsed
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no message supplied");
        return Err(MintError::DhanError(capture_body(raw_message, 300)));
    }

    let token = parsed
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| MintError::NoToken("no `accessToken` field in the response".to_string()))?
        .trim();

    if !looks_like_jwt(token) {
        return Err(MintError::MalformedToken(format!(
            "value is {} chars and is not a 3-segment JWT",
            token.len()
        )));
    }

    Ok(SecretString::from(token.to_string()))
}

/// The TOTP time step, in seconds. RFC 6238 default and Dhan's contract.
const TOTP_STEP_SECS: u64 = 30;

/// Minimum remaining life a TOTP code must have before we spend it on a mint.
///
/// Sized from measured Dhan behaviour, not guessed. Across 2026-08-12..18 the
/// mint round-trip was 80–246 ms on six days and **10,067 ms** on one
/// (2026-08-17). 12 s clears that worst observed case with margin and still
/// bounds the pre-mint sleep to 12 s.
const MIN_CODE_LIFE_SECS: u64 = 12;

/// How long to wait so the next generated TOTP code has a useful lifetime.
///
/// # The bug this fixes
///
/// EventBridge delivers this Lambda ~27.5 s after its cron minute, with
/// millisecond consistency. The code was therefore generated at ~`:29.5` of a
/// step that ends at `:30.000` — **200–540 ms of life, every single day**:
///
/// | Day | POST sent | Dhan RTT | Outcome |
/// |---|---|---|---|
/// | 08-12..08-16 | :29.46–:29.77 | 82–246 ms | OK |
/// | 08-17 | :29.480 | 10,067 ms | **Invalid TOTP** |
/// | 08-18 | :29.574 | 80 ms | **Invalid TOTP** |
///
/// Nothing changed on 08-17 — no commit touched this file and the secret has
/// been stable since 2026-06-30. It was always a sub-second coin flip that
/// happened to land heads five times, and on 08-18 it failed even at 80 ms RTT,
/// which means Dhan's validator is at least ~350 ms ahead of us and applies no
/// backward skew.
///
/// Returns the seconds to sleep: `0` when the current code already has
/// [`MIN_CODE_LIFE_SECS`] left, otherwise just enough to cross into the next
/// step, where the fresh code starts with a full 30 s.
///
/// Note `with_skew(1)` on the builder does NOT help here — skew widens
/// `check_current` on the *verifier* side; it has no effect on `generate`.
#[must_use]
pub fn secs_to_sleep_for_fresh_totp(unix_secs: u64) -> u64 {
    let remaining = TOTP_STEP_SECS - (unix_secs % TOTP_STEP_SECS);
    if remaining < MIN_CODE_LIFE_SECS {
        remaining
    } else {
        0
    }
}

/// Generates the current 6-digit TOTP code from a base32 secret.
///
/// SHA-1 / 6 digits / 30-second period, matching Dhan's 2FA requirement and
/// `tickvault_core::auth::totp_generator` exactly.
///
/// # Errors
///
/// Returns [`MintError::TotpGeneration`] if the secret is not valid base32,
/// the parameters are rejected, or the system clock predates the unix epoch.
pub fn generate_totp_code(totp_secret: &SecretString) -> Result<String, MintError> {
    // The clock is read HERE rather than via `Totp::generate_current()`.
    //
    // totp-rs 6.0.0 changed `generate_current()` to PANIC on a pre-epoch
    // clock instead of returning `Result`. This workspace builds release with
    // `panic = "abort"`, so calling it would convert a previously-HANDLED error
    // into a process abort on the mint path. Reading the clock here and calling
    // `generate(t)` reproduces the 5.7.x contract exactly: a bad clock stays a
    // typed `MintError::TotpGeneration`.
    let unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| {
            MintError::TotpGeneration(format!("system clock is before the unix epoch: {err}"))
        })?
        .as_secs();

    generate_totp_code_at_unix_time(totp_secret, unix_secs)
}

/// Generates the TOTP code for an EXPLICIT unix timestamp (seconds).
///
/// Deliberately time-injected: this is the seam that lets the known-answer
/// tests pin exact code values against the RFC 6238 vectors. A silent change
/// to the algorithm, digit count, time step, or dynamic truncation fails those
/// tests instead of shipping.
fn generate_totp_code_at_unix_time(
    totp_secret: &SecretString,
    unix_secs: u64,
) -> Result<String, MintError> {
    use totp_rs::{Algorithm, Builder as TotpBuilder, Secret as TotpSecret};

    let secret = TotpSecret::try_from_base32(totp_secret.expose_secret())
        .map_err(|err| MintError::TotpGeneration(format!("invalid base32 secret: {err}")))?;

    let totp = TotpBuilder::new()
        .with_algorithm(Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret)
        .with_issuer(Some("tickvault"))
        .with_account_name("dhan-auth")
        .build()
        .map_err(|err| MintError::TotpGeneration(format!("TOTP initialization failed: {err}")))?;

    Ok(totp.generate(unix_secs).to_string())
}

// ---------------------------------------------------------------------------
// I/O
// ---------------------------------------------------------------------------

/// The three Dhan credentials, read fresh from SSM on every invocation so a
/// rotation is picked up without redeploying this Lambda.
pub struct DhanCredentials {
    pub client_id: SecretString,
    /// Dhan calls this the `pin` — our SSM `client-secret` holds the 6-digit
    /// trading PIN.
    pub pin: SecretString,
    pub totp_secret: SecretString,
}

// ---------------------------------------------------------------------------
// Seams — the whole orchestration is drivable from a unit test with fakes
// ---------------------------------------------------------------------------

/// The two SSM operations the mint job needs.
///
/// Extracted as a seam for the same reason `start_watchdog.rs` abstracts its
/// AWS calls: the ORCHESTRATION is where the safety properties live (a bad
/// mint must never overwrite a good token; a credential failure must never
/// reach the write), and those properties are only provable if a test can
/// drive the flow. The real SDK impl below is a thin, uncovered-by-design
/// shell; every decision sits above it.
pub trait SecretStore {
    /// Reads one parameter, decrypted. Empty or missing is an ERROR, not an
    /// `Option` — a blank credential must fail loudly, never mint with an
    /// empty PIN.
    fn read(
        &self,
        path: String,
    ) -> impl std::future::Future<Output = Result<SecretString, MintError>> + Send;

    /// Writes one parameter as a `SecureString`, overwriting.
    fn write_secure(
        &self,
        path: String,
        value: SecretString,
    ) -> impl std::future::Future<Output = Result<(), MintError>> + Send;
}

/// The mint step, as a seam.
pub trait TokenMinter {
    fn mint(
        &self,
        credentials: &DhanCredentials,
    ) -> impl std::future::Future<Output = Result<SecretString, MintError>> + Send;
}

/// Live SSM implementation of [`SecretStore`].
pub struct SsmSecretStore<'a> {
    client: &'a SsmClient,
}

impl<'a> SsmSecretStore<'a> {
    #[must_use]
    pub fn new(client: &'a SsmClient) -> Self {
        Self { client }
    }
}

/// An SSM failure with the AWS error code, or its chain of causes when AWS
/// never answered: `SdkError`'s own `Display` is only "service error", which
/// reads the same for a missing parameter and for denied access.
///
/// AWS's message and the raw response are left out on purpose: a refused
/// write can quote the value it was given, which here is the token.
fn ssm_failure_text<E, R>(err: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    if let Some(aws_code) = err.code() {
        return format!("{err}: {aws_code}");
    }
    let mut text = err.to_string();
    let mut cause = std::error::Error::source(err);
    while let Some(inner) = cause {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        cause = inner.source();
    }
    sanitize_dhan_error_body(&text)
}

impl SecretStore for SsmSecretStore<'_> {
    // TEST-EXEMPT: thin live-AWS shell — every decision it feeds is covered by the fake-driven orchestration tests.
    async fn read(&self, path: String) -> Result<SecretString, MintError> {
        let response = self
            .client
            .get_parameter()
            .name(&path)
            .with_decryption(true)
            .send()
            .await
            .map_err(|err| {
                MintError::CredentialRead(format!("{path}: {}", ssm_failure_text(&err)))
            })?;

        let value = response
            .parameter()
            .and_then(aws_sdk_ssm::types::Parameter::value)
            .ok_or_else(|| MintError::CredentialRead(format!("{path}: parameter has no value")))?;

        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(MintError::CredentialRead(format!("{path}: value is empty")));
        }

        Ok(SecretString::from(trimmed.to_string()))
    }

    // TEST-EXEMPT: thin live-AWS shell — the refusal that protects it is covered by the fake-driven orchestration tests.
    async fn write_secure(&self, path: String, value: SecretString) -> Result<(), MintError> {
        self.client
            .put_parameter()
            .name(&path)
            .value(value.expose_secret())
            .r#type(ParameterType::SecureString)
            .overwrite(true)
            .send()
            .await
            .map_err(|err| MintError::Publish(format!("{path}: {}", ssm_failure_text(&err))))?;
        Ok(())
    }
}

/// Live Dhan HTTP implementation of [`TokenMinter`].
pub struct DhanHttpMinter<'a> {
    http: &'a reqwest::Client,
    auth_base_url: &'a str,
    deadline: Option<tokio::time::Instant>,
}

impl<'a> DhanHttpMinter<'a> {
    #[must_use]
    pub fn new(http: &'a reqwest::Client, auth_base_url: &'a str) -> Self {
        Self {
            http,
            auth_base_url,
            deadline: None,
        }
    }

    #[must_use]
    fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

impl TokenMinter for DhanHttpMinter<'_> {
    // TEST-EXEMPT: thin live-HTTP shell — delegates to mint_token / mint_token_with_sleeper_and_deadline, whose decision points (URL building, response classification, deadline enforcement) are covered by unit tests.
    async fn mint(&self, credentials: &DhanCredentials) -> Result<SecretString, MintError> {
        match self.deadline {
            Some(deadline) => {
                mint_token_with_sleeper_and_deadline(
                    self.http,
                    self.auth_base_url,
                    credentials,
                    deadline,
                    |secs| async move {
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                    },
                )
                .await
            }
            None => mint_token(self.http, self.auth_base_url, credentials).await,
        }
    }
}

async fn fetch_credentials_from_by_deadline<S: SecretStore>(
    store: &S,
    environment: &str,
    service: &str,
    invocation_deadline: tokio::time::Instant,
) -> Result<DhanCredentials, MintError> {
    let client_id_path = build_ssm_path(environment, service, DHAN_CLIENT_ID_SECRET);
    let pin_path = build_ssm_path(environment, service, DHAN_CLIENT_SECRET_SECRET);
    let totp_path = build_ssm_path(environment, service, DHAN_TOTP_SECRET);

    info!(
        service,
        client_id_path = %client_id_path,
        pin_path = %pin_path,
        totp_path = %totp_path,
        "reading Dhan credentials from SSM"
    );

    let remaining = invocation_deadline.saturating_duration_since(tokio::time::Instant::now());
    let budget = Duration::from_secs(CREDENTIAL_FETCH_TIMEOUT_SECS).min(remaining);
    if budget.is_zero() {
        return Err(MintError::CredentialRead(format!(
            "invocation deadline ({INVOCATION_DEADLINE_SECS}s) exhausted before credential fetch"
        )));
    }

    let (client_id, pin, totp_secret) = tokio::time::timeout(budget, async {
        tokio::try_join!(
            store.read(client_id_path),
            store.read(pin_path),
            store.read(totp_path),
        )
    })
    .await
    .map_err(|_| {
        MintError::CredentialRead(format!(
            "reading Dhan credentials from SSM timed out after {}s",
            budget.as_secs()
        ))
    })??;

    Ok(DhanCredentials {
        client_id,
        pin,
        totp_secret,
    })
}

/// Reads all three Dhan credentials concurrently, through the store seam,
/// capped at [`CREDENTIAL_FETCH_TIMEOUT_SECS`] (10s).
///
/// # Errors
///
/// Returns [`MintError::CredentialRead`] if any parameter is missing, empty, or
/// the read exceeds [`CREDENTIAL_FETCH_TIMEOUT_SECS`].
pub async fn fetch_credentials_from<S: SecretStore>(
    store: &S,
    environment: &str,
    service: &str,
) -> Result<DhanCredentials, MintError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(CREDENTIAL_FETCH_TIMEOUT_SECS);
    fetch_credentials_from_by_deadline(store, environment, service, deadline).await
}

/// The vendor's own rejection text, whichever envelope carried it.
///
/// Dhan is documented to answer a wrong PIN or a wrong TOTP as **200 with an
/// error body** (`DhanError`), and the 2026-09-04 / 2026-09-10 rejections are
/// only recorded in CloudWatch, not in this tree — so the status code they
/// actually carried is **Unknown here**. Matching `DhanError` alone would make
/// the retry unreachable on its own incident if that rejection was a 4xx.
///
/// Both envelopes are therefore read. The cost of being wrong in this
/// direction is one extra login attempt on a body that merely mentions the
/// word; the cost of being wrong the other way is the retry never firing at
/// all. Every other variant (transport, config, SSM, malformed token) returns
/// `None`: none of them is a code the next step can fix.
fn totp_rejection_message(err: &MintError) -> Option<&str> {
    match err {
        MintError::DhanError(message) => Some(message.as_str()),
        MintError::HttpStatus { body, .. } => Some(body.as_str()),
        MintError::CredentialRead(_)
        | MintError::TotpGeneration(_)
        | MintError::Transport(_)
        | MintError::NoToken(_)
        | MintError::MalformedToken(_)
        | MintError::Configuration(_)
        | MintError::Publish(_) => None,
    }
}

/// Rejections Dhan phrases as a TOTP problem, and nothing else.
///
/// Matched case-insensitively on the token `totp` because the wording is
/// Dhan's, not ours. A PIN or client-id rejection must NOT be retried: a
/// second identical PIN is a second failed login on the account and cannot
/// succeed, whereas a TOTP rejection is a CLOCK problem that the next 30 s
/// step genuinely resolves.
#[must_use]
pub fn is_totp_rejection(message: &str) -> bool {
    message.to_ascii_lowercase().contains("totp")
}

/// Mint attempts per invocation: the first, plus ONE retry with the NEXT TOTP
/// step's code after a TOTP rejection.
///
/// # Why one, and why in-invocation (MEASURED 2026-09-04 and 2026-09-10)
///
/// The 12 s freshness floor ([`secs_to_sleep_for_fresh_totp`]) ended the
/// sub-second coin flip, and the mint STILL came back `Invalid TOTP` on the
/// first attempt on two of the seven trading days to 2026-09-10 (09-04 and
/// 09-10), each time succeeding on the platform's async retry about a minute
/// later. So the code was fresh and Dhan rejected it anyway — a validator-side
/// clock offset larger than the floor covers, or a step boundary crossed in
/// flight. Two consequences: every such morning FIRED the Lambda `Errors`
/// alarm and paged for a condition that healed itself, and the shared token
/// stayed stale for the minute the platform retry takes. Waiting for the NEXT
/// step and trying once more with a code generated at that step's start turns
/// the page into a WARN line and the stale minute into ~30 s.
///
/// One, not more: a second consecutive rejection is not a clock artefact — it
/// is a wrong secret, a changed PIN, or a Dhan-side outage — and looping on it
/// would spend the account's login attempts. Two rejections fail the
/// invocation exactly as before, so the alarm still fires when something is
/// actually wrong. Budget: 12 s floor + 20 s HTTP + 30 s step + 20 s HTTP =
/// 82 s worst case, inside the Lambda's 120 s timeout.
pub const MAX_TOTP_ATTEMPTS: u8 = 2;

/// Seconds until the NEXT TOTP step begins: `1..=30`, never 0.
///
/// Unlike [`secs_to_sleep_for_fresh_totp`], which sleeps ONLY when the current
/// code is nearly spent, this always crosses the boundary — the retry must
/// generate a code from a step Dhan has not yet judged.
#[must_use]
pub fn secs_to_sleep_for_next_totp_step(unix_secs: u64) -> u64 {
    TOTP_STEP_SECS - (unix_secs % TOTP_STEP_SECS)
}

/// The unix clock in whole seconds, or `None` if it predates the epoch.
fn now_unix_secs() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Mints a token with a freshly generated TOTP code, retrying ONCE with the
/// next step's code on a TOTP rejection (see [`MAX_TOTP_ATTEMPTS`]).
///
/// # Errors
///
/// Returns the [`MintError`] describing which stage failed.
// TEST-EXEMPT: thin shell over mint_token_with_sleeper with the real tokio sleep — the retry ladder is tested through the injected sleeper.
pub async fn mint_token(
    http: &reqwest::Client,
    auth_base_url: &str,
    credentials: &DhanCredentials,
) -> Result<SecretString, MintError> {
    mint_token_with_sleeper(http, auth_base_url, credentials, |secs| async move {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    })
    .await
}

/// [`mint_token`] with the sleep injected, so the retry ladder is testable
/// without waiting out a real TOTP step.
///
/// # Errors
///
/// Returns the [`MintError`] describing which stage failed. A TOTP rejection
/// on the LAST permitted attempt is returned as-is (`dhan_rejected`), so the
/// operator alarm still keys on it.
async fn mint_token_with_sleeper_and_deadline<F, Fut>(
    http: &reqwest::Client,
    auth_base_url: &str,
    credentials: &DhanCredentials,
    mint_deadline: tokio::time::Instant,
    sleep: F,
) -> Result<SecretString, MintError>
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let min_post_budget = Duration::from_secs(MIN_POST_ATTEMPT_BUDGET_SECS);
    let mut attempt: u8 = 1;
    loop {
        let remaining = mint_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining < min_post_budget {
            return Err(MintError::Transport(format!(
                "mint deadline leaves less than {MIN_POST_ATTEMPT_BUDGET_SECS}s budget before mint attempt {attempt}"
            )));
        }
        // Never spend a TOTP code that is about to expire. Without this the
        // mint POST went out with 200–540 ms of code life on every invocation,
        // which failed as "Invalid TOTP" whenever Dhan's round-trip or clock
        // offset exceeded that — twice in the week of 2026-08-17. See
        // `secs_to_sleep_for_fresh_totp` for the measured evidence.
        let fresh_wait = now_unix_secs().map_or(0, secs_to_sleep_for_fresh_totp);
        if fresh_wait > 0 {
            let required = Duration::from_secs(fresh_wait).saturating_add(min_post_budget);
            if remaining < required {
                return Err(MintError::Transport(format!(
                    "mint deadline leaves insufficient budget for {fresh_wait}s TOTP freshness wait plus {MIN_POST_ATTEMPT_BUDGET_SECS}s POST budget"
                )));
            }
            info!(
                sleep_secs = fresh_wait,
                "waiting for the next TOTP step so the mint uses a code with a full 30s of life"
            );
            if tokio::time::timeout(remaining, sleep(fresh_wait))
                .await
                .is_err()
            {
                return Err(MintError::Transport(format!(
                    "invocation deadline ({INVOCATION_DEADLINE_SECS}s) exhausted during TOTP freshness wait"
                )));
            }
        }
        let remaining_for_post =
            mint_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_for_post < min_post_budget {
            return Err(MintError::Transport(format!(
                "mint deadline leaves less than {MIN_POST_ATTEMPT_BUDGET_SECS}s budget before mint POST attempt {attempt}"
            )));
        }
        let outcome = match tokio::time::timeout(
            remaining_for_post,
            mint_token_once(http, auth_base_url, credentials),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                return Err(MintError::Transport(format!(
                    "invocation deadline ({INVOCATION_DEADLINE_SECS}s) exhausted during mint attempt {attempt}"
                )));
            }
        };
        match outcome {
            Err(err)
                if attempt < MAX_TOTP_ATTEMPTS
                    && totp_rejection_message(&err).is_some_and(is_totp_rejection) =>
            {
                let next_step =
                    now_unix_secs().map_or(TOTP_STEP_SECS, secs_to_sleep_for_next_totp_step);
                let remaining_before_retry =
                    mint_deadline.saturating_duration_since(tokio::time::Instant::now());
                let required_for_retry =
                    Duration::from_secs(next_step).saturating_add(min_post_budget);
                if remaining_before_retry < required_for_retry {
                    warn!(
                        attempt,
                        wait_secs = next_step,
                        remaining_secs = remaining_before_retry.as_secs(),
                        min_post_budget_secs = MIN_POST_ATTEMPT_BUDGET_SECS,
                        "Dhan rejected TOTP code but mint deadline leaves insufficient room for next-step wait + POST budget"
                    );
                    return Err(err);
                }
                // The vendor rejection text — never the code, the PIN or the
                // token. Read from EITHER envelope: a non-2xx carrying the same
                // wording must retry too, or the fix misses its own incident.
                warn!(
                    attempt,
                    wait_secs = next_step,
                    reason = %capture_body(totp_rejection_message(&err).unwrap_or_default(), 300),
                    "Dhan rejected the TOTP code; waiting for the next step and \
                     retrying ONCE with a code generated from it"
                );
                if tokio::time::timeout(remaining_before_retry, sleep(next_step))
                    .await
                    .is_err()
                {
                    return Err(err);
                }
                if mint_deadline.saturating_duration_since(tokio::time::Instant::now())
                    < min_post_budget
                {
                    return Err(err);
                }
                attempt = attempt.saturating_add(1);
            }
            outcome => return outcome,
        }
    }
}

pub async fn mint_token_with_sleeper<F, Fut>(
    http: &reqwest::Client,
    auth_base_url: &str,
    credentials: &DhanCredentials,
    sleep: F,
) -> Result<SecretString, MintError>
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(INVOCATION_DEADLINE_SECS.saturating_sub(MIN_PUBLISH_HEADROOM_SECS));
    mint_token_with_sleeper_and_deadline(http, auth_base_url, credentials, deadline, sleep).await
}

/// Hard byte ceiling on `generateAccessToken` HTTP response bodies (64 KiB).
/// Prevents an oversized hostile/proxy response from exhausting Lambda RAM.
const MAX_MINT_RESPONSE_BYTES: usize = 64 * 1024;

/// ONE mint attempt with the CURRENT step's code — no freshness wait, no retry.
///
/// # Errors
///
/// Returns the [`MintError`] describing which stage failed.
// TEST-EXEMPT: live Dhan HTTP call — its two decision points (URL building, response classification) are covered by build_mint_url + parse_mint_response tests, and the call itself by the loopback-server tests through mint_token_with_sleeper.
async fn mint_token_once(
    http: &reqwest::Client,
    auth_base_url: &str,
    credentials: &DhanCredentials,
) -> Result<SecretString, MintError> {
    let totp_code = generate_totp_code(&credentials.totp_secret)?;
    let url = build_mint_url(auth_base_url);

    // The credentials travel as query params (Dhan's documented contract), so
    // `url` is logged WITHOUT them — it carries no query string by construction.
    info!(url = %url, "minting a fresh Dhan access token");

    let mut response = http
        .post(&url)
        .query(&[
            ("dhanClientId", credentials.client_id.expose_secret()),
            ("pin", credentials.pin.expose_secret()),
            ("totp", &totp_code),
        ])
        .send()
        .await
        .map_err(|err| {
            // reqwest errors can embed the full URL including the query
            // string, which carries the PIN. Report the error KIND only.
            MintError::Transport(describe_transport_error(&err))
        })?;

    let status = response.status();
    let mut raw = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| MintError::Transport(describe_transport_error(&err)))?
    {
        let remaining = MAX_MINT_RESPONSE_BYTES.saturating_sub(raw.len());
        if remaining == 0 {
            if status.is_success() {
                return Err(MintError::Transport(
                    "response body exceeded 64 KiB cap".to_string(),
                ));
            }
            break;
        }
        let take = chunk.len().min(remaining);
        raw.extend_from_slice(&chunk[..take]);
        if take < chunk.len() && status.is_success() {
            return Err(MintError::Transport(
                "response body exceeded 64 KiB cap".to_string(),
            ));
        }
    }
    let body = String::from_utf8_lossy(&raw).into_owned();

    if !status.is_success() {
        return Err(MintError::HttpStatus {
            status: status.as_u16(),
            body: capture_body(&body, 300),
        });
    }

    parse_mint_response(&body)
}

/// Describes a transport failure WITHOUT echoing the URL.
///
/// `reqwest::Error`'s `Display` includes the request URL, and this request's
/// URL carries the PIN and the TOTP code in its query string. Classifying by
/// kind keeps those out of CloudWatch entirely.
#[must_use]
// TEST-EXEMPT: reqwest::Error cannot be constructed outside reqwest, so this classifier is unreachable from a unit test; it exists specifically to avoid rendering that error's URL-bearing Display.
pub fn describe_transport_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "timed out".to_string()
    } else if err.is_connect() {
        "connection failed".to_string()
    } else if err.is_request() {
        "request could not be sent".to_string()
    } else if err.is_body() || err.is_decode() {
        "response body could not be read".to_string()
    } else {
        "transport error".to_string()
    }
}

/// Maximum attempts for post-mint SSM `PutParameter` publish (`PR26`).
/// `PutParameter(..., overwrite=true)` with the already-minted JWT is
/// idempotent; retrying transient failures in-invocation avoids leaving
/// consumers on a dead token or re-minting into Dhan's 2-minute rate limit.
pub const MAX_PUBLISH_ATTEMPTS: u32 = 3;

/// Linear backoff step (milliseconds) between transient post-mint SSM publish
/// retries (attempt 1 -> 500ms, attempt 2 -> 1000ms).
pub const PUBLISH_RETRY_BASE_MS: u64 = 500;

/// Total wall-clock budget (seconds) for post-mint SSM `PutParameter` publish
/// retries, further clamped by the remaining [`INVOCATION_DEADLINE_SECS`] (110s)
/// budget so worst-case cred-fetch + TOTP retry + publish stays strictly under
/// the 120s Lambda timeout with 10s headroom.
pub const PUBLISH_TOTAL_BUDGET_SECS: u64 = 20;

/// Returns `true` when an SSM publish error is plausibly transient (throttling,
/// 5xx, timeout, connection drop) and safe to retry with the same already-minted
/// JWT, and `false` for permanent IAM/validation refusals.
#[must_use]
pub fn is_retryable_publish_error(err: &MintError) -> bool {
    let MintError::Publish(reason) = err else {
        return false;
    };
    let lower = reason.to_ascii_lowercase();
    const NON_RETRYABLE: &[&str] = &[
        "accessdenied",
        "unauthorized",
        "validationexception",
        "parameterlimitexceeded",
        "invalidkeyid",
        "notfound",
        "hierarchytypemismatch",
    ];
    !NON_RETRYABLE.iter().any(|needle| lower.contains(needle))
}

async fn publish_token_to_with_sleeper_and_deadline<S, F, Fut>(
    store: &S,
    environment: &str,
    service: &str,
    token: &SecretString,
    invocation_deadline: tokio::time::Instant,
    sleep_ms: F,
) -> Result<String, MintError>
where
    S: SecretStore,
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let path = build_ssm_path(environment, service, DHAN_ACCESS_TOKEN_SECRET);
    let now = tokio::time::Instant::now();
    let remaining_deadline = invocation_deadline.saturating_duration_since(now);
    let budget = Duration::from_secs(PUBLISH_TOTAL_BUDGET_SECS).min(remaining_deadline);
    let budget_secs = budget.as_secs();
    let deadline = now + budget;
    let mut attempt: u32 = 1;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(MintError::Publish(format!(
                "{path}: publish budget ({budget_secs}s) exhausted before attempt {attempt}"
            )));
        }
        let write_result = match tokio::time::timeout(
            remaining,
            store.write_secure(path.clone(), token.clone()),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                return Err(MintError::Publish(format!(
                    "{path}: publish timed out after {budget_secs}s total budget on attempt {attempt}"
                )));
            }
        };
        match write_result {
            Ok(()) => return Ok(path),
            Err(err) if attempt < MAX_PUBLISH_ATTEMPTS && is_retryable_publish_error(&err) => {
                let wait_ms = PUBLISH_RETRY_BASE_MS.saturating_mul(u64::from(attempt));
                let remaining_after =
                    deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining_after <= Duration::from_millis(wait_ms) {
                    warn!(
                        attempt,
                        max_attempts = MAX_PUBLISH_ATTEMPTS,
                        budget_secs,
                        parameter = %path,
                        reason = %err,
                        "post-mint SSM PutParameter publish budget exhausted — stopping retries"
                    );
                    return Err(err);
                }
                warn!(
                    attempt,
                    max_attempts = MAX_PUBLISH_ATTEMPTS,
                    wait_ms,
                    parameter = %path,
                    reason = %err,
                    "post-mint SSM PutParameter failed transiently — retrying idempotent publish without re-minting"
                );
                if tokio::time::timeout(remaining_after, sleep_ms(wait_ms))
                    .await
                    .is_err()
                {
                    return Err(err);
                }
                attempt = attempt.saturating_add(1);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Publishes the already-minted token to the shared SSM parameter with bounded
/// idempotent retry/backoff on transient failures (injected sleeper for
/// deterministic unit tests), capped by [`PUBLISH_TOTAL_BUDGET_SECS`].
///
/// # Errors
///
/// Returns [`MintError::Publish`] on a permanent refusal, when the total
/// publish budget is exhausted, or once all [`MAX_PUBLISH_ATTEMPTS`] attempts fail.
pub async fn publish_token_to_with_sleeper<S, F, Fut>(
    store: &S,
    environment: &str,
    service: &str,
    token: &SecretString,
    sleep_ms: F,
) -> Result<String, MintError>
where
    S: SecretStore,
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(PUBLISH_TOTAL_BUDGET_SECS);
    publish_token_to_with_sleeper_and_deadline(
        store,
        environment,
        service,
        token,
        deadline,
        sleep_ms,
    )
    .await
}

/// Publishes the token to the shared SSM parameter consumers read, with bounded
/// idempotent retry/backoff on transient SSM errors (without re-minting).
///
/// # Errors
///
/// Returns [`MintError::Publish`] if the write fails — a loud condition: the
/// mint already invalidated the previous token, so a failed write leaves every
/// consumer holding a dead one.
pub async fn publish_token_to<S: SecretStore>(
    store: &S,
    environment: &str,
    service: &str,
    token: &SecretString,
) -> Result<String, MintError> {
    publish_token_to_with_sleeper(store, environment, service, token, |ms| async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    })
    .await
}

async fn run_mint_and_publish_with_deadline<S: SecretStore, M: TokenMinter>(
    store: &S,
    minter: &M,
    environment: &str,
    service: &str,
    invocation_deadline: tokio::time::Instant,
) -> Result<String, MintError> {
    let credentials =
        fetch_credentials_from_by_deadline(store, environment, service, invocation_deadline)
            .await?;
    let now = tokio::time::Instant::now();
    let mint_deadline = invocation_deadline
        .checked_sub(Duration::from_secs(MIN_PUBLISH_HEADROOM_SECS))
        .unwrap_or(now);
    let remaining_for_mint = mint_deadline.saturating_duration_since(now);
    if remaining_for_mint < Duration::from_secs(MIN_POST_ATTEMPT_BUDGET_SECS) {
        return Err(MintError::Transport(format!(
            "invocation deadline ({INVOCATION_DEADLINE_SECS}s) leaves less than {MIN_POST_ATTEMPT_BUDGET_SECS}s for mint while preserving {MIN_PUBLISH_HEADROOM_SECS}s publish headroom"
        )));
    }
    let raw_token = tokio::time::timeout(remaining_for_mint, minter.mint(&credentials))
        .await
        .map_err(|_| {
            MintError::Transport(format!(
                "invocation deadline ({INVOCATION_DEADLINE_SECS}s) exhausted during mint (preserving {MIN_PUBLISH_HEADROOM_SECS}s publish headroom)"
            ))
        })??;
    let trimmed = raw_token.expose_secret().trim();

    // THE GATE. A non-JWT value never reaches the write, so an error body or a
    // truncated response can never replace a working token. It sits here rather
    // than only inside the minter so the module's headline safety property is
    // true for ANY `TokenMinter`, not just the one that validates internally.
    if !looks_like_jwt(trimmed) {
        warn!(
            token_len = trimmed.len(),
            "refusing to publish — the minted value is not JWT-shaped; the \
             previous token is left in place"
        );
        return Err(MintError::MalformedToken(format!(
            "minted value is not JWT-shaped (len {})",
            trimmed.len()
        )));
    }
    let token = SecretString::from(trimmed.to_string());

    // Length only — never the value.
    info!(
        token_len = token.expose_secret().len(),
        "mint succeeded; publishing to SSM"
    );

    let path = publish_token_to_with_sleeper_and_deadline(
        store,
        environment,
        service,
        &token,
        invocation_deadline,
        |ms| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        },
    )
    .await?;

    info!(
        parameter = %path,
        "Dhan access token published — consumers reading this parameter are now live"
    );

    Ok(path)
}

/// The full daily job: read credentials → mint → publish.
///
/// Returns the parameter path written, for the invocation log.
///
/// # Errors
///
/// Returns the [`MintError`] describing which stage failed. Every failure is
/// loud: the Lambda invocation fails, which is what the operator alarm keys on.
pub async fn run_mint_and_publish_with<S: SecretStore, M: TokenMinter>(
    store: &S,
    minter: &M,
    environment: &str,
    service: &str,
) -> Result<String, MintError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(INVOCATION_DEADLINE_SECS);
    run_mint_and_publish_with_deadline(store, minter, environment, service, deadline).await
}

/// The full daily job against live AWS + Dhan.
///
/// # Errors
///
/// Returns the [`MintError`] describing which stage failed.
pub async fn run_mint_and_publish(
    ssm: &SsmClient,
    http: &reqwest::Client,
    environment: &str,
    service: &str,
    auth_base_url: &str,
) -> Result<String, MintError> {
    let now = tokio::time::Instant::now();
    let deadline = now + Duration::from_secs(INVOCATION_DEADLINE_SECS);
    let mint_deadline = deadline
        .checked_sub(Duration::from_secs(MIN_PUBLISH_HEADROOM_SECS))
        .unwrap_or(now);
    run_mint_and_publish_with_deadline(
        &SsmSecretStore::new(ssm),
        &DhanHttpMinter::new(http, auth_base_url).with_deadline(mint_deadline),
        environment,
        service,
        deadline,
    )
    .await
}

/// Builds the HTTP client used for the mint.
///
/// Disables HTTP proxies (`.no_proxy()`) and HTTP redirects (`Policy::none()`)
/// so credentials carried in the mint URL query string can never be routed
/// through an environment proxy or forwarded to an unexpected host.
///
/// # Errors
///
/// Returns [`MintError::Transport`] if the client cannot be constructed.
pub fn build_http_client() -> Result<reqwest::Client, MintError> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(MINT_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| MintError::Transport(format!("could not build HTTP client: {err}")))
}

/// Resolves the target environment from `TV_ENVIRONMENT`, defaulting to `prod`.
///
/// Defaulting is deliberate: this Lambda is deployed per-environment by
/// terraform, and a missing variable must not silently mint into the wrong
/// namespace — `prod` is the only environment that exists (operator 2026-06-30,
/// single-real-env consolidation).
#[must_use]
pub fn resolve_environment() -> String {
    match std::env::var("TV_ENVIRONMENT") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => {
            warn!("TV_ENVIRONMENT unset — defaulting to `prod`");
            "prod".to_string()
        }
    }
}

/// Validates a Dhan auth base URL (`PR26`): must be non-empty, use lowercase
/// `https://`, contain no whitespace/control bytes/`@`/`\`, and parse cleanly
/// via `reqwest::Url::parse` with `scheme == "https"`, empty userinfo,
/// non-empty host, and no query or fragment so `dhanClientId`, `pin`, and
/// `totp` can never be redirected or sent over plaintext HTTP.
///
/// # Errors
///
/// Returns [`MintError::Configuration`] when empty, non-HTTPS, or malformed.
pub fn validate_auth_base_url(raw: &str) -> Result<String, MintError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} is unset or empty — terraform must inject \
             the Dhan auth host; refusing to guess it"
        )));
    }
    let Some(after_scheme) = trimmed.strip_prefix("https://") else {
        return Err(MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} must use https:// — refusing plaintext or \
             unsupported scheme so dhanClientId/pin/totp never travel unencrypted"
        )));
    };
    if after_scheme.is_empty()
        || after_scheme.starts_with('/')
        || after_scheme.contains(char::is_whitespace)
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'@' || b == b'\\')
    {
        return Err(MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} must specify a valid host after https://"
        )));
    }
    let url = reqwest::Url::parse(trimmed).map_err(|err| {
        MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} is not a valid https URL: {err}"
        ))
    })?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none_or(str::is_empty)
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} must be a clean https:// host URL without userinfo, query, or fragment"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod test_loopback_seam {
    use std::sync::atomic::{AtomicBool, Ordering};

    static ALLOW_LOOPBACK_HTTP: AtomicBool = AtomicBool::new(false);

    pub(super) struct AllowLoopbackHttpGuard;

    impl AllowLoopbackHttpGuard {
        pub(super) fn enable() -> Self {
            ALLOW_LOOPBACK_HTTP.store(true, Ordering::SeqCst);
            Self
        }
    }

    impl Drop for AllowLoopbackHttpGuard {
        fn drop(&mut self) {
            ALLOW_LOOPBACK_HTTP.store(false, Ordering::SeqCst);
        }
    }

    pub(super) fn permits_loopback_http(trimmed: &str) -> bool {
        ALLOW_LOOPBACK_HTTP.load(Ordering::SeqCst)
            && trimmed.starts_with("http://127.0.0.1:")
            && !trimmed.contains(char::is_whitespace)
    }
}

/// Resolves the Dhan auth base URL from the environment, enforcing `https://`
/// fail-closed in production.
///
/// There is no in-code default (see [`DHAN_AUTH_BASE_URL_ENV`]). Terraform
/// injects the value; an absent, empty, or non-HTTPS one is a deployment error,
/// and failing here is strictly better than minting over plaintext or against a
/// guessed host.
///
/// # Errors
///
/// Returns [`MintError::Configuration`] if the variable is unset, empty, or
/// does not use `https://`.
pub fn resolve_auth_base_url() -> Result<String, MintError> {
    let raw = std::env::var(DHAN_AUTH_BASE_URL_ENV).map_err(|_| {
        MintError::Configuration(format!(
            "{DHAN_AUTH_BASE_URL_ENV} is unset or empty — terraform must inject \
             the Dhan auth host; refusing to guess it"
        ))
    })?;
    let trimmed = raw.trim();
    #[cfg(test)]
    if test_loopback_seam::permits_loopback_http(trimmed) {
        return Ok(trimmed.to_string());
    }
    validate_auth_base_url(trimmed)
}

/// Maps the raw [`SSM_SERVICE_ENV`] value to the service segment to mint for.
///
/// `None` or blank → the primary account ([`SSM_DHAN_SERVICE`]). A value in
/// [`ALLOWED_SSM_SERVICES`] → that segment. Anything else is a deployment error.
///
/// # Errors
///
/// Returns [`MintError::Configuration`] for a value outside the allowlist.
pub fn parse_ssm_service(raw: Option<&str>) -> Result<&'static str, MintError> {
    let value = match raw.map(str::trim) {
        None | Some("") => return Ok(SSM_DHAN_SERVICE),
        Some(value) => value,
    };
    ALLOWED_SSM_SERVICES
        .iter()
        .copied()
        .find(|allowed| *allowed == value)
        .ok_or_else(|| {
            MintError::Configuration(format!(
                "{SSM_SERVICE_ENV}={value:?} is not one of {ALLOWED_SSM_SERVICES:?} — \
                 refusing to mint into an unknown namespace"
            ))
        })
}

/// Resolves the service segment from the [`SSM_SERVICE_ENV`] environment variable.
///
/// # Errors
///
/// Returns [`MintError::Configuration`] for a value outside the allowlist.
pub fn resolve_ssm_service() -> Result<&'static str, MintError> {
    let raw = std::env::var(SSM_SERVICE_ENV).ok();
    parse_ssm_service(raw.as_deref())
}

/// Logs a structured `LAMBDA-MINT-01` failure with sanitized reason and converts
/// it to a `lambda_runtime::Error` so startup and runtime failures always emit
/// the alarm-indexed error code without leaking secrets.
fn fail_with_mint_error(service: &str, err: &MintError) -> lambda_runtime::Error {
    let safe_reason = sanitize_dhan_error_body(&err.to_string());
    tracing::error!(
        code = "LAMBDA-MINT-01",
        service,
        stage = err.stage(),
        reason = %safe_reason,
        "Dhan token mint FAILED — consumers will keep serving a stale token \
         until this succeeds"
    );
    lambda_runtime::Error::from(safe_reason)
}

/// Lambda entry point.
///
/// Mints and publishes, then reports which parameter was written. A failure
/// returns `Err`, which surfaces as a Lambda invocation error — the signal the
/// operator alarm keys on. Deliberately NOT swallowed: a silent failure here
/// leaves every consumer on a dead token, which is exactly the class of bug
/// this Lambda exists to end.
///
/// # Errors
///
/// Returns the boxed [`MintError`] from whichever stage failed.
// TEST-EXEMPT: Lambda entry point — builds live AWS clients; the logic it delegates to is unit-tested and the failure mapping is covered by the stage-label test.
pub async fn handle(_event: serde_json::Value) -> Result<serde_json::Value, lambda_runtime::Error> {
    let started_at = tokio::time::Instant::now();
    let invocation_deadline = started_at + Duration::from_secs(INVOCATION_DEADLINE_SECS);
    let environment = resolve_environment();
    let service = resolve_ssm_service().map_err(|err| fail_with_mint_error("unknown", &err))?;
    let auth_base_url =
        resolve_auth_base_url().map_err(|err| fail_with_mint_error(service, &err))?;
    info!(
        environment = %environment,
        service,
        auth_base_url = %auth_base_url,
        deadline_secs = INVOCATION_DEADLINE_SECS,
        "dhan-token-minter invocation starting"
    );

    let sdk_budget = invocation_deadline.saturating_duration_since(tokio::time::Instant::now());
    let config = tokio::time::timeout(sdk_budget, crate::clients::sdk_config())
        .await
        .map_err(|_| {
            let err = MintError::CredentialRead(format!(
                "AWS SDK config initialization timed out after invocation deadline ({INVOCATION_DEADLINE_SECS}s)"
            ));
            fail_with_mint_error(service, &err)
        })?;
    let ssm = crate::clients::ssm(&config);
    let http = build_http_client().map_err(|err| fail_with_mint_error(service, &err))?;

    let store = SsmSecretStore::new(&ssm);
    let mint_deadline = invocation_deadline
        .checked_sub(Duration::from_secs(MIN_PUBLISH_HEADROOM_SECS))
        .unwrap_or(started_at);
    let minter = DhanHttpMinter::new(&http, &auth_base_url).with_deadline(mint_deadline);
    let job: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, MintError>> + Send + '_>,
    > = Box::pin(run_mint_and_publish_with_deadline(
        &store,
        &minter,
        &environment,
        service,
        invocation_deadline,
    ));
    match job.await {
        Ok(path) => Ok(serde_json::json!({
            "status": "ok",
            "environment": environment,
            "service": service,
            "parameter": path,
        })),
        Err(err) => Err(fail_with_mint_error(service, &err)),
    }
}

impl MintError {
    /// A short, stable stage label for log filters and alarms.
    #[must_use]
    pub fn stage(&self) -> &'static str {
        match self {
            Self::Configuration(_) => "configuration",
            Self::CredentialRead(_) => "credential_read",
            Self::TotpGeneration(_) => "totp",
            Self::Transport(_) => "transport",
            Self::HttpStatus { .. } => "http_status",
            Self::DhanError(_) => "dhan_rejected",
            Self::NoToken(_) => "no_token",
            Self::MalformedToken(_) => "malformed_token",
            Self::Publish(_) => "publish",
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A JWT-shaped string long enough to pass the shape gate.
    fn sample_jwt() -> String {
        format!("eyJhbGciOiJIUzI1NiJ9.{}.{}", "a".repeat(40), "b".repeat(20))
    }

    #[test]
    fn test_build_ssm_path_matches_the_house_layout() {
        assert_eq!(
            build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET),
            "/tickvault/prod/dhan/access-token"
        );
    }

    #[test]
    fn test_published_path_is_the_one_consumers_read() {
        // This exact string is what brutex and every other consumer reads. If
        // it ever drifts, the minter writes into the void and every consumer
        // silently keeps a dead token — the failure this Lambda exists to end.
        assert_eq!(
            build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET),
            "/tickvault/prod/dhan/access-token"
        );
    }

    #[test]
    fn test_dhan_path_never_collides_with_the_groww_token_path() {
        // Both brokers name the secret `access-token`; only the service
        // segment separates them. Writing the Dhan token over the Groww one
        // would 401 the Groww REST legs.
        let dhan = build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
        let groww = build_ssm_path("prod", "groww", DHAN_ACCESS_TOKEN_SECRET);
        assert_ne!(dhan, groww);
        assert!(dhan.contains("/dhan/"));
        assert!(groww.contains("/groww/"));
    }

    #[test]
    fn test_build_mint_url_tolerates_a_trailing_slash() {
        assert_eq!(
            build_mint_url("https://auth.dhan.co"),
            "https://auth.dhan.co/app/generateAccessToken"
        );
        assert_eq!(
            build_mint_url("https://auth.dhan.co/"),
            "https://auth.dhan.co/app/generateAccessToken"
        );
    }

    #[test]
    fn test_build_mint_url_carries_no_query_string() {
        // The credentials are attached by reqwest as query params; the URL we
        // LOG must never contain them.
        assert!(!build_mint_url("https://auth.example.test").contains('?'));
    }

    #[test]
    fn test_looks_like_jwt_accepts_a_real_shape() {
        assert!(looks_like_jwt(&sample_jwt()));
    }

    #[test]
    fn test_looks_like_jwt_rejects_junk() {
        for junk in [
            "",
            "   ",
            "short",
            "no-dots-at-all-but-quite-long-indeed-padding-padding",
            "only.two-segments-but-long-enough-to-pass-the-length-gate",
            "..",
        ] {
            assert!(!looks_like_jwt(junk), "should have rejected {junk:?}");
        }
    }

    #[test]
    fn test_looks_like_jwt_rejects_empty_segments() {
        assert!(!looks_like_jwt(
            "eyJhbGciOiJIUzI1NiJ9..bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        ));
    }

    #[test]
    fn test_parse_mint_response_extracts_the_token() {
        let jwt = sample_jwt();
        let body = format!(r#"{{"accessToken":"{jwt}","dhanClientId":"1106656882"}}"#);
        let parsed = parse_mint_response(&body).expect("valid body must parse");
        assert_eq!(parsed.expose_secret(), jwt);
    }

    #[test]
    fn test_parse_mint_response_classifies_dhans_200_with_error_envelope() {
        // Dhan answers 200 for a wrong PIN. Misclassifying this as a parse
        // failure would send an operator hunting the wrong problem.
        let body = r#"{"status":"error","message":"Invalid Pin"}"#;
        match parse_mint_response(body) {
            Err(MintError::DhanError(message)) => assert_eq!(message, "Invalid Pin"),
            other => panic!("expected DhanError, got {:?}", other.map(|_| "<token>")),
        }
    }

    #[test]
    fn test_parse_mint_response_handles_an_error_envelope_with_no_message() {
        let body = r#"{"status":"error"}"#;
        match parse_mint_response(body) {
            Err(MintError::DhanError(message)) => assert!(message.contains("no message")),
            other => panic!("expected DhanError, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_mint_response_rejects_a_missing_token_field() {
        match parse_mint_response(r#"{"dhanClientId":"1106656882"}"#) {
            Err(MintError::NoToken(reason)) => assert!(reason.contains("accessToken")),
            other => panic!("expected NoToken, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_mint_response_rejects_non_json() {
        match parse_mint_response("<html>502 Bad Gateway</html>") {
            Err(MintError::NoToken(reason)) => assert!(reason.contains("not JSON")),
            other => panic!("expected NoToken, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_mint_response_refuses_a_malformed_token() {
        // The critical safety property: a garbage value must NEVER reach the
        // SSM write, or it silently replaces a working token with junk.
        match parse_mint_response(r#"{"accessToken":"not-a-jwt"}"#) {
            Err(MintError::MalformedToken(reason)) => assert!(reason.contains("not a 3-segment")),
            other => panic!("expected MalformedToken, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_mint_response_refuses_an_empty_token() {
        assert!(matches!(
            parse_mint_response(r#"{"accessToken":""}"#),
            Err(MintError::MalformedToken(_))
        ));
    }

    #[test]
    fn test_error_envelope_wins_over_a_present_token_field() {
        // If Dhan somehow sends both, the error is authoritative.
        let jwt = sample_jwt();
        let body =
            format!(r#"{{"status":"error","message":"Rate limited","accessToken":"{jwt}"}}"#);
        assert!(matches!(
            parse_mint_response(&body),
            Err(MintError::DhanError(_))
        ));
    }

    /// 20,000 replies made by changing bytes of real ones: reading them never
    /// panics, and a token is accepted only when it is the whole, well-shaped
    /// `accessToken` of a reply that is not an error.
    #[test]
    fn test_parse_mint_response_survives_random_changes() {
        // splitmix64 from a fixed seed, so a failure repeats.
        let mut state = 0x5EED_u64;
        let mut next = move |below: usize| -> usize {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            usize::try_from((z ^ (z >> 31)) % below as u64).unwrap_or(0)
        };
        let token = sample_jwt();
        let seeds = [
            format!(
                r#"{{"dhanClientId":"1","accessToken":"{token}","expiryTime":"2026-01-01T00:00:00.000"}}"#
            ),
            r#"{"status":"error","message":"Invalid TOTP"}"#.to_string(),
            format!(r#"{{"status":"error","accessToken":"{token}"}}"#),
        ];
        let (mut accepted, mut refused) = (0u32, 0u32);
        for round in 0..20_000usize {
            let mut body = seeds[round % seeds.len()].clone().into_bytes();
            for _ in 0..next(4) {
                let at = next(body.len());
                match next(4) {
                    0 => body[at] = u8::try_from(next(256)).unwrap_or(0),
                    1 => body.truncate(at.max(1)),
                    2 => body.insert(at, b"\"{}[]:,.\\ e0"[next(12)]),
                    _ if body.len() > 1 => {
                        body.remove(at);
                    }
                    _ => {}
                }
            }
            let text = String::from_utf8_lossy(&body);
            match parse_mint_response(&text) {
                Ok(secret) => {
                    accepted += 1;
                    assert!(looks_like_jwt(secret.expose_secret()));
                    let reply: serde_json::Value = serde_json::from_str(&text).expect("JSON");
                    assert_ne!(reply["status"], "error");
                    assert_eq!(
                        reply["accessToken"].as_str().map(str::trim),
                        Some(secret.expose_secret())
                    );
                }
                Err(err) => {
                    refused += 1;
                    assert!(!err.to_string().contains(&token), "{err}");
                }
            }
        }
        assert!(
            accepted > 1_000 && refused > 5_000,
            "{accepted} / {refused}"
        );
    }

    #[test]
    fn test_capture_body_truncates_long_bodies() {
        let long = "x".repeat(5_000);
        let captured = capture_body(&long, 300);
        assert!(captured.len() < 400);
        assert!(captured.ends_with("… [truncated]"));
    }

    #[test]
    fn test_capture_body_leaves_short_bodies_intact() {
        assert_eq!(capture_body("  short body  ", 300), "short body");
    }

    #[test]
    fn test_capture_body_does_not_split_a_multibyte_char() {
        // A naive slice at a byte index would panic mid-codepoint.
        let body = "नमस्ते".repeat(100);
        let captured = capture_body(&body, 17);
        assert!(captured.ends_with("… [truncated]"));
    }

    #[test]
    fn test_capture_body_and_dhan_error_scrub_pin_totp_jwt_and_query_params() {
        // 1. Bare query-param echo (no scheme).
        let query_echo = "bad params ?dhanClientId=1&pin=123456&totp=654321 failed";
        let scrubbed_q = capture_body(query_echo, 300);
        assert!(!scrubbed_q.contains("123456"), "PIN leaked: {scrubbed_q}");
        assert!(!scrubbed_q.contains("654321"), "TOTP leaked: {scrubbed_q}");
        assert!(
            !scrubbed_q.contains("dhanClientId=1"),
            "dhanClientId leaked: {scrubbed_q}"
        );
        assert!(scrubbed_q.contains("pin=[REDACTED]"), "{scrubbed_q}");
        assert!(scrubbed_q.contains("totp=[REDACTED]"), "{scrubbed_q}");

        // 2. JSON string & numeric field echo.
        let json_echo = concat!(
            r#"{"p"#,
            r#"in":"123456","totp":"654321","dhanClientId":"998877","error":"bad"}"#
        );
        let scrubbed_json = capture_body(json_echo, 300);
        assert!(!scrubbed_json.contains("123456"), "{scrubbed_json}");
        assert!(!scrubbed_json.contains("654321"), "{scrubbed_json}");
        assert!(!scrubbed_json.contains("998877"), "{scrubbed_json}");
        assert!(
            scrubbed_json.contains("\"error\":\"bad\""),
            "{scrubbed_json}"
        );

        let json_num = r#"{"pin":123456,"totp":654321}"#;
        let scrubbed_num = capture_body(json_num, 300);
        assert!(!scrubbed_num.contains("123456"), "{scrubbed_num}");
        assert!(!scrubbed_num.contains("654321"), "{scrubbed_num}");

        // 3. Full URL + JWT + Bearer echo.
        let jwt = concat!(
            "eyJhbGciOiJIUzI1NiJ9",
            ".eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".fakeSig123456"
        );
        let url_jwt = format!(
            "https://auth.dhan.co/app/generateAccessToken?dhanClientId=1&pin=123456&totp=654321 Bearer opaque_tok_99 {jwt}"
        );
        let scrubbed_url = capture_body(&url_jwt, 300);
        assert!(!scrubbed_url.contains("123456"), "{scrubbed_url}");
        assert!(!scrubbed_url.contains("654321"), "{scrubbed_url}");
        assert!(!scrubbed_url.contains("opaque_tok_99"), "{scrubbed_url}");
        assert!(!scrubbed_url.contains("fakeSig123456"), "{scrubbed_url}");

        // 4. parse_mint_response routes MintError::DhanError through the same scrubber.
        let err_msg = concat!(
            r#"rejected ?dhanClientId=1&pin=123456&totp=654321 {"p"#,
            r#"in":"123456","totp":"654321"}"#
        );
        let err_payload = serde_json::json!({
            "status": "error",
            "message": err_msg
        })
        .to_string();
        match parse_mint_response(&err_payload) {
            Err(MintError::DhanError(msg)) => {
                assert!(!msg.contains("123456"), "DhanError leaked PIN: {msg}");
                assert!(!msg.contains("654321"), "DhanError leaked TOTP: {msg}");
                assert!(
                    !msg.contains("dhanClientId=1"),
                    "DhanError leaked clientId: {msg}"
                );
            }
            other => panic!("expected DhanError, got {:?}", other.map(|_| "<token>")),
        }
    }

    #[test]
    fn test_wave42_capture_body_idempotence_control_split_cookies_digest_and_jwt_variants() {
        // 1. Control-char-split headers must never leak their tail or corrupt markers.
        let split_pin = capture_body("PIN: 12\r\n3456", 300);
        assert_eq!(split_pin, "PIN: [REDACTED]");
        assert_eq!(capture_body(&split_pin, 300), split_pin);

        let split_jwt_hdr = capture_body("access-token: eyJaaa\nbbb.ccc.ddd", 300);
        assert_eq!(split_jwt_hdr, "access-token: [REDACTED]");
        assert_eq!(capture_body(&split_jwt_hdr, 300), split_jwt_hdr);

        let split_basic = capture_body("Authorization: Basic dXNlc\njpwYXNz ok", 300);
        assert_eq!(split_basic, "Authorization: Basic [REDACTED] ok");
        assert_eq!(capture_body(&split_basic, 300), split_basic);

        // 2. Redaction-marker prefix smuggling must never leak trailing secrets.
        assert_eq!(
            capture_body("Bearer [REDACTED]REAL_SECRET_TOK", 300),
            "Bearer [REDACTED]"
        );
        assert_eq!(
            capture_body("access-token: [REDACTED]REAL_SECRET_TOK", 300),
            "access-token: [REDACTED]"
        );
        assert_eq!(
            capture_body("access-token: [REDACTED-JWT]REAL_SECRET_TOK", 300),
            "access-token: [REDACTED]"
        );
        assert_eq!(
            capture_body("Authorization: Basic [REDACTED]REAL_SECRET_TOK ok", 300),
            "Authorization: Basic [REDACTED] ok"
        );
        assert_eq!(
            capture_body("pin=[REDACTED]998877&ok=1", 300),
            "pin=[REDACTED]&ok=1"
        );

        // 3. Double-capture_body idempotence (no `[REDACTED]]` corruption).
        let fixture_jwt = concat!(
            "eyJhbGciOiJIUzI1NiJ9",
            ".eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".fakeSig123456"
        );
        for sample in [
            "PIN: 123456",
            "pin=123456&totp=654321",
            "access-token: secret_tok_xyz",
            "access-token: [REDACTED], ok",
            "Bearer opaque_tok_99",
            "Bearer [REDACTED-JWT] ok",
            "Authorization: Basic dXNlcjpwYXNz",
            "Authorization: Digest username=\"u\", realm=\"api\", nonce=\"N1\", response=\"SECRET_RESP\"",
            "Cookie: a=1; session=SECRET_COOKIE_2",
            "Set-Cookie: sid=SECRET_1; HttpOnly; token=SECRET_2",
            fixture_jwt,
        ] {
            let once = capture_body(sample, 300);
            let twice = capture_body(&once, 300);
            assert!(
                !once.contains("[REDACTED]]"),
                "corrupted marker on first pass: {sample:?} -> {once:?}"
            );
            assert_eq!(
                twice, once,
                "capture_body must be idempotent for {sample:?}"
            );
        }

        // 4. All new secret keys in JSON and header forms are scrubbed.
        let fixture_json = concat!(
            r#"{"cookie":"sid=abc","set-cookie":"sid=def","x-control-key":"ctrl_88","#,
            r#""x-telegram-bot-api-secret-token":"tg_99","dhan_p"#,
            r#"in":"111222","dhan-p"#,
            r#"in":"333444","totp_sec"#,
            r#"ret":"JBSWY3DPEHPK3PXP","totp-secret":"ABCDEF123456"}"#
        );
        let scrubbed_json = capture_body(fixture_json, 300);
        for leaked in [
            "sid=abc",
            "sid=def",
            "ctrl_88",
            "tg_99",
            "111222",
            "333444",
            "JBSWY3DPEHPK3PXP",
            "ABCDEF123456",
        ] {
            assert!(
                !scrubbed_json.contains(leaked),
                "JSON secret {leaked} leaked: {scrubbed_json}"
            );
        }

        let hdrs = "X-Control-Key: ctrl_hdr_88\r\nX-Telegram-Bot-Api-Secret-Token: tg_hdr_99\r\n\
                    dhan-pin: 555666\r\ntotp-secret: TOTPSEC999";
        let scrubbed_hdrs = capture_body(hdrs, 300);
        for leaked in ["ctrl_hdr_88", "tg_hdr_99", "555666", "TOTPSEC999"] {
            assert!(
                !scrubbed_hdrs.contains(leaked),
                "header secret {leaked} leaked: {scrubbed_hdrs}"
            );
        }

        // 5. Multi-pair Cookie / Set-Cookie and Authorization: Digest redact through CRLF.
        let cookie_multi = capture_body(
            "Cookie: a=1; session=SECRET_COOKIE_2; csrf=SECRET_CSRF\r\nHost: api.dhan.co",
            300,
        );
        for leaked in ["a=1", "SECRET_COOKIE_2", "SECRET_CSRF"] {
            assert!(
                !cookie_multi.contains(leaked),
                "Cookie leaked {leaked}: {cookie_multi}"
            );
        }
        assert_eq!(capture_body(&cookie_multi, 300), cookie_multi);

        let set_cookie_multi = capture_body(
            "Set-Cookie: sid=SECRET_1; Path=/; HttpOnly; extra=SECRET_2\r\nX-Req: 1",
            300,
        );
        for leaked in ["SECRET_1", "SECRET_2"] {
            assert!(
                !set_cookie_multi.contains(leaked),
                "Set-Cookie leaked {leaked}: {set_cookie_multi}"
            );
        }
        assert_eq!(capture_body(&set_cookie_multi, 300), set_cookie_multi);

        let digest_multi = capture_body(
            "Authorization: Digest username=\"admin\", realm=\"api\", nonce=\"SECRET_NONCE\", response=\"SECRET_HASH\"\r\nHost: api.dhan.co",
            300,
        );
        for leaked in ["admin", "SECRET_NONCE", "SECRET_HASH"] {
            assert!(
                !digest_multi.contains(leaked),
                "Digest auth leaked {leaked}: {digest_multi}"
            );
        }
        assert_eq!(digest_multi, "Authorization: Digest [REDACTED]");
        assert_eq!(capture_body(&digest_multi, 300), digest_multi);

        // 6. Percent-encoded (`%2E`) and truncated 2-segment `eyJ...` JWTs are redacted.
        let pct_jwt = capture_body(
            "echo eyJhbGciOiJIUzI1NiJ9%2EeyJzdWIiOiIxMjM0NTY3ODkwIn0%2EsecretSig end",
            300,
        );
        assert_eq!(pct_jwt, "echo [REDACTED-JWT] end");

        let two_seg_jwt = capture_body(
            "truncated eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0 end",
            300,
        );
        assert_eq!(two_seg_jwt, "truncated [REDACTED-JWT] end");
    }

    #[test]
    fn test_generate_totp_code_produces_six_digits() {
        // 32 base32 chars = a valid 160-bit secret.
        let secret = SecretString::from("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string());
        let code = generate_totp_code(&secret).expect("valid base32 must generate");
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_generate_totp_code_rejects_an_invalid_secret() {
        let secret = SecretString::from("!!! not base32 !!!".to_string());
        assert!(matches!(
            generate_totp_code(&secret),
            Err(MintError::TotpGeneration(_))
        ));
    }

    // -----------------------------------------------------------------------
    // Pinned known-answer tests (KAT)
    //
    // The two shape tests above cannot see an algorithm change — a swap to
    // SHA-256, a different time step, or broken dynamic truncation all still
    // produce "6 numeric digits". These pin EXACT codes for FIXED
    // (secret, timestamp) pairs, so any such change fails the build. They also
    // pin this Lambda to the SAME answers as
    // `tickvault_core::auth::totp_generator`, which is the property the doc
    // comment on `generate_totp_code` claims.
    // -----------------------------------------------------------------------

    /// RFC 6238 Appendix B seed: ASCII "12345678901234567890", base32-encoded.
    const RFC6238_SHA1_SEED_BASE32: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn test_rfc6238_seed_base32_literal_decodes_to_the_ascii_seed() {
        let decoded = totp_rs::Secret::try_from_base32(RFC6238_SHA1_SEED_BASE32)
            .expect("RFC 6238 seed must be valid base32");
        assert_eq!(
            decoded.as_bytes(),
            b"12345678901234567890",
            "a typo in the base32 literal would silently move every KAT below"
        );
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_matches_rfc6238_truncated_to_six_digits() {
        // The official RFC 6238 SHA-1 vectors (8-digit): 94287082, 07081804,
        // 14050471, 89005924, 69279037, 65353130. Truncation is
        // `value % 10^digits` and 10^6 divides 10^8, so the 6-digit answer is
        // exactly the last 6 digits, zero-padded (see the t=1234567890 row).
        let secret = SecretString::from(RFC6238_SHA1_SEED_BASE32.to_string());

        let vectors: [(u64, &str, &str); 6] = [
            (59, "94287082", "287082"),
            (1_111_111_109, "07081804", "081804"),
            (1_111_111_111, "14050471", "050471"),
            (1_234_567_890, "89005924", "005924"),
            (2_000_000_000, "69279037", "279037"),
            (20_000_000_000, "65353130", "353130"),
        ];

        for (unix_secs, official_eight, expected_six) in vectors {
            assert_eq!(
                expected_six,
                &official_eight[2..],
                "the 6-digit expectation must be the last 6 digits of the official answer"
            );
            let code = generate_totp_code_at_unix_time(&secret, unix_secs)
                .expect("RFC 6238 seed must produce a code");
            assert_eq!(
                code, expected_six,
                "generate_totp_code_at_unix_time at t={unix_secs} must be exactly {expected_six}"
            );
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_pins_our_own_secret_vectors() {
        // Golden vectors on this module's own test secret, on and around
        // 30-second step boundaries. These are the SAME values the core crate
        // pins for the same secret — the two implementations must not drift.
        let secret = SecretString::from("OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN".to_string());

        // Timestamps are 30-second-STEP-ALIGNED where noted, so the pairs
        // (aligned, aligned+29) provably sit inside one step.
        let vectors: [(u64, &str); 6] = [
            (0, "379080"),             // step 0
            (29, "379080"),            // step 0 — same code, proves the step window
            (30, "514961"),            // step 1
            (59, "514961"),            // step 1 — same code
            (1_700_000_010, "878957"), // step 56666667 (30-aligned)
            (1_700_000_040, "502753"), // step 56666668
        ];

        for (unix_secs, expected) in vectors {
            let code = generate_totp_code_at_unix_time(&secret, unix_secs)
                .expect("valid base32 secret must produce a code");
            assert_eq!(
                code, expected,
                "generate_totp_code_at_unix_time at t={unix_secs} must be exactly {expected}"
            );
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_rejects_invalid_base32() {
        let secret = SecretString::from("!!! not base32 !!!".to_string());
        match generate_totp_code_at_unix_time(&secret, 59) {
            Err(MintError::TotpGeneration(reason)) => {
                assert!(reason.contains("invalid base32"), "got: {reason}");
            }
            other => panic!("expected TotpGeneration, got: {other:?}"),
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_rejects_too_short_secret() {
        // A well-formed base32 string under 128 bits must be REFUSED as a typed
        // error at builder validation — never a panic on the mint path.
        let secret = SecretString::from("MFRGGZDF".to_string());
        match generate_totp_code_at_unix_time(&secret, 59) {
            Err(MintError::TotpGeneration(reason)) => {
                assert!(
                    reason.contains("TOTP initialization failed"),
                    "a short secret must fail at builder validation, got: {reason}"
                );
            }
            other => panic!("expected TotpGeneration, got: {other:?}"),
        }
    }

    #[test]
    fn test_auth_base_url_has_no_in_code_default() {
        // The house rule bans hardcoded URLs in production source, and
        // terraform owns this value. Asserted by NAME so a future session
        // cannot quietly reintroduce a literal default.
        assert_eq!(DHAN_AUTH_BASE_URL_ENV, "DHAN_AUTH_BASE_URL");
        let source = include_str!("dhan_token_minter.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(
            !production.contains("//auth.dhan.co"),
            "production code must not hardcode the Dhan auth host — terraform \
             injects DHAN_AUTH_BASE_URL"
        );
    }

    #[test]
    fn test_mint_error_messages_are_operator_actionable() {
        // Each variant must say what failed in words an operator can act on.
        assert!(
            MintError::DhanError("Invalid Pin".to_string())
                .to_string()
                .contains("Invalid Pin")
        );
        assert!(
            MintError::Publish("denied".to_string())
                .to_string()
                .contains("NOT published")
        );
        assert!(
            MintError::MalformedToken("bad".to_string())
                .to_string()
                .contains("refusing to publish")
        );
    }

    #[test]
    fn test_no_error_variant_echoes_a_secret_bearing_url() {
        // Every message an operator sees must be free of query strings, which
        // is where the PIN and TOTP travel.
        for error in [
            MintError::Transport("timed out".to_string()),
            MintError::HttpStatus {
                status: 401,
                body: "unauthorized".to_string(),
            },
            MintError::DhanError("Invalid Pin".to_string()),
        ] {
            let rendered = error.to_string();
            assert!(!rendered.contains("pin="), "leaked a PIN: {rendered}");
            assert!(!rendered.contains("totp="), "leaked a TOTP: {rendered}");
        }
    }
    // -----------------------------------------------------------------------
    // Env-dependent resolvers.
    //
    // `std::env::set_var` is process-global, so these serialize behind a shared
    // mutex and restore the prior value on drop — the house pattern from
    // `crates/api/tests/tv_api_token_prod_guard.rs`, added there after parallel
    // test threads flipped an asserted branch.
    // -----------------------------------------------------------------------

    // One crate-wide lock: the SDK loopback tests in other modules set the
    // same AWS_* variables.
    use crate::test_support::ENV_LOCK;

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = std::env::var(key).ok();
            match value {
                // SAFETY: serialized by ENV_LOCK, restored on drop.
                Some(v) => unsafe { std::env::set_var(key, v) },
                None => unsafe { std::env::remove_var(key) },
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn test_resolve_auth_base_url_reads_the_injected_value() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, Some("  https://stub.test  "));
        assert_eq!(
            resolve_auth_base_url().expect("a set value must resolve"),
            "https://stub.test",
            "surrounding whitespace must be trimmed"
        );
    }

    #[test]
    fn test_resolve_auth_base_url_refuses_to_guess_when_unset() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, None);
        assert!(
            matches!(resolve_auth_base_url(), Err(MintError::Configuration(_))),
            "an unset host must FAIL, never fall back to a guessed default"
        );
    }

    #[test]
    fn test_resolve_auth_base_url_treats_empty_as_unset() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, Some("   "));
        assert!(matches!(
            resolve_auth_base_url(),
            Err(MintError::Configuration(_))
        ));
    }

    #[test]
    fn test_resolve_environment_reads_the_injected_value() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set("TV_ENVIRONMENT", Some("prod"));
        assert_eq!(resolve_environment(), "prod");
    }

    #[test]
    fn test_resolve_environment_defaults_to_prod_when_unset() {
        // Unlike the auth host, defaulting here is safe and deliberate: prod is
        // the only environment that exists (2026-06-30 single-env consolidation).
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set("TV_ENVIRONMENT", None);
        assert_eq!(resolve_environment(), "prod");
    }

    #[test]
    fn test_resolve_ssm_service_reads_the_env_var_through_the_allowlist() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        {
            let _guard = EnvGuard::set(SSM_SERVICE_ENV, None);
            assert_eq!(resolve_ssm_service(), Ok(SSM_DHAN_SERVICE));
        }
        {
            let _guard = EnvGuard::set(SSM_SERVICE_ENV, Some("dhan-depth"));
            assert_eq!(resolve_ssm_service(), Ok(SSM_DHAN_DEPTH_SERVICE));
        }
        {
            let _guard = EnvGuard::set(SSM_SERVICE_ENV, Some("groww"));
            assert_eq!(
                resolve_ssm_service().map_err(|err| err.stage()),
                Err("configuration")
            );
        }
    }

    #[test]
    fn test_build_http_client_succeeds_and_is_bounded() {
        assert!(
            build_http_client().is_ok(),
            "the HTTP client must construct — a failure here means no mint is \
             possible at all"
        );
        assert_eq!(
            MINT_TIMEOUT_SECS, 20,
            "the mint must stay bounded well inside the Lambda's 60s timeout"
        );
    }

    #[test]
    fn test_stage_labels_are_stable_and_distinct() {
        // These labels are what log filters and future alarms key on, so they
        // are part of the operator contract, not an implementation detail.
        let labelled = [
            (MintError::Configuration(String::new()), "configuration"),
            (MintError::CredentialRead(String::new()), "credential_read"),
            (MintError::TotpGeneration(String::new()), "totp"),
            (MintError::Transport(String::new()), "transport"),
            (
                MintError::HttpStatus {
                    status: 500,
                    body: String::new(),
                },
                "http_status",
            ),
            (MintError::DhanError(String::new()), "dhan_rejected"),
            (MintError::NoToken(String::new()), "no_token"),
            (MintError::MalformedToken(String::new()), "malformed_token"),
            (MintError::Publish(String::new()), "publish"),
        ];
        for (error, expected) in &labelled {
            assert_eq!(error.stage(), *expected);
        }
        let mut seen: Vec<&str> = labelled.iter().map(|(_, label)| *label).collect();
        seen.sort_unstable();
        let before = seen.len();
        seen.dedup();
        assert_eq!(before, seen.len(), "stage labels must be distinct");
    }

    // -----------------------------------------------------------------------
    // Orchestration tests — fake seams, real flow.
    //
    // These exist because the module's safety properties live in the ORDER of
    // the steps, not in any single step: a bad mint must never reach the write,
    // a credential failure must never reach the mint, and a write failure must
    // be loud and name its path. Reading the code is not proof; these are.
    // -----------------------------------------------------------------------

    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeStore {
        /// path -> Some(value) to succeed, None to fail that read.
        reads: HashMap<String, Option<String>>,
        /// Every write that actually happened, in order.
        writes: Mutex<Vec<(String, String)>>,
        /// When true, every write fails.
        write_fails: bool,
    }

    impl FakeStore {
        fn healthy(env: &str) -> Self {
            Self::healthy_for(env, SSM_DHAN_SERVICE)
        }

        fn healthy_for(env: &str, service: &str) -> Self {
            let mut reads = HashMap::new();
            reads.insert(
                build_ssm_path(env, service, DHAN_CLIENT_ID_SECRET),
                Some("1106656882".to_string()),
            );
            reads.insert(
                build_ssm_path(env, service, DHAN_CLIENT_SECRET_SECRET),
                Some("123456".to_string()),
            );
            reads.insert(
                build_ssm_path(env, service, DHAN_TOTP_SECRET),
                Some("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string()),
            );
            Self {
                reads,
                writes: Mutex::new(Vec::new()),
                write_fails: false,
            }
        }

        fn writes(&self) -> Vec<(String, String)> {
            self.writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl SecretStore for FakeStore {
        async fn read(&self, path: String) -> Result<SecretString, MintError> {
            match self.reads.get(&path) {
                Some(Some(value)) => Ok(SecretString::from(value.clone())),
                Some(None) => Err(MintError::CredentialRead(format!("{path}: value is empty"))),
                None => Err(MintError::CredentialRead(format!(
                    "{path}: parameter has no value"
                ))),
            }
        }

        async fn write_secure(&self, path: String, value: SecretString) -> Result<(), MintError> {
            if self.write_fails {
                return Err(MintError::Publish(format!("{path}: AccessDenied")));
            }
            self.writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((path, value.expose_secret().to_string()));
            Ok(())
        }
    }

    struct FakeMinter(Result<String, MintError>);

    impl TokenMinter for FakeMinter {
        async fn mint(&self, _credentials: &DhanCredentials) -> Result<SecretString, MintError> {
            match &self.0 {
                Ok(token) => Ok(SecretString::from(token.clone())),
                Err(err) => Err(err.clone()),
            }
        }
    }

    /// A minter that PANICS if reached — proves an earlier stage gated it.
    struct NeverMinter;

    impl TokenMinter for NeverMinter {
        async fn mint(&self, _credentials: &DhanCredentials) -> Result<SecretString, MintError> {
            panic!("the mint must never run when a credential read failed");
        }
    }

    #[tokio::test]
    async fn orchestration_happy_path_writes_the_token_to_the_expected_path() {
        let store = FakeStore::healthy("prod");
        let jwt = sample_jwt();
        let minter = FakeMinter(Ok(jwt.clone()));

        let path = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("the healthy flow must publish");

        assert_eq!(path, "/tickvault/prod/dhan/access-token");
        assert_eq!(
            store.writes(),
            vec![("/tickvault/prod/dhan/access-token".to_string(), jwt)],
            "exactly one write, of the minted token, to the access-token path"
        );
    }

    #[tokio::test]
    async fn test_run_mint_and_publish_with_trims_valid_jwt_and_rejects_non_jwt() {
        let store = FakeStore::healthy("prod");
        let jwt = sample_jwt();
        let minter = FakeMinter(Ok(format!("  {jwt}\n")));
        let path = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("trimmed JWT must publish");
        assert_eq!(path, "/tickvault/prod/dhan/access-token");
        assert_eq!(store.writes(), vec![(path, jwt)]);

        let bad_store = FakeStore::healthy("prod");
        let bad_minter = FakeMinter(Ok("not-a-jwt".to_string()));
        assert!(
            run_mint_and_publish_with(&bad_store, &bad_minter, "prod", SSM_DHAN_SERVICE)
                .await
                .is_err()
        );
        assert!(bad_store.writes().is_empty());
    }

    #[tokio::test]
    async fn orchestration_writes_to_the_env_it_was_given_never_a_hardcoded_prod() {
        let store = FakeStore::healthy("staging");
        let minter = FakeMinter(Ok(sample_jwt()));

        let path = run_mint_and_publish_with(&store, &minter, "staging", SSM_DHAN_SERVICE)
            .await
            .expect("the staging flow must publish");

        assert_eq!(path, "/tickvault/staging/dhan/access-token");
    }

    #[tokio::test]
    async fn orchestration_never_writes_a_groww_parameter() {
        // The secret NAME is identical for both brokers (`access-token`); only
        // the service segment keeps this Lambda off Groww's parameter, and a
        // write there would 401 every Groww REST leg.
        let store = FakeStore::healthy("prod");
        let minter = FakeMinter(Ok(sample_jwt()));

        run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("the healthy flow must publish");

        for (path, _) in store.writes() {
            assert!(
                !path.contains("/groww/"),
                "the minter must never write a Groww parameter; it wrote {path}"
            );
            assert!(path.contains("/dhan/"), "expected a Dhan path, got {path}");
        }
    }

    #[tokio::test]
    async fn orchestration_a_non_jwt_mint_is_refused_before_the_write() {
        // The module's headline safety property: an error body reaching the
        // publish step must NOT replace a working token.
        let store = FakeStore::healthy("prod");
        let minter = FakeMinter(Ok("{\"status\":\"error\"}".to_string()));

        let err = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("a non-JWT value must be refused");

        assert_eq!(err.stage(), "malformed_token");
        assert!(
            store.writes().is_empty(),
            "NOTHING may be written when the minted value is malformed"
        );
    }

    #[tokio::test]
    async fn orchestration_an_empty_mint_is_refused_before_the_write() {
        let store = FakeStore::healthy("prod");
        let minter = FakeMinter(Ok(String::new()));

        let err = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("an empty value must be refused");

        assert_eq!(err.stage(), "malformed_token");
        assert!(
            store.writes().is_empty(),
            "an empty token must never be written"
        );
    }

    #[tokio::test]
    async fn orchestration_a_mint_failure_never_reaches_the_write() {
        let store = FakeStore::healthy("prod");
        let minter = FakeMinter(Err(MintError::DhanError("wrong TOTP".to_string())));

        let err = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("a rejected mint must fail the job");

        assert_eq!(err.stage(), "dhan_rejected");
        assert!(
            store.writes().is_empty(),
            "a failed mint must leave the parameter untouched"
        );
    }

    #[tokio::test]
    async fn orchestration_a_missing_credential_never_reaches_the_mint_or_the_write() {
        let mut store = FakeStore::healthy("prod");
        store.reads.insert(
            build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_TOTP_SECRET),
            None,
        );

        let err = run_mint_and_publish_with(&store, &NeverMinter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("a missing credential must fail the job");

        assert_eq!(err.stage(), "credential_read");
        assert!(store.writes().is_empty());
    }

    #[tokio::test]
    async fn orchestration_a_publish_failure_is_loud_and_names_the_path() {
        let mut store = FakeStore::healthy("prod");
        store.write_fails = true;
        let minter = FakeMinter(Ok(sample_jwt()));

        let err = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("a failed write must fail the job");

        assert_eq!(err.stage(), "publish");
        assert!(
            err.to_string()
                .contains("/tickvault/prod/dhan/access-token"),
            "the operator needs the path in the message; got: {err}"
        );
        // The message must also say the parameter is now stale — the mint
        // already invalidated the old token, so a failed write is not benign.
        assert!(err.to_string().contains("stale"), "got: {err}");
    }

    #[tokio::test]
    async fn orchestration_never_leaks_the_token_value_into_an_error() {
        let mut store = FakeStore::healthy("prod");
        store.write_fails = true;
        let jwt = sample_jwt();
        let minter = FakeMinter(Ok(jwt.clone()));

        let err = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect_err("a failed write must fail the job");

        assert!(
            !err.to_string().contains(&jwt),
            "the token value must never appear in an error message"
        );
    }

    #[tokio::test]
    async fn fetch_credentials_from_reads_exactly_the_three_dhan_paths() {
        let store = FakeStore::healthy("prod");
        let creds = fetch_credentials_from(&store, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("the healthy reads must succeed");

        assert_eq!(creds.client_id.expose_secret(), "1106656882");
        assert_eq!(creds.pin.expose_secret(), "123456");
        assert_eq!(
            creds.totp_secret.expose_secret(),
            "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP"
        );
    }

    #[tokio::test]
    async fn fetch_credentials_from_fails_on_an_empty_value_rather_than_minting_blank() {
        let mut store = FakeStore::healthy("prod");
        store.reads.insert(
            build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_CLIENT_SECRET_SECRET),
            None,
        );

        // Deliberately NOT `expect_err` — that needs `Debug` on the Ok side, and
        // DhanCredentials must never gain a Debug impl it does not need.
        let stage = match fetch_credentials_from(&store, "prod", SSM_DHAN_SERVICE).await {
            Ok(_) => panic!("an empty PIN must fail rather than mint blank"),
            Err(err) => err.stage(),
        };
        assert_eq!(stage, "credential_read");
    }

    #[tokio::test]
    async fn publish_token_to_targets_the_access_token_path() {
        let store = FakeStore::healthy("prod");
        let token = SecretString::from(sample_jwt());
        let path = publish_token_to(&store, "prod", SSM_DHAN_SERVICE, &token)
            .await
            .expect("the write must succeed");
        assert_eq!(path, "/tickvault/prod/dhan/access-token");
        assert_eq!(store.writes().len(), 1);
    }

    // -----------------------------------------------------------------------
    // One minter per account (§10.9): the service segment is chosen by
    // SSM_SERVICE from a closed list of two, and a depth-account run reads and
    // writes ONLY the dhan-depth segment.
    // -----------------------------------------------------------------------

    #[test]
    fn parse_ssm_service_defaults_to_the_primary_account_when_unset_or_blank() {
        assert_eq!(parse_ssm_service(None), Ok(SSM_DHAN_SERVICE));
        assert_eq!(parse_ssm_service(Some("")), Ok(SSM_DHAN_SERVICE));
        assert_eq!(parse_ssm_service(Some("   ")), Ok(SSM_DHAN_SERVICE));
    }

    #[test]
    fn parse_ssm_service_accepts_exactly_the_two_account_segments() {
        assert_eq!(parse_ssm_service(Some("dhan")), Ok(SSM_DHAN_SERVICE));
        assert_eq!(
            parse_ssm_service(Some("dhan-depth")),
            Ok(SSM_DHAN_DEPTH_SERVICE)
        );
        assert_eq!(
            parse_ssm_service(Some(" dhan-depth ")),
            Ok(SSM_DHAN_DEPTH_SERVICE)
        );
    }

    #[test]
    fn parse_ssm_service_refuses_anything_outside_the_allowlist() {
        for bad in [
            "groww",
            "dhan/",
            "dhan-depth-2",
            "DHAN",
            "*",
            "dhan/*",
            "api",
        ] {
            let err = parse_ssm_service(Some(bad))
                .expect_err("an unknown service segment must fail the mint");
            assert_eq!(err.stage(), "configuration", "value {bad:?}");
        }
    }

    #[test]
    fn the_two_account_segments_never_share_a_parameter_path() {
        for secret in [
            DHAN_CLIENT_ID_SECRET,
            DHAN_CLIENT_SECRET_SECRET,
            DHAN_TOTP_SECRET,
            DHAN_ACCESS_TOKEN_SECRET,
        ] {
            let primary = build_ssm_path("prod", SSM_DHAN_SERVICE, secret);
            let depth = build_ssm_path("prod", SSM_DHAN_DEPTH_SERVICE, secret);
            assert_ne!(primary, depth);
            // A prefix match would let a `/dhan/*`-style grant reach the other
            // account; the segment boundary must separate them.
            assert!(!depth.starts_with(&format!("/tickvault/prod/{SSM_DHAN_SERVICE}/")));
        }
    }

    #[tokio::test]
    async fn a_depth_account_run_reads_and_writes_only_the_depth_segment() {
        let store = FakeStore::healthy_for("prod", SSM_DHAN_DEPTH_SERVICE);
        let minter = FakeMinter(Ok(sample_jwt()));

        let path = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_DEPTH_SERVICE)
            .await
            .expect("the depth-account mint must succeed");

        assert_eq!(path, "/tickvault/prod/dhan-depth/access-token");
        let writes = store.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "/tickvault/prod/dhan-depth/access-token");
    }

    #[tokio::test]
    async fn a_depth_account_run_never_falls_back_to_the_primary_credentials() {
        // The store holds ONLY the primary account's credentials. A depth run
        // must fail at the read, never mint with the primary account's secrets.
        let store = FakeStore::healthy("prod");
        let err = run_mint_and_publish_with(&store, &NeverMinter, "prod", SSM_DHAN_DEPTH_SERVICE)
            .await
            .expect_err("missing depth credentials must fail the job");
        assert_eq!(err.stage(), "credential_read");
        assert!(store.writes().is_empty());
    }

    // -----------------------------------------------------------------------
    // mint_token against a real local HTTP server.
    //
    // Follows the house idiom already used by crates/api/src/handlers/stats.rs:
    // a one-shot TcpListener on a random loopback port. No new dependency, and
    // it exercises the REAL reqwest path — query construction, status
    // classification, body reading — rather than a mock of it.
    // -----------------------------------------------------------------------

    /// Starts a loopback HTTP server that answers ONE connection per entry of
    /// `responses`, in order, capturing each request. Returns
    /// (base_url, captured_requests). A caller that connects more times than
    /// there are responses gets a refused connection — which is what proves a
    /// retry did NOT happen.
    async fn start_mint_server_sequence(
        responses: &'static [(&'static str, &'static str)],
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind must succeed");
        let port = listener
            .local_addr()
            .expect("local_addr must be readable")
            .port();
        let base_url = format!("http://127.0.0.1:{port}");
        let captured = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&captured);

        tokio::spawn(async move {
            for (status_line, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let read = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                    .await
                    .unwrap_or(0);
                if let Ok(mut guard) = sink.lock() {
                    guard.push(String::from_utf8_lossy(&buf[..read]).to_string());
                }
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        (base_url, captured)
    }

    /// One-shot variant: a single response, then the listener closes.
    async fn start_mint_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let responses: &'static [(&'static str, &'static str)] =
            Box::leak(vec![(status_line, body)].into_boxed_slice());
        start_mint_server_sequence(responses).await
    }

    /// The boxed future a recording sleeper hands back — named so the tuple
    /// below stays readable (clippy::type_complexity).
    type RecordedSleep = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    /// A sleeper that records what it was asked and returns at once.
    fn recording_sleeper() -> (
        impl Fn(u64) -> RecordedSleep,
        std::sync::Arc<Mutex<Vec<u64>>>,
    ) {
        let sleeps = std::sync::Arc::new(Mutex::new(Vec::<u64>::new()));
        let recorder = std::sync::Arc::clone(&sleeps);
        let sleeper = move |secs: u64| {
            let recorder = std::sync::Arc::clone(&recorder);
            Box::pin(async move {
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(secs);
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        };
        (sleeper, sleeps)
    }

    fn test_credentials() -> DhanCredentials {
        DhanCredentials {
            client_id: SecretString::from("1106656882".to_string()),
            pin: SecretString::from("123456".to_string()),
            totp_secret: SecretString::from("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string()),
        }
    }

    #[tokio::test]
    async fn mint_token_sends_all_three_credentials_as_query_params_to_the_right_path() {
        let jwt = sample_jwt();
        let body: &'static str = Box::leak(
            format!("{{\"accessToken\":\"{jwt}\",\"dhanClientId\":\"1106656882\"}}")
                .into_boxed_str(),
        );
        let (base, captured) = start_mint_server("200 OK", body).await;
        let http = build_http_client().expect("client must build");

        let token = mint_token(&http, &base, &test_credentials())
            .await
            .expect("a 200 with a JWT must mint");

        assert_eq!(token.expose_secret(), jwt);

        let request = captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first()
            .cloned()
            .unwrap_or_default();
        assert!(
            request.starts_with("POST /app/generateAccessToken?"),
            "must POST the documented path; got: {}",
            request.lines().next().unwrap_or_default()
        );
        assert!(
            request.contains("dhanClientId=1106656882"),
            "got: {request}"
        );
        assert!(request.contains("pin=123456"), "got: {request}");
        assert!(request.contains("totp="), "the TOTP code must be sent");
    }

    #[tokio::test]
    async fn mint_token_maps_a_non_2xx_to_http_status_with_a_captured_body() {
        let (base, _) = start_mint_server("503 Service Unavailable", "upstream down").await;
        let http = build_http_client().expect("client must build");

        let err = mint_token(&http, &base, &test_credentials())
            .await
            .expect_err("a 503 must fail");

        assert_eq!(err.stage(), "http_status");
        match err {
            MintError::HttpStatus { status, body } => {
                assert_eq!(status, 503);
                assert_eq!(body, "upstream down");
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mint_token_maps_a_repeated_totp_rejection_to_dhan_rejected() {
        // Dhan answers 200 with an error envelope for a wrong TOTP. Since
        // 2026-09-10 the FIRST such answer is retried once with the next
        // step's code; a SECOND one is final and keeps the `dhan_rejected`
        // stage so the operator alarm still fires on a genuinely wrong secret.
        const TOTP_REJECTED: &str = "{\"status\":\"error\",\"message\":\"Invalid TOTP\"}";
        let (base, served) =
            start_mint_server_sequence(&[("200 OK", TOTP_REJECTED), ("200 OK", TOTP_REJECTED)])
                .await;
        let http = build_http_client().expect("client must build");
        let (sleeper, sleeps) = recording_sleeper();

        let err = mint_token_with_sleeper(&http, &base, &test_credentials(), sleeper)
            .await
            .expect_err("two rejections must fail even at HTTP 200");

        assert_eq!(err.stage(), "dhan_rejected");
        assert!(err.to_string().contains("Invalid TOTP"), "got: {err}");
        assert_eq!(
            served
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            usize::from(MAX_TOTP_ATTEMPTS),
            "exactly MAX_TOTP_ATTEMPTS mints, never a loop"
        );
        let waited = sleeps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            waited.iter().any(|s| (1..=30).contains(s)),
            "the retry must wait for the NEXT TOTP step, got sleeps {waited:?}"
        );
    }

    #[tokio::test]
    async fn mint_token_retries_once_with_the_next_step_after_a_totp_rejection() {
        // The 2026-09-04 / 2026-09-10 shape: first attempt rejected on TOTP,
        // the next step's code accepted. Before 2026-09-10 this paged the
        // Lambda Errors alarm and left the shared token stale for a minute.
        let jwt = sample_jwt();
        let ok_body: &'static str = Box::leak(
            format!("{{\"accessToken\":\"{jwt}\",\"dhanClientId\":\"1106656882\"}}")
                .into_boxed_str(),
        );
        let (base, served) = start_mint_server_sequence(Box::leak(
            vec![
                (
                    "200 OK",
                    "{\"status\":\"error\",\"message\":\"Invalid TOTP\"}",
                ),
                ("200 OK", ok_body),
            ]
            .into_boxed_slice(),
        ))
        .await;
        let http = build_http_client().expect("client must build");
        let (sleeper, sleeps) = recording_sleeper();

        let token = mint_token_with_sleeper(&http, &base, &test_credentials(), sleeper)
            .await
            .expect("the retry must succeed on the second response");

        assert_eq!(token.expose_secret(), jwt);
        assert_eq!(
            served
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            2
        );
        let waited = sleeps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            waited.iter().any(|s| (1..=30).contains(s)),
            "a retry without waiting for the next step would resend the code Dhan \
             just rejected; got sleeps {waited:?}"
        );
    }

    #[tokio::test]
    async fn mint_token_does_not_retry_a_pin_rejection() {
        // A one-shot server: if the code retried, the second connection would
        // be refused and the stage would read `transport`, not `dhan_rejected`.
        let (base, served) = start_mint_server(
            "200 OK",
            "{\"status\":\"error\",\"message\":\"Invalid PIN\"}",
        )
        .await;
        let http = build_http_client().expect("client must build");
        let (sleeper, _) = recording_sleeper();

        let err = mint_token_with_sleeper(&http, &base, &test_credentials(), sleeper)
            .await
            .expect_err("a PIN rejection must fail");

        assert_eq!(err.stage(), "dhan_rejected", "got: {err}");
        assert!(err.to_string().contains("Invalid PIN"), "got: {err}");
        assert_eq!(
            served
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "a second identical PIN is a second failed login and cannot succeed"
        );
    }

    /// A TOTP rejection delivered as a **non-2xx** must retry too.
    ///
    /// Dhan is documented to answer credential problems as 200-with-error, and
    /// the retry originally matched that envelope alone. The status code the
    /// 2026-09-04 / 2026-09-10 rejections actually carried is not recorded in
    /// this tree, so a 4xx would have left the fix unreachable on the very
    /// incident it was written for.
    #[tokio::test]
    async fn mint_token_retries_a_totp_rejection_carried_by_a_non_2xx_status() {
        // One-shot server: the retry is REFUSED at the socket, so reaching
        // `transport` proves a SECOND attempt was made. A no-retry build stops
        // at the first response and reports `http_status`.
        let (base, served) = start_mint_server(
            "401 Unauthorized",
            "{\"status\":\"error\",\"message\":\"Invalid TOTP\"}",
        )
        .await;
        let http = build_http_client().expect("client must build");
        let (sleeper, waits) = recording_sleeper();

        let err = mint_token_with_sleeper(&http, &base, &test_credentials(), sleeper)
            .await
            .expect_err("a one-shot server cannot serve the retry");

        assert_eq!(
            err.stage(),
            "transport",
            "the second attempt must have been made and refused; got: {err}"
        );
        assert_eq!(
            served
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "the one-shot server served the first attempt only"
        );
        let waited = waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // NO COUNT IS ASSERTED, and that is deliberate: a count here would
        // pin an artefact of the fake sleeper rather than a product property.
        // The recording sleeper returns AT ONCE and never advances the clock,
        // so both freshness reads see the same second and fire together or
        // not at all — the reachable counts are 1 and 3, never 2. In
        // PRODUCTION the sleeps are real, the step boundary is crossed, and
        // the second freshness read returns 0, so the true count is 2. An
        // `== 2` assertion therefore encoded the production shape and failed
        // whenever the wall clock started with more than `MIN_CODE_LIFE_SECS`
        // of code life; relaxing it to `2 || 3` still failed the other ~63%
        // of the step (measured over 250 isolated runs of the compiled
        // binary). The two assertions ABOVE are what actually prove the
        // retry: `stage() == "transport"` says a second attempt reached the
        // socket, and `served.len() == 1` says the one-shot server answered
        // only the first. What is left to check here is the timeout budget.
        assert!(
            !waited.is_empty(),
            "the rejection path always waits for the next TOTP step before \
             the second attempt: {waited:?}"
        );
        assert!(
            waited.iter().all(|secs| *secs <= TOTP_STEP_SECS),
            "no single wait may exceed one TOTP step, or the 82 s worst case \
             behind the 120 s Lambda timeout stops holding: {waited:?}"
        );
    }

    /// A non-2xx that is NOT a TOTP problem still must not burn a second login.
    #[tokio::test]
    async fn mint_token_does_not_retry_a_non_totp_http_error() {
        let (base, served) = start_mint_server(
            "401 Unauthorized",
            "{\"status\":\"error\",\"message\":\"Invalid client id\"}",
        )
        .await;
        let http = build_http_client().expect("client must build");
        let (sleeper, _) = recording_sleeper();

        let err = mint_token_with_sleeper(&http, &base, &test_credentials(), sleeper)
            .await
            .expect_err("a client-id rejection must fail");

        assert_eq!(err.stage(), "http_status", "got: {err}");
        assert_eq!(
            served
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "a wrong client id cannot be fixed by the next TOTP step"
        );
    }

    /// The rejection text is read from BOTH envelopes and from nothing else.
    #[test]
    fn totp_rejection_message_reads_either_envelope_and_no_other_variant() {
        assert_eq!(
            totp_rejection_message(&MintError::DhanError("Invalid TOTP".into())),
            Some("Invalid TOTP")
        );
        assert_eq!(
            totp_rejection_message(&MintError::HttpStatus {
                status: 401,
                body: "Invalid TOTP".into(),
            }),
            Some("Invalid TOTP")
        );
        for other in [
            MintError::Transport("dns".into()),
            MintError::TotpGeneration("bad base32".into()),
            MintError::CredentialRead("denied".into()),
            MintError::NoToken("{}".into()),
            MintError::MalformedToken("nope".into()),
            MintError::Configuration("missing".into()),
            MintError::Publish("ssm".into()),
        ] {
            assert_eq!(
                totp_rejection_message(&other),
                None,
                "no TOTP step can fix {other}"
            );
        }
    }

    #[test]
    fn test_is_totp_rejection_matches_dhans_wording_and_nothing_else() {
        assert!(is_totp_rejection("Invalid TOTP"));
        assert!(is_totp_rejection("invalid totp code"));
        assert!(is_totp_rejection("TOTP expired"));
        assert!(!is_totp_rejection("Invalid PIN"));
        assert!(!is_totp_rejection("Invalid client id"));
        assert!(!is_totp_rejection(""));
    }

    #[test]
    fn test_secs_to_sleep_for_next_totp_step_always_crosses_the_boundary() {
        for base in [0u64, 1_700_000_010, 1_756_705_200] {
            for offset in 0..TOTP_STEP_SECS {
                let now = base + offset;
                let wait = secs_to_sleep_for_next_totp_step(now);
                assert!(
                    (1..=TOTP_STEP_SECS).contains(&wait),
                    "now={now} wait={wait}"
                );
                assert_eq!(
                    (now + wait) % TOTP_STEP_SECS,
                    0,
                    "must land on a step boundary"
                );
                assert_ne!(
                    (now + wait) / TOTP_STEP_SECS,
                    now / TOTP_STEP_SECS,
                    "the retry must use a DIFFERENT step's code"
                );
            }
        }
    }

    #[test]
    fn test_max_totp_attempts_is_exactly_one_retry() {
        // One retry heals a clock artefact; a loop would spend login attempts
        // on a wrong secret. Changing this needs the dated record in
        // groww-shared-token-minter-2026-07-02.md §10.8 updated first.
        assert_eq!(MAX_TOTP_ATTEMPTS, 2);
    }

    #[tokio::test]
    async fn mint_token_refuses_a_200_carrying_a_non_jwt_token() {
        let (base, _) = start_mint_server("200 OK", "{\"accessToken\":\"not-a-jwt\"}").await;
        let http = build_http_client().expect("client must build");

        let err = mint_token(&http, &base, &test_credentials())
            .await
            .expect_err("a non-JWT token must be refused");

        assert_eq!(err.stage(), "malformed_token");
    }

    #[tokio::test]
    async fn mint_token_error_for_a_bad_status_never_echoes_the_pin() {
        // The URL carries the PIN in its query string. No error rendering may
        // include it — that is why describe_transport_error exists and why the
        // HttpStatus arm captures only the BODY.
        let (base, _) = start_mint_server("500 Internal Server Error", "boom").await;
        let http = build_http_client().expect("client must build");

        let err = mint_token(&http, &base, &test_credentials())
            .await
            .expect_err("a 500 must fail");

        let rendered = err.to_string();
        assert!(!rendered.contains("123456"), "PIN leaked: {rendered}");
        assert!(!rendered.contains("pin="), "PIN param leaked: {rendered}");
    }

    #[tokio::test]
    async fn mint_token_surfaces_a_transport_failure_without_the_url() {
        // Nothing is listening on this port, so reqwest fails at connect. The
        // error must be classified by KIND, never rendered with its URL.
        let http = build_http_client().expect("client must build");

        let err = mint_token(&http, "http://127.0.0.1:1", &test_credentials())
            .await
            .expect_err("a closed port must fail");

        assert_eq!(err.stage(), "transport");
        let rendered = err.to_string();
        assert!(!rendered.contains("127.0.0.1"), "URL leaked: {rendered}");
        assert!(!rendered.contains("123456"), "PIN leaked: {rendered}");
    }

    #[tokio::test]
    async fn run_mint_and_publish_end_to_end_over_real_http_and_a_fake_store() {
        // The FULL flow with only the SSM boundary faked: real HTTP mint, real
        // gate, real path construction.
        let jwt = sample_jwt();
        let body: &'static str =
            Box::leak(format!("{{\"accessToken\":\"{jwt}\"}}").into_boxed_str());
        let (base, _) = start_mint_server("200 OK", body).await;
        let http = build_http_client().expect("client must build");
        let store = FakeStore::healthy("prod");
        let minter = DhanHttpMinter::new(&http, &base);

        let path = run_mint_and_publish_with(&store, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("the end-to-end flow must publish");

        assert_eq!(path, "/tickvault/prod/dhan/access-token");
        assert_eq!(
            store.writes(),
            vec![("/tickvault/prod/dhan/access-token".to_string(), jwt)]
        );
    }

    // ---- TOTP freshness (the 2026-08-17/18 "Invalid TOTP" regression) ----

    #[test]
    fn test_secs_to_sleep_for_fresh_totp_is_zero_when_the_code_has_plenty_of_life() {
        // t % 30 == 0 -> a brand-new code with the full 30s ahead of it.
        assert_eq!(secs_to_sleep_for_fresh_totp(1_787_011_200), 0);
        // 17s left is still comfortably above the 12s floor.
        assert_eq!(secs_to_sleep_for_fresh_totp(1_787_011_213), 0);
    }

    #[test]
    fn test_secs_to_sleep_for_fresh_totp_crosses_into_the_next_step_when_stale() {
        // THE production case. EventBridge lands this Lambda at ~:29.5 of the
        // step, leaving ~0.5s of code life — which is exactly what failed on
        // 2026-08-17 and 2026-08-18.
        let t = 1_787_011_200 + 29; // 1s of life left
        assert_eq!(
            secs_to_sleep_for_fresh_totp(t),
            1,
            "a code with 1s left must be skipped, not spent"
        );
        let t = 1_787_011_200 + 20; // 10s left, still under the 12s floor
        assert_eq!(secs_to_sleep_for_fresh_totp(t), 10);
    }

    #[test]
    fn test_secs_to_sleep_for_fresh_totp_boundary_is_exactly_the_min_life_floor() {
        // Exactly MIN_CODE_LIFE_SECS remaining must NOT sleep (the `<`
        // comparison), and one second less must.
        let base = 1_787_011_200;
        let at_floor = base + (TOTP_STEP_SECS - MIN_CODE_LIFE_SECS);
        assert_eq!(secs_to_sleep_for_fresh_totp(at_floor), 0);
        assert_eq!(
            secs_to_sleep_for_fresh_totp(at_floor + 1),
            MIN_CODE_LIFE_SECS - 1
        );
    }

    #[test]
    fn test_secs_to_sleep_for_fresh_totp_never_exceeds_the_min_life_floor() {
        // Bounds the added Lambda latency: whatever the clock says, we can
        // never sleep longer than the floor, so the mint stays well inside the
        // function timeout.
        for offset in 0..600u64 {
            let sleep = secs_to_sleep_for_fresh_totp(1_787_011_200 + offset);
            assert!(
                sleep < MIN_CODE_LIFE_SECS,
                "offset {offset} produced a {sleep}s sleep, above the {MIN_CODE_LIFE_SECS}s floor"
            );
        }
    }

    #[test]
    fn test_secs_to_sleep_for_fresh_totp_lands_on_a_step_boundary() {
        // After sleeping, the resulting instant must start a fresh step — that
        // is the whole point: a full 30s of life, not a partial top-up.
        for offset in 0..600u64 {
            let t = 1_787_011_200 + offset;
            let after = t + secs_to_sleep_for_fresh_totp(t);
            let life_left = TOTP_STEP_SECS - (after % TOTP_STEP_SECS);
            assert!(
                life_left >= MIN_CODE_LIFE_SECS,
                "t={t} left only {life_left}s of code life after the wait"
            );
        }
    }

    // -----------------------------------------------------------------------
    // The live-AWS and live-HTTP shells, driven through the REAL SDK and the
    // REAL reqwest client against loopback servers (crate::test_support).
    // These cover the adapters every fake-driven test above stands in for:
    // `SsmSecretStore`, `run_mint_and_publish`, `handle`, and the transport
    // classifier — and they check, on the wire, that no secret travels
    // anywhere it should not.
    // -----------------------------------------------------------------------
    mod sdk_loopback {
        use super::*;
        use crate::test_support::{
            LoopbackResponse, aws_env_guards, json_error, loopback_sdk_config, recorded,
            start_loopback_aws,
        };

        const PIN: &str = "918273";
        const FAKE_DHAN_ACCOUNT: &str = "loopback-account";
        const TOTP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

        fn get_parameter_reply(value: &str) -> LoopbackResponse {
            LoopbackResponse::json(
                200,
                format!(
                    r#"{{"Parameter":{{"Name":"/x","Type":"SecureString","Value":"{value}","Version":1}}}}"#
                ),
            )
        }

        /// An SSM endpoint holding the three Dhan credentials and accepting
        /// one `PutParameter`.
        fn credential_ssm(req: &crate::test_support::LoopbackRequest) -> LoopbackResponse {
            if req.target.ends_with("PutParameter") {
                return LoopbackResponse::json(200, r#"{"Version":2,"Tier":"Standard"}"#);
            }
            if req.body.contains("/client-id") {
                get_parameter_reply(FAKE_DHAN_ACCOUNT)
            } else if req.body.contains("/client-secret") {
                get_parameter_reply(PIN)
            } else if req.body.contains("/totp-secret") {
                get_parameter_reply(TOTP_SECRET)
            } else {
                json_error("ParameterNotFound", "no such parameter")
            }
        }

        async fn ssm_client(endpoint: &str) -> SsmClient {
            aws_sdk_ssm::Client::new(&loopback_sdk_config(endpoint).await)
        }

        #[test]
        fn test_mint_error_display_names_every_stage() {
            let cases = [
                (MintError::Configuration("x".into()), "misconfigured: x"),
                (
                    MintError::CredentialRead("x".into()),
                    "could not read Dhan credentials from SSM: x",
                ),
                (
                    MintError::TotpGeneration("x".into()),
                    "TOTP generation failed: x",
                ),
                (
                    MintError::Transport("x".into()),
                    "generateAccessToken request failed: x",
                ),
                (
                    MintError::HttpStatus {
                        status: 503,
                        body: "x".into(),
                    },
                    "generateAccessToken HTTP 503: x",
                ),
                (
                    MintError::DhanError("x".into()),
                    "Dhan rejected the mint: x",
                ),
                (
                    MintError::NoToken("x".into()),
                    "mint response carried no accessToken: x",
                ),
                (
                    MintError::MalformedToken("x".into()),
                    "refusing to publish a malformed token: x",
                ),
            ];
            for (err, expected) in cases {
                assert_eq!(err.to_string(), expected, "stage {}", err.stage());
            }
            assert!(MintError::Publish("x".into()).to_string().contains('x'));
        }

        #[tokio::test]
        async fn test_ssm_secret_store_reads_a_secure_parameter_with_decryption() {
            let (endpoint, requests) = start_loopback_aws(|_| get_parameter_reply(PIN)).await;
            let client = ssm_client(&endpoint).await;
            let store = SsmSecretStore::new(&client);
            let value = store
                .read("/tickvault/prod/dhan/client-secret".to_string())
                .await
                .expect("a present value must read");
            assert_eq!(value.expose_secret(), PIN);
            let seen = recorded(&requests);
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].target, "AmazonSSM.GetParameter");
            assert!(seen[0].body.contains("\"WithDecryption\":true"));
            assert!(seen[0].body.contains("/tickvault/prod/dhan/client-secret"));
        }

        #[tokio::test]
        async fn test_ssm_secret_store_refuses_a_blank_value() {
            let (endpoint, _) = start_loopback_aws(|_| get_parameter_reply("   ")).await;
            let client = ssm_client(&endpoint).await;
            let err = SsmSecretStore::new(&client)
                .read("/p".to_string())
                .await
                .expect_err("a blank value must be refused");
            assert_eq!(err, MintError::CredentialRead("/p: value is empty".into()));
        }

        #[tokio::test]
        async fn test_ssm_secret_store_refuses_a_parameter_with_no_value() {
            let (endpoint, _) = start_loopback_aws(|_| {
                LoopbackResponse::json(200, r#"{"Parameter":{"Name":"/p"}}"#)
            })
            .await;
            let client = ssm_client(&endpoint).await;
            let err = SsmSecretStore::new(&client)
                .read("/p".to_string())
                .await
                .expect_err("a value-less parameter must be refused");
            assert_eq!(
                err,
                MintError::CredentialRead("/p: parameter has no value".into())
            );
        }

        #[tokio::test]
        async fn test_ssm_secret_store_maps_an_sdk_error_to_credential_read() {
            let (endpoint, _) =
                start_loopback_aws(|_| json_error("ParameterNotFound", "missing")).await;
            let client = ssm_client(&endpoint).await;
            let err = SsmSecretStore::new(&client)
                .read("/p".to_string())
                .await
                .expect_err("an SDK error must surface");
            assert_eq!(err.stage(), "credential_read");
            assert!(
                err.to_string().contains("/p"),
                "the path names the parameter: {err}"
            );
        }

        /// Regression (24 Dec 2026 audit): both failures said only "service
        /// error". They now name the AWS code, and a refused write never
        /// carries AWS's message, which can quote the token.
        #[tokio::test]
        async fn test_regression_ssm_failure_text_names_the_code_and_never_the_token() {
            let (endpoint, _) = start_loopback_aws(|_| {
                json_error(
                    "AccessDeniedException",
                    &format!("refused {}", sample_jwt()),
                )
            })
            .await;
            let client = ssm_client(&endpoint).await;
            let store = SsmSecretStore::new(&client);
            let read = store
                .read("/p".to_string())
                .await
                .expect_err("denied")
                .to_string();
            assert!(read.contains("AccessDeniedException"), "{read}");
            let token = sample_jwt();
            let write = store
                .write_secure("/p".to_string(), SecretString::from(token.clone()))
                .await
                .expect_err("denied")
                .to_string();
            assert!(write.contains("AccessDeniedException"), "{write}");
            assert!(!write.contains(&token), "the token reached the error text");
        }

        #[tokio::test]
        async fn test_ssm_secret_store_writes_a_secure_string_with_overwrite() {
            let (endpoint, requests) = start_loopback_aws(|_| {
                LoopbackResponse::json(200, r#"{"Version":2,"Tier":"Standard"}"#)
            })
            .await;
            let client = ssm_client(&endpoint).await;
            let token = sample_jwt();
            SsmSecretStore::new(&client)
                .write_secure(
                    "/tickvault/prod/dhan/access-token".to_string(),
                    SecretString::from(token.clone()),
                )
                .await
                .expect("the write must succeed");
            let seen = recorded(&requests);
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].target, "AmazonSSM.PutParameter");
            assert!(seen[0].body.contains("\"Type\":\"SecureString\""));
            assert!(seen[0].body.contains("\"Overwrite\":true"));
            assert!(seen[0].body.contains(&token));
        }

        #[tokio::test]
        async fn test_ssm_secret_store_write_failure_is_a_publish_error_without_the_token() {
            let (endpoint, _) =
                start_loopback_aws(|_| json_error("AccessDeniedException", "denied")).await;
            let client = ssm_client(&endpoint).await;
            let token = sample_jwt();
            let err = SsmSecretStore::new(&client)
                .write_secure("/p".to_string(), SecretString::from(token.clone()))
                .await
                .expect_err("a refused write must surface");
            assert_eq!(err.stage(), "publish");
            assert!(
                !err.to_string().contains(&token),
                "a publish error must never echo the token"
            );
        }

        #[tokio::test]
        async fn test_run_mint_and_publish_reads_mints_and_publishes_end_to_end() {
            let (ssm_endpoint, ssm_requests) = start_loopback_aws(credential_ssm).await;
            let token: &'static str = Box::leak(sample_jwt().into_boxed_str());
            let body: &'static str =
                Box::leak(format!(r#"{{"accessToken":"{token}"}}"#).into_boxed_str());
            let (dhan_url, dhan_requests) = start_mint_server("200 OK", body).await;
            let client = ssm_client(&ssm_endpoint).await;
            let http = build_http_client().expect("client builds");

            let path = run_mint_and_publish(&client, &http, "prod", SSM_DHAN_SERVICE, &dhan_url)
                .await
                .expect("the full job must succeed");
            assert_eq!(path, "/tickvault/prod/dhan/access-token");

            let seen = recorded(&ssm_requests);
            let puts: Vec<_> = seen
                .iter()
                .filter(|r| r.target == "AmazonSSM.PutParameter")
                .collect();
            assert_eq!(puts.len(), 1, "exactly one publish");
            assert!(puts[0].body.contains(token));
            assert!(puts[0].body.contains("/tickvault/prod/dhan/access-token"));
            for get in seen.iter().filter(|r| r.target == "AmazonSSM.GetParameter") {
                assert!(!get.body.contains(token), "a read never carries the token");
            }
            assert_eq!(seen.len(), 4, "three reads and one write");

            let mint = dhan_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            assert_eq!(mint.len(), 1);
            assert!(mint[0].contains(&format!("pin={PIN}")));
            assert!(mint[0].contains(&format!("dhanClientId={FAKE_DHAN_ACCOUNT}")));
        }

        #[tokio::test]
        async fn test_run_mint_and_publish_never_writes_after_a_dhan_rejection() {
            let (ssm_endpoint, ssm_requests) = start_loopback_aws(credential_ssm).await;
            let (dhan_url, _) =
                start_mint_server("200 OK", r#"{"status":"error","message":"Invalid Pin"}"#).await;
            let client = ssm_client(&ssm_endpoint).await;
            let http = build_http_client().expect("client builds");

            let err = run_mint_and_publish(&client, &http, "prod", SSM_DHAN_SERVICE, &dhan_url)
                .await
                .expect_err("a PIN rejection must fail the job");
            assert_eq!(err, MintError::DhanError("Invalid Pin".into()));
            assert!(
                recorded(&ssm_requests)
                    .iter()
                    .all(|r| r.target != "AmazonSSM.PutParameter"),
                "a failed mint must leave the old token in place"
            );
            assert!(
                !err.to_string().contains(PIN),
                "the PIN never reaches the error"
            );
        }

        #[test]
        fn test_handle_mints_and_reports_the_parameter_it_wrote() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread fixture runtime")
                .block_on(async {
                    let (ssm_endpoint, ssm_requests) = start_loopback_aws(credential_ssm).await;
                    let token: &'static str = Box::leak(sample_jwt().into_boxed_str());
                    let body: &'static str =
                        Box::leak(format!(r#"{{"accessToken":"{token}"}}"#).into_boxed_str());
                    let (dhan_url, _) = start_mint_server("200 OK", body).await;

                    let _aws = aws_env_guards(&ssm_endpoint);
                    let _env = EnvGuard::set("TV_ENVIRONMENT", Some("prod"));
                    let _service = EnvGuard::set(SSM_SERVICE_ENV, Some("dhan-depth"));
                    let _host = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, Some(&dhan_url));
                    let _loopback = test_loopback_seam::AllowLoopbackHttpGuard::enable();

                    let reply = handle(serde_json::json!({}))
                        .await
                        .expect("handle must succeed");
                    assert_eq!(reply["status"], "ok");
                    assert_eq!(reply["service"], "dhan-depth");
                    assert_eq!(
                        reply["parameter"],
                        "/tickvault/prod/dhan-depth/access-token"
                    );
                    let reply_text = reply.to_string();
                    assert!(
                        !reply_text.contains(token),
                        "the reply never carries the token"
                    );
                    assert!(
                    recorded(&ssm_requests)
                        .iter()
                        .any(|r| r.target == "AmazonSSM.PutParameter" && r.body.contains(token))
                );
                });
        }

        #[test]
        fn test_handle_fails_loudly_and_publishes_nothing_on_a_rejected_mint() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread fixture runtime")
                .block_on(async {
                    let (ssm_endpoint, ssm_requests) = start_loopback_aws(credential_ssm).await;
                    let (dhan_url, _) =
                        start_mint_server("401 Unauthorized", r#"{"errorMessage":"bad client"}"#)
                            .await;

                    let _aws = aws_env_guards(&ssm_endpoint);
                    let _env = EnvGuard::set("TV_ENVIRONMENT", Some("prod"));
                    let _service = EnvGuard::set(SSM_SERVICE_ENV, None);
                    let _host = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, Some(&dhan_url));
                    let _loopback = test_loopback_seam::AllowLoopbackHttpGuard::enable();

                    let err = handle(serde_json::json!({}))
                        .await
                        .expect_err("a rejected mint must fail the invocation");
                    let text = err.to_string();
                    assert!(text.contains("HTTP 401"), "{text}");
                    assert!(
                        !text.contains(PIN),
                        "the PIN never reaches the Lambda error"
                    );
                    assert!(
                        recorded(&ssm_requests)
                            .iter()
                            .all(|r| r.target != "AmazonSSM.PutParameter")
                    );
                });
        }

        #[test]
        fn test_handle_refuses_an_unknown_service_before_any_call() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread fixture runtime")
                .block_on(async {
                    let _service = EnvGuard::set(SSM_SERVICE_ENV, Some("groww"));
                    let err = handle(serde_json::json!({}))
                        .await
                        .expect_err("an unknown namespace must be refused");
                    assert!(
                        err.to_string()
                            .contains("refusing to mint into an unknown namespace")
                    );
                });
        }

        #[test]
        fn test_handle_refuses_to_guess_the_auth_host() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread fixture runtime")
                .block_on(async {
                    let _service = EnvGuard::set(SSM_SERVICE_ENV, None);
                    let _host = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, None);
                    let err = handle(serde_json::json!({}))
                        .await
                        .expect_err("an unset auth host must be refused");
                    assert!(err.to_string().contains(DHAN_AUTH_BASE_URL_ENV));
                });
        }

        // ---- describe_transport_error, on real reqwest errors -------------

        /// A loopback listener that accepts and then does `behaviour` with
        /// the socket, for a single connection.
        async fn one_shot_server<F, Fut>(behaviour: F) -> String
        where
            F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
            Fut: std::future::Future<Output = ()> + Send,
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    behaviour(stream).await;
                }
            });
            format!("http://127.0.0.1:{port}/app/generateAccessToken?pin={PIN}")
        }

        #[tokio::test]
        async fn test_describe_transport_error_classifies_a_timeout_without_the_url() {
            let url = one_shot_server(|stream| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(stream);
            })
            .await;
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(200))
                .build()
                .expect("client");
            let err = client.post(&url).send().await.expect_err("must time out");
            let described = describe_transport_error(&err);
            assert_eq!(described, "timed out");
            assert!(!described.contains(PIN));
        }

        #[tokio::test]
        async fn test_describe_transport_error_classifies_a_refused_connection() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            drop(listener);
            let err = reqwest::Client::new()
                .post(format!("http://127.0.0.1:{port}/?pin={PIN}"))
                .send()
                .await
                .expect_err("a closed port must refuse");
            assert_eq!(describe_transport_error(&err), "connection failed");
        }

        #[tokio::test]
        async fn test_describe_transport_error_classifies_a_dropped_request() {
            let url = one_shot_server(|stream| async move { drop(stream) }).await;
            let err = reqwest::Client::new()
                .post(&url)
                .send()
                .await
                .expect_err("a connection closed before any reply must fail");
            let described = describe_transport_error(&err);
            assert!(
                [
                    "request could not be sent",
                    "transport error",
                    "connection failed"
                ]
                .contains(&described.as_str()),
                "unexpected class {described}"
            );
            assert!(!described.contains(PIN));
        }

        #[tokio::test]
        async fn test_describe_transport_error_classifies_a_truncated_body() {
            let url = one_shot_server(|mut stream| async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nshort")
                    .await;
                let _ = stream.shutdown().await;
            })
            .await;
            let response = reqwest::Client::new()
                .post(&url)
                .send()
                .await
                .expect("the headers arrive");
            let err = response.text().await.expect_err("the body is cut short");
            assert_eq!(
                describe_transport_error(&err),
                "response body could not be read"
            );
        }

        #[tokio::test]
        async fn test_describe_transport_error_falls_back_for_a_builder_error() {
            let err = reqwest::Client::new()
                .post("not a url")
                .send()
                .await
                .expect_err("an unparsable URL must fail");
            assert_eq!(describe_transport_error(&err), "transport error");
        }

        #[tokio::test]
        async fn test_wave25_minter_hardening_strict_jwt_no_redirect_body_cap_and_trim() {
            // 1) Two-period error sentences and non-base64url chars are rejected by looks_like_jwt.
            assert!(!looks_like_jwt(
                "Error 500 occurred. Please retry later. Contact support."
            ));
            assert!(!looks_like_jwt(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig with spaces"
            ));
            assert!(!looks_like_jwt(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.a.extra_dot"
            ));

            // 2) Whitespace around a valid JWT is trimmed cleanly before publish.
            let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"; // secret-scan-ignore: public sample JWT in a test
            let padded_body = format!(r#"{{"accessToken":"  {jwt}\n"}}"#);
            let parsed = parse_mint_response(&padded_body).expect("trimmed jwt parses");
            assert_eq!(parsed.expose_secret(), jwt);

            // 3) HTTP 302 redirect is NOT followed (Policy::none -> HttpStatus 302, never leaks creds).
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                }
            });
            let http = build_http_client().expect("client builds");
            let creds = DhanCredentials {
                client_id: SecretString::from("1100000001".to_string()),
                pin: SecretString::from("123456".to_string()),
                totp_secret: SecretString::from("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string()),
            };
            let err = mint_token_once(&http, &format!("http://127.0.0.1:{port}"), &creds)
                .await
                .expect_err("302 redirect must be refused without following");
            assert!(
                matches!(err, MintError::HttpStatus { status: 302, .. }),
                "expected HttpStatus 302, got {err:?}"
            );

            // 4) 200 OK body exceeding 64 KiB is rejected with MintError::Transport.
            let big_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let big_port = big_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                if let Ok((mut stream, _)) = big_listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let huge = "a".repeat(MAX_MINT_RESPONSE_BYTES + 1024);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{huge}",
                        huge.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            let big_err = mint_token_once(&http, &format!("http://127.0.0.1:{big_port}"), &creds)
                .await
                .expect_err("oversized 200 body must fail closed");
            assert!(
                matches!(big_err, MintError::Transport(ref msg) if msg.contains("64 KiB")),
                "expected 64 KiB cap error, got {big_err:?}"
            );
        }
    }

    #[test]
    fn test_validate_auth_base_url_enforces_https_fail_closed() {
        assert_eq!(
            validate_auth_base_url("  https://auth.example.test  ").expect("https accepted"),
            "https://auth.example.test"
        );
        assert_eq!(
            validate_auth_base_url("https://auth.example.test:8443/prefix/")
                .expect("https with port and path accepted"),
            "https://auth.example.test:8443/prefix/"
        );
        for bad in [
            "",
            "   ",
            "http://auth.example.test",
            "http://127.0.0.1:8080",
            "HTTPS://auth.example.test",
            "ftp://auth.example.test",
            "https://",
            "https:///path",
            "https://auth.example.test bad",
            "https://user@auth.example.test",
            "https://user:pass@auth.example.test",
            "https://auth.example.test\\@evil.example",
            "https://auth.example.test\\path",
            "https://auth.example.test\x00",
            "https://auth.example.test\x7f",
            "https://auth.example.test\r\nX-Injected: 1",
            "https://auth.example.test?foo=bar",
            "https://auth.example.test#frag",
            "https://:443",
            "https://auth.example.test:99999",
        ] {
            assert!(
                matches!(
                    validate_auth_base_url(bad),
                    Err(MintError::Configuration(_))
                ),
                "must reject non-https or malformed URL: {bad:?}"
            );
        }

        // Without AllowLoopbackHttpGuard, resolve_auth_base_url rejects http:// too.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::set(DHAN_AUTH_BASE_URL_ENV, Some("http://127.0.0.1:8080"));
        assert!(
            matches!(resolve_auth_base_url(), Err(MintError::Configuration(_))),
            "resolve_auth_base_url must fail closed on http:// without explicit test loopback seam"
        );
    }

    #[test]
    fn test_is_retryable_publish_error_classifies_transient_vs_permanent() {
        assert!(is_retryable_publish_error(&MintError::Publish(
            "/p: service error: ThrottlingException".into()
        )));
        assert!(is_retryable_publish_error(&MintError::Publish(
            "/p: dispatch failure: timed out".into()
        )));
        assert!(is_retryable_publish_error(&MintError::Publish(
            "/p: service error: InternalServerError".into()
        )));
        for perm in [
            "/p: service error: AccessDeniedException",
            "/p: Unauthorized",
            "/p: ValidationException",
            "/p: InvalidKeyId",
            "/p: ParameterLimitExceeded",
        ] {
            assert!(
                !is_retryable_publish_error(&MintError::Publish(perm.into())),
                "permanent refusal must not be retried: {perm}"
            );
        }
        assert!(!is_retryable_publish_error(&MintError::DhanError(
            "Invalid Pin".into()
        )));
    }

    #[tokio::test]
    async fn test_publish_token_to_with_sleeper_retries_transient_without_reminting() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};

        struct FlakyStore {
            fail_count: AtomicU32,
            writes: AtomicU32,
            error_text: String,
        }
        impl SecretStore for FlakyStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                Ok(SecretString::from("test_fake_cred".to_string()))
            }
            async fn write_secure(
                &self,
                path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                let n = self.writes.fetch_add(1, Ordering::SeqCst);
                if n < self.fail_count.load(Ordering::SeqCst) {
                    Err(MintError::Publish(format!("{path}: {}", self.error_text)))
                } else {
                    Ok(())
                }
            }
        }

        struct CountingMinter {
            mints: AtomicU32,
            token: String,
        }
        impl TokenMinter for CountingMinter {
            async fn mint(&self, _creds: &DhanCredentials) -> Result<SecretString, MintError> {
                self.mints.fetch_add(1, Ordering::SeqCst);
                Ok(SecretString::from(self.token.clone()))
            }
        }

        // 1. Two transient ThrottlingException failures then success on attempt 3.
        let store = FlakyStore {
            fail_count: AtomicU32::new(2),
            writes: AtomicU32::new(0),
            error_text: "service error: ThrottlingException".into(),
        };
        let sleeps: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let sleeps_c = Arc::clone(&sleeps);
        let token = SecretString::from(sample_jwt());
        let path =
            publish_token_to_with_sleeper(&store, "prod", SSM_DHAN_SERVICE, &token, move |ms| {
                let s = Arc::clone(&sleeps_c);
                async move {
                    s.lock().unwrap().push(ms);
                }
            })
            .await
            .expect("transient publish failure must recover within MAX_PUBLISH_ATTEMPTS");
        assert_eq!(path, "/tickvault/prod/dhan/access-token");
        assert_eq!(store.writes.load(Ordering::SeqCst), 3);
        assert_eq!(
            *sleeps.lock().unwrap(),
            vec![PUBLISH_RETRY_BASE_MS, PUBLISH_RETRY_BASE_MS * 2]
        );

        // 2. Permanent AccessDeniedException fails immediately with zero retries.
        let perm_store = FlakyStore {
            fail_count: AtomicU32::new(5),
            writes: AtomicU32::new(0),
            error_text: "service error: AccessDeniedException".into(),
        };
        let perm_sleeps: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let perm_sleeps_c = Arc::clone(&perm_sleeps);
        let err = publish_token_to_with_sleeper(
            &perm_store,
            "prod",
            SSM_DHAN_SERVICE,
            &token,
            move |ms| {
                let s = Arc::clone(&perm_sleeps_c);
                async move {
                    s.lock().unwrap().push(ms);
                }
            },
        )
        .await
        .expect_err("AccessDeniedException must fail fast");
        assert!(matches!(err, MintError::Publish(_)));
        assert_eq!(perm_store.writes.load(Ordering::SeqCst), 1);
        assert!(perm_sleeps.lock().unwrap().is_empty());

        // 3. Full run_mint_and_publish_with mints ONCE even when PutParameter fails transiently once.
        let flaky = FlakyStore {
            fail_count: AtomicU32::new(1),
            writes: AtomicU32::new(0),
            error_text: "dispatch failure: timed out".into(),
        };
        let minter = CountingMinter {
            mints: AtomicU32::new(0),
            token: sample_jwt(),
        };
        let published = run_mint_and_publish_with(&flaky, &minter, "prod", SSM_DHAN_SERVICE)
            .await
            .expect("publish retry must succeed without re-minting");
        assert_eq!(published, "/tickvault/prod/dhan/access-token");
        assert_eq!(
            minter.mints.load(Ordering::SeqCst),
            1,
            "minter must be called strictly ONCE during transient SSM publish retry"
        );
        assert_eq!(flaky.writes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_publish_token_to_enforces_total_budget_preventing_retry_stacking() {
        use std::sync::atomic::{AtomicU32, Ordering};

        struct SlowTransientStore {
            delay_secs: u64,
            writes: AtomicU32,
        }
        impl SecretStore for SlowTransientStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                Ok(SecretString::from("test_fake_cred".to_string()))
            }
            async fn write_secure(
                &self,
                path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(self.delay_secs)).await;
                Err(MintError::Publish(format!(
                    "{path}: dispatch failure: timed out"
                )))
            }
        }

        let token = SecretString::from(sample_jwt());

        // 1. Three 12s attempts would stack to 37.5s without a total budget;
        //    PUBLISH_TOTAL_BUDGET_SECS (20s) caps total elapsed time strictly at 20s.
        let slow_store = SlowTransientStore {
            delay_secs: 12,
            writes: AtomicU32::new(0),
        };
        let t0 = tokio::time::Instant::now();
        let err = publish_token_to(&slow_store, "prod", SSM_DHAN_SERVICE, &token)
            .await
            .expect_err("slow stacked retries must fail at total budget");
        assert!(matches!(err, MintError::Publish(_)));
        assert_eq!(
            t0.elapsed(),
            Duration::from_secs(PUBLISH_TOTAL_BUDGET_SECS),
            "publish retries must never exceed PUBLISH_TOTAL_BUDGET_SECS"
        );
        assert_eq!(
            slow_store.writes.load(Ordering::SeqCst),
            2,
            "attempt 2 must abort at the 20s ceiling before attempt 3 can start"
        );

        // 2. Single attempt consuming 20s leaves 0ms -> returns immediately without sleeping.
        let nearly_exhausted = SlowTransientStore {
            delay_secs: 20,
            writes: AtomicU32::new(0),
        };
        let t1 = tokio::time::Instant::now();
        let err2 = publish_token_to(&nearly_exhausted, "prod", SSM_DHAN_SERVICE, &token)
            .await
            .expect_err("exhausted budget must stop retries immediately");
        assert!(matches!(err2, MintError::Publish(_)));
        assert_eq!(t1.elapsed(), Duration::from_secs(PUBLISH_TOTAL_BUDGET_SECS));
        assert_eq!(nearly_exhausted.writes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_fetch_credentials_from_caps_hung_ssm_at_10s() {
        struct HungCredStore;
        impl SecretStore for HungCredStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                std::future::pending().await
            }
            async fn write_secure(
                &self,
                _path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                Ok(())
            }
        }

        let t0 = tokio::time::Instant::now();
        let err = fetch_credentials_from(&HungCredStore, "prod", SSM_DHAN_SERVICE)
            .await
            .err()
            .expect("hung SSM credential read must fail at 10s cap");
        assert_eq!(err.stage(), "credential_read");
        assert_eq!(
            t0.elapsed(),
            Duration::from_secs(CREDENTIAL_FETCH_TIMEOUT_SECS),
            "fetch_credentials_from must cap hung reads at CREDENTIAL_FETCH_TIMEOUT_SECS (10s)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_publish_budget_clamps_to_min_of_20s_and_remaining_deadline() {
        struct HungPublishStore;
        impl SecretStore for HungPublishStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                Ok(SecretString::from("test_fake_cred".to_string()))
            }
            async fn write_secure(
                &self,
                _path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                std::future::pending().await
            }
        }

        let token = SecretString::from(sample_jwt());

        // 1. Only 7s left on invocation deadline -> publish clamps strictly to 7s (< 20s).
        let t0 = tokio::time::Instant::now();
        let short_deadline = t0 + Duration::from_secs(7);
        let err = publish_token_to_with_sleeper_and_deadline(
            &HungPublishStore,
            "prod",
            SSM_DHAN_SERVICE,
            &token,
            short_deadline,
            |ms| async move { tokio::time::sleep(Duration::from_millis(ms)).await },
        )
        .await
        .expect_err("hung publish must clamp to remaining invocation deadline");
        assert_eq!(err.stage(), "publish");
        assert_eq!(t0.elapsed(), Duration::from_secs(7));

        // 2. 50s left on invocation deadline -> publish clamps strictly to 20s (PUBLISH_TOTAL_BUDGET_SECS).
        let t1 = tokio::time::Instant::now();
        let long_deadline = t1 + Duration::from_secs(50);
        let err2 = publish_token_to_with_sleeper_and_deadline(
            &HungPublishStore,
            "prod",
            SSM_DHAN_SERVICE,
            &token,
            long_deadline,
            |ms| async move { tokio::time::sleep(Duration::from_millis(ms)).await },
        )
        .await
        .expect_err("hung publish must still clamp to 20s max publish budget");
        assert_eq!(err2.stage(), "publish");
        assert_eq!(t1.elapsed(), Duration::from_secs(PUBLISH_TOTAL_BUDGET_SECS));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_invocation_wide_deadline_caps_full_mint_and_publish_at_110s() {
        struct SlowReadHungPublishStore;
        impl SecretStore for SlowReadHungPublishStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                tokio::time::sleep(Duration::from_secs(8)).await;
                Ok(SecretString::from("test_fake_cred".to_string()))
            }
            async fn write_secure(
                &self,
                _path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                std::future::pending().await
            }
        }
        struct SlowMinter(Duration, String);
        impl TokenMinter for SlowMinter {
            async fn mint(
                &self,
                _credentials: &DhanCredentials,
            ) -> Result<SecretString, MintError> {
                tokio::time::sleep(self.0).await;
                Ok(SecretString::from(self.1.clone()))
            }
        }

        // 1. 8s cred fetch + 85s slow mint = 93s spent (inside 100s mint_deadline) ->
        //    publish gets 17s left (< 20s max publish budget), so full invocation finishes
        //    cleanly at 110s (leaving 10s before 120s Lambda SIGKILL).
        let t0 = tokio::time::Instant::now();
        let deadline = t0 + Duration::from_secs(INVOCATION_DEADLINE_SECS);
        let minter = SlowMinter(Duration::from_secs(85), sample_jwt());
        let err = run_mint_and_publish_with_deadline(
            &SlowReadHungPublishStore,
            &minter,
            "prod",
            SSM_DHAN_SERVICE,
            deadline,
        )
        .await
        .expect_err("hung publish after slow mint must abort at 110s invocation deadline");
        assert_eq!(err.stage(), "publish");
        assert_eq!(t0.elapsed(), Duration::from_secs(INVOCATION_DEADLINE_SECS));

        // 2. Mint headroom reservation: 8s cred fetch + 95s slow mint would leave only 7s
        //    for publish (< MIN_PUBLISH_HEADROOM_SECS = 10s), so mint aborts at 100s
        //    (preserving 10s publish headroom) with stage == "transport".
        let t1 = tokio::time::Instant::now();
        let deadline2 = t1 + Duration::from_secs(INVOCATION_DEADLINE_SECS);
        let over_mint = SlowMinter(Duration::from_secs(95), sample_jwt());
        let err2 = run_mint_and_publish_with_deadline(
            &SlowReadHungPublishStore,
            &over_mint,
            "prod",
            SSM_DHAN_SERVICE,
            deadline2,
        )
        .await
        .expect_err("slow mint exceeding mint_deadline must abort before starving publish");
        assert_eq!(err2.stage(), "transport");
        assert_eq!(
            t1.elapsed(),
            Duration::from_secs(INVOCATION_DEADLINE_SECS - MIN_PUBLISH_HEADROOM_SECS)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_min_post_attempt_budget_refuses_sub_5s_destructive_post_and_pins_no_proxy()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Sub-5s remaining before mint_deadline refuses BEFORE calling mint_token_once
        //    so destructive POST /app/generateAccessToken is never fired on a dying budget.
        let http = build_http_client().expect("build_http_client succeeds");
        let creds = DhanCredentials {
            client_id: SecretString::from("1100000001".to_string()),
            pin: SecretString::from("123456".to_string()),
            totp_secret: SecretString::from("JBSWY3DPEHPK3PXP".to_string()),
        };
        let sleep_calls = AtomicUsize::new(0);
        let t0 = tokio::time::Instant::now();
        let tiny_deadline = t0 + Duration::from_secs(MIN_POST_ATTEMPT_BUDGET_SECS - 1);
        let err = mint_token_with_sleeper_and_deadline(
            &http,
            "http://127.0.0.1:1",
            &creds,
            tiny_deadline,
            |_| {
                sleep_calls.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        )
        .await
        .expect_err("sub-5s mint deadline must fail before firing POST");
        assert_eq!(err.stage(), "transport");
        assert_eq!(
            sleep_calls.load(Ordering::SeqCst),
            0,
            "sub-5s mint deadline must fail immediately without sleeping or firing POST"
        );
        assert_eq!(t0.elapsed(), Duration::ZERO);

        // 2. run_mint_and_publish_with_deadline also refuses to invoke minter.mint when
        //    remaining budget after cred fetch minus 10s publish headroom is < 5s.
        struct InstantCredStore;
        impl SecretStore for InstantCredStore {
            async fn read(&self, _path: String) -> Result<SecretString, MintError> {
                Ok(SecretString::from("test_fake_cred".to_string()))
            }
            async fn write_secure(
                &self,
                _path: String,
                _value: SecretString,
            ) -> Result<(), MintError> {
                Ok(())
            }
        }
        struct CountingRejectMinter(AtomicUsize);
        impl TokenMinter for CountingRejectMinter {
            async fn mint(
                &self,
                _credentials: &DhanCredentials,
            ) -> Result<SecretString, MintError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(SecretString::from(sample_jwt()))
            }
        }
        let minter = CountingRejectMinter(AtomicUsize::new(0));
        let tight_invocation_deadline = tokio::time::Instant::now()
            + Duration::from_secs(MIN_PUBLISH_HEADROOM_SECS + MIN_POST_ATTEMPT_BUDGET_SECS - 1);
        let tight_err = run_mint_and_publish_with_deadline(
            &InstantCredStore,
            &minter,
            "prod",
            SSM_DHAN_SERVICE,
            tight_invocation_deadline,
        )
        .await
        .expect_err("invocation deadline leaving <5s beyond 10s publish headroom must refuse mint");
        assert_eq!(tight_err.stage(), "transport");
        assert_eq!(
            minter.0.load(Ordering::SeqCst),
            0,
            "minter.mint must not be called when < MIN_POST_ATTEMPT_BUDGET_SECS remains"
        );

        // 3. Production source ratchets: build_http_client uses .no_proxy() and handle()
        //    bounds crate::clients::sdk_config() with tokio::time::timeout.
        let src = include_str!("dhan_token_minter.rs");
        let prod = src.split("\nmod tests {").next().unwrap_or(src);
        let build_idx = prod
            .find("pub fn build_http_client()")
            .expect("build_http_client exists");
        let build_block = &prod[build_idx..build_idx + 300];
        assert!(
            build_block.contains(".no_proxy()"),
            "build_http_client must disable proxy env overrides via .no_proxy()"
        );
        let handle_idx = prod.find("pub async fn handle(").expect("handle exists");
        let handle_block = &prod[handle_idx..handle_idx + 1000];
        assert!(
            handle_block.contains("tokio::time::timeout(sdk_budget, crate::clients::sdk_config())"),
            "handle() must wrap crate::clients::sdk_config() in tokio::time::timeout bounded by invocation_deadline"
        );
    }

    /// Wave 44 HIGH #5 Terraform lockstep ratchet: verifies the invocation-wide
    /// deadline (`INVOCATION_DEADLINE_SECS = 110s`) fits strictly within
    /// `timeout - 10` for both Dhan token minter Lambdas, and that worst-case
    /// credential fetch + double-attempt TOTP mint still leaves positive publish
    /// headroom before the invocation deadline.
    #[test]
    fn test_wave44_terraform_lockstep_budget_fits_within_timeout_minus_10s() {
        for (name, tf) in [
            (
                "dhan-token-minter-lambda.tf",
                include_str!("../../../deploy/aws/terraform/dhan-token-minter-lambda.tf"),
            ),
            (
                "dhan-depth-token-minter-lambda.tf",
                include_str!("../../../deploy/aws/terraform/dhan-depth-token-minter-lambda.tf"),
            ),
        ] {
            let timeout: u64 = tf
                .lines()
                .map(|line| match line.find('#') {
                    Some(idx) => &line[..idx],
                    None => line,
                })
                .find_map(|line| {
                    let trimmed = line.trim();
                    let rest = trimmed.strip_prefix("timeout")?;
                    let rhs = rest.trim_start().strip_prefix('=')?;
                    rhs.trim().parse::<u64>().ok()
                })
                .unwrap_or_else(|| panic!("{name} must set an explicit Lambda timeout"));

            assert!(
                INVOCATION_DEADLINE_SECS <= timeout.saturating_sub(10),
                "{name}: INVOCATION_DEADLINE_SECS ({INVOCATION_DEADLINE_SECS}s) must be <= timeout - 10 ({}s)",
                timeout.saturating_sub(10)
            );
            let worst_case_pre_publish = CREDENTIAL_FETCH_TIMEOUT_SECS
                + (MIN_CODE_LIFE_SECS - 1)
                + MINT_TIMEOUT_SECS * u64::from(MAX_TOTP_ATTEMPTS)
                + TOTP_STEP_SECS * u64::from(MAX_TOTP_ATTEMPTS - 1);
            assert!(
                worst_case_pre_publish <= INVOCATION_DEADLINE_SECS - MIN_PUBLISH_HEADROOM_SECS,
                "{name}: worst-case pre-publish ({worst_case_pre_publish}s) must leave >= {MIN_PUBLISH_HEADROOM_SECS}s publish headroom inside {INVOCATION_DEADLINE_SECS}s"
            );
            const {
                assert!(
                    PUBLISH_TOTAL_BUDGET_SECS <= 20,
                    "PUBLISH_TOTAL_BUDGET_SECS must stay <= 20s"
                );
            }
        }
    }

    #[test]
    fn test_wave45_dhan_token_minter_multi_vector_redaction_and_startup_failure_logging() {
        let raw = concat!(
            "access_token = \"quoted_tok_45\" pin='998877' token = \"closed_45\"\n", // secret-scan-ignore: synthetic Wave 45 test fixture
            "{\\\"access_token\\\":\\\"esc_tok_45\\\",\\\"pin\\\":654321,\\\"ok\\\":true}\n",
            "Proxy-Authorization: Basic cHJveHk6c2Vj\r\n cont_proxy_45\r\n",
            "Authorization: Bearer tok_a\r\n tok_b\r\n",
            "Cookie: a=1;\r\n sid=cookie_45\r\n",
            "https://api.telegram.org/bot123456789:AAFakeMinterBot_45/sendMessage?chat_id=1 \n", // secret-scan-ignore: synthetic Wave 45 test fixture
            "Authorization: AWS4-HMAC-SHA256 Credential=AKIAW45/20261227/ap-south-1/ssm/aws4_request,\r\n ",
            "Signature=0123456789abcdef45\r\nHost: ssm"
        );
        let scrubbed = sanitize_error_text(raw);
        for leaked in [
            "quoted_tok_45",
            "998877",
            "closed_45",
            "esc_tok_45",
            "654321",
            "cHJveHk6c2Vj",
            "cont_proxy_45",
            "tok_a",
            "tok_b",
            "cookie_45",
            "123456789",
            "AAFakeMinterBot_45",
            "AKIAW45",
            "0123456789abcdef45",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "sanitize_error_text leaked {leaked:?}: {scrubbed}"
            );
        }
        assert!(
            scrubbed.contains("/[REDACTED-BOT]/sendMessage"),
            "{scrubbed}"
        );
        assert!(
            scrubbed.contains("Authorization: AWS4-HMAC-SHA256 [REDACTED]"),
            "{scrubbed}"
        );
        assert_eq!(sanitize_error_text(&scrubbed), scrubbed);
        assert_eq!(
            sanitize_error_text("token = \"unclosed_45"),
            "token = \"[REDACTED]"
        );

        // Multiline scrubber keeps newlines and non-secret query params intact.
        let multiline = "status=ok&view=1\nProxy-Authorization: Basic abc12345\r\n cont_ml\r\nHost: x\n/bot123456:ml_bot_tok/getMe";
        let scrubbed_ml = scrub_multiline_secrets(multiline);
        assert!(scrubbed_ml.contains("status=ok&view=1\n"), "{scrubbed_ml}");
        assert!(
            scrubbed_ml.contains("/[REDACTED-BOT]/getMe"),
            "{scrubbed_ml}"
        );
        assert!(!scrubbed_ml.contains("abc12345"), "{scrubbed_ml}");
        assert!(!scrubbed_ml.contains("cont_ml"), "{scrubbed_ml}");
        assert!(!scrubbed_ml.contains("ml_bot_tok"), "{scrubbed_ml}");
        assert_eq!(scrub_multiline_secrets(&scrubbed_ml), scrubbed_ml);

        // fail_with_mint_error scrubs secrets before converting to lambda_runtime::Error.
        let err = MintError::Configuration(
            "bad url https://api.telegram.org/bot123456:SEC_CFG_45/sendMessage?pin=112233"
                .to_string(),
        );
        let lambda_err = fail_with_mint_error("dhan", &err).to_string();
        assert!(!lambda_err.contains("SEC_CFG_45"), "{lambda_err}");
        assert!(!lambda_err.contains("112233"), "{lambda_err}");
        assert!(
            lambda_err.contains("/[REDACTED-BOT]/sendMessage"),
            "{lambda_err}"
        );
    }

    #[test]
    fn test_sanitize_error_text_wave45() {
        let raw = concat!(
            "Cookie: \"a\"=1; qdb_session=SECRET_MINTER_C1\r\n cont_c1=2\r\n",
            "Set-Cookie: \"session=SECRET_MINTER_C2\"\r\n",
            "Cookie: 'a'=1; sid=SECRET_MINTER_C3\r\n",
            "Authorization: Bearer \"quoted_bearer_m1\"\r\n",
            "Proxy-Authorization: Basic 'cHJveHk6cGFzcw=='\r\n",
            "Bearer \"bare_bearer_m1\"\r\n",
            "token: \\\"colon_esc_m1\\\"\r\n",
            "access-token:\r\n POST_COLON_M1\r\n",
            "Proxy-Authorization:\r\n Basic cG9zdF9jb2xvbl9tMQ==\r\n",
            "access-token: \"q1_m1\"\r\n q2_fold_m1\r\n",
            "Host: api.dhan.co"
        );
        let scrubbed = sanitize_error_text(raw);
        for leaked in [
            "SECRET_MINTER_C1",
            "cont_c1=2",
            "SECRET_MINTER_C2",
            "SECRET_MINTER_C3",
            "quoted_bearer_m1",
            "cHJveHk6cGFzcw==",
            "bare_bearer_m1",
            "colon_esc_m1",
            "POST_COLON_M1",
            "cG9zdF9jb2xvbl9tMQ==",
            "q1_m1",
            "q2_fold_m1",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "sanitize_error_text leaked {leaked:?}: {scrubbed}"
            );
        }
        assert_eq!(sanitize_error_text(&scrubbed), scrubbed);
    }

    #[test]
    fn test_scrub_multiline_secrets_wave45() {
        let raw = concat!(
            "status=ok\n",
            "Cookie: \"a\"=1; qdb_session=SECRET_ML_C1\r\n cont_ml=2\r\n",
            "Cookie: \"session=SECRET_ML_C2\"\r\n",
            "Authorization: Bearer \"quoted_bearer_ml\"\r\n",
            "Proxy-Authorization: Basic 'cHJveHk6cGFzcw=='\r\n",
            "Bearer \"bare_bearer_ml\"\r\n",
            "token: \\\"colon_esc_ml\\\"\r\n",
            "access-token:\r\n POST_COLON_ML\r\n",
            "Proxy-Authorization:\r\n Basic cG9zdF9jb2xvbl9tbA==\r\n",
            "access-token: \"q1_ml\"\r\n q2_fold_ml\r\n",
            "Host: api.dhan.co\n"
        );
        let scrubbed = scrub_multiline_secrets(raw);
        assert!(scrubbed.contains("status=ok\n"), "{scrubbed}");
        assert!(scrubbed.contains("Host: api.dhan.co\n"), "{scrubbed}");
        for leaked in [
            "SECRET_ML_C1",
            "cont_ml=2",
            "SECRET_ML_C2",
            "quoted_bearer_ml",
            "cHJveHk6cGFzcw==",
            "bare_bearer_ml",
            "colon_esc_ml",
            "POST_COLON_ML",
            "cG9zdF9jb2xvbl9tbA==",
            "q1_ml",
            "q2_fold_ml",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "scrub_multiline_secrets leaked {leaked:?}: {scrubbed}"
            );
        }
        assert_eq!(scrub_multiline_secrets(&scrubbed), scrubbed);
    }
}
