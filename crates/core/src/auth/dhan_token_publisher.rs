//! Publishes the minted Dhan access token to SSM so peer consumers READ it
//! instead of minting their own.
//!
//! # Why this module exists
//!
//! Dhan permits **exactly one active access token per account**
//! (`docs/dhan-ref/02-authentication.md:216` — *"One active token at a time —
//! generating new token invalidates the old one"*). tickvault mints a Dhan
//! token via TOTP and, before this module, never published it — it lived only
//! in process memory (`arc-swap`) plus the local crash cache
//! (`token_cache.rs` → `TOKEN_CACHE_FILE_PATH`, under `data/cache/` on the
//! persistent disk, 0600).
//!
//! Any second consumer of the same Dhan account therefore had to mint its own
//! token, which instantly invalidated tickvault's. tickvault's mid-session
//! watchdog then re-minted, invalidating the peer's — a flapping re-mint war
//! in which *last-to-mint wins* and both sides intermittently 401.
//!
//! Groww already solved exactly this shape: ONE minter publishes to SSM and
//! everyone else reads (`.claude/rules/project/groww-shared-token-minter-2026-07-02.md`).
//! This module gave Dhan the same contract with the roles reversed.
//!
//! **⚠ CORRECTED 2026-12-24 — tickvault is no longer the scheduled minter.**
//! Since §10 of that rule file the `tv-<env>-dhan-token-minter` Lambda mints
//! every day at 06:05 IST and publishes; this box ADOPTS that token from SSM at
//! boot. It still renews during the day and mints only as a fallback, and
//! either way it republishes through this module so peers keep reading the
//! live token.
//!
//! | Broker | Minter | Publishes to SSM | tickvault's role |
//! |---|---|---|---|
//! | Groww  | bruteX Lambda | yes | reader (`secret_manager::fetch_groww_access_token`) |
//! | Dhan   | minter Lambda (scheduled); tickvault only as a fallback | yes — the Lambda, and this module after a renewal or fallback mint | reader, renewer, republisher |
//!
//! Operator directive 2026-08-08, recorded in that rule file's §9.
//!
//! # Why a separate module (not `secret_manager.rs`)
//!
//! `crates/common/tests/groww_no_mint_guard.rs:129` is a build-failing ratchet
//! asserting `secret_manager.rs` contains no `put_parameter` — *"must remain
//! read-only — no SSM put_parameter, ever."* That pin is correct and stays
//! green; the single SSM WRITE in the auth tree lives here instead.
//!
//! # Fail-soft contract (non-negotiable)
//!
//! The publish is strictly best-effort and off the critical path. tickvault
//! already holds the token in memory, so a publish failure must never degrade
//! tickvault's own auth. Concretely this module:
//!
//! - is **spawned, never awaited** by the mint path (a slow/hanging SSM call
//!   can never delay a token mint or stall the Step-6 boot deadline);
//! - never panics (no `unwrap`/`expect`; every error is matched);
//! - never retries in a loop — the next mint/renewal simply republishes;
//! - **never logs the token value**, only the parameter path.
//!
//! Ratchet: `crates/core/tests/dhan_token_publish_guard.rs`.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aws_sdk_ssm::error::ProvideErrorMetadata;
use aws_sdk_ssm::types::ParameterType;
use secrecy::ExposeSecret;
use tickvault_common::constants::{DHAN_ACCESS_TOKEN_SECRET, SSM_DHAN_SERVICE};
use tracing::{debug, error, warn};
use zeroize::Zeroizing;

use super::secret_manager::{
    build_ssm_path, create_ssm_client_public, resolve_environment, ssm_failure_text,
};
use super::types::{TokenState, jwt_exp_epoch_seconds};

/// Hard wall-clock ceiling on a single serialized SSM publish (including IMDS /
/// SDK client init, existing-token expiry pre-check, and `PutParameter`) so
/// [`PUBLISH_LOCK`] can never wedge on a blackholed network socket.
const PUBLISH_TOTAL_TIMEOUT_SECS: u64 = 20;

