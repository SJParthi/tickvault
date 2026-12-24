//! Authentication types for the Dhan token lifecycle.
//!
//! All sensitive values wrapped in `Secret<String>` — Debug prints `[REDACTED]`.
//! Token memory zeroized on drop via `zeroize` crate.

use std::fmt;

use chrono::{DateTime, Duration, FixedOffset, Utc};
use secrecy::SecretString;
use serde::Deserialize;
use zeroize::{Zeroize, ZeroizeOnDrop};

use tickvault_common::trading_calendar::ist_offset;

/// Parses `expiryTime` from Dhan's generateAccessToken response.
///
/// Handles multiple formats:
/// - Epoch milliseconds (number): `1772113432557`
/// - Epoch seconds (number < 10_000_000_000): `1772113432`
/// - ISO 8601 string: `"2026-02-27T13:45:00+05:30"`
fn parse_expiry_time(value: &serde_json::Value) -> Option<DateTime<FixedOffset>> {
    let ist = ist_offset();
    match value {
        serde_json::Value::Number(n) => {
            let epoch = n.as_i64()?;
            // Distinguish millis vs seconds: millis are > 10 billion
            let epoch_secs = if epoch > 10_000_000_000 {
                epoch / 1000
            } else {
                epoch
            };
            let dt = DateTime::from_timestamp(epoch_secs, 0)?;
            Some(dt.with_timezone(&ist))
        }
        serde_json::Value::String(s) => {
            // Try parsing as ISO 8601 with timezone
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&ist));
            }
            // Try common date-time formats. Dhan's documented generateAccessToken
            // `expiryTime` carries milliseconds ("2026-01-01T00:00:00.000", IST,
            // docs/dhan-ref/02-authentication.md); `%S` alone rejects the
            // fraction, which made the documented shape fall back to now + 24 h.
            for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
                if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, format) {
                    return dt.and_local_timezone(ist).single();
                }
            }
            // Try epoch millis as string
            if let Ok(epoch) = s.parse::<i64>() {
                let epoch_secs = if epoch > 10_000_000_000 {
                    epoch / 1000
                } else {
                    epoch
                };
                let dt = DateTime::from_timestamp(epoch_secs, 0)?;
                return Some(dt.with_timezone(&ist));
            }
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Dhan Credentials (from SSM)
// ---------------------------------------------------------------------------

/// Dhan API credentials fetched from AWS SSM Parameter Store.
///
/// All fields are `Secret<String>` — Debug/Display never leak raw values.
pub struct DhanCredentials {
    /// Dhan client ID (account identifier).
    pub client_id: SecretString,
    /// Dhan client secret (password).
    pub client_secret: SecretString,
    /// TOTP base32-encoded secret for 2FA.
    pub totp_secret: SecretString,
}

impl fmt::Debug for DhanCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DhanCredentials")
            .field("client_id", &"[REDACTED]")
            .field("client_secret", &"[REDACTED]")
            .field("totp_secret", &"[REDACTED]")
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Groww credentials type: DELETED 2026-07-02 (shared token-minter lock,
// `.claude/rules/project/groww-shared-token-minter-2026-07-02.md`). TickVault
// never holds Groww api-key/totp-secret — the bruteX `groww-token-minter`
// Lambda is the sole credential reader/minter; TickVault reads ONLY the minted
// access token (`fetch_groww_access_token` → SecretString).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// QuestDB Credentials (from SSM)
// ---------------------------------------------------------------------------

/// QuestDB PG wire protocol credentials fetched from AWS SSM Parameter Store.
///
/// Used for PostgreSQL wire protocol connections (port 8812).
/// All fields are `Secret<String>` — Debug/Display never leak raw values.
pub struct QuestDbCredentials {
    /// QuestDB PG wire protocol username.
    pub pg_user: SecretString,
    /// QuestDB PG wire protocol password.
    pub pg_password: SecretString,
}

impl fmt::Debug for QuestDbCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestDbCredentials")
            .field("pg_user", &"[REDACTED]")
            .field("pg_password", &"[REDACTED]")
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Telegram Credentials (from SSM)
// ---------------------------------------------------------------------------

/// Telegram bot credentials fetched from AWS SSM Parameter Store.
///
/// Used by the infra orchestrator to inject into docker-compose
/// environment variables for Grafana alerting.
pub struct TelegramCredentials {
    /// Telegram bot token.
    pub bot_token: SecretString,
    /// Telegram chat ID.
    pub chat_id: SecretString,
}

impl fmt::Debug for TelegramCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramCredentials")
            .field("bot_token", &"[REDACTED]")
            .field("chat_id", &"[REDACTED]")
            .finish()
    }
}

/// Dhan Sandbox credentials from AWS SSM Parameter Store.
///
/// Sandbox uses a separate client ID and pre-generated token (30-day validity).
/// No TOTP or JWT refresh needed — token generated manually on DevPortal.
pub struct SandboxCredentials {
    /// Sandbox client ID (different from live client ID).
    pub client_id: SecretString,
    /// Sandbox access token (pre-generated, 30-day validity).
    pub access_token: SecretString,
}

