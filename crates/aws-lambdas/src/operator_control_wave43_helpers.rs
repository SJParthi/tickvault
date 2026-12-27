//! Wave 43 (`PR26`) operator-portal hardening helpers extracted from
//! `operator_control.rs` to keep the root handler well under
//! `source_size_ratchet_guard`'s 10,000-line ceiling.

use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;

/// Maximum permitted `command_id` length on `command-status` (AWS SSM UUIDs are
/// 36 chars; 64 chars bounds arbitrary input cleanly).
pub(super) const MAX_COMMAND_ID_LEN: usize = 64;

/// Validates `command_id` on `command-status`: non-empty, ASCII `[A-Za-z0-9-]`
/// only, and at most [`MAX_COMMAND_ID_LEN`] characters.
#[must_use]
pub(super) fn is_valid_command_id(cid: &str) -> bool {
    !cid.is_empty()
        && cid.len() <= MAX_COMMAND_ID_LEN
        && cid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Minimum polling interval (milliseconds) between SSM command-invocation
/// polls so invalid, non-positive, or sub-100ms inputs never spin-loop AWS SSM.
pub(super) const MIN_POLL_INTERVAL_MS: u64 = 100;

/// True only when the request actually supplied a single valid
/// `Authorization: Bearer <non-blank>` string header (not missing, non-Bearer,
/// blank, or duplicate-smuggled). Prevents unauthenticated requests from
/// triggering SSM `GetParameter` rotation rereads (`newer_control_secret`).
#[must_use]
pub(super) fn has_supplied_auth_header(headers: &Value) -> bool {
    super::authorization_header(headers)
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|tok| !tok.trim().is_empty())
}

/// Aligns `capture_window_now` with `data_destructive_locked_now` so late
/// evening Muhurat sessions crossing IST midnight keep the capture window
/// active throughout the post-midnight tail (`in_muhurat_up_window_raw`).
#[must_use]
pub(super) fn capture_window_with_muhurat_tail(
    in_day: bool,
    now_utc: DateTime<Utc>,
    muhurat_raw: &str,
) -> bool {
    in_day || crate::muhurat_window::in_muhurat_up_window_raw(now_utc, muhurat_raw)
}

static RE_PEM_PRIVATE_KEY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE\s+KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE\s+KEY-----",
    )
    .ok()
});

static RE_PEM_PRIVATE_KEY_TRUNCATED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE\s+KEY-----[\s\S]*").ok());

static RE_BEARER_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=%-]{8,}").ok());

static RE_JWT_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{6,}\b").ok()
});

static RE_AWS_ACCESS_KEY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").ok());

static RE_GH_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:gh[opsru]_|github_pat_)[A-Za-z0-9_]{20,}\b").ok());

static RE_TG_BOT_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:bot)?[0-9]{8,10}:AA[A-Za-z0-9_-]{20,}\b").ok());

static RE_URL_CREDENTIALS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(postgres(?:ql)?|redis|https?)://[^\s:/@]+:[^\s/@]+@").ok());

const KV_SECRET_KEYS: &[&str] = &[
    "access[_-]?token",
    "refresh[_-]?token",
    "auth[_-]?token",
    "session[_-]?token",
    "bot[_-]?token",
    "secret[_-]?access[_-]?key",
    "secret[_-]?key",
    "private[_-]?key",
    "api[_-]?key",
    "api[_-]?secret",
    "client[_-]?secret",
    "totp(?:[_-]?(?:secret|seed|code))?",
    "x[_-]?amz[_-]?security[_-]?token",
    "x[_-]?amz[_-]?signature",
    "qdb[_-]?sess",
    "set[_-]?cookie",
    "cookie",
    "password",
    "passwd",
    "pin",
    "secret",
    "token",
    "tok",
];

fn kv_secret_key_prefix_pattern() -> String {
    let joined = KV_SECRET_KEYS.join("|");
    format!(
        r"((?:\b|%3[Ff]|%26)(?:[A-Za-z0-9]+[_-])*(?:{joined}))\b((?:\\?[\x22\x27])?\s*(?:[:=]|%3[Dd])\s*)"
    )
}

static RE_KV_SECRET_JSON_ESCAPED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let key_pat = kv_secret_key_prefix_pattern();
    let pat = format!(r#"(?im){key_pat}\\"(?:\\\\.|\\[^"\r\n]|[^\\"\r\n])+(?:\\"|\r?$)"#);
    Regex::new(&pat).ok()
});

static RE_KV_SECRET_DBL_QUOTED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let key_pat = kv_secret_key_prefix_pattern();
    let pat = format!(r#"(?im){key_pat}"(?:\\.|[^"\r\n])+(?:"|\r?$)"#);
    Regex::new(&pat).ok()
});

static RE_KV_SECRET_SGL_QUOTED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let key_pat = kv_secret_key_prefix_pattern();
    let pat = format!(r"(?im){key_pat}'(?:\\.|[^'\r\n])+(?:'|\r?$)");
    Regex::new(&pat).ok()
});