/// Bounded timeout on the pre-publish `GetParameter` freshness check so a slow
/// read still leaves budget for `PutParameter` inside
/// [`PUBLISH_TOTAL_TIMEOUT_SECS`].
const EXISTING_TOKEN_CHECK_TIMEOUT_SECS: u64 = 5;

/// Upper plausibility ceiling for an existing SSM JWT `exp` claim (48 hours,
/// matching [`TokenState::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS`]). A corrupt
/// millisecond-epoch `exp` in SSM must not permanently block future publishes.
const MAX_PLAUSIBLE_TOKEN_EXPIRY_SECS: i64 = TokenState::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS * 3_600;

/// SSM error code indicating the target parameter does not yet exist.
const SSM_PARAMETER_NOT_FOUND_CODE: &str = "ParameterNotFound";

/// Outcome of comparing our candidate JWT's `exp` against any existing SSM JWT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishDecision {
    /// Proceed with `PutParameter(..., overwrite=true)`.
    Publish,
    /// Refuse: our candidate JWT is already expired (`exp <= now_epoch`).
    SkipCandidateExpired,
    /// Refuse: SSM already holds a plausible, unexpired JWT strictly fresher
    /// than our candidate (or valid while our candidate has no parseable `exp`).
    SkipExistingFresher,
}

/// Pure freshness comparison guarding `PutParameter(overwrite=true)`.
///
/// Fails open to [`PublishDecision::Publish`] when SSM has no parameter or an
/// unparseable / expired / implausible value, while refusing to publish an
/// already-expired token or clobber a fresher live SSM JWT.
fn decide_publish_against_existing(
    candidate_exp: Option<i64>,
    existing_exp: Option<i64>,
    now_epoch: i64,
) -> PublishDecision {
    if let Some(c_exp) = candidate_exp
        && c_exp <= now_epoch
    {
        return PublishDecision::SkipCandidateExpired;
    }
    let max_plausible = now_epoch.saturating_add(MAX_PLAUSIBLE_TOKEN_EXPIRY_SECS);
    if let Some(e_exp) = existing_exp
        && e_exp > now_epoch
        && e_exp <= max_plausible
    {
        match candidate_exp {
            Some(c_exp) if e_exp > c_exp => return PublishDecision::SkipExistingFresher,
            None => return PublishDecision::SkipExistingFresher,
            Some(_) => {}
        }
    }
    PublishDecision::Publish
}

/// Serializes SSM `PutParameter` writes so concurrent token refreshes cannot
/// overlap in flight or race to overwrite a newer JWT with an older dead one
/// (Wave-33).
static PUBLISH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Monotonic publish sequence assigned synchronously inside
/// [`spawn_publish_dhan_token`]. Under [`PUBLISH_LOCK`], any queued publish
/// whose sequence is strictly older than this counter is skipped as superseded.
static LATEST_PUBLISH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Spawns a best-effort publish of the current Dhan access token to SSM.
///
/// Returns immediately — the SSM round-trip happens on a detached task so the
/// mint path is never blocked. Call this directly after a successful mint or
/// renewal, alongside the existing crash-cache save.
///
/// Concurrent spawns are serialized behind [`PUBLISH_LOCK`] and ordered by
/// [`LATEST_PUBLISH_SEQ`] so an older refresh task can never overwrite a newer
/// JWT in SSM. The token payload is held in [`Zeroizing<String>`] so memory is
/// scrubbed on drop.
///
/// A failure is logged and counted; it is deliberately NOT propagated, because
/// tickvault's own auth does not depend on the published copy.
pub fn spawn_publish_dhan_token(token_state: &TokenState) {
    // Copy the value out synchronously into a Zeroizing<String> so the spawned
    // task owns it, memory is zeroed on drop, and we never hold a lock/guard
    // across an await point on the caller's path.
    let token = Zeroizing::new(token_state.access_token().expose_secret().to_owned());
    let seq = LATEST_PUBLISH_SEQ
        .fetch_add(1, Ordering::AcqRel)
        .saturating_add(1);

    tokio::spawn(async move {
        let _ = publish_serialized_with(
            &PUBLISH_LOCK,
            &LATEST_PUBLISH_SEQ,
            seq,
            token,
            publish_dhan_token,
        )
        .await;
    });
}