impl fmt::Debug for SandboxCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxCredentials")
            .field("client_id", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Token State (stored in ArcSwap)
// ---------------------------------------------------------------------------

/// Active JWT token state held atomically via arc-swap.
///
/// Consumers call `arc_swap.load()` for O(1) reads on every WebSocket
/// frame and REST API call. The token is swapped atomically on renewal.
///
/// `SecretString` internally zeroizes its memory on drop, so the access
/// token is automatically wiped when this struct is dropped.
pub struct TokenState {
    /// JWT access token value (zeroized on drop by SecretString).
    access_token: SecretString,

    /// When this token expires (IST).
    expires_at: DateTime<FixedOffset>,

    /// When this token was issued (IST).
    issued_at: DateTime<FixedOffset>,
}

impl TokenState {
    /// Creates a new `TokenState` from a Dhan auth response (renewal/legacy).
    pub fn from_response(response: &DhanAuthResponseData) -> Self {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let delta = Duration::seconds(i64::from(response.expires_in));
        let expires_at = now_ist.checked_add_signed(delta).unwrap_or(now_ist);

        Self {
            access_token: SecretString::from(response.access_token.clone()),
            expires_at,
            issued_at: now_ist,
        }
    }

    /// Default token validity in hours when Dhan omits, returns an unparseable,
    /// or returns an out-of-bounds `expiryTime` (Dhan standard JWT lifetime).
    pub const DEFAULT_TOKEN_VALIDITY_HOURS: i64 = 24;

    /// Upper bound on accepted `expiryTime` from Dhan `generateAccessToken`
    /// responses (48 hours). Parsed timestamps `<= now_ist` (already expired)
    /// or `> now_ist + 48h` (absurdly distant / unit-mismatched timestamps that
    /// would stall renewal indefinitely) are rejected in favour of the 24h
    /// default (Wave-33).
    pub const MAX_ACCEPTED_TOKEN_EXPIRY_HOURS: i64 = 48;

    /// Validates that a parsed `expiryTime` sits strictly inside
    /// `(now_ist, now_ist + MAX_ACCEPTED_TOKEN_EXPIRY_HOURS]`.
    #[must_use]
    pub fn validate_expiry_time(
        parsed: DateTime<FixedOffset>,
        now_ist: DateTime<FixedOffset>,
    ) -> Option<DateTime<FixedOffset>> {
        let max_expiry =
            now_ist.checked_add_signed(Duration::hours(Self::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS))?;
        (parsed > now_ist && parsed <= max_expiry).then_some(parsed)
    }

    /// Creates a new `TokenState` from the Dhan generateAccessToken response.
    ///
    /// Handles `expiryTime` as either epoch milliseconds (number) or ISO string,
    /// validating that the parsed timestamp sits within `(now_ist, now_ist + 48h]`.
    /// Falls back to 24-hour default validity if parsing fails or the timestamp
    /// is already expired / absurdly distant.
    pub fn from_generate_response(response: &DhanGenerateTokenResponse) -> Self {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let fallback_expiry = now_ist
            .checked_add_signed(Duration::hours(Self::DEFAULT_TOKEN_VALIDITY_HOURS))
            .unwrap_or(now_ist);

        let expires_at = match parse_expiry_time(&response.expiry_time) {
            Some(parsed) => match Self::validate_expiry_time(parsed, now_ist) {
                Some(valid) => valid,
                None => {
                    tracing::warn!(
                        parsed_expiry = %parsed,
                        now_ist = %now_ist,
                        max_hours = Self::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS,
                        fallback_hours = Self::DEFAULT_TOKEN_VALIDITY_HOURS,
                        "Dhan generateAccessToken expiryTime outside (now, now+48h] — \
                         falling back to 24h default"
                    );
                    fallback_expiry
                }
            },
            None => fallback_expiry,
        };

        Self {
            access_token: SecretString::from(response.access_token.clone()),
            expires_at,
            issued_at: now_ist,
        }
    }

    /// Creates a `TokenState` from cached values (used by token_cache module).
    ///
    /// Bypasses the Dhan API response parsing — used only when loading a
    /// previously-validated token from the local cache file.
    pub(crate) fn from_cached(
        access_token: SecretString,
        expires_at: DateTime<FixedOffset>,
        issued_at: DateTime<FixedOffset>,
    ) -> Self {
        Self {
            access_token,
            expires_at,
            issued_at,
        }
    }

    /// Returns a reference to the access token secret.
    ///
    /// Callers must use `expose_secret()` to extract the raw value
    /// for HTTP Authorization headers. Never log the exposed value.
    pub fn access_token(&self) -> &SecretString {
        &self.access_token
    }

    /// Returns the expiry timestamp (IST).
    pub fn expires_at(&self) -> DateTime<FixedOffset> {
        self.expires_at
    }

    /// Returns the issuance timestamp (IST).
    pub fn issued_at(&self) -> DateTime<FixedOffset> {
        self.issued_at
    }

    /// Returns `true` if the token has not yet expired.
    pub fn is_valid(&self) -> bool {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        now_ist < self.expires_at
    }

    /// Returns `true` if the token is within the refresh window.
    ///
    /// The refresh window starts at `token_validity - refresh_before_expiry`
    /// hours after issuance.
    pub fn needs_refresh(&self, refresh_before_expiry_hours: u64) -> bool {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        #[allow(clippy::cast_possible_wrap)]
        // APPROVED: safe cast — clamped to 8760 before widening
        let hours = refresh_before_expiry_hours.min(8760) as i64;
        let refresh_threshold = self
            .expires_at
            .checked_sub_signed(Duration::hours(hours))
            .unwrap_or(self.expires_at);
        now_ist >= refresh_threshold
    }

    /// Returns the duration until this token should be refreshed.
    ///
    /// Returns zero if already past the refresh window.
    pub fn time_until_refresh(&self, refresh_before_expiry_hours: u64) -> std::time::Duration {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        #[allow(clippy::cast_possible_wrap)]
        // APPROVED: safe cast — clamped to 8760 before widening
        let hours = refresh_before_expiry_hours.min(8760) as i64;
        let refresh_at = self
            .expires_at
            .checked_sub_signed(Duration::hours(hours))
            .unwrap_or(self.expires_at);
        if now_ist >= refresh_at {
            std::time::Duration::ZERO
        } else {
            refresh_at
                .signed_duration_since(now_ist)
                .to_std()
                .unwrap_or(std::time::Duration::ZERO)
        }
    }

    /// Returns the token age in hours (for logging only).
    ///
    /// Uses seconds-based precision. Clamps negative durations to zero.
    #[allow(clippy::arithmetic_side_effects)] // APPROVED: logging-only cold path, f64 division safe
    pub fn age_hours(&self) -> f64 {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let age = now_ist.signed_duration_since(self.issued_at);
        let seconds = age.num_seconds().max(0);
        seconds as f64 / 3600.0
    }
}

impl fmt::Debug for TokenState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenState")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("issued_at", &self.issued_at)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Dhan API Request/Response Types
// ---------------------------------------------------------------------------

/// Query parameters for `POST https://auth.dhan.co/app/generateAccessToken`.
///
/// Fields are zeroized on drop to prevent credential leakage from freed memory.
/// Dhan API expects: `dhanClientId`, `pin` (6-digit trading PIN), `totp`.
#[derive(serde::Serialize, Zeroize, ZeroizeOnDrop)]
pub struct GenerateTokenRequest {
    #[serde(rename = "dhanClientId")]
    pub dhan_client_id: String,
    pub pin: String,
    pub totp: String,
}

/// Request body for token renewal (unused — actual renewal uses `GET /v2/RenewToken` with headers).
///
/// Fields are zeroized on drop to prevent credential leakage from freed memory.
#[derive(serde::Serialize, Zeroize, ZeroizeOnDrop)]
pub struct RenewTokenRequest {
    pub client_id: String,
    pub totp: String,
}

/// Response from `POST https://auth.dhan.co/app/generateAccessToken`.
///
/// Dhan returns a flat JSON with camelCase field names (no wrapper).
#[derive(Deserialize)]
pub struct DhanGenerateTokenResponse {
    /// Dhan client ID (echoed back).
    #[serde(rename = "dhanClientId")]
    pub dhan_client_id: String,
    /// JWT access token string.
    #[serde(rename = "accessToken")]
    pub access_token: String,
    /// Token expiry time as epoch milliseconds (or ISO timestamp string).
    /// Example: "2026-02-27T13:45:00+05:30" or epoch millis.
    #[serde(rename = "expiryTime")]
    pub expiry_time: serde_json::Value,
}

impl fmt::Debug for DhanGenerateTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DhanGenerateTokenResponse")
            .field("dhan_client_id", &self.dhan_client_id)
            .field("access_token", &"[REDACTED]")
            .field("expiry_time", &self.expiry_time)
            .finish()
    }
}

/// Legacy wrapped response format (kept for renewToken compatibility).
#[derive(Debug, Deserialize)]
pub struct DhanAuthResponse {
    pub status: String,
    pub data: Option<DhanAuthResponseData>,
    /// Error message present when `status != "success"`.
    #[serde(default)]
    pub remarks: Option<String>,
}

/// Data payload from a Dhan auth response (renewal endpoint).
#[derive(Deserialize)]
pub struct DhanAuthResponseData {
    /// JWT access token string.
    pub access_token: String,
    /// Token type (always "Bearer").
    pub token_type: String,
    /// Token validity in seconds (typically 86400 = 24 hours).
    pub expires_in: u32,
}

impl fmt::Debug for DhanAuthResponseData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DhanAuthResponseData")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// User Profile Response (GET /v2/profile)
// Source: docs/dhan-ref/02-authentication.md Section 2.5
// ---------------------------------------------------------------------------