static RE_KV_SECRET: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let key_pat = kv_secret_key_prefix_pattern();
    let pat = format!(
        r"(?i){key_pat}(?:\[REDACTED(?:-[A-Z-]+)?\]|[^\\\s\x22\x27&;,}}\)\]]|\\[^\x22\x27\s])+"
    );
    Regex::new(&pat).ok()
});

/// Scrubs known credential/secret patterns from SSM command `stdout_tail`
/// before returning output to the browser portal.
#[must_use]
pub(super) fn scrub_command_output(raw: &str) -> String {
    let mut out = crate::dhan_token_minter::scrub_multiline_secrets(raw);
    let rules: [(&LazyLock<Option<Regex>>, &str); 12] = [
        (&RE_PEM_PRIVATE_KEY, "[REDACTED-PRIVATE-KEY]"),
        (&RE_PEM_PRIVATE_KEY_TRUNCATED, "[REDACTED-PRIVATE-KEY]"),
        (&RE_URL_CREDENTIALS, "$1://[REDACTED]@"),
        (&RE_BEARER_TOKEN, "$1 [REDACTED]"),
        (&RE_KV_SECRET_JSON_ESCAPED, "$1$2\\\"[REDACTED]\\\""),
        (&RE_KV_SECRET_DBL_QUOTED, "$1$2\"[REDACTED]\""),
        (&RE_KV_SECRET_SGL_QUOTED, "$1$2'[REDACTED]'"),
        (&RE_KV_SECRET, "$1$2[REDACTED]"),
        (&RE_JWT_TOKEN, "[REDACTED-JWT]"),
        (&RE_AWS_ACCESS_KEY, "[REDACTED-AWS-KEY]"),
        (&RE_GH_TOKEN, "[REDACTED-GH-TOKEN]"),
        (&RE_TG_BOT_TOKEN, "[REDACTED-TG-TOKEN]"),
    ];
    for (re, replacement) in rules {
        if let Some(regex) = re.as_ref() {
            out = regex.replace_all(&out, replacement).into_owned();
        }
    }
    out
}

/// Runs remote shell dispatch + invocation polling with every individual
/// SSM SDK call wrapped in `tokio::time::timeout` capped by the remaining
/// `deadline`, so no single stalled SDK call can overrun `timeout_secs`.
pub(super) async fn ssm_shell_sync_bounded<SendFn, SendFut, PollFn, PollFut>(
    timeout_secs: f64,
    poll_interval_secs: f64,
    send_cmd: SendFn,
    mut poll_inv: PollFn,
) -> String
where
    SendFn: FnOnce() -> SendFut,
    SendFut: Future<Output = Result<String, String>>,
    PollFn: FnMut(String) -> PollFut,
    PollFut: Future<Output = Result<(String, String, String), String>>,
{
    let Some(total_budget) = Duration::try_from_secs_f64(timeout_secs)
        .ok()
        .filter(|d| !d.is_zero())
    else {
        return String::new();
    };
    let Some(deadline) = tokio::time::Instant::now().checked_add(total_budget) else {
        return String::new();
    };
    let min_poll = Duration::from_millis(MIN_POLL_INTERVAL_MS);
    let poll_step = Duration::try_from_secs_f64(poll_interval_secs)
        .ok()
        .map_or(min_poll, |d| d.max(min_poll));

    let cid = match tokio::time::timeout(total_budget, send_cmd()).await {
        Ok(Ok(cid)) => cid,
        Ok(Err(exc)) => {
            tracing::warn!(exc, "operator-portal ssm dispatch failed (box offline?)");
            return String::new();
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs,
                "operator-portal ssm dispatch timed out before deadline"
            );
            return String::new();
        }
    };

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(poll_step.min(remaining)).await;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, poll_inv(cid.clone())).await {
            Err(_) => {
                tracing::warn!(
                    timeout_secs,
                    "operator-portal ssm get_command_invocation timed out at deadline"
                );
                break;
            }
            Ok(Err(_)) => continue, // not registered yet
            Ok(Ok((status, stdout, stderr))) => {
                if matches!(
                    status.as_str(),
                    "Success" | "Failed" | "Cancelled" | "TimedOut" | "DeliveryTimedOut"
                ) {
                    return format!("{stdout}{stderr}");
                }
            }
        }
    }
    String::new()
}

/// Negative-cache cooldown (seconds) after a failed GitHub main-SHA fetch so
/// unauthenticated `GET /` traffic cannot stampede the GitHub API.
pub(super) const MAIN_SHA_FAIL_COOLDOWN_SECS: f64 = 15.0;

/// Cached GitHub `main` SHA plus positive-fetch and negative-cooldown timestamps.
#[derive(Debug, Default)]
pub(super) struct MainShaCache {
    sha: String,
    fetched_at: Option<std::time::Instant>,
    last_failed_at: Option<std::time::Instant>,
}