/// Pure serialization core behind [`spawn_publish_dhan_token`]: acquires `lock`,
/// skips superseded publishes (`seq < latest_seq`), and invokes `publish_fn`
/// with the [`Zeroizing<String>`] payload. Returns `true` if `publish_fn` ran,
/// `false` if skipped as superseded.
#[doc(hidden)]
pub async fn publish_serialized_with<F, Fut>(
    lock: &tokio::sync::Mutex<()>,
    latest_seq: &AtomicU64,
    seq: u64,
    token: Zeroizing<String>,
    publish_fn: F,
) -> bool
where
    F: FnOnce(Zeroizing<String>) -> Fut,
    Fut: Future<Output = ()>,
{
    let _guard = lock.lock().await;
    if seq < latest_seq.load(Ordering::Acquire) {
        debug!(
            seq,
            "Dhan token publish skipped: superseded by a newer minted token"
        );
        metrics::counter!("tv_dhan_token_publish_total", "outcome" => "superseded").increment(1);
        return false;
    }
    publish_fn(token).await;
    true
}

/// Runs any publish future under [`PUBLISH_TOTAL_TIMEOUT_SECS`] so
/// [`PUBLISH_LOCK`] is always released even if IMDS or SSM hangs.
async fn run_publish_bounded<Fut: Future<Output = ()>>(fut: Fut) -> bool {
    match tokio::time::timeout(Duration::from_secs(PUBLISH_TOTAL_TIMEOUT_SECS), fut).await {
        Ok(()) => true,
        Err(_elapsed) => {
            error!(
                code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                timeout_secs = PUBLISH_TOTAL_TIMEOUT_SECS,
                "Dhan token publish TIMED OUT (fail-soft) — releasing PUBLISH_LOCK so \
                 later refreshes are not wedged on an IMDS/network stall."
            );
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "timeout").increment(1);
            false
        }
    }
}

/// Performs the SSM `PutParameter` write under a bounded timeout. Never panics;
/// never propagates.
///
/// Separated from the spawn wrapper so it is directly unit-testable.
async fn publish_dhan_token(token: Zeroizing<String>) {
    let _ = run_publish_bounded(publish_dhan_token_inner(token)).await;
}

/// Inner publish flow: resolve env -> init SSM client -> check candidate &
/// existing SSM JWT expiry -> `PutParameter`.
async fn publish_dhan_token_inner(token: Zeroizing<String>) {
    let environment = match resolve_environment() {
        Ok(env) => env,
        Err(e) => {
            // No token value in the log — only the failure class.
            error!(
                code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                source = "publish_env_unresolved",
                error = %e,
                "Dhan token publish skipped: could not resolve environment. \
                 tickvault's own token is unaffected (in-memory); peers may \
                 continue to see a stale published token until the next mint."
            );
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "error").increment(1);
            return;
        }
    };

    let path = build_ssm_path(&environment, SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
    let now_epoch = chrono::Utc::now().timestamp();
    if let Some(c_exp) = jwt_exp_epoch_seconds(token.as_str())
        && c_exp <= now_epoch
    {
        warn!(
            param = %path,
            candidate_exp = c_exp,
            now_epoch,
            "Dhan token publish skipped: candidate JWT is already expired"
        );
        metrics::counter!("tv_dhan_token_publish_total", "outcome" => "skipped_expired")
            .increment(1);
        return;
    }

    let client = create_ssm_client_public().await;
    let _ = publish_dhan_token_with_client(&client, &path, token, now_epoch).await;
}