/// Response from `GET /v2/profile` with `access-token` header.
///
/// Used for pre-market validation: check `dataPlan`, `activeSegment`,
/// and `tokenValidity` before trading begins.
///
/// `tokenValidity` format: `"DD/MM/YYYY HH:MM"` IST (NOT ISO format).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfileResponse {
    /// Dhan client ID.
    pub dhan_client_id: String,
    /// Token validity timestamp in `"DD/MM/YYYY HH:MM"` IST format.
    pub token_validity: String,
    /// Active trading segments (e.g., contains `"Derivative"` for F&O access).
    pub active_segment: String,
    /// DDPI status.
    #[serde(default)]
    pub ddpi: String,
    /// MTF (Margin Trading Facility) status.
    #[serde(default)]
    pub mtf: String,
    /// Data plan status (must be `"Active"` for market data access).
    pub data_plan: String,
    /// Data plan end, IST wall clock (documented shape
    /// `"2024-12-05 09:37:52.0"`); read by `auth::data_plan_validity`.
    #[serde(default)]
    pub data_validity: String,
}

// ---------------------------------------------------------------------------
// Static IP API Types (POST/PUT/GET /v2/ip/*)
// Source: docs/dhan-ref/02-authentication.md Section 2.4
// ---------------------------------------------------------------------------

/// Request body for `POST /v2/ip/setIP` — sets a static IP for order APIs.
///
/// Dhan requires static IP whitelisting for all Order API endpoints.
/// Supports both IPv4 and IPv6. Primary + Secondary IP per account.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetIpRequest {
    /// Dhan client ID.
    pub dhan_client_id: String,
    /// IP address to whitelist (IPv4 or IPv6).
    pub ip: String,
    /// IP slot: `"PRIMARY"` or `"SECONDARY"`.
    pub ip_flag: String,
}

/// Response from `POST /v2/ip/setIP`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetIpResponse {
    /// Status message from Dhan.
    #[serde(default)]
    pub status: String,
    /// Additional message or confirmation.
    #[serde(default)]
    pub message: String,
}

/// Request body for `PUT /v2/ip/modifyIP` — modifies the whitelisted IP.
///
/// WARNING: 7-day cooldown after modification. Do NOT modify during live trading.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModifyIpRequest {
    /// Dhan client ID.
    pub dhan_client_id: String,
    /// New IP address.
    pub ip: String,
    /// IP slot: `"PRIMARY"` or `"SECONDARY"`.
    pub ip_flag: String,
}

/// Response from `PUT /v2/ip/modifyIP`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModifyIpResponse {
    /// Status message from Dhan.
    #[serde(default)]
    pub status: String,
    /// Additional message or confirmation.
    #[serde(default)]
    pub message: String,
}

/// Response from `GET /v2/ip/getIP` — retrieves current IP configuration.
///
/// Per Dhan auth API: response includes the registered whitelist IP plus
/// the server-detected source IP for the current request, a match status,
/// and an `ordersAllowed` flag. Per `.claude/rules/dhan/authentication.md`
/// rule 7, the static-IP enforcement effective 2026-04-01 means orders
/// from unregistered IPs are REJECTED by the exchange — the pre-market
/// boot gate MUST verify `orders_allowed == true` before spawning the
/// order path.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetIpResponse {
    /// Currently whitelisted IP address.
    #[serde(default)]
    pub ip: String,
    /// IP slot: `"PRIMARY"` or `"SECONDARY"`.
    #[serde(default)]
    pub ip_flag: String,
    /// Last modification date for primary IP.
    #[serde(default)]
    pub modify_date_primary: String,
    /// Last modification date for secondary IP.
    #[serde(default)]
    pub modify_date_secondary: String,
    /// Server-detected source IP for the current request.
    ///
    /// Field name in Dhan JSON is `detectedIP` (uppercase IP),
    /// inconsistent with the camelCase convention used elsewhere
    /// in the response — explicit `rename` required.
    #[serde(default, rename = "detectedIP")]
    pub detected_ip: String,
    /// Match status between `ip` and `detected_ip`.
    ///
    /// Observed values: `"MATCH"`, `"MISMATCH"`. Treat any unknown
    /// value as MISMATCH for safety (orders MUST NOT be placed when
    /// the match status is ambiguous).
    #[serde(default)]
    pub ip_match_status: String,
    /// Whether orders may be placed from the current IP.
    ///
    /// Effective 2026-04-01 the exchange REJECTS orders from
    /// unregistered IPs. This flag is the authoritative pre-trade
    /// gate; do NOT infer order eligibility from `ip_match_status`
    /// alone.
    #[serde(default)]
    pub orders_allowed: bool,
}

// ---------------------------------------------------------------------------
// Shared-token adoption: reading a JWT's own expiry
// ---------------------------------------------------------------------------

/// Decode a base64url segment with no padding — the JWT wire form.
///
/// Hand-rolled rather than taking a dependency: this reads ONE integer out of
/// a token we already hold, a new dependency root needs operator approval per
/// CLAUDE.md, and the alternative (guessing an expiry) is the thing that must
/// not happen. Returns `None` on any byte outside the alphabet or a length
/// that cannot be a whole number of bytes.
fn decode_base64url_nopad(segment: &str) -> Option<Vec<u8>> {
    const fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }

    // A 4-char group carries 3 bytes; 2 and 3 leftover chars carry 1 and 2.
    // A single leftover char is not a valid encoding of anything.
    if segment.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity(segment.len() / 4 * 3 + 2);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for byte in segment.bytes() {
        let v = value(byte)?;
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            // `try_from` rather than a cast with a lint exemption: the mask
            // already makes this lossless, so the fallible form costs nothing
            // and leaves no silenced lint for a later edit to widen behind.
            out.push(u8::try_from((acc >> bits) & 0xFF).ok()?);
        }
    }
    Some(out)
}

/// The `exp` claim of a JWT, as epoch seconds.
///
/// # Why this must be read rather than assumed
///
/// A token adopted from the shared SSM parameter arrives with no
/// `expires_in` — the mint response that carried it went to whoever minted it.
/// The only honest source for its expiry is the token itself.
///
/// Defaulting to "24 hours from now" would be worse than not adopting the
/// token at all: a token minted at 06:05 and adopted at 15:00 would be treated
/// as fresh until the following afternoon, so the renewal loop would sit idle
/// through the token's real expiry and the first symptom would be a 401 in the
/// middle of a session. Every failure path here therefore returns `None`, and
/// the caller declines to adopt.
#[must_use]
pub fn jwt_exp_epoch_seconds(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _signature = parts.next()?;
    if parts.next().is_some() {
        return None; // more than three segments is not a JWT
    }

    let bytes = decode_base64url_nopad(payload)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    json.get("exp")?.as_i64()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)] // APPROVED: test code
mod tests {
    use secrecy::{ExposeSecret, SecretString};

    use super::*;

    #[test]
    fn test_token_state_from_valid_response() {
        let response_data = DhanAuthResponseData {
            access_token: "test-jwt-token-value".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let state = TokenState::from_response(&response_data);

        assert_eq!(state.access_token().expose_secret(), "test-jwt-token-value");
        assert!(state.is_valid());
        assert!(state.expires_at() > state.issued_at());
    }

    #[test]
    fn test_token_state_expiry_calculation() {
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400, // 24 hours
        };

        let state = TokenState::from_response(&response_data);
        let duration = state.expires_at() - state.issued_at();

        // Should be ~24 hours (86400 seconds)
        assert_eq!(duration.num_seconds(), 86400);
    }

    #[test]
    fn test_token_state_no_refresh_before_window() {
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let state = TokenState::from_response(&response_data);

        // Just created — should NOT need refresh yet (refresh window is 1h before expiry)
        assert!(!state.needs_refresh(1));
    }

    #[test]
    fn test_token_state_time_until_refresh() {
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let state = TokenState::from_response(&response_data);
        let until_refresh = state.time_until_refresh(1);

        // Should be approximately 23 hours (82800 seconds) from now
        assert!(until_refresh.as_secs() > 82000);
        assert!(until_refresh.as_secs() < 83000);
    }