impl MainShaCache {
    /// Returns a cached answer when either the positive cache is fresh
    /// (`<= MAIN_SHA_TTL_SECS`) or a recent fetch failed within the 15s
    /// negative-cache cooldown (serving a still-valid cached SHA under
    /// `MAIN_SHA_MAX_AGE_SECS` or `"unknown"` without hammering GitHub).
    #[must_use]
    pub(super) fn lookup(&self, now: std::time::Instant) -> Option<String> {
        let age = self.fetched_at.map_or(f64::INFINITY, |ts| {
            now.saturating_duration_since(ts).as_secs_f64()
        });
        if super::main_sha_cache_fresh(&self.sha, age) {
            return Some(self.sha.clone());
        }
        if let Some(failed_at) = self.last_failed_at
            && now.saturating_duration_since(failed_at).as_secs_f64() < MAIN_SHA_FAIL_COOLDOWN_SECS
        {
            return Some(super::resolve_main_sha_after_failed_fetch(&self.sha, age));
        }
        None
    }

    /// Records a successful GitHub ref fetch and clears any failure cooldown.
    pub(super) fn record_success(&mut self, sha: String, now: std::time::Instant) {
        self.sha = sha;
        self.fetched_at = Some(now);
        self.last_failed_at = None;
    }

    /// Records a failed GitHub ref fetch, arms the 15s negative-cache cooldown,
    /// and returns the degraded SHA (stale cached SHA while `<= 600s` old, else `"unknown"`).
    #[must_use]
    pub(super) fn record_failure(&mut self, now: std::time::Instant) -> String {
        self.last_failed_at = Some(now);
        let age = self.fetched_at.map_or(f64::INFINITY, |ts| {
            now.saturating_duration_since(ts).as_secs_f64()
        });
        super::resolve_main_sha_after_failed_fetch(&self.sha, age)
    }
}

/// Parses the 40-char lowercase hex commit SHA from GitHub's
/// `/repos/{repo}/git/ref/heads/main` JSON response (`{"object": {"sha": "..."}}`),
/// rejecting missing, truncated, or uppercase values to match `HEX_SHA_RE`.
#[must_use]
pub(super) fn parse_github_ref_sha(body: &Value) -> Option<String> {
    let sha = body.pointer("/object/sha").and_then(Value::as_str)?.trim();
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Some(sha.to_string())
    } else {
        None
    }
}

/// Per-leg wall-clock timeout caps for `action: "aws_status"` (concurrent
/// `tokio::join!`), keeping worst-case wall time <= 8s inside the 30s Lambda timeout.
pub(super) const AWS_STATUS_ALARMS_TIMEOUT_SECS: u64 = 8;
pub(super) const AWS_STATUS_BUDGETS_TIMEOUT_SECS: u64 = 8;
pub(super) const AWS_STATUS_SSM_TIMEOUT_SECS: u64 = 6;

/// Runs the three independent `aws_status` legs concurrently with per-leg
/// `tokio::time::timeout` caps (8s alarms, 6s SSM, 8s budgets) so total wall
/// time is bounded by `max(8s, 6s, 8s) = 8s` with fail-soft partial degradation.
pub(super) async fn fetch_aws_status_concurrent<AlarmsFut, SsmFut, CostFut>(
    alarms_fut: AlarmsFut,
    ssm_fut: SsmFut,
    cost_fut: CostFut,
) -> (Option<(Vec<String>, bool)>, String, String)
where
    AlarmsFut: Future<Output = Option<(Vec<String>, bool)>>,
    SsmFut: Future<Output = String>,
    CostFut: Future<Output = String>,
{
    let (alarms, ssm_out, cost) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(AWS_STATUS_ALARMS_TIMEOUT_SECS),
            alarms_fut,
        ),
        tokio::time::timeout(Duration::from_secs(AWS_STATUS_SSM_TIMEOUT_SECS), ssm_fut),
        tokio::time::timeout(
            Duration::from_secs(AWS_STATUS_BUDGETS_TIMEOUT_SECS),
            cost_fut,
        ),
    );
    let alarms = match alarms {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!(
                timeout_secs = AWS_STATUS_ALARMS_TIMEOUT_SECS,
                "operator-portal aws_status firing_alarms_paged timed out"
            );
            None
        }
    };
    let ssm_out = match ssm_out {
        Ok(out) => out,
        Err(_) => {
            tracing::warn!(
                timeout_secs = AWS_STATUS_SSM_TIMEOUT_SECS,
                "operator-portal aws_status ssm_shell_sync timed out"
            );
            String::new()
        }
    };
    let cost = match cost {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(
                timeout_secs = AWS_STATUS_BUDGETS_TIMEOUT_SECS,
                "operator-portal aws_status month_to_date_cost timed out"
            );
            String::new()
        }
    };
    (alarms, ssm_out, cost)
}