/// Reads any existing SSM parameter's JWT `exp` within
/// [`EXISTING_TOKEN_CHECK_TIMEOUT_SECS`], failing open (`None`) on
/// `ParameterNotFound`, empty/unparseable values, or transient read errors.
async fn read_existing_ssm_jwt_exp(client: &aws_sdk_ssm::Client, path: &str) -> Option<i64> {
    let read_fut = client
        .get_parameter()
        .name(path)
        .with_decryption(true)
        .send();
    match tokio::time::timeout(
        Duration::from_secs(EXISTING_TOKEN_CHECK_TIMEOUT_SECS),
        read_fut,
    )
    .await
    {
        Ok(Ok(out)) => out
            .parameter()
            .and_then(|p| p.value())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .and_then(jwt_exp_epoch_seconds),
        Ok(Err(e)) if e.code() == Some(SSM_PARAMETER_NOT_FOUND_CODE) => {
            debug!(
                param = %path,
                "Dhan token publish pre-check: parameter absent (fail-open to publish)"
            );
            None
        }
        Ok(Err(e)) => {
            debug!(
                param = %path,
                error = %ssm_failure_text(&e),
                "Dhan token publish pre-check GetParameter failed (fail-open to publish)"
            );
            None
        }
        Err(_elapsed) => {
            warn!(
                param = %path,
                timeout_secs = EXISTING_TOKEN_CHECK_TIMEOUT_SECS,
                "Dhan token publish pre-check GetParameter timed out (fail-open to publish)"
            );
            None
        }
    }
}