    #[test]
    fn test_token_debug_redacted() {
        let response_data = DhanAuthResponseData {
            access_token: "super-secret-jwt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let state = TokenState::from_response(&response_data);
        let debug_output = format!("{state:?}");

        assert!(debug_output.contains("[REDACTED]"));
        assert!(!debug_output.contains("super-secret-jwt"));
    }

    #[test]
    fn test_credentials_debug_redacted() {
        let creds = DhanCredentials {
            client_id: SecretString::from("my-client-id".to_string()),
            client_secret: SecretString::from("my-secret".to_string()),
            totp_secret: SecretString::from("base32secret".to_string()),
        };

        let debug_output = format!("{creds:?}");

        assert!(debug_output.contains("[REDACTED]"));
        assert!(!debug_output.contains("my-client-id"));
        assert!(!debug_output.contains("my-secret"));
        assert!(!debug_output.contains("base32secret"));
    }

    #[test]
    fn test_questdb_credentials_debug_redacted() {
        let creds = QuestDbCredentials {
            pg_user: SecretString::from("questdb-admin".to_string()),
            pg_password: SecretString::from("super-secret-pw".to_string()),
        };

        let debug_output = format!("{creds:?}");

        assert!(debug_output.contains("[REDACTED]"));
        assert!(!debug_output.contains("questdb-admin"));
        assert!(!debug_output.contains("super-secret-pw"));
    }

    #[test]
    fn test_token_age_hours_just_created() {
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let state = TokenState::from_response(&response_data);
        let age = state.age_hours();

        // Just created — age should be very close to 0
        assert!(age < 0.1);
    }

    #[test]
    fn test_ssm_path_construction() {
        use tickvault_common::constants::{
            DHAN_CLIENT_ID_SECRET, SSM_DHAN_SERVICE, SSM_SECRET_BASE_PATH,
        };

        let environment = "dev";
        let path = format!(
            "{}/{}/{}/{}",
            SSM_SECRET_BASE_PATH, environment, SSM_DHAN_SERVICE, DHAN_CLIENT_ID_SECRET
        );

        assert_eq!(path, "/tickvault/dev/dhan/client-id");
    }

    #[test]
    fn test_ssm_path_prod_environment() {
        use tickvault_common::constants::{
            DHAN_CLIENT_SECRET_SECRET, SSM_DHAN_SERVICE, SSM_SECRET_BASE_PATH,
        };

        let environment = "prod";
        let path = format!(
            "{}/{}/{}/{}",
            SSM_SECRET_BASE_PATH, environment, SSM_DHAN_SERVICE, DHAN_CLIENT_SECRET_SECRET
        );

        assert_eq!(path, "/tickvault/prod/dhan/client-secret");
    }

    #[test]
    fn test_dhan_auth_response_deserialize_success() {
        let json = r#"{
            "status": "success",
            "data": {
                "access_token": "jwt-value",
                "token_type": "Bearer",
                "expires_in": 86400
            }
        }"#;

        let response: DhanAuthResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.status, "success");
        let data = response.data.expect("data should be present");
        assert_eq!(data.access_token, "jwt-value");
        assert_eq!(data.token_type, "Bearer");
        assert_eq!(data.expires_in, 86400);
    }

    #[test]
    fn test_dhan_auth_response_deserialize_error() {
        let json = r#"{
            "status": "failure",
            "data": null,
            "remarks": "Invalid TOTP code"
        }"#;

        let response: DhanAuthResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.status, "failure");
        assert!(response.data.is_none());
        assert_eq!(response.remarks.as_deref(), Some("Invalid TOTP code"));
    }

    // -----------------------------------------------------------------------
    // CRITICAL gap tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_state_is_valid_returns_false_when_expired() {
        // Construct a TokenState with expires_at in the past.
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let state = TokenState {
            access_token: SecretString::from("expired-token".to_string()),
            expires_at: now_ist - Duration::seconds(60), // expired 1 minute ago
            issued_at: now_ist - Duration::hours(25),    // issued 25 hours ago
        };

        assert!(
            !state.is_valid(),
            "Token with past expires_at must not be valid"
        );
    }

    #[test]
    fn test_token_state_needs_refresh_returns_true_inside_window() {
        // Token with expires_in=3600 (1 hour from now).
        // With refresh_before_expiry_hours=1, the refresh threshold is
        // expires_at - 1h = now, so needs_refresh(1) should return true.
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600, // 1 hour
        };

        let state = TokenState::from_response(&response_data);

        // refresh window = 1 hour before expiry. Token expires in 1 hour,
        // so the refresh threshold is approximately now. needs_refresh should be true.
        assert!(
            state.needs_refresh(1),
            "Token expiring in 1h with 1h refresh window should need refresh"
        );
    }

    #[test]
    fn test_token_state_needs_refresh_returns_true_when_expired() {
        // Construct a TokenState that has already expired.
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let state = TokenState {
            access_token: SecretString::from("expired-token".to_string()),
            expires_at: now_ist - Duration::hours(2), // expired 2 hours ago
            issued_at: now_ist - Duration::hours(26),
        };

        assert!(
            state.needs_refresh(1),
            "An expired token should always need refresh"
        );
    }

    // -----------------------------------------------------------------------
    // HIGH gap tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_state_time_until_refresh_returns_zero_when_past_window() {
        // Token with 30 minutes left, refresh_before_expiry=1h.
        // Refresh threshold = expires_at - 1h, which is 30 min in the past.
        // time_until_refresh should return Duration::ZERO.
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let state = TokenState {
            access_token: SecretString::from("token".to_string()),
            expires_at: now_ist + Duration::minutes(30), // 30 min left
            issued_at: now_ist - Duration::hours(23) - Duration::minutes(30),
        };

        let until_refresh = state.time_until_refresh(1); // 1h window
        assert_eq!(
            until_refresh,
            std::time::Duration::ZERO,
            "Past the refresh window should return Duration::ZERO"
        );
    }

    #[test]
    fn test_generate_token_request_serializes_correctly() {
        let request = GenerateTokenRequest {
            dhan_client_id: "test-client-id".to_string(),
            pin: "123456".to_string(), // secret-scan-ignore: made-up PIN in a test
            totp: "654321".to_string(),
        };

        let json_value: serde_json::Value =
            serde_json::to_value(&request).expect("should serialize");

        // Verify the serialized field names match Dhan API expectations (camelCase).
        assert_eq!(json_value["dhanClientId"], "test-client-id");
        assert_eq!(json_value["pin"], "123456");
        assert_eq!(json_value["totp"], "654321");

        // Verify no extra fields are present
        let obj = json_value.as_object().expect("should be an object");
        assert_eq!(
            obj.len(),
            3,
            "GenerateTokenRequest should have exactly 3 fields"
        );
    }

    #[test]
    fn test_renew_token_request_serializes_correctly() {
        let request = RenewTokenRequest {
            client_id: "renew-client-id".to_string(),
            totp: "654321".to_string(),
        };

        let json_value: serde_json::Value =
            serde_json::to_value(&request).expect("should serialize");

        assert_eq!(json_value["client_id"], "renew-client-id");
        assert_eq!(json_value["totp"], "654321");

        let obj = json_value.as_object().expect("should be an object");
        assert_eq!(
            obj.len(),
            2,
            "RenewTokenRequest should have exactly 2 fields"
        );
    }

    #[test]
    fn test_dhan_auth_response_data_debug_redacted() {
        let data = DhanAuthResponseData {
            access_token: "super-secret-jwt-value-12345".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let debug_output = format!("{data:?}");

        assert!(
            debug_output.contains("[REDACTED]"),
            "Debug output must show [REDACTED] for access_token"
        );
        assert!(
            !debug_output.contains("super-secret-jwt-value-12345"),
            "Debug output must NOT contain the raw access_token value"
        );
        // token_type and expires_in should still be visible
        assert!(
            debug_output.contains("Bearer"),
            "Debug output should show token_type"
        );
        assert!(
            debug_output.contains("86400"),
            "Debug output should show expires_in"
        );
    }

    // -----------------------------------------------------------------------
    // MEDIUM gap tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_token_state_from_response_with_zero_expires_in() {
        let response_data = DhanAuthResponseData {
            access_token: "zero-expiry-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 0,
        };

        let state = TokenState::from_response(&response_data);

        // expires_in=0 means the token expires at issuance time.
        // By the time we check, it should already be invalid (or at the boundary).
        // is_valid checks now_ist < expires_at, and now_ist >= issued_at == expires_at.
        assert!(
            !state.is_valid(),
            "Token with zero expires_in should be expired immediately"
        );
        assert_eq!(
            state.expires_at(),
            state.issued_at(),
            "With zero expires_in, expires_at should equal issued_at"
        );
    }

    #[test]
    fn test_token_state_from_response_with_max_expires_in() {
        let response_data = DhanAuthResponseData {
            access_token: "max-expiry-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: u32::MAX,
        };

        // Must not panic due to overflow in Duration::seconds(i64::from(u32::MAX))
        let state = TokenState::from_response(&response_data);

        // u32::MAX = 4294967295 seconds (~136 years). Token should be valid.
        assert!(
            state.is_valid(),
            "Token with u32::MAX expires_in should be valid"
        );
        assert!(
            state.expires_at() > state.issued_at(),
            "expires_at must be after issued_at"
        );
    }

    #[test]
    fn test_token_state_needs_refresh_with_zero_window() {
        // Fresh 24h token with refresh_before_expiry_hours=0.
        // Refresh threshold = expires_at - 0h = expires_at.
        // Since now < expires_at, needs_refresh(0) should be false.
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400, // 24 hours
        };

        let state = TokenState::from_response(&response_data);

        assert!(
            !state.needs_refresh(0),
            "Fresh 24h token with zero refresh window should NOT need refresh"
        );
    }

    #[test]
    fn test_token_state_needs_refresh_with_window_larger_than_expiry() {
        // 24h token with refresh_before_expiry_hours=48.
        // Refresh threshold = expires_at - 48h, which is 24 hours in the PAST.
        // Since now > threshold, needs_refresh(48) should be true immediately.
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400, // 24 hours
        };

        let state = TokenState::from_response(&response_data);

        assert!(
            state.needs_refresh(48),
            "24h token with 48h refresh window should immediately need refresh"
        );
    }

    #[test]
    fn test_dhan_auth_response_deserialize_missing_remarks() {
        // JSON without a "remarks" field at all — should deserialize fine
        // because remarks has #[serde(default)].
        let json = r#"{
            "status": "success",
            "data": {
                "access_token": "jwt-value",
                "token_type": "Bearer",
                "expires_in": 86400
            }
        }"#;

        let response: DhanAuthResponse =
            serde_json::from_str(json).expect("should deserialize without remarks field");
        assert_eq!(response.status, "success");
        assert!(
            response.remarks.is_none(),
            "Missing remarks field should deserialize as None"
        );
        assert!(response.data.is_some());
    }

    // -----------------------------------------------------------------------
    // parse_expiry_time tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_expiry_time_epoch_millis_number() {
        // 1772113432557 > 10_000_000_000 -> millis -> divides by 1000
        let val = serde_json::json!(1772113432557_i64);
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_epoch_seconds_number() {
        let val = serde_json::json!(1772113432_i64);
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_iso8601_string() {
        let val = serde_json::json!("2026-02-27T13:45:00+05:30");
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_naive_datetime_string() {
        let val = serde_json::json!("2026-02-27T13:45:00");
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_documented_millisecond_string_is_parsed_exactly() {
        // The shape docs/dhan-ref/02-authentication.md documents for
        // generateAccessToken. Before 2026-10-26 this returned None and the
        // caller silently assumed now + 24 h.
        let val = serde_json::json!("2026-01-01T09:30:15.000");
        let parsed = parse_expiry_time(&val);
        assert_eq!(
            parsed.map(|dt| dt.to_rfc3339()),
            Some("2026-01-01T09:30:15+05:30".to_string())
        );
        let with_millis = serde_json::json!("2026-01-01T09:30:15.250");
        assert_eq!(
            parse_expiry_time(&with_millis).map(|dt| dt.timestamp_subsec_millis()),
            Some(250)
        );
    }

    #[test]
    fn test_parse_expiry_time_epoch_millis_as_string() {
        let val = serde_json::json!("1772113432557");
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_epoch_seconds_as_string() {
        let val = serde_json::json!("1772113432");
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_invalid_string_returns_none() {
        let val = serde_json::json!("not-a-date");
        assert!(parse_expiry_time(&val).is_none());
    }

    #[test]
    fn test_parse_expiry_time_null_returns_none() {
        let val = serde_json::Value::Null;
        assert!(parse_expiry_time(&val).is_none());
    }

    #[test]
    fn test_parse_expiry_time_bool_returns_none() {
        let val = serde_json::json!(true);
        assert!(parse_expiry_time(&val).is_none());
    }

    // -----------------------------------------------------------------------
    // from_generate_response tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_from_generate_response_with_epoch_millis_expiry() {
        // Dynamic future timestamp (+12h, strictly within (now, now + 48h]).
        let future_ms = (chrono::Utc::now() + chrono::Duration::hours(12)).timestamp_millis();
        let response = DhanGenerateTokenResponse {
            dhan_client_id: "test-client".to_string(),
            access_token: "test-jwt".to_string(),
            expiry_time: serde_json::json!(future_ms),
        };
        let state = TokenState::from_generate_response(&response);
        assert_eq!(state.access_token().expose_secret(), "test-jwt");
        assert!(state.is_valid());
        let hours = (state.expires_at() - state.issued_at()).num_hours();
        assert!((11..=12).contains(&hours), "Expected ~12h, got {hours}h");
    }

    #[test]
    fn test_from_generate_response_rejects_expired_and_far_future_expiry_with_24h_fallback() {
        let past_ms = (chrono::Utc::now() - chrono::Duration::hours(2)).timestamp_millis();
        let past = TokenState::from_generate_response(&DhanGenerateTokenResponse {
            dhan_client_id: "test-client".to_string(),
            access_token: "test-jwt".to_string(),
            expiry_time: serde_json::json!(past_ms),
        });
        assert!(past.is_valid(), "expired expiryTime must fall back to 24h");
        let past_hours = (past.expires_at() - past.issued_at()).num_hours();
        assert!(
            (23..=25).contains(&past_hours),
            "Expected ~24h fallback, got {past_hours}h"
        );

        let distant_ms = (chrono::Utc::now() + chrono::Duration::days(30)).timestamp_millis();
        let distant = TokenState::from_generate_response(&DhanGenerateTokenResponse {
            dhan_client_id: "test-client".to_string(),
            access_token: "test-jwt".to_string(),
            expiry_time: serde_json::json!(distant_ms),
        });
        assert!(distant.is_valid());
        let distant_hours = (distant.expires_at() - distant.issued_at()).num_hours();
        assert!(
            (23..=25).contains(&distant_hours),
            "far-future (+30d) expiryTime must fall back to 24h, got {distant_hours}h"
        );
    }

    #[test]
    fn test_from_generate_response_with_unparsable_expiry_defaults_24h() {
        let response = DhanGenerateTokenResponse {
            dhan_client_id: "test-client".to_string(),
            access_token: "test-jwt".to_string(),
            expiry_time: serde_json::json!("garbage"),
        };
        let state = TokenState::from_generate_response(&response);
        assert_eq!(state.access_token().expose_secret(), "test-jwt");
        assert!(state.is_valid());
        // Should have ~24 hour validity
        let duration = state.expires_at() - state.issued_at();
        let hours = duration.num_hours();
        assert!((23..=25).contains(&hours), "Expected ~24h, got {hours}h");
    }

    #[test]
    fn test_from_generate_response_with_null_expiry_defaults_24h() {
        let response = DhanGenerateTokenResponse {
            dhan_client_id: "test-client".to_string(),
            access_token: "test-jwt".to_string(),
            expiry_time: serde_json::Value::Null,
        };
        let state = TokenState::from_generate_response(&response);
        assert!(state.is_valid());
        let duration = state.expires_at() - state.issued_at();
        let hours = duration.num_hours();
        assert!((23..=25).contains(&hours));
    }

    // -----------------------------------------------------------------------
    // DhanGenerateTokenResponse deserialization tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_dhan_generate_token_response_deserialize() {
        let json = r#"{
            "dhanClientId": "1234567890",
            "accessToken": "jwt-token-value",
            "expiryTime": 1772113432557
        }"#;
        let response: DhanGenerateTokenResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.dhan_client_id, "1234567890");
        assert_eq!(response.access_token, "jwt-token-value");
    }

    #[test]
    fn test_dhan_generate_token_response_debug_redacted() {
        let response = DhanGenerateTokenResponse {
            dhan_client_id: "client-123".to_string(),
            access_token: "super-secret-token".to_string(),
            expiry_time: serde_json::json!(1772113432557_i64),
        };
        let debug = format!("{response:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("super-secret-token"));
    }

    // -----------------------------------------------------------------------
    // UserProfileResponse tests (A1)
    // -----------------------------------------------------------------------

    #[test]
    fn test_user_profile_response_deserializes() {
        let json = r#"{
            "dhanClientId": "1000000001",
            "tokenValidity": "17/03/2026 23:59",
            "activeSegment": "Equity, Derivative",
            "ddpi": "Active",
            "mtf": "Active",
            "dataPlan": "Active",
            "dataValidity": "31/12/2026"
        }"#;

        let profile: UserProfileResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(profile.dhan_client_id, "1000000001");
        assert_eq!(profile.token_validity, "17/03/2026 23:59");
        assert!(profile.active_segment.contains("Derivative"));
        assert_eq!(profile.data_plan, "Active");
    }

    #[test]
    fn test_user_profile_token_validity_format() {
        // tokenValidity is DD/MM/YYYY HH:MM IST, NOT ISO format
        let json = r#"{
            "dhanClientId": "1000000001",
            "tokenValidity": "17/03/2026 23:59",
            "activeSegment": "Equity",
            "dataPlan": "Active"
        }"#;

        let profile: UserProfileResponse = serde_json::from_str(json).expect("should deserialize");
        // Must contain "/" separators (DD/MM/YYYY), not "-" (ISO)
        assert!(
            profile.token_validity.contains('/'),
            "tokenValidity must be DD/MM/YYYY format, got: {}",
            profile.token_validity
        );
    }

    // -----------------------------------------------------------------------
    // IP API types tests (A4)
    // -----------------------------------------------------------------------

    #[test]
    fn test_set_ip_request_serializes() {
        let request = SetIpRequest {
            dhan_client_id: "1000000001".to_string(),
            ip: "203.0.113.42".to_string(),
            ip_flag: "PRIMARY".to_string(),
        };

        let json_value: serde_json::Value =
            serde_json::to_value(&request).expect("should serialize");

        assert_eq!(json_value["dhanClientId"], "1000000001");
        assert_eq!(json_value["ip"], "203.0.113.42");
        assert_eq!(json_value["ipFlag"], "PRIMARY");
    }

    #[test]
    fn test_get_ip_response_deserializes() {
        let json = r#"{
            "ip": "203.0.113.42",
            "ipFlag": "PRIMARY",
            "modifyDatePrimary": "2026-01-15",
            "modifyDateSecondary": "",
            "detectedIP": "203.0.113.42",
            "ipMatchStatus": "MATCH",
            "ordersAllowed": true
        }"#;

        let response: GetIpResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.ip, "203.0.113.42");
        assert_eq!(response.ip_flag, "PRIMARY");
        assert_eq!(response.modify_date_primary, "2026-01-15");
        assert_eq!(response.detected_ip, "203.0.113.42");
        assert_eq!(response.ip_match_status, "MATCH");
        assert!(response.orders_allowed);
    }

    #[test]
    fn test_get_ip_response_mismatch_blocks_orders() {
        let json = r#"{
            "ip": "203.0.113.42",
            "ipFlag": "PRIMARY",
            "modifyDatePrimary": "2026-01-15",
            "modifyDateSecondary": "",
            "detectedIP": "198.51.100.7",
            "ipMatchStatus": "MISMATCH",
            "ordersAllowed": false
        }"#;

        let response: GetIpResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.ip, "203.0.113.42");
        assert_eq!(response.detected_ip, "198.51.100.7");
        assert_eq!(response.ip_match_status, "MISMATCH");
        assert!(!response.orders_allowed);
    }

    #[test]
    fn test_get_ip_response_detected_ip_uses_uppercase_rename() {
        // Sanity check: the Dhan field is `detectedIP` (uppercase IP),
        // not `detectedIp` (camelCase). If serde stops honouring the
        // explicit rename, this test breaks loudly instead of silently
        // returning an empty string at boot.
        let json = r#"{"detectedIP": "10.0.0.1"}"#;
        let response: GetIpResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.detected_ip, "10.0.0.1");

        let json_wrong_case = r#"{"detectedIp": "10.0.0.1"}"#;
        let response: GetIpResponse =
            serde_json::from_str(json_wrong_case).expect("should deserialize");
        assert_eq!(
            response.detected_ip, "",
            "the lowercase variant must NOT bind to detected_ip — Dhan uses uppercase IP"
        );
    }

    #[test]
    fn test_modify_ip_request_serializes_camel_case() {
        let request = ModifyIpRequest {
            dhan_client_id: "1000000001".to_string(),
            ip: "198.51.100.1".to_string(),
            ip_flag: "SECONDARY".to_string(),
        };

        let json_value: serde_json::Value =
            serde_json::to_value(&request).expect("should serialize");
        assert_eq!(json_value["dhanClientId"], "1000000001");
        assert_eq!(json_value["ipFlag"], "SECONDARY");
    }

    #[test]
    fn test_set_ip_response_deserializes() {
        let json = r#"{"status": "success", "message": "IP set successfully"}"#;
        let response: SetIpResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.status, "success");
    }

    #[test]
    fn test_modify_ip_response_deserializes() {
        let json = r#"{"status": "success", "message": "IP modified"}"#;
        let response: ModifyIpResponse = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(response.status, "success");
    }

    // =====================================================================
    // Additional coverage: parse_expiry_time edge cases, from_cached,
    // TelegramCredentials Debug, age_hours for old token, token accessors
    // =====================================================================

    #[test]
    fn test_parse_expiry_time_array_returns_none() {
        let val = serde_json::json!([1, 2, 3]);
        assert!(parse_expiry_time(&val).is_none());
    }

    #[test]
    fn test_parse_expiry_time_object_returns_none() {
        let val = serde_json::json!({"key": "value"});
        assert!(parse_expiry_time(&val).is_none());
    }

    #[test]
    fn test_parse_expiry_time_negative_epoch_returns_none() {
        // Negative epoch is technically valid but very old
        let val = serde_json::json!(-1);
        // DateTime::from_timestamp should handle negatives (before epoch)
        let result = parse_expiry_time(&val);
        // Negative epoch IS valid in chrono, so this should succeed
        if let Some(dt) = result {
            assert!(dt.timestamp() < 0);
        }
    }

    #[test]
    fn test_parse_expiry_time_zero_epoch() {
        let val = serde_json::json!(0);
        let result = parse_expiry_time(&val);
        assert!(result.is_some());
    }

    #[test]
    fn test_parse_expiry_time_float_number_returns_none() {
        // JSON float numbers cannot be converted to i64
        let val = serde_json::json!(1772113432.557);
        let result = parse_expiry_time(&val);
        // serde_json Number::as_i64() returns None for floats
        assert!(result.is_none());
    }

    #[test]
    fn test_token_state_from_cached() {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let expires = now_ist + Duration::hours(24);
        let state = TokenState::from_cached(
            SecretString::from("cached-jwt".to_string()),
            expires,
            now_ist,
        );
        assert_eq!(state.access_token().expose_secret(), "cached-jwt");
        assert_eq!(state.expires_at(), expires);
        assert_eq!(state.issued_at(), now_ist);
        assert!(state.is_valid());
    }

    #[test]
    fn test_token_state_age_hours_old_token() {
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let state = TokenState {
            access_token: SecretString::from("old-token".to_string()),
            expires_at: now_ist + Duration::hours(1),
            issued_at: now_ist - Duration::hours(10),
        };
        let age = state.age_hours();
        // Should be approximately 10 hours
        assert!(age > 9.9 && age < 10.1, "age should be ~10h, got {age}");
    }

    #[test]
    fn test_telegram_credentials_debug_redacted() {
        let creds = TelegramCredentials {
            bot_token: SecretString::from("123456:ABC-DEF".to_string()),
            chat_id: SecretString::from("-1001234567890".to_string()),
        };
        let debug = format!("{creds:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("123456:ABC"));
        assert!(!debug.contains("-1001234567890"));
    }

    #[test]
    fn test_user_profile_response_missing_optional_fields() {
        // Only required fields
        let json = r#"{
            "dhanClientId": "1000000001",
            "tokenValidity": "17/03/2026 23:59",
            "activeSegment": "Equity",
            "dataPlan": "Active"
        }"#;
        let profile: UserProfileResponse = serde_json::from_str(json).unwrap();
        assert_eq!(profile.ddpi, ""); // #[serde(default)]
        assert_eq!(profile.mtf, "");
        assert_eq!(profile.data_validity, "");
    }

    #[test]
    fn test_get_ip_response_missing_optional_fields() {
        let json = r#"{}"#;
        let response: GetIpResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.ip, "");
        assert_eq!(response.ip_flag, "");
        assert_eq!(response.modify_date_primary, "");
        assert_eq!(response.modify_date_secondary, "");
        assert_eq!(response.detected_ip, "");
        assert_eq!(response.ip_match_status, "");
        // SAFETY: when Dhan omits `ordersAllowed` we default to `false`.
        // The boot gate MUST treat "absent" identically to "denied" so
        // a malformed response cannot accidentally allow order flow.
        assert!(!response.orders_allowed);
    }

    #[test]
    fn test_set_ip_response_missing_optional_fields() {
        let json = r#"{}"#;
        let response: SetIpResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.status, "");
        assert_eq!(response.message, "");
    }

    #[test]
    fn test_modify_ip_request_debug_format() {
        let req = ModifyIpRequest {
            dhan_client_id: "1000000001".to_string(),
            ip: "198.51.100.1".to_string(),
            ip_flag: "PRIMARY".to_string(),
        };
        let debug = format!("{req:?}");
        assert!(debug.contains("ModifyIpRequest"));
        assert!(debug.contains("198.51.100.1"));
    }

    #[test]
    fn test_token_state_needs_refresh_with_very_large_window() {
        // Very large window (u64::MAX), should still not panic
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let state = TokenState::from_response(&response_data);
        // Window is clamped to 8760, so should need refresh immediately
        // since 8760h > 24h token validity
        assert!(state.needs_refresh(u64::MAX));
    }

    #[test]
    fn test_token_state_time_until_refresh_with_very_large_window() {
        let response_data = DhanAuthResponseData {
            access_token: "token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };
        let state = TokenState::from_response(&response_data);
        // Very large window clamped to 8760, past refresh → ZERO
        assert_eq!(
            state.time_until_refresh(u64::MAX),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn test_dhan_generate_token_response_with_string_expiry_time() {
        let json = r#"{
            "dhanClientId": "1234567890",
            "accessToken": "jwt-token-value",
            "expiryTime": "2026-02-27T13:45:00"
        }"#;
        let response: DhanGenerateTokenResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.dhan_client_id, "1234567890");
        assert!(response.expiry_time.is_string());
    }
}