/// Executes the freshness-checked `PutParameter` write against `client`.
/// Returns `"ok"`, `"skipped_expired"`, `"skipped_existing_fresher"`, or `"error"`.
async fn publish_dhan_token_with_client(
    client: &aws_sdk_ssm::Client,
    path: &str,
    token: Zeroizing<String>,
    now_epoch: i64,
) -> &'static str {
    let candidate_exp = jwt_exp_epoch_seconds(token.as_str());
    if candidate_exp.is_some_and(|c_exp| c_exp <= now_epoch) {
        warn!(
            param = %path,
            candidate_exp,
            now_epoch,
            "Dhan token publish skipped: candidate JWT is already expired"
        );
        metrics::counter!("tv_dhan_token_publish_total", "outcome" => "skipped_expired")
            .increment(1);
        return "skipped_expired";
    }

    let existing_exp = read_existing_ssm_jwt_exp(client, path).await;
    match decide_publish_against_existing(candidate_exp, existing_exp, now_epoch) {
        PublishDecision::SkipCandidateExpired => {
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "skipped_expired")
                .increment(1);
            return "skipped_expired";
        }
        PublishDecision::SkipExistingFresher => {
            warn!(
                param = %path,
                candidate_exp,
                existing_exp,
                "Dhan token publish skipped: SSM already holds a fresher live JWT"
            );
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "skipped_fresher")
                .increment(1);
            return "skipped_existing_fresher";
        }
        PublishDecision::Publish => {}
    }

    let result = client
        .put_parameter()
        .name(path)
        .value(token.as_str())
        .r#type(ParameterType::SecureString)
        .overwrite(true)
        .send()
        .await;

    match result {
        Ok(_) => {
            // Path only — never the value.
            debug!(
                param = %path,
                "Dhan access token published to SSM for peer consumers"
            );
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "ok").increment(1);
            "ok"
        }
        Err(e) => {
            error!(
                code = tickvault_common::error_code::ErrorCode::AuthGapTokenExpiry.code_str(),
                param = %path,
                error = %ssm_failure_text(&e),
                "Dhan token publish FAILED (fail-soft). tickvault's own token is \
                 unaffected (held in memory); a peer reading this parameter may \
                 use a stale token until the next mint republishes. Check the \
                 instance role has ssm:PutParameter + kms:Encrypt on this parameter."
            );
            metrics::counter!("tv_dhan_token_publish_total", "outcome" => "error").increment(1);
            "error"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::types::DhanAuthResponseData;

    fn sample_token_state() -> TokenState {
        TokenState::from_response(&DhanAuthResponseData {
            access_token: "test-jwt-value".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86_400,
        })
    }

    /// The publish must RETURN IMMEDIATELY — it is spawned, never awaited.
    ///
    /// This is the contract that keeps a hanging SSM call from delaying a token
    /// mint or stalling the Step-6 boot deadline. The spawned task will fail
    /// (no AWS credentials in a test environment) and that is the point: the
    /// failure is absorbed on the detached task, never surfaced to the caller.
    #[tokio::test]
    async fn test_spawn_publish_dhan_token_returns_immediately_and_never_panics() {
        let state = sample_token_state();

        let started = std::time::Instant::now();
        spawn_publish_dhan_token(&state);
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "spawn_publish_dhan_token must return immediately (spawned, never \
             awaited) — took {elapsed:?}. Blocking here would delay every token \
             mint and can stall boot."
        );
    }

    /// Calling it repeatedly must stay panic-free and non-blocking — renewals
    /// republish on every cycle, so this runs for the life of the process.
    #[tokio::test]
    async fn test_spawn_publish_dhan_token_is_safe_to_call_repeatedly() {
        let state = sample_token_state();
        let started = std::time::Instant::now();
        for _ in 0..3 {
            spawn_publish_dhan_token(&state);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "repeated spawn_publish_dhan_token calls must remain non-blocking"
        );
    }

    /// The published parameter path must be the one terraform already reserved
    /// (`dhan_access_token_ssm_param` → `/tickvault/<env>/dhan/access-token`).
    #[test]
    fn test_publish_path_matches_reserved_terraform_param() {
        let path = build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
        assert_eq!(
            path, "/tickvault/prod/dhan/access-token",
            "publish path must match the reserved terraform variable default"
        );
    }

    /// Environment scoping must hold — a dev boot must never overwrite the prod
    /// token (that would hand peers a sandbox token and 401 the real feed).
    #[test]
    fn test_publish_path_is_environment_scoped() {
        let dev = build_ssm_path("dev", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
        let prod = build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
        assert_ne!(dev, prod, "dev must never write the prod parameter");
        assert!(dev.starts_with("/tickvault/dev/"));
        assert!(prod.starts_with("/tickvault/prod/"));
    }

    /// The Dhan publish must be scoped by its SERVICE segment. The secret NAME
    /// (`access-token`) is shared across vendors, so the service segment is the
    /// only thing preventing a publish from landing on another vendor.s token.
    #[test]
    fn test_dhan_publish_path_is_scoped_by_its_service_segment() {
        let dhan = build_ssm_path("prod", SSM_DHAN_SERVICE, DHAN_ACCESS_TOKEN_SECRET);
        assert!(
            dhan.contains('/'),
            "the publish path must carry a service segment: {dhan}"
        );
        assert!(
            dhan.contains(SSM_DHAN_SERVICE),
            "the Dhan publish must target the Dhan service segment: {dhan}"
        );
        assert!(
            dhan.ends_with(DHAN_ACCESS_TOKEN_SECRET),
            "the publish path must end at the token secret name: {dhan}"
        );
    }

    fn encode_b64url_nopad(input: &[u8]) -> String {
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

    fn test_jwt_with_exp(exp: i64) -> String {
        let header = encode_b64url_nopad(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = encode_b64url_nopad(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.fake_test_sig")
    }

    #[test]
    fn test_decide_publish_against_existing_boundaries() {
        let now = 1_800_000_000_i64;
        assert_eq!(
            decide_publish_against_existing(Some(now), None, now),
            PublishDecision::SkipCandidateExpired
        );
        assert_eq!(
            decide_publish_against_existing(Some(now - 60), None, now),
            PublishDecision::SkipCandidateExpired
        );
        assert_eq!(
            decide_publish_against_existing(Some(now + 3600), Some(now + 7200), now),
            PublishDecision::SkipExistingFresher
        );
        assert_eq!(
            decide_publish_against_existing(None, Some(now + 7200), now),
            PublishDecision::SkipExistingFresher
        );
        assert_eq!(
            decide_publish_against_existing(Some(now + 7200), Some(now + 3600), now),
            PublishDecision::Publish
        );
        assert_eq!(
            decide_publish_against_existing(Some(now + 3600), Some(now + 3600), now),
            PublishDecision::Publish
        );
        assert_eq!(
            decide_publish_against_existing(Some(now + 3600), Some(now - 1), now),
            PublishDecision::Publish
        );
        // Millisecond-epoch garbage in SSM (> now + 48h) must not block a valid publish.
        assert_eq!(
            decide_publish_against_existing(Some(now + 3600), Some(now * 1000), now),
            PublishDecision::Publish
        );
        // ParameterNotFound or unparseable existing value fails open to publish.
        assert_eq!(
            decide_publish_against_existing(Some(now + 3600), None, now),
            PublishDecision::Publish
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_run_publish_bounded_releases_publish_lock_on_stall() {
        use std::sync::Arc;
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let latest_seq = Arc::new(AtomicU64::new(1));
        let entered = Arc::new(tokio::sync::Notify::new());
        let second_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let lock1 = Arc::clone(&lock);
        let seq1 = Arc::clone(&latest_seq);
        let entered1 = Arc::clone(&entered);
        let first = tokio::spawn(async move {
            publish_serialized_with(
                &lock1,
                &seq1,
                1,
                Zeroizing::new("test_stalled_tok".to_string()),
                |_tok| async move {
                    entered1.notify_one();
                    let completed = run_publish_bounded(std::future::pending::<()>()).await;
                    assert!(!completed, "stalled publish must time out");
                },
            )
            .await
        });

        entered.notified().await;
        latest_seq.store(2, Ordering::Release);

        let lock2 = Arc::clone(&lock);
        let seq2 = Arc::clone(&latest_seq);
        let second_ran_c = Arc::clone(&second_ran);
        let second = tokio::spawn(async move {
            publish_serialized_with(
                &lock2,
                &seq2,
                2,
                Zeroizing::new("test_next_tok".to_string()),
                |_tok| async move {
                    second_ran_c.store(true, Ordering::Release);
                },
            )
            .await
        });

        tokio::time::advance(Duration::from_secs(PUBLISH_TOTAL_TIMEOUT_SECS + 1)).await;
        assert!(first.await.expect("first join"));
        assert!(second.await.expect("second join"));
        assert!(
            second_ran.load(Ordering::Acquire),
            "second queued publish must acquire lock once stalled publish times out"
        );
    }

    async fn start_mock_ssm_server(
        get_response: (&'static str, String),
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ssm");
        let port = listener.local_addr().expect("addr").port();
        let targets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let targets_bg = std::sync::Arc::clone(&targets);
        let (get_status, get_body) = get_response;
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("x-amz-target")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                targets_bg.lock().unwrap().push(target.clone());
                let (status, body) = if target.ends_with("GetParameter") {
                    (get_status, get_body.as_str())
                } else {
                    ("200 OK", r#"{"Version":2,"Tier":"Standard"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/x-amz-json-1.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{port}"), targets, handle)
    }

    fn mock_ssm_client(endpoint: &str) -> aws_sdk_ssm::Client {
        let cfg = aws_sdk_ssm::Config::builder()
            .behavior_version_latest()
            .region(aws_sdk_ssm::config::Region::new("ap-south-1"))
            .endpoint_url(endpoint)
            .retry_config(aws_sdk_ssm::config::retry::RetryConfig::disabled())
            .credentials_provider(aws_sdk_ssm::config::Credentials::new(
                "test_fake_key",
                "test_fake_secret",
                None,
                None,
                "unit-test",
            ))
            .build();
        aws_sdk_ssm::Client::from_conf(cfg)
    }

    #[tokio::test]
    async fn test_publish_dhan_token_with_client_checks_expiry_and_fails_open() {
        let now = 1_800_000_000_i64;
        let path = "/tickvault/test/dhan/access-token";

        // 1. Existing SSM JWT is fresher -> refuse PutParameter.
        let fresher_ssm = test_jwt_with_exp(now + 7200);
        let (ep1, targets1, h1) = start_mock_ssm_server((
            "200 OK",
            format!(r#"{{"Parameter":{{"Name":"{path}","Value":"{fresher_ssm}"}}}}"#),
        ))
        .await;
        let out1 = publish_dhan_token_with_client(
            &mock_ssm_client(&ep1),
            path,
            Zeroizing::new(test_jwt_with_exp(now + 3600)),
            now,
        )
        .await;
        assert_eq!(out1, "skipped_existing_fresher");
        assert_eq!(
            *targets1.lock().unwrap(),
            vec!["AmazonSSM.GetParameter".to_string()],
            "must NOT overwrite a fresher SSM JWT"
        );
        h1.abort();

        // 2. Candidate JWT is already expired -> refuse before any SSM call.
        let (ep2, targets2, h2) =
            start_mock_ssm_server(("200 OK", r#"{"Parameter":{"Value":"unused"}}"#.to_string()))
                .await;
        let out2 = publish_dhan_token_with_client(
            &mock_ssm_client(&ep2),
            path,
            Zeroizing::new(test_jwt_with_exp(now - 10)),
            now,
        )
        .await;
        assert_eq!(out2, "skipped_expired");
        assert!(
            targets2.lock().unwrap().is_empty(),
            "expired candidate must be rejected before calling SSM"
        );
        h2.abort();

        // 3. ParameterNotFound -> fail open and publish.
        let (ep3, targets3, h3) = start_mock_ssm_server((
            "400 Bad Request",
            r#"{"__type":"ParameterNotFound","message":"not found"}"#.to_string(),
        ))
        .await;
        let out3 = publish_dhan_token_with_client(
            &mock_ssm_client(&ep3),
            path,
            Zeroizing::new(test_jwt_with_exp(now + 3600)),
            now,
        )
        .await;
        assert_eq!(out3, "ok");
        assert_eq!(
            *targets3.lock().unwrap(),
            vec![
                "AmazonSSM.GetParameter".to_string(),
                "AmazonSSM.PutParameter".to_string()
            ]
        );
        h3.abort();

        // 4. Unparseable existing SSM value -> fail open and publish.
        let (ep4, targets4, h4) = start_mock_ssm_server((
            "200 OK",
            format!(r#"{{"Parameter":{{"Name":"{path}","Value":"not-a-valid-jwt"}}}}"#),
        ))
        .await;
        let out4 = publish_dhan_token_with_client(
            &mock_ssm_client(&ep4),
            path,
            Zeroizing::new(test_jwt_with_exp(now + 3600)),
            now,
        )
        .await;
        assert_eq!(out4, "ok");
        assert_eq!(
            *targets4.lock().unwrap(),
            vec![
                "AmazonSSM.GetParameter".to_string(),
                "AmazonSSM.PutParameter".to_string()
            ]
        );
        h4.abort();

        // 5. Existing SSM JWT is older -> overwrite with fresher candidate.
        let older_ssm = test_jwt_with_exp(now + 1800);
        let (ep5, targets5, h5) = start_mock_ssm_server((
            "200 OK",
            format!(r#"{{"Parameter":{{"Name":"{path}","Value":"{older_ssm}"}}}}"#),
        ))
        .await;
        let out5 = publish_dhan_token_with_client(
            &mock_ssm_client(&ep5),
            path,
            Zeroizing::new(test_jwt_with_exp(now + 3600)),
            now,
        )
        .await;
        assert_eq!(out5, "ok");
        assert_eq!(
            *targets5.lock().unwrap(),
            vec![
                "AmazonSSM.GetParameter".to_string(),
                "AmazonSSM.PutParameter".to_string()
            ]
        );
        h5.abort();
    }
}