#[cfg(test)]
mod shared_token_expiry_tests {
    use chrono::{DateTime, Datelike, Duration, Utc};

    /// A millisecond `exp` must be REFUSED, not adopted with a wrong expiry.
    ///
    /// # The failure this pins shut
    ///
    /// `exp > now` alone accepts `{"exp":1786800000000}` — an exp in
    /// milliseconds. chrono's range runs to roughly year 262000, so it parses
    /// into the year 58500, sails past "is it in the future?", and the token is
    /// adopted with an expiry ~56,000 years out. Every downstream decision is
    /// expiry-anchored, so `needs_refresh` never fires, the renewal loop sleeps
    /// through the real 06:05 expiry, and the first symptom is a 401
    /// mid-session — exactly the failure the adoption path was written to
    /// remove.
    ///
    /// This decoder is deliberately NOT where the bound lives: `exp` really is
    /// what the claim says, and a decoder that silently rescaled it would hide
    /// a vendor change. The bound belongs at the adoption site, and this test
    /// records the raw value so the two cannot drift apart.
    #[test]
    fn test_a_millisecond_exp_is_returned_verbatim_for_the_caller_to_reject() {
        let ms = 1_786_800_000_000_i64;
        let token = jwt_with_payload(&format!("{{\"exp\":{ms}}}"));
        assert_eq!(
            jwt_exp_epoch_seconds(&token),
            Some(ms),
            "the decoder must report the claim as written — rescaling here \
             would mask a vendor unit change instead of surfacing it"
        );

        // And the value really does land absurdly far in the future, which is
        // what makes an unbounded `exp > now` check dangerous.
        let as_dt = chrono::DateTime::from_timestamp(ms, 0)
            .expect("chrono accepts it — that is the whole problem");
        assert!(
            as_dt.year() > 50_000,
            "if chrono ever rejected this the adoption bound would be \
             redundant; it does not, so the bound is load-bearing"
        );
    }

    /// The plausible-token ceiling must sit between a real token and the
    /// millisecond band.
    ///
    /// Dhan tokens are 24-hour. The adoption site rejects anything beyond 48h.
    /// This pins that the chosen ceiling actually separates the two cases —
    /// a ceiling of, say, 100 years would pass this file's other tests while
    /// admitting the entire millisecond band.
    #[test]
    fn test_the_48h_ceiling_separates_a_real_token_from_a_millisecond_one() {
        let now = 1_786_800_000_i64; // seconds
        let ceiling = now + 48 * 3_600;

        // A real 24-hour Dhan token clears the bar.
        assert!(now + 24 * 3_600 < ceiling);
        // Even a generous 47-hour one does.
        assert!(now + 47 * 3_600 < ceiling);
        // The same instant expressed in milliseconds does not, by a mile.
        assert!(now * 1_000 > ceiling);
    }

    use super::{
        DhanGenerateTokenResponse, TokenState, decode_base64url_nopad, jwt_exp_epoch_seconds,
        parse_expiry_time,
    };

    /// Build a JWT-shaped string with the given payload JSON.
    fn jwt_with_payload(payload_json: &str) -> String {
        // Encode base64url without padding, mirroring the wire form.
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = payload_json.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            let idx = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
            let keep = chunk.len() + 1;
            for i in idx.iter().take(keep) {
                out.push(ALPHABET[*i as usize] as char);
            }
        }
        format!("header.{out}.signature")
    }

    #[test]
    fn test_decoder_round_trips_every_byte_length_remainder() {
        // The three remainder cases (0, 1, 2 bytes over a 3-byte group) are
        // where a hand-rolled decoder goes wrong, and they are silent when
        // they do — a truncated payload usually still parses as JSON right up
        // until the field you wanted is the one that got cut.
        for text in ["", "a", "ab", "abc", "abcd", "abcde", "abcdef"] {
            let jwt = jwt_with_payload(text);
            let payload = jwt.split('.').nth(1).expect("payload segment");
            let decoded = decode_base64url_nopad(payload).expect("decodes");
            assert_eq!(
                String::from_utf8_lossy(&decoded),
                text,
                "round-trip failed for {text:?} (len {})",
                text.len()
            );
        }
    }

    #[test]
    fn test_jwt_exp_epoch_seconds_reads_the_exp_claim() {
        let jwt = jwt_with_payload(r#"{"exp":1786800000,"sub":"x"}"#);
        assert_eq!(jwt_exp_epoch_seconds(&jwt), Some(1_786_800_000));
    }

    #[test]
    fn test_jwt_exp_epoch_seconds_declines_every_malformed_shape() {
        // Each of these must return None so the caller falls back to its
        // existing paths. Adopting a token with an INVENTED expiry is the one
        // outcome that is worse than not adopting it: the renewal loop would
        // sleep through the real expiry and the first symptom would be a 401
        // mid-session, which is exactly the failure this whole change exists
        // to remove.
        for (token, why) in [
            ("", "empty"),
            ("notajwt", "no dots"),
            ("a.b", "two segments"),
            ("a.b.c.d", "four segments"),
            ("header..signature", "empty payload"),
            ("header.!!!!.signature", "payload outside the alphabet"),
            (
                "header.A.signature",
                "payload length 1 mod 4 — not decodable",
            ),
        ] {
            assert_eq!(
                jwt_exp_epoch_seconds(token),
                None,
                "accepted a malformed token ({why}): {token:?}"
            );
        }
        // Structurally fine, but the claim is absent or the wrong type.
        for payload in [
            r#"{"sub":"x"}"#,
            r#"{"exp":"1786800000"}"#,
            r#"{"exp":null}"#,
            r#"{"exp":1.5}"#,
            "not json at all",
            "[]",
        ] {
            let jwt = jwt_with_payload(payload);
            assert_eq!(
                jwt_exp_epoch_seconds(&jwt),
                None,
                "accepted a payload with no usable exp: {payload}"
            );
        }
    }

    #[test]
    fn test_a_negative_or_zero_exp_is_returned_not_swallowed() {
        // The decoder's job is to report what the token says. Deciding that a
        // past expiry means "do not adopt" belongs to the caller, which can
        // log the reason; swallowing it here would make an expired token
        // indistinguishable from an unparseable one.
        let jwt = jwt_with_payload(r#"{"exp":0}"#);
        assert_eq!(jwt_exp_epoch_seconds(&jwt), Some(0));
        let jwt = jwt_with_payload(r#"{"exp":-1}"#);
        assert_eq!(jwt_exp_epoch_seconds(&jwt), Some(-1));
    }

    /// Any value an `expiryTime` can hold: numbers over the whole range and at
    /// the first and last date there is, text of every shape, other JSON.
    fn any_expiry_value() -> impl proptest::strategy::Strategy<Value = serde_json::Value> {
        use proptest::prelude::*;
        let first = DateTime::<Utc>::MIN_UTC.timestamp();
        let last = DateTime::<Utc>::MAX_UTC.timestamp();
        let secs = prop_oneof![
            any::<i64>(),
            (first - 100_000)..(first + 100_000),
            (last - 100_000)..(last + 100_000),
            Just(i64::MIN),
            Just(i64::MAX),
            (-200_000i64..200_000).prop_map(|near| Utc::now().timestamp() + near),
        ];
        let dates = (-300_000i32..300_000, 0u32..14, 0u32..33, 0u32..26, 0u32..62)
            .prop_map(|(y, mo, d, h, s)| format!("{y:+}-{mo:02}-{d:02}T{h:02}:59:{s:02}"));
        prop_oneof![
            secs.clone().prop_map(|n| serde_json::json!(n)),
            secs.clone()
                .prop_map(|n| serde_json::json!(n.saturating_mul(1_000))),
            secs.prop_map(|n| serde_json::json!(n.to_string())),
            any::<u64>().prop_map(|n| serde_json::json!(n)),
            any::<f64>().prop_map(|n| serde_json::json!(n)),
            dates.clone().prop_map(|d| serde_json::json!(d)),
            dates.prop_map(|d| serde_json::json!(format!("{d}+05:30"))),
            ".{0,40}".prop_map(|t| serde_json::json!(t)),
            any::<bool>().prop_map(|b| serde_json::json!(b)),
            Just(serde_json::Value::Null),
            Just(serde_json::json!({"a": [1]})),
        ]
    }

    proptest::proptest! {
        /// Whatever Dhan writes as the expiry, reading and printing it never
        /// panics, and the token never ends in the past or past 48 hours.
        #[test]
        fn proptest_from_generate_response_always_ends_inside_48_hours(
            expiry_time in any_expiry_value(),
        ) {
            if let Some(parsed) = parse_expiry_time(&expiry_time) {
                proptest::prop_assert!(!parsed.to_string().is_empty());
            }
            let before = Utc::now();
            let state = TokenState::from_generate_response(&DhanGenerateTokenResponse {
                dhan_client_id: "1".to_string(),
                access_token: "t".to_string(),
                expiry_time,
            });
            let after = Utc::now();
            let limit = after + Duration::hours(TokenState::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS);
            proptest::prop_assert!(state.expires_at() > before, "{}", state.expires_at());
            proptest::prop_assert!(state.expires_at() <= limit, "{}", state.expires_at());
        }

        /// A token's own expiry reads back exactly, whatever else it says.
        #[test]
        fn proptest_jwt_exp_epoch_seconds_reads_back_any_exp(
            exp in proptest::prelude::any::<i64>(),
            sub in ".{0,30}",
        ) {
            let payload = serde_json::json!({ "sub": sub, "exp": exp }).to_string();
            proptest::prop_assert_eq!(jwt_exp_epoch_seconds(&jwt_with_payload(&payload)), Some(exp));
        }

        /// Text that is no token never panics.
        #[test]
        fn proptest_jwt_exp_epoch_seconds_never_panics(
            text in "[A-Za-z0-9_.=+/ -]{0,80}",
            wild in ".{0,80}",
        ) {
            let _ = jwt_exp_epoch_seconds(&text);
            let _ = jwt_exp_epoch_seconds(&wild);
            let _ = jwt_exp_epoch_seconds(&format!("{text}.{wild}.{text}"));
            // Two dots and nothing else usable: no expiry is ever made up.
            proptest::prop_assert_eq!(jwt_exp_epoch_seconds(&format!("..{}", text.replace('.', ""))), None);
        }
    }
}
