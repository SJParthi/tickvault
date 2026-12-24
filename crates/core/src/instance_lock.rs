//! Phase 0 Item 19 — Dual-instance lock primitives (SSM-backed).
//!
//! The dual-instance lock prevents two `tickvault` processes from running
//! against the same Dhan client-id at the same time. The downstream
//! consequences of a second instance starting under the same JWT are
//! severe:
//!
//!   * The static-IP enforcement (effective 2026-04-01) bans a second
//!     instance from placing orders, but the SECOND instance is the one
//!     Dhan keeps connected — the original instance loses its WebSocket
//!     sessions when the duplicate auth arrives.
//!   * Two instances each compute their own depth/order state, so state
//!     machines disagree, P&L reconciliation breaks, audit fragments.
//!   * The 24h JWT cycle gets corrupted because both processes try to
//!     refresh, racing each other into DH-901 invalidations.
//!
//! **Backend (operator lock 2026-05-24): AWS SSM Parameter Store.**
//! Earlier revisions used Valkey (`SET NX EX`). After the CloudWatch-only
//! migration (#O1) the operator chose SSM so the source-of-truth lives in
//! the same AWS account that runs the EC2 instance — guaranteeing "AWS up
//! → Mac dev cannot accidentally start a duplicate" without keeping a
//! Valkey container alive.
//!
//! Parameter path: `/tickvault/<env>/instance-lock` (plain String — this
//! is operational data, not a secret).
//!
//! Value shape (JSON):
//! ```json
//! { "host_id": "...", "started_at_unix": 1700000000, "last_heartbeat_unix": 1700000030 }
//! ```
//!
//! Acquire semantics:
//!   * `PutParameter` with `overwrite=false` is the atomic "claim" —
//!     SSM rejects the request if the parameter already exists.
//!   * On rejection we `GetParameter`, parse the JSON, and classify the
//!     holder's `last_heartbeat_unix` via [`LockValue::freshness`]. If
//!     older than `INSTANCE_LOCK_TTL_SECS` — and the two clocks
//!     plausibly agree — the slot is considered stale and we take over
//!     via `PutParameter(overwrite=true)`. Otherwise we return
//!     `AlreadyHeld { holder }`.
//!   * **Clock skew (2026-08-09).** The takeover decision compares two
//!     WALL clocks on two different boxes and there is no fencing token,
//!     so it is only as good as time sync. A heartbeat dated in the
//!     acquirer's FUTURE beyond `INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS` is
//!     therefore refused as `ClockSkewFuture` — loudly, with a
//!     `RESILIENCE-01` line and `tv_instance_lock_clock_skew_refused_total`
//!     — instead of being floored to age 0 by `saturating_sub` and
//!     silently deadlocking boot until wall clock caught up. The opposite
//!     direction (an acquirer whose clock jumped FORWARD past the TTL,
//!     stealing the lock from a HEALTHY holder — the Dhan
//!     one-active-token mint war) is NOT distinguishable from a real
//!     crash using these two numbers, so every takeover is counted
//!     (`tv_instance_lock_stale_takeover_total`) and warned instead.
//!   * Heartbeat: every 30s the owner re-issues `PutParameter` with a
//!     refreshed `last_heartbeat_unix`. Two missed renewals still leave
//!     30s of headroom before another instance considers the slot stale.
//!     **⚠ CORRECTED 2026-10-11 (review of SUP-9):** not with the 20 s
//!     renewal timeout. The second failure can end at +80 s (10 s of
//!     headroom), and the third renewal starts at the +90 s tick, the TTL
//!     boundary itself, so it races a peer's staleness check. See
//!     `spawn_instance_lock_heartbeat`.
//!   * **Parameter Store outage (owner decision 2026-12-24).** While SSM
//!     cannot be reached, throttles or times out, a process that already
//!     holds the lock keeps its flag and keeps capturing, however long the
//!     outage lasts; the heartbeat keeps retrying and reads the holder
//!     before it writes. It stops at once when SSM answers and names
//!     another holder. A first start still opens nothing without the lock.
//!   * Release: `GetParameter` + ownership check + `DeleteParameter`.
//!     A foreign holder is left alone (logged at WARN, not ERROR).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow};
use aws_sdk_ssm::Client as SsmClient;
use aws_sdk_ssm::types::ParameterType;
use serde::{Deserialize, Serialize};
use tickvault_common::error_code::{ErrorCode, Severity};
use tickvault_common::sanitize::sanitize_ilp_symbol;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// TTL on the lock value. 90 seconds is long enough that a brief network
/// blip won't drop the lock and short enough that a hard crash only
/// blocks recovery for ~90 s.
pub const INSTANCE_LOCK_TTL_SECS: u64 = 90;

/// Heartbeat interval — 1/3 of the TTL. Two missed renewals still leave
/// 30 seconds of headroom before the lock is considered stale.
///
/// **⚠ CORRECTED 2026-10-11 (review of SUP-9):** true only when a failure
/// is instant. With [`INSTANCE_LOCK_RENEW_TIMEOUT_SECS`] (20 s), two
/// timed-out renewals end at +80 s, 10 s before the TTL, and the third
/// renewal starts at +90 s, the TTL boundary itself.
pub const INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// Tolerated skew, in seconds, between the ACQUIRER's wall clock and the
/// holder's recorded `last_heartbeat_unix`.
///
/// The lock has no fencing token: staleness is judged purely by comparing
/// two wall clocks on two different boxes. A heartbeat that sits in the
/// acquirer's FUTURE by more than this tolerance cannot be explained by a
/// healthy holder writing a slightly-ahead timestamp — it means the two
/// clocks genuinely disagree, so NO staleness verdict from those numbers
/// is trustworthy. 5 s is generous for NTP-disciplined hosts (typical
/// offsets are sub-100 ms) while still catching a real step.
pub const INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS: u64 = 5;

/// Settle time, in seconds, between a stale-TAKEOVER put and its read-back
/// (2026-10-01, R7).
///
/// SSM has no compare-and-swap, so two booting peers that both read the
/// same stale value would both overwrite it and both return `Acquired`.
/// This borrows Fischer's mutual-exclusion timing: a contender whose own
/// get→put window exceeded [`INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS`] does
/// not trust its write, and every other contender's put therefore lands
/// inside a 5 s window — so after waiting 10 s the stored value is final
/// and exactly one contender reads itself back. Cold path only: boot, and
/// each renewal since Wave-12.
pub const INSTANCE_LOCK_TAKEOVER_SETTLE_SECS: u64 = 10;

/// Longest get→put window, in seconds, after which a takeover write is not
/// trusted even if it reads back as ours (2026-10-01, R7). Must stay
/// strictly below [`INSTANCE_LOCK_TAKEOVER_SETTLE_SECS`] or the settle no
/// longer covers a racing contender's put.
pub const INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS: u64 = 5;

/// Local bound, in seconds, on one heartbeat renewal (2026-10-11, audit
/// SUP-9). The SSM client has no operation timeout of its own, so a hung
/// renewal used to stall the heartbeat with no log line at all. 20 s is
/// below the 30 s heartbeat interval, so one renewal can never overlap the
/// next tick, and a renewal that times out is counted as a failure.
pub const INSTANCE_LOCK_RENEW_TIMEOUT_SECS: u64 = 20;

/// Consecutive renewal failures (errors or timeouts) after which the
/// heartbeat logs ONE coded RESILIENCE-01 `error!` (2026-10-11, audit
/// SUP-9). 2 failures × 30 s = 60 s, plus the 20 s timeout = 80 s, still
/// inside the 90 s TTL, so the line lands before a peer can see the lock
/// stale. Edge-latched: once per failure episode; a success re-arms it.
pub const INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR: u32 = 2;

/// Local bound, in seconds, on one boot-time acquire attempt (Wave-12 CRIT-07).
/// Covers the initial `PutParameter`, stale read, takeover put, 10 s Fischer
/// settle, and read-back while staying strictly inside `BOOT_TIMEOUT_SECS`.
pub const INSTANCE_LOCK_ACQUIRE_TIMEOUT_SECS: u64 = 30;

/// Fast-retry cadence, in seconds, used when `tracker.consecutive > 0`
/// (Wave-33): two transient 50 ms network blips retry within seconds instead
/// of waiting another full 30 s heartbeat interval. It is also the retry
/// cadence for as long as a Parameter Store outage lasts (2026-12-24).
pub const INSTANCE_LOCK_FAST_RETRY_SECS: u64 = 5;

/// Freshness margin subtracted from [`INSTANCE_LOCK_TTL_SECS`] during
/// shutdown release so we never issue an unconditional `DeleteParameter` on a
/// lock that is already close enough to expiry for a booting peer to be
/// performing a stale takeover (`max_skew + max_window + settle = 20 s`,
/// leaving a safe release window of `age <= 70 s`).
const INSTANCE_LOCK_RELEASE_TTL_MARGIN_SECS: u64 = INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS
    + INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS
    + INSTANCE_LOCK_TAKEOVER_SETTLE_SECS;

/// Longest `GetParameter` read latency tolerated before issuing
/// `DeleteParameter` during release; a slow read makes the ownership check
/// stale before the delete hits SSM.
const INSTANCE_LOCK_RELEASE_MAX_GET_SECS: u64 = 2;

// The renewal bound must leave the next tick free, accommodate Fischer's
// `max_window + settle` timing with read-back headroom, and ensure escalation
// lands before a peer can judge the lock stale.
const _: () = assert!(INSTANCE_LOCK_FAST_RETRY_SECS > 0);
const _: () = assert!(INSTANCE_LOCK_FAST_RETRY_SECS < INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
const _: () = assert!(INSTANCE_LOCK_RENEW_TIMEOUT_SECS < INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
const _: () = assert!(
    INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + INSTANCE_LOCK_TAKEOVER_SETTLE_SECS
        < INSTANCE_LOCK_RENEW_TIMEOUT_SECS
);
const _: () = assert!(
    INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + INSTANCE_LOCK_TAKEOVER_SETTLE_SECS
        < INSTANCE_LOCK_ACQUIRE_TIMEOUT_SECS
);
const _: () =
    assert!(INSTANCE_LOCK_ACQUIRE_TIMEOUT_SECS <= tickvault_common::constants::BOOT_TIMEOUT_SECS);
const _: () = assert!(
    (INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR as u64) * INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS
        + INSTANCE_LOCK_RENEW_TIMEOUT_SECS
        < INSTANCE_LOCK_TTL_SECS
);

/// SSM Parameter path prefix. Full path is `{prefix}/{env}/instance-lock`
/// so dev / sandbox / prod cannot stomp on each other.
pub const INSTANCE_LOCK_SSM_PATH_PREFIX: &str = "/tickvault";

/// The Dhan-session dual-instance lock name (the original Phase 0 Item 19
/// lock). Kept as a named constant so the generic named-lock knob below can
/// prove the legacy path stays byte-identical.
pub const DHAN_INSTANCE_LOCK_NAME: &str = "instance-lock";

/// The Groww scale-FLEET dual-instance lock name (Session-B fix, operator go
/// 2026-07-04). A scale-test boot runs `dhan_enabled=false`, so it never
/// reaches the Dhan lock — without THIS lock two hosts (Mac + AWS, or two
/// Macs) can scale the SAME Groww account simultaneously and the failure
/// masquerades as provider throttle.
///
/// Deliberately OUTSIDE the `/tickvault/<env>/groww/*` namespace: the
/// token-minter lock (`groww-shared-token-minter-2026-07-02.md`) bans
/// TickVault from WRITING any `groww/*` parameter, and this lock parameter
/// is written (Put/Delete) by the lock machinery. The name yields
/// `/tickvault/<env>/instance-lock-groww-scale` — sibling of the Dhan lock,
/// never under `groww/`.
pub const GROWW_SCALE_FLEET_LOCK_NAME: &str = "instance-lock-groww-scale";

/// Formats the SSM Parameter path for a NAMED dual-instance lock:
/// `/tickvault/<env>/<lock_name>`.
///
/// Both components are sanitised through `sanitize_ilp_symbol` so a
/// misconfigured value (`prod\n` or `prod;`) cannot inject a path break.
/// Empty / whitespace-only environments fall back to a literal
/// `"unknown"` so the path remains valid and the operator sees the issue
/// in the boot log.
#[must_use]
pub fn compute_named_lock_path(env: &str, lock_name: &str) -> String {
    // Defense-in-depth (2026-07-04 adversarial review LOW): the generic
    // `sanitize_ilp_symbol` strips control chars / ',' / '=' but NOT '/'
    // or '.', so a garbage env ("prod/groww") or lock name could inject a
    // path break and escape the `/tickvault/<env>/` namespace — including
    // into the token-minter-banned `groww/*` subtree. Production callers
    // already validate (resolve_environment allows [a-zA-Z0-9-] only;
    // lock names are &'static consts), but both fns are `pub`, so strip
    // here as well. No-op for every legitimate input; the Dhan wrapper
    // delegates here, so Dhan vs named paths stay identical by
    // construction (pinned by test_named_lock_path_dhan_name_matches_legacy_path).
    let sanitised: String = sanitize_ilp_symbol(env)
        .chars()
        .filter(|c| *c != '/' && *c != '.')
        .collect();
    let trimmed = sanitised.trim();
    let effective = if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    };
    let name_sanitised: String = sanitize_ilp_symbol(lock_name)
        .chars()
        .filter(|c| *c != '/' && *c != '.')
        .collect();
    let name = name_sanitised.trim();
    format!("{INSTANCE_LOCK_SSM_PATH_PREFIX}/{effective}/{name}")
}

/// Formats the canonical SSM Parameter path for the Dhan dual-instance lock.
///
/// Delegates to [`compute_named_lock_path`] with the unchanged
/// [`DHAN_INSTANCE_LOCK_NAME`] — output is byte-identical to the pre-knob
/// implementation (pinned by `test_named_lock_path_dhan_name_matches_legacy_path`).
#[must_use]
pub fn compute_instance_lock_path(env: &str) -> String {
    compute_named_lock_path(env, DHAN_INSTANCE_LOCK_NAME)
}

/// Composes the `host_id` written into the lock value.
///
/// Components (joined with `:`):
///
///   * `pid` — the process ID, gives same-host uniqueness across rapid
///             restarts (the OS recycles PIDs so this is not unique
///             forever, but it's unique within a TTL window).
///   * `boot_random` — a 64-bit random value the caller draws ONCE at
///             boot. Guarantees uniqueness across hosts even if two
///             boxes happen to share a PID.
///   * `aws_instance_id` (optional) — the EC2 instance metadata tag.
///             When present, makes the audit trail human-readable
///             ("which i-0123abc was holding the lock?").
///
/// Returns a string passed through `sanitize_ilp_symbol` so it is
/// directly usable as a QuestDB SYMBOL column without further escaping.
#[must_use]
pub fn generate_host_id(pid: u32, boot_random: u64, aws_instance_id: Option<&str>) -> String {
    let raw = match aws_instance_id {
        Some(aws) if !aws.trim().is_empty() => {
            format!("{}:{pid}:{boot_random:016x}", aws.trim())
        }
        _ => format!("local:{pid}:{boot_random:016x}"),
    };
    sanitize_ilp_symbol(&raw).into_owned()
}

/// JSON shape stored in the SSM Parameter value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockValue {
    pub host_id: String,
    pub started_at_unix: u64,
    pub last_heartbeat_unix: u64,
}

impl LockValue {
    #[must_use]
    pub fn new(host_id: &str, now_unix: u64) -> Self {
        Self {
            host_id: host_id.to_string(),
            started_at_unix: now_unix,
            last_heartbeat_unix: now_unix,
        }
    }

    /// Pure function: is this lock value stale relative to `now_unix`
    /// using the given TTL?
    ///
    /// **Clock-skew blind.** `saturating_sub` floors a future-dated
    /// heartbeat at age 0, so this returns `false` forever against a
    /// holder whose recorded heartbeat is ahead of `now_unix` — a boot
    /// that can never take over even after that holder is long dead.
    /// Acquire decisions therefore go through [`LockValue::freshness`],
    /// which separates that case out. Kept for callers that only need
    /// the plain TTL question.
    #[must_use]
    pub fn is_stale(&self, now_unix: u64, ttl_secs: u64) -> bool {
        now_unix.saturating_sub(self.last_heartbeat_unix) > ttl_secs
    }

    /// Pure function: classify this holder's heartbeat against the
    /// acquirer's own wall clock — the skew-aware replacement for
    /// [`LockValue::is_stale`] on the acquire path.
    ///
    /// Evaluation order matters: the skew check runs FIRST, because when
    /// the two clocks disagree the age arithmetic is meaningless and must
    /// not be allowed to produce a takeover verdict.
    #[must_use]
    pub fn freshness(&self, now_unix: u64, ttl_secs: u64, max_skew_secs: u64) -> LockFreshness {
        let skew_secs = self.last_heartbeat_unix.saturating_sub(now_unix);
        if skew_secs > max_skew_secs {
            return LockFreshness::ClockSkewFuture { skew_secs };
        }
        let age_secs = now_unix.saturating_sub(self.last_heartbeat_unix);
        if age_secs > ttl_secs {
            LockFreshness::Stale { age_secs }
        } else {
            LockFreshness::Fresh { age_secs }
        }
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("serialise LockValue to JSON")
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        serde_json::from_str(raw).context("parse LockValue JSON")
    }
}

/// Verdict of [`LockValue::freshness`] — the acquire path's three-way
/// split over "is the current holder alive?".
///
/// The two-clock comparison this is derived from has NO fencing token, so
/// the honest envelope is: a BACKWARD-dated heartbeat is detectable and
/// refused (`ClockSkewFuture`); an acquirer clock that jumped FORWARD past
/// the TTL is NOT distinguishable from a genuinely dead holder using these
/// two numbers alone, so it is counted and logged on takeover
/// (`tv_instance_lock_stale_takeover_total`) rather than prevented. A fleet
/// with no crashes should see that counter stay at 0; any increment is
/// either a real crash recovery or a forward clock step, and both deserve
/// the operator's eye.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockFreshness {
    /// Heartbeat within TTL — the holder is alive. Do NOT take over.
    Fresh { age_secs: u64 },
    /// Heartbeat older than TTL, with the clocks in plausible agreement —
    /// takeover is allowed.
    Stale { age_secs: u64 },
    /// The heartbeat is dated in the acquirer's FUTURE beyond
    /// [`INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS`]. The clocks disagree, so no
    /// staleness verdict is trustworthy: fail closed (refuse the lock) and
    /// say so loudly instead of silently deadlocking on
    /// `saturating_sub`-floored age 0.
    ClockSkewFuture { skew_secs: u64 },
}

impl LockFreshness {
    /// `true` only for [`LockFreshness::Stale`] — the ONE verdict that
    /// authorises overwriting another instance's lock.
    #[must_use]
    pub fn allows_takeover(&self) -> bool {
        matches!(self, Self::Stale { .. })
    }

    /// Short stable label for logs / metric labels.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh { .. } => "fresh",
            Self::Stale { .. } => "stale",
            Self::ClockSkewFuture { .. } => "clock_skew_future",
        }
    }
}

/// Outcome of a `try_acquire_instance_lock` call.
///
/// Distinct from `Result<bool, _>` so the call site can pattern-match on
/// the two outcomes without losing the live `host_id` of the other
/// instance — critical operator diagnostic on the boot-halt path ("which
/// box is already running?").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    /// The lock was acquired by this process; the caller now owns the
    /// SSM Parameter and must release it on shutdown.
    Acquired,
    /// The lock was already held by a fresh peer; `holder` is the JSON
    /// `host_id` field currently stored in SSM.
    AlreadyHeld { holder: String },
}

/// Verdict of a lock WRITE checked by reading it back (2026-10-01, R7).
///
/// SSM `PutParameter` is not conditional, so a write can silently clobber
/// a peer's, or be clobbered by one right after. Two numbers SSM already
/// returns make both visible: every successful put bumps the parameter
/// version by exactly 1, so `put version == read version + 1` proves no
/// one wrote between our read and our put, and a read-back carrying our
/// host at our put version proves no one wrote after it. This NARROWS the
/// race; it cannot close it (no fencing token — see the runbook's honest
/// limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteVerdict {
    /// Our value is stored at our put version and nothing landed between
    /// our read and our put.
    Held,
    /// Our value is stored at our put version, but someone else wrote
    /// between our read and our put (we overwrote it). We still hold —
    /// the interloper's own read-back sees our host and yields — but it is
    /// counted and logged.
    HeldAfterContention,
    /// Someone wrote after our put (foreign host or a newer version), or
    /// the parameter was deleted. We do not hold.
    Lost,
    /// The versions do not let us decide (absent, non-monotonic, or a
    /// read-back older than our own put). Never treated as held.
    Inconclusive,
}

impl WriteVerdict {
    /// Short stable label for logs.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::HeldAfterContention => "held_after_contention",
            Self::Lost => "lost",
            Self::Inconclusive => "inconclusive",
        }
    }
}

/// Classifies a lock write from the version we READ before it, the version
/// our PUT returned, and the `(host_id, version)` read back after it
/// (`None` = the parameter is gone). Pure, O(1) (2026-10-01, R7).
///
/// A read-back older than our own put is `Inconclusive`, never `Held`:
/// SSM `GetParameter` read-after-write consistency is not documented as
/// strong, so a lagging read proves nothing either way.
#[must_use]
pub fn classify_write(
    read_v: i64,
    put_v: i64,
    post: Option<(&str, i64)>,
    ours: &str,
) -> WriteVerdict {
    // Versions absent (the SDK reads 0 when the field is missing), or not
    // increasing — SSM versions only ever grow, so a put version at or
    // below what we read means the numbers cannot be trusted.
    if read_v <= 0 || put_v <= 0 || put_v <= read_v {
        return WriteVerdict::Inconclusive;
    }
    match post {
        // Deleted after our put.
        None => WriteVerdict::Lost,
        // Read-back older than our own write: a lagging read.
        Some((_, v)) if v < put_v => WriteVerdict::Inconclusive,
        // Someone wrote after us.
        Some((h, v)) if h != ours || v != put_v => WriteVerdict::Lost,
        // Ours at our version, but a write landed between read and put.
        Some(_) if put_v != read_v.saturating_add(1) => WriteVerdict::HeldAfterContention,
        Some(_) => WriteVerdict::Held,
    }
}

/// Returns current Unix seconds since epoch. Wall-clock — the lock TTL
/// tolerates a few seconds of skew between hosts so monotonic clocks
/// would be wrong here.
fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Attempts to acquire the dual-instance lock for the given env.
///
/// On `AlreadyHeld` the caller MUST refuse to start. The `holder` string
/// flows into the `RESILIENCE-01` Telegram payload so the operator can
/// identify which instance is winning the race.
// TEST-EXEMPT: end-to-end behaviour requires a real AWS SSM endpoint.
// Pure-logic invariants (path format, host_id format, JSON ser/de,
// staleness) are covered by the unit tests below.
pub async fn try_acquire_instance_lock(
    ssm: &SsmClient,
    env: &str,
    host_id: &str,
) -> Result<AcquireOutcome> {
    try_acquire_lock_at_path_bounded(
        ssm,
        &compute_instance_lock_path(env),
        host_id,
        Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS),
        Duration::from_secs(INSTANCE_LOCK_ACQUIRE_TIMEOUT_SECS),
    )
    .await
}

async fn try_acquire_lock_at_path_bounded(
    ssm: &SsmClient,
    path: &str,
    host_id: &str,
    settle: Duration,
    timeout: Duration,
) -> Result<AcquireOutcome> {
    match tokio::time::timeout(
        timeout,
        try_acquire_lock_at_path(ssm, path, host_id, settle),
    )
    .await
    {
        Ok(result) => result,
        Err(_elapsed) => Err(anyhow!(
            "instance-lock acquire timed out after {}s for path={path}",
            timeout.as_secs()
        )),
    }
}

/// Shared acquire body — the SSM `PutParameter(overwrite=false)` atomic
/// claim + stale-takeover + fail-closed evaluation, against an explicit
/// parameter path. Private so the public surface stays the two thin
/// wrappers above.
///
/// `settle` is the wait between a stale-takeover put and its read-back
/// (2026-10-01, R7): the public wrapper passes
/// [`INSTANCE_LOCK_TAKEOVER_SETTLE_SECS`]; tests pass `Duration::ZERO`.
async fn try_acquire_lock_at_path(
    ssm: &SsmClient,
    path: &str,
    host_id: &str,
    settle: Duration,
) -> Result<AcquireOutcome> {
    try_acquire_lock_at_path_with_clock(ssm, path, host_id, settle, now_unix_secs).await
}

/// Pre-write monotonic acquire timestamp captured inside
/// [`try_acquire_lock_at_path_with_clock`] BEFORE `eval_now` / `PutParameter`
/// + 10 s Fischer settle + `GetParameter`, consumed once by
/// [`spawn_instance_lock_heartbeat`] on the same runtime/path/host_id so
/// [`RenewFailureTracker`] has zero 10–30 s split-brain TTL skew (Wave-33).
struct AcquiredStamp {
    runtime_id: Option<tokio::runtime::Id>,
    path: String,
    host_id: String,
    acquired_mono: tokio::time::Instant,
}

const MAX_ACQUIRED_STAMPS: usize = 32;

static LAST_ACQUIRED_STAMP: std::sync::Mutex<Vec<AcquiredStamp>> =
    std::sync::Mutex::new(Vec::new());

fn record_acquired_mono(path: &str, host_id: &str, acquired_mono: tokio::time::Instant) {
    let runtime_id = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
    let mut guard = LAST_ACQUIRED_STAMP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard
        .iter_mut()
        .find(|s| s.runtime_id == runtime_id && s.path == path && s.host_id == host_id)
    {
        existing.acquired_mono = acquired_mono;
        return;
    }
    if guard.len() >= MAX_ACQUIRED_STAMPS {
        guard.remove(0);
    }
    guard.push(AcquiredStamp {
        runtime_id,
        path: path.to_owned(),
        host_id: host_id.to_owned(),
        acquired_mono,
    });
}

fn take_acquired_mono(path: &str, host_id: &str) -> Option<tokio::time::Instant> {
    let runtime_id = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
    let mut guard = LAST_ACQUIRED_STAMP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let idx = guard
        .iter()
        .position(|s| s.runtime_id == runtime_id && s.path == path && s.host_id == host_id)?;
    Some(guard.swap_remove(idx).acquired_mono)
}

/// Clock-injectable acquire body so unit tests can simulate wall-clock
/// advancement across slow SSM round-trips without sleeping in real time.
async fn try_acquire_lock_at_path_with_clock<F>(
    ssm: &SsmClient,
    path: &str,
    host_id: &str,
    settle: Duration,
    now_fn: F,
) -> Result<AcquireOutcome>
where
    F: Fn() -> u64,
{
    // Wave-33: capture monotonic instant BEFORE `now_fn()` and `PutParameter`
    // so `RenewFailureTracker` errs conservatively early (zero RTT TTL skew).
    let claim_mono = tokio::time::Instant::now();
    let now = now_fn();
    let value = LockValue::new(host_id, now);
    let payload = value.to_json()?;

    // Step 1 — atomic claim via overwrite=false. SSM rejects if the
    // parameter already exists. This is the SSM equivalent of Redis
    // SET NX.
    match put_parameter(ssm, path, &payload, false).await {
        Ok(_) => {
            record_acquired_mono(path, host_id, claim_mono);
            info!(
                target: "tickvault::instance_lock",
                path = %path,
                host_id = %host_id,
                ttl_secs = INSTANCE_LOCK_TTL_SECS,
                "RESILIENCE-01 lock acquired (atomic claim)"
            );
            return Ok(AcquireOutcome::Acquired);
        }
        Err(err) if is_already_exists(&err) => {
            // Fall through to the read-and-evaluate path below.
        }
        Err(err) => {
            return Err(err.context(format!(
                "PutParameter(overwrite=false) failed for instance lock path={path}"
            )));
        }
    }

    // Step 2 — read the existing holder. The version and the read instant
    // feed the takeover's write check (2026-10-01, R7).
    let read_at = tokio::time::Instant::now();
    let (raw, read_v) = match get_parameter_versioned(ssm, path).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            // Rare race: the previous holder's parameter was deleted
            // between our failed Put and the Get. Refuse boot anyway —
            // re-running boot will hit the clean-slate path.
            return Ok(AcquireOutcome::AlreadyHeld {
                holder: String::new(),
            });
        }
        Err(err) => {
            // An Err, not AlreadyHeld (2026-12-24): SSM did not name a
            // holder. AlreadyHeld spends the boot loop's patience, pages a
            // dual instance and then parks for the rest of the process, so a
            // restart during a throttled Parameter Store stayed dark after
            // the service came back. Still no lock and no dial.
            return Err(err.context(format!(
                "GetParameter failed for instance lock path={path} after the claim was \
                 rejected (holder unknown)"
            )));
        }
    };

    // Step 3 — evaluate freshness (SKEW-AWARE since 2026-08-09). If stale
    // AND the two clocks plausibly agree, take over via overwrite=true.
    // Re-read wall clock AFTER `get_parameter_versioned` (Wave-32 RT1-01) so
    // a slow SSM round-trip (>5s) comparing a newly refreshed holder heartbeat
    // against our pre-Put timestamp never triggers a false `ClockSkewFuture`.
    // Wave-33: capture `eval_mono` BEFORE `eval_now` / `PutParameter` + 10 s
    // Fischer settle + `GetParameter` read-back so `RenewFailureTracker` never
    // loses 10–30 s of TTL headroom across the takeover settle.
    let eval_mono = tokio::time::Instant::now();
    let eval_now = now_fn();
    let parsed = LockValue::from_json(&raw).map(|existing| {
        let verdict = existing.freshness(
            eval_now,
            INSTANCE_LOCK_TTL_SECS,
            INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
        );
        (existing, verdict)
    });
    match parsed {
        Ok((existing, LockFreshness::Fresh { .. } | LockFreshness::ClockSkewFuture { .. }))
            if existing.host_id == host_id =>
        {
            // OUR OWN value (R7 review, 2026-10-01): a host id carries this
            // process's pid and boot random, so only this process wrote it,
            // on an earlier attempt whose takeover could not be verified.
            // Reading it as a live peer would spend the boot loop's patience
            // and page a dual instance against ourselves. Re-write and
            // re-verify it exactly like a takeover. A future-dated value of
            // our own (2026-12-24) only means this machine's clock stepped
            // back since that write; no other clock is involved.
            info!(
                target: "tickvault::instance_lock",
                path = %path,
                host_id = %host_id,
                "instance lock holds this process's own earlier write — re-verifying"
            );
            let refresh_payload = LockValue::new(host_id, eval_now).to_json()?;
            let outcome = write_and_verify(
                ssm,
                path,
                &refresh_payload,
                host_id,
                read_v,
                read_at,
                settle,
            )
            .await?;
            if outcome == AcquireOutcome::Acquired {
                record_acquired_mono(path, host_id, eval_mono);
            }
            Ok(outcome)
        }
        Ok((existing, LockFreshness::ClockSkewFuture { skew_secs })) => {
            // The holder's heartbeat is dated in OUR future by more than
            // the tolerance: the clocks disagree, so the age arithmetic
            // that decides staleness is meaningless. Fail closed (the
            // existing house intent: when in doubt, do NOT take the lock)
            // — but LOUDLY, because the pre-2026-08-09 code silently
            // floored this to age 0 via `saturating_sub` and therefore
            // refused boot FOREVER, self-healing only once wall clock
            // caught up.
            metrics::counter!(
                "tv_instance_lock_clock_skew_refused_total",
                "direction" => "holder_ahead"
            )
            .increment(1);
            error!(
                target: "tickvault::instance_lock",
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                severity = ErrorCode::Resilience01DualInstanceDetected
                    .severity()
                    .as_str(),
                path = %path,
                prior_holder = %existing.host_id,
                prior_heartbeat_unix = existing.last_heartbeat_unix,
                our_now_unix = eval_now,
                skew_secs,
                max_skew_secs = INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
                verdict = LockFreshness::ClockSkewFuture { skew_secs }.as_str(),
                "RESILIENCE-01: instance-lock CLOCK SKEW — the holder's heartbeat is \
                 dated in our future; staleness cannot be judged, refusing boot \
                 (fail-closed). Fix time sync on this host or the holder before \
                 retrying; this will NOT clear on its own"
            );
            Ok(AcquireOutcome::AlreadyHeld {
                holder: existing.host_id,
            })
        }
        Ok((existing, LockFreshness::Stale { age_secs })) => {
            // Forward direction: an acquirer clock that jumped ahead past
            // the TTL is indistinguishable from a genuinely dead holder
            // using only these two wall clocks (no fencing token exists).
            // It is therefore COUNTED and logged on every takeover, never
            // silently performed — on a healthy fleet this counter stays
            // at 0.
            metrics::counter!("tv_instance_lock_stale_takeover_total").increment(1);
            warn!(
                target: "tickvault::instance_lock",
                path = %path,
                prior_holder = %existing.host_id,
                prior_heartbeat_unix = existing.last_heartbeat_unix,
                our_now_unix = eval_now,
                age_secs,
                ttl_secs = INSTANCE_LOCK_TTL_SECS,
                verdict = LockFreshness::Stale { age_secs }.as_str(),
                "prior lock holder is stale — taking over via overwrite. If the prior \
                 holder is in fact ALIVE, this host's clock has jumped forward: \
                 verify time sync (the lock has no fencing token, so a forward step \
                 is observable here but not preventable)"
            );
            let takeover_payload = LockValue::new(host_id, eval_now).to_json()?;
            let outcome = write_and_verify(
                ssm,
                path,
                &takeover_payload,
                host_id,
                read_v,
                read_at,
                settle,
            )
            .await?;
            if outcome == AcquireOutcome::Acquired {
                record_acquired_mono(path, host_id, eval_mono);
                info!(
                    target: "tickvault::instance_lock",
                    path = %path,
                    host_id = %host_id,
                    "RESILIENCE-01 lock acquired (stale takeover)"
                );
            }
            Ok(outcome)
        }
        Ok((existing, LockFreshness::Fresh { .. })) => Ok(AcquireOutcome::AlreadyHeld {
            holder: existing.host_id,
        }),
        Err(parse_err) => {
            // Corrupted JSON in the SSM parameter — refuse boot. An
            // operator must clean it up (`aws ssm delete-parameter`) so
            // we never silently auto-recover from an unknown state.
            warn!(
                target: "tickvault::instance_lock",
                path = %path,
                error = %parse_err,
                raw_value = %raw,
                "instance-lock SSM value is not valid JSON — refusing boot. Confirm no other \
                 process runs, then delete the parameter at `path` (aws ssm delete-parameter) \
                 and restart"
            );
            Ok(AcquireOutcome::AlreadyHeld {
                holder: format!("(corrupt-json: {raw})"),
            })
        }
    }
}

/// Renews the instance lock by re-writing the SSM Parameter with a
/// refreshed `last_heartbeat_unix`.
///
/// Implements an ownership-checked overwrite: the Get-then-Put dance is
/// NOT atomic, so since Wave-12 (CRIT-07) renewal enforces Fischer's timing
/// invariant (`get -> put <= 5 s` followed by a `10 s` settle before
/// read-back, fitting strictly inside the 20 s renewal timeout and 30 s
/// heartbeat interval).
///
/// Returns `false` if the lock no longer belongs to this process
/// (someone else won a race or the lock was deleted) — the caller MUST
/// halt the process on this signal because the dual-instance invariant
/// has broken.
///
/// `after_failure`: the attempt before this one failed, so a put of ours may
/// still land late (2026-12-24, see [`renew_lock_at_path`]).
// TEST-EXEMPT: end-to-end behaviour requires a real AWS SSM endpoint.
pub async fn renew_instance_lock(
    ssm: &SsmClient,
    env: &str,
    host_id: &str,
    after_failure: bool,
) -> Result<bool> {
    renew_lock_at_path(
        ssm,
        &compute_instance_lock_path(env),
        host_id,
        Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS),
        after_failure,
    )
    .await
}

/// [`renew_instance_lock`] for the heartbeat: a stop request ends the
/// post-put settle early instead of waiting behind it (2026-12-24).
///
/// The settle is 10 s and `main` gives the release 3 s, so a stop that landed
/// in the settle left the lock in SSM for the next boot to wait out. Only the
/// settle is cut: a put already on the wire is always awaited, because a late
/// one could land on top of the next process's lock. The permit is put back,
/// so the heartbeat loop still sees the stop and runs the release.
async fn renew_instance_lock_until_stop(
    ssm: &SsmClient,
    env: &str,
    host_id: &str,
    after_failure: bool,
    stop: &Notify,
) -> Result<bool> {
    let settle = async {
        tokio::select! {
            biased;
            () = stop.notified() => stop.notify_one(),
            () = tokio::time::sleep(Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS)) => {}
        }
    };
    renew_lock_at_path_after(
        ssm,
        &compute_instance_lock_path(env),
        host_id,
        after_failure,
        settle,
    )
    .await
}

/// A renewal whose own read-to-put window was over
/// [`INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS`], yet whose write is stored:
/// after the settle the read-back shows our host at our put version, and the
/// put took the version right after the one we read (2026-12-24).
///
/// So nobody wrote between our read and our put, and a peer that had read the
/// old value must write within its own 5 s window, which the 10 s settle
/// outlasts. The heartbeat counts it as landed, not as a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SlowRenewalLanded {
    window_ms: u64,
}

impl std::fmt::Display for SlowRenewalLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "instance-lock renewal window inconclusive (window_ms={} is over the {}s bound), but \
             the read-back shows our write stored",
            self.window_ms, INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS
        )
    }
}

impl std::error::Error for SlowRenewalLanded {}

/// Shared ownership-checked renewal body against an explicit parameter path.
///
/// Enforces the Fischer `get -> put <= INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS`
/// bound and post-put `settle` before read-back so a stalled renewal can never
/// race past a booting peer's stale takeover without being caught as `Lost` or
/// `Inconclusive`.
///
/// Since 2026-12-24 nothing is written on a holder read older than that same
/// bound (a slow answer, or a process frozen between the read and the put), and
/// any read that names another holder is a loss whatever its version says.
/// `after_failure` keeps a version gap that our own late put explains from
/// being reported as a second process.
async fn renew_lock_at_path(
    ssm: &SsmClient,
    path: &str,
    host_id: &str,
    settle: Duration,
    after_failure: bool,
) -> Result<bool> {
    renew_lock_at_path_after(ssm, path, host_id, after_failure, async move {
        if !settle.is_zero() {
            tokio::time::sleep(settle).await;
        }
    })
    .await
}

/// [`renew_lock_at_path`] with the settle as a future, awaited between the
/// put and the read-back.
async fn renew_lock_at_path_after(
    ssm: &SsmClient,
    path: &str,
    host_id: &str,
    after_failure: bool,
    settle: impl Future<Output = ()>,
) -> Result<bool> {
    let read_at = tokio::time::Instant::now();
    let raw = get_parameter_versioned(ssm, path).await.with_context(|| {
        format!("GetParameter failed for instance lock path={path} during renewal")
    })?;
    let Some((raw_value, read_v)) = raw else {
        // Lock vanished mid-session. Treat as lost ownership.
        return Ok(false);
    };
    let existing = match LockValue::from_json(&raw_value) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if existing.host_id != host_id {
        return Ok(false);
    }
    let read_age = read_at.elapsed();
    if read_age > Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS) {
        // A peer may have taken a stale lock since that read, and SSM has no
        // conditional put: read again instead of writing over it.
        return Err(anyhow!(
            "instance-lock holder read inconclusive: it is {}ms old, nothing written \
             path={path} (during renewal)",
            u64::try_from(read_age.as_millis()).unwrap_or(u64::MAX),
        ));
    }
    let now = now_unix_secs();
    let refreshed = LockValue {
        host_id: existing.host_id,
        started_at_unix: existing.started_at_unix,
        last_heartbeat_unix: now,
    };
    let payload = refreshed.to_json()?;
    let put_v = put_parameter(ssm, path, &payload, true)
        .await
        .with_context(|| {
            format!("PutParameter(overwrite=true) failed for path={path} during renewal")
        })?;
    let window = read_at.elapsed();
    settle.await;
    let post = get_parameter_versioned(ssm, path).await.with_context(|| {
        format!("GetParameter read-back failed for instance lock path={path} during renewal")
    })?;
    let post_host = post.as_ref().map(|(raw, v)| (stored_host_id(raw), *v));
    // 2026-12-24: two answers a slow or recovering Parameter Store can give
    // are told apart. A read-back that names another holder stops this
    // process at once, however slow the round trip was and whatever version
    // it carries. A read-back that still names THIS process at a newer
    // version is an earlier put of ours that timed out here and landed late,
    // so it is retried, not a loss.
    let names_another = post_host
        .as_ref()
        .is_some_and(|(holder, _)| !holder.is_empty() && holder != host_id);
    let ours_landed_late = post_host
        .as_ref()
        .is_some_and(|(holder, v)| holder == host_id && *v > put_v);
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    let classified = classify_write(
        read_v,
        put_v,
        post_host.as_ref().map(|(h, v)| (h.as_str(), *v)),
        host_id,
    );
    let too_slow = window > Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS);
    let verdict = if names_another {
        WriteVerdict::Lost
    } else if too_slow && classified == WriteVerdict::Held {
        return Err(anyhow::Error::new(SlowRenewalLanded { window_ms }));
    } else if ours_landed_late || (too_slow && classified != WriteVerdict::Lost) {
        WriteVerdict::Inconclusive
    } else {
        classified
    };
    match verdict {
        WriteVerdict::Held => Ok(true),
        WriteVerdict::HeldAfterContention if after_failure => {
            // The write in between is most likely our own put from the
            // attempt that failed. Not coded: a RESILIENCE-01 line here would
            // report a second process after every outage. A real one yields on
            // its own read-back, or is named by our next read.
            warn!(
                target: "tickvault::instance_lock",
                stage = "renew_version_gap",
                path = %path,
                host_id = %host_id,
                read_v,
                put_v,
                "instance-lock renewed; a write landed between our read and our put, \
                 most likely our own earlier put that was never answered"
            );
            Ok(true)
        }
        WriteVerdict::HeldAfterContention => {
            metrics::counter!("tv_instance_lock_contention_total", "stage" => "renew").increment(1);
            error!(
                target: "tickvault::instance_lock",
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                severity = ErrorCode::Resilience01DualInstanceDetected
                    .severity()
                    .as_str(),
                stage = "renew_contention",
                path = %path,
                host_id = %host_id,
                read_v,
                put_v,
                verdict = verdict.as_str(),
                "RESILIENCE-01: instance-lock renewal overwrote a write that landed \
                 between our read and our put — another process wrote the lock \
                 parameter. Our value is stored, so we still hold it; the other \
                 writer's read-back sees our host and must yield. Find the other \
                 process"
            );
            Ok(true)
        }
        WriteVerdict::Lost => Ok(false),
        WriteVerdict::Inconclusive => Err(anyhow!(
            "instance-lock read-back inconclusive read_v={read_v} put_v={put_v} \
             post_v={} window_ms={window_ms} path={path} (during renewal)",
            post_host.as_ref().map_or(0, |(_, v)| *v),
        )),
    }
}

/// The `host_id` stored in a raw lock value, or an empty string when the
/// value is not valid lock JSON (2026-10-01, R7). An empty host never
/// equals ours, so a corrupt read-back classifies as `Lost`.
fn stored_host_id(raw: &str) -> String {
    LockValue::from_json(raw)
        .map(|l| l.host_id)
        .unwrap_or_default()
}

/// Stale-TAKEOVER write with a settled read-back (2026-10-01, R7).
///
/// Puts our value, refuses to trust it if our own get→put window exceeded
/// [`INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS`], waits `settle`, reads back
/// and classifies with [`classify_write`]. Fails CLOSED: `Lost` reports the
/// holder actually stored, `Inconclusive` reports an unverified takeover;
/// both return `AlreadyHeld` so the boot loop retries instead of minting.
async fn write_and_verify(
    ssm: &SsmClient,
    path: &str,
    payload: &str,
    host_id: &str,
    read_v: i64,
    read_at: tokio::time::Instant,
    settle: Duration,
) -> Result<AcquireOutcome> {
    let put_v = put_parameter(ssm, path, payload, true)
        .await
        .with_context(|| format!("PutParameter(overwrite=true) takeover failed for path={path}"))?;
    let window = read_at.elapsed();
    tokio::time::sleep(settle).await;
    let post = get_parameter_versioned(ssm, path)
        .await
        .with_context(|| format!("GetParameter takeover read-back failed for path={path}"))?;
    let post_host = post.as_ref().map(|(raw, v)| (stored_host_id(raw), *v));
    let verdict = if window > Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS) {
        WriteVerdict::Inconclusive
    } else {
        classify_write(
            read_v,
            put_v,
            post_host.as_ref().map(|(h, v)| (h.as_str(), *v)),
            host_id,
        )
    };
    match verdict {
        WriteVerdict::Held => Ok(AcquireOutcome::Acquired),
        WriteVerdict::HeldAfterContention => {
            metrics::counter!("tv_instance_lock_contention_total", "stage" => "takeover")
                .increment(1);
            error!(
                target: "tickvault::instance_lock",
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                severity = ErrorCode::Resilience01DualInstanceDetected
                    .severity()
                    .as_str(),
                stage = "takeover_contention",
                path = %path,
                host_id = %host_id,
                read_v,
                put_v,
                verdict = verdict.as_str(),
                "RESILIENCE-01: stale takeover overwrote a write that landed between \
                 our read and our put — another process is taking the lock at the \
                 same time. Our value survived the settle, so we hold it; the other \
                 process must yield"
            );
            Ok(AcquireOutcome::Acquired)
        }
        WriteVerdict::Lost => {
            let holder = post_host.map(|(h, _)| h).unwrap_or_default();
            warn!(
                target: "tickvault::instance_lock",
                stage = "takeover_lost",
                path = %path,
                host_id = %host_id,
                holder = %holder,
                read_v,
                put_v,
                verdict = verdict.as_str(),
                "stale takeover lost the race — another process's write landed after \
                 ours; not holding the lock"
            );
            Ok(AcquireOutcome::AlreadyHeld { holder })
        }
        WriteVerdict::Inconclusive => {
            warn!(
                target: "tickvault::instance_lock",
                stage = "takeover_unverified",
                path = %path,
                host_id = %host_id,
                read_v,
                put_v,
                window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX),
                max_window_secs = INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS,
                verdict = verdict.as_str(),
                "stale takeover could not be verified (get→put window too long or the \
                 read-back versions do not prove ownership) — failing closed, not \
                 holding the lock"
            );
            // An Err, not AlreadyHeld (R7 review, 2026-10-01): the boot loop's
            // AlreadyHeld arm spends its bounded patience and pages
            // DualInstanceDetected, which an unverifiable read is not. The
            // transport-retry arm re-runs the acquire, and the own-write arm
            // re-verifies the value this attempt may have left stored.
            Err(anyhow!(
                "stale takeover unverified for path={path} (read_v={read_v} \
                 put_v={put_v}); not holding the lock, retrying"
            ))
        }
    }
}

/// Releases the instance lock IFF this process still owns it.
///
/// Ownership-checked DeleteParameter: a foreign instance's lock will
/// never be stomped. Logs at WARN (not ERROR) if the lock is foreign or
/// already gone, because by the time graceful shutdown runs the lock may
/// have expired naturally — that's not an alertable condition.
// TEST-EXEMPT: end-to-end behaviour requires a real AWS SSM endpoint.
pub async fn release_instance_lock(ssm: &SsmClient, env: &str, host_id: &str) -> Result<()> {
    release_lock_at_path(ssm, &compute_instance_lock_path(env), host_id)
        .await
        .map(|_| ())
}

/// What an ownership-checked release found (CONC-4 review, 2026-10-11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseFound {
    /// Our parameter was deleted.
    Deleted,
    /// No parameter was there.
    AlreadyGone,
    /// Another process holds the lock; left intact.
    HeldByOther,
    /// The value could not be read as a lock; left intact, so it stays in SSM.
    Unparseable,
    /// Our lock was too close to TTL expiry, future-skewed, or the read took
    /// too long to safely issue an unconditional `DeleteParameter` (CRIT-07).
    SkippedUnsafe,
}

async fn release_lock_at_path(ssm: &SsmClient, path: &str, host_id: &str) -> Result<ReleaseFound> {
    let read_at = tokio::time::Instant::now();
    let raw = get_parameter(ssm, path).await.with_context(|| {
        format!("GetParameter failed for instance lock path={path} during release")
    })?;
    let Some(raw_value) = raw else {
        warn!(
            target: "tickvault::instance_lock",
            path = %path,
            "instance lock already gone at release time"
        );
        return Ok(ReleaseFound::AlreadyGone);
    };
    let existing = match LockValue::from_json(&raw_value) {
        Ok(v) => v,
        Err(err) => {
            warn!(
                target: "tickvault::instance_lock",
                path = %path,
                error = %err,
                "instance-lock SSM value is not valid JSON at release time; leaving it alone"
            );
            return Ok(ReleaseFound::Unparseable);
        }
    };
    if existing.host_id != host_id {
        warn!(
            target: "tickvault::instance_lock",
            path = %path,
            ours = %host_id,
            theirs = %existing.host_id,
            "instance lock held by another process at release time \
             (heartbeat likely raced TTL expiry); leaving foreign lock intact"
        );
        return Ok(ReleaseFound::HeldByOther);
    }
    let read_elapsed = read_at.elapsed();
    if read_elapsed > Duration::from_secs(INSTANCE_LOCK_RELEASE_MAX_GET_SECS) {
        warn!(
            target: "tickvault::instance_lock",
            path = %path,
            read_ms = u64::try_from(read_elapsed.as_millis()).unwrap_or(u64::MAX),
            max_get_secs = INSTANCE_LOCK_RELEASE_MAX_GET_SECS,
            "instance-lock GetParameter at release time was too slow to safely \
             delete without TOCTOU risk; leaving parameter for TTL expiry"
        );
        return Ok(ReleaseFound::SkippedUnsafe);
    }
    let safe_release_ttl =
        INSTANCE_LOCK_TTL_SECS.saturating_sub(INSTANCE_LOCK_RELEASE_TTL_MARGIN_SECS);
    match existing.freshness(
        now_unix_secs(),
        safe_release_ttl,
        INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
    ) {
        LockFreshness::Fresh { .. } => {}
        verdict @ (LockFreshness::Stale { .. } | LockFreshness::ClockSkewFuture { .. }) => {
            warn!(
                target: "tickvault::instance_lock",
                path = %path,
                verdict = verdict.as_str(),
                safe_release_ttl,
                "instance lock is near/past TTL or clock-skewed at release time; \
                 refusing unconditional DeleteParameter to avoid deleting a peer takeover"
            );
            return Ok(ReleaseFound::SkippedUnsafe);
        }
    }
    if let Err(err) = ssm.delete_parameter().name(path).send().await {
        let msg = format!("{}", aws_sdk_ssm::error::DisplayErrorContext(&err));
        if msg.contains("ParameterNotFound") {
            warn!(
                target: "tickvault::instance_lock",
                path = %path,
                "instance lock vanished before DeleteParameter completed"
            );
            return Ok(ReleaseFound::AlreadyGone);
        }
        return Err(anyhow!("DeleteParameter failed for path={path}: {msg}"));
    }
    info!(
        target: "tickvault::instance_lock",
        path = %path,
        "instance lock released cleanly"
    );
    Ok(ReleaseFound::Deleted)
}

/// Overwrites the instance lock UNCONDITIONALLY — the operator escape
/// hatch behind the `--force-instance-takeover` CLI flag (dual-instance
/// lock hardening, operator "go" 2026-07-04).
///
/// **NOT WIRED (2026-12-24): nothing parses that flag and nothing calls this
/// function.** For a wedged lock, confirm no peer runs, then delete the
/// parameter (`aws ssm delete-parameter --name <lock path>`) and restart.
///
/// The 90 s TTL already auto-clears a crashed holder via the stale-
/// takeover path in [`try_acquire_instance_lock`]; this function exists
/// ONLY for the wedged-lock case that TTL cannot clear (e.g. corrupt
/// JSON in the SSM parameter, or a holder whose heartbeat keeps
/// renewing but that the operator has decided must yield). It logs a
/// loud RESILIENCE-01-coded `error!` audit line (Telegram pages) naming
/// the displaced holder — a force takeover is NEVER silent.
///
/// # Errors
///
/// Propagates the SSM `PutParameter(overwrite=true)` failure.
// TEST-EXEMPT: end-to-end behaviour requires a real AWS SSM endpoint
// (same class as try_acquire_instance_lock). The pure-logic pieces
// (path format, JSON payload) are covered by the unit tests below;
// a smoke test pins the public symbol.
pub async fn force_takeover_instance_lock(ssm: &SsmClient, env: &str, host_id: &str) -> Result<()> {
    let path = compute_instance_lock_path(env);
    let now = now_unix_secs();
    // Best-effort read of the displaced holder for the audit line.
    let displaced = match get_parameter(ssm, &path).await {
        Ok(Some(raw)) => LockValue::from_json(&raw)
            .map(|v| v.host_id)
            .unwrap_or_else(|_| format!("(corrupt-json: {raw})")),
        Ok(None) => "(none — lock absent)".to_string(),
        Err(err) => format!("(unreadable: {err})"),
    };
    let payload = LockValue::new(host_id, now).to_json()?;
    put_parameter(ssm, &path, &payload, true)
        .await
        .with_context(|| {
            format!("PutParameter(overwrite=true) force-takeover failed for path={path}")
        })?;
    // Loud audit line — operator-initiated, but it MUST page so a
    // mistaken takeover against a live peer is never invisible.
    error!(
        target: "tickvault::instance_lock",
        code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
        severity = ErrorCode::Resilience01DualInstanceDetected
            .severity()
            .as_str(),
        path = %path,
        host_id = %host_id,
        displaced_holder = %displaced,
        "RESILIENCE-01: OPERATOR FORCE TAKEOVER — instance lock overwritten via \
         --force-instance-takeover; the displaced instance (if live) will observe \
         lock loss within one 30s heartbeat and must halt its Dhan session"
    );
    Ok(())
}

/// Consecutive-failure count for the heartbeat's renewals (2026-10-11,
/// audit SUP-9). O(1), no allocation.
///
/// Also keeps the START instant of the last successful renewal (2026-10-11,
/// review of SUP-9): the count alone understates how long the lock has gone
/// without a renewal when ticks run late, so the lapse past the TTL is judged
/// on time. `None` means no success is known yet, and no lapse is judged.
///
/// `last_unrefused` (2026-12-24) is the last moment an attempt succeeded or
/// ended without an answer from SSM. Only an unbroken [`INSTANCE_LOCK_TTL_SECS`]
/// of permission refusals after it stops the process; an outage moves it
/// forward on every attempt, so an outage of any length never does.
#[derive(Debug, Default)]
struct RenewFailureTracker {
    consecutive: u32,
    escalated: bool,
    last_success: Option<tokio::time::Instant>,
    last_unrefused: Option<tokio::time::Instant>,
    lapsed: bool,
}

impl RenewFailureTracker {
    /// A tracker whose last successful write is `acquired_at` (the lock was
    /// just acquired when the heartbeat starts).
    fn starting_at(acquired_at: tokio::time::Instant) -> Self {
        Self {
            last_success: Some(acquired_at),
            last_unrefused: Some(acquired_at),
            ..Self::default()
        }
    }

    /// Returns the seconds since the last successful renewal exactly once
    /// per failure episode: the first time they reach
    /// [`INSTANCE_LOCK_TTL_SECS`], when a booting peer can judge the lock
    /// stale. Measured from the START of that renewal, which is no later
    /// than the heartbeat it stored, so it errs early. A success re-arms it.
    fn lapse_edge(&mut self, now: tokio::time::Instant) -> Option<u64> {
        let last = self.last_success?;
        let elapsed_secs = now.saturating_duration_since(last).as_secs();
        if self.lapsed || elapsed_secs < INSTANCE_LOCK_TTL_SECS {
            return None;
        }
        self.lapsed = true;
        Some(elapsed_secs)
    }
    /// Records one failed renewal. Returns `true` exactly once per failure
    /// episode: when the count first reaches
    /// [`INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR`].
    fn on_failure(&mut self) -> bool {
        self.consecutive = self.consecutive.saturating_add(1);
        if !self.escalated && self.consecutive >= INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR {
            self.escalated = true;
            return true;
        }
        false
    }

    /// Records an attempt that ended at `now` with no answer about the holder
    /// (unreachable, throttled, timed out, inconclusive). O(1).
    fn on_no_answer(&mut self, now: tokio::time::Instant) {
        if self.last_unrefused.is_some() {
            self.last_unrefused = Some(now);
        }
    }

    /// `true` once SSM has done nothing but refuse this process on
    /// permissions for [`INSTANCE_LOCK_TTL_SECS`]. O(1).
    fn refused_past_ttl(&self, now: tokio::time::Instant) -> bool {
        self.last_unrefused.is_some_and(|last| {
            now.saturating_duration_since(last) >= Duration::from_secs(INSTANCE_LOCK_TTL_SECS)
        })
    }

    /// Whole seconds from the last successful renewal to `now` (0 when none
    /// is known).
    fn secs_since_success(&self, now: tokio::time::Instant) -> u64 {
        self.last_success
            .map_or(0, |last| now.saturating_duration_since(last).as_secs())
    }

    /// Monotonic deadline for the next renewal attempt from `now` (Wave-33).
    ///
    /// - Healthy (`consecutive == 0`): waits until
    ///   `last_success + INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS` (floored to
    ///   `now` so a slow acquire/settle never pushes the first renewal late).
    /// - Failing (`consecutive > 0`): fast-retries every
    ///   [`INSTANCE_LOCK_FAST_RETRY_SECS`] from `now`, for as long as the
    ///   failures last, so a recovered Parameter Store is noticed in seconds.
    fn next_renew_deadline(&self, now: tokio::time::Instant) -> tokio::time::Instant {
        if self.consecutive > 0 {
            now + Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS)
        } else {
            let interval = Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
            self.last_success
                .map_or(now + interval, |last| (last + interval).max(now))
        }
    }

    /// Records one successful renewal that started at `started`. Returns the
    /// failure count it ends, if any, and re-arms both latches.
    fn on_success(&mut self, started: tokio::time::Instant) -> Option<u32> {
        let ended = (self.consecutive > 0).then_some(self.consecutive);
        self.consecutive = 0;
        self.escalated = false;
        self.lapsed = false;
        self.last_success = Some(started);
        self.last_unrefused = Some(started);
        ended
    }
}

/// What the heartbeat loop does after one tick.
#[derive(Debug, PartialEq, Eq)]
enum HeartbeatStep {
    Continue,
    Exit,
}

/// SSM error codes that mean "answered, and refused this process on
/// permissions" (2026-12-24). An expired credential or a rejected signature
/// time is deliberately absent: both follow from an outage or a clock step,
/// and neither says anything about another holder.
const SSM_REFUSAL_CODES: [&str; 3] = ["AccessDenied", "UnrecognizedClient", "InvalidClientTokenId"];

/// `true` when a renewal error is a permission refusal rather than an outage.
/// Everything not recognised counts as an outage. Cold path, once per failed
/// renewal.
fn is_ssm_refusal(error_chain: &str) -> bool {
    SSM_REFUSAL_CODES
        .iter()
        .any(|code| error_chain.contains(code))
}

/// One heartbeat tick: runs `renew` under
/// [`INSTANCE_LOCK_RENEW_TIMEOUT_SECS`] and acts on the verdict (2026-10-11,
/// audit SUP-9; outage rule 2026-12-24, dual-instance-lock runbook, last
/// section).
///
/// - `Ok(true)`: renewed. Logs once at INFO when it ends a failure run.
/// - `Err(SlowRenewalLanded)`: renewed too, counted and warned (2026-12-24).
/// - `Ok(false)`: SSM answered and this process is not the holder. Clears
///   `held_flag` first (the RESILIENCE-03 mint tripwire and the socket dial
///   gate), logs RESILIENCE-01, returns `Exit`: the process stops at once.
/// - `Err` or timeout, any length of time: Parameter Store gave no answer
///   about the holder, so `held_flag` is NOT touched and capture continues.
///   Counted on `tv_instance_lock_renew_failed_total` and the consecutive
///   gauge every time; ONE coded RESILIENCE-01 `error!`
///   (`stage = "renew_failing"`) per episode, at the failure that reaches
///   [`INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR`]; uncoded `warn!` lines at
///   powers of two and once past the TTL; the rest at `debug!`.
/// - A permission refusal is not an outage: SSM answered. The rule is
///   unchanged, an unbroken [`INSTANCE_LOCK_TTL_SECS`] of refusals clears the
///   flag, logs one RESILIENCE-01 `error!` (`stage = "renew_lapsed"`) and
///   returns `Exit`.
///
/// `renew_failing` and `renew_lapsed` reuse the RESILIENCE-01 code for SSM
/// reachability, NOT a dual-instance detection: no peer has been seen. Their
/// `severity` field is therefore `high`, not the code's `critical`, and the
/// feed scoreboard does not count these stages as dual-instance evidence
/// (`feed_scoreboard_boot`).
///
/// A renewal cancelled by the timeout may still land its put on the server.
/// If a peer took the lock in the meantime, our next read-back sees a
/// foreign holder (`Ok(false)`) and the heartbeat exits. Cold path, at most
/// once per 5 s, O(1).
async fn heartbeat_tick<Fut>(
    renew: Fut,
    tracker: &mut RenewFailureTracker,
    held_flag: &std::sync::atomic::AtomicBool,
    env: &str,
    host_id: &str,
) -> HeartbeatStep
where
    Fut: Future<Output = Result<bool>>,
{
    let started = tokio::time::Instant::now();
    let unrenewed_secs = tracker.secs_since_success(started);
    let outcome =
        tokio::time::timeout(Duration::from_secs(INSTANCE_LOCK_RENEW_TIMEOUT_SECS), renew)
            .await
            .map(|renewed| accept_slow_renewal(renewed, env, host_id));
    let (reason, err) = match outcome {
        Ok(Ok(true)) => {
            if let Some(failed_attempts) = tracker.on_success(started) {
                info!(
                    target: "tickvault::instance_lock",
                    stage = "renew_recovered",
                    env = %env,
                    host_id = %host_id,
                    failed_attempts,
                    unrenewed_secs,
                    "instance-lock renewal succeeded again after {failed_attempts} \
                     failed attempt(s): the holder was read back as this process \
                     before anything was written"
                );
            }
            metrics::gauge!("tv_instance_lock_renew_consecutive_failures").set(0.0);
            return HeartbeatStep::Continue;
        }
        Ok(Ok(false)) => {
            // Flip BEFORE logging so the mint tripwire (RESILIENCE-03) is
            // armed at the earliest possible instant.
            held_flag.store(false, std::sync::atomic::Ordering::Release);
            error!(
                target: "tickvault::instance_lock",
                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                severity = ErrorCode::Resilience01DualInstanceDetected
                    .severity()
                    .as_str(),
                env = %env,
                host_id = %host_id,
                "instance lock lost — another process now holds the lock; \
                 heartbeat task exiting; token mint is now REFUSED \
                 (RESILIENCE-03 tripwire armed)"
            );
            return HeartbeatStep::Exit;
        }
        Ok(Err(err)) => ("error", err),
        Err(_elapsed) => (
            "timeout",
            anyhow!("renewal did not finish within {INSTANCE_LOCK_RENEW_TIMEOUT_SECS}s"),
        ),
    };
    metrics::counter!("tv_instance_lock_renew_failed_total", "reason" => reason).increment(1);
    let escalate = tracker.on_failure();
    let consecutive = tracker.consecutive;
    metrics::gauge!("tv_instance_lock_renew_consecutive_failures").set(f64::from(consecutive));
    // `{:#}` prints the whole anyhow chain, so the SDK cause (DNS, connect,
    // AccessDenied, throttling) reaches the log, not only the outer context.
    // Cold path, at most once per 5 s: the allocation is fine.
    let error_chain = format!("{err:#}");
    let refused = is_ssm_refusal(&error_chain);
    let now = tokio::time::Instant::now();
    if !refused {
        tracker.on_no_answer(now);
    }
    let past_ttl = tracker.lapse_edge(now).is_some();
    if escalate {
        // The one coded line of the episode. RESILIENCE-01 is reused for SSM
        // reachability; this is NOT a dual-instance detection, so the
        // severity is `high`, not the code's `critical` (see
        // `heartbeat_tick` docs).
        error!(
            target: "tickvault::instance_lock",
            code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
            severity = Severity::High.as_str(),
            stage = "renew_failing",
            env = %env,
            host_id = %host_id,
            reason,
            refused,
            consecutive,
            retry_secs = INSTANCE_LOCK_FAST_RETRY_SECS,
            ttl_secs = INSTANCE_LOCK_TTL_SECS,
            error = %error_chain,
            "instance-lock renewal has failed {consecutive} times in a row (SSM \
             reachability, not a peer). This process still holds the lock and keeps \
             capturing while Parameter Store gives no answer; it stops at once if an \
             answer names another holder, or after {INSTANCE_LOCK_TTL_SECS}s of \
             nothing but permission refusals"
        );
    } else if past_ttl || consecutive.is_power_of_two() {
        warn!(
            target: "tickvault::instance_lock",
            stage = "renew_failed",
            env = %env,
            host_id = %host_id,
            reason,
            refused,
            consecutive,
            past_ttl,
            unrenewed_secs = tracker.secs_since_success(now),
            error = %error_chain,
            "instance-lock renewal failed; retrying, capture continues"
        );
    } else {
        debug!(
            target: "tickvault::instance_lock",
            stage = "renew_failed",
            reason,
            refused,
            consecutive,
            error = %error_chain,
            "instance-lock renewal failed; retrying"
        );
    }
    if refused && tracker.refused_past_ttl(now) {
        // SSM answers but will not let this process read or renew the lock,
        // which is not the outage the owner's 2026-12-24 decision covers, so
        // the earlier rule stands: stop after one TTL. Flag first, so the
        // mint tripwire and the dial gate see it immediately.
        held_flag.store(false, std::sync::atomic::Ordering::Release);
        error!(
            target: "tickvault::instance_lock",
            code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
            severity = Severity::High.as_str(),
            stage = "renew_lapsed",
            env = %env,
            host_id = %host_id,
            reason,
            consecutive,
            unrenewed_secs = tracker.secs_since_success(now),
            ttl_secs = INSTANCE_LOCK_TTL_SECS,
            error = %error_chain,
            "Parameter Store has refused this process the instance lock on permissions \
             for {INSTANCE_LOCK_TTL_SECS}s: ownership cannot be shown, stopping \
             (held_flag=false, graceful shutdown). Check the instance role's SSM \
             permissions"
        );
        return HeartbeatStep::Exit;
    }
    HeartbeatStep::Continue
}

/// Turns a [`SlowRenewalLanded`] into the success it is, counted and warned;
/// every other result passes through.
fn accept_slow_renewal(renewed: Result<bool>, env: &str, host_id: &str) -> Result<bool> {
    let slow = match &renewed {
        Err(err) => err.downcast_ref::<SlowRenewalLanded>().copied(),
        Ok(_) => None,
    };
    let Some(slow) = slow else {
        return renewed;
    };
    metrics::counter!("tv_instance_lock_renew_slow_total").increment(1);
    warn!(
        target: "tickvault::instance_lock",
        code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
        stage = "renew_slow",
        env = %env,
        host_id = %host_id,
        window_ms = slow.window_ms,
        "instance-lock renewal landed, but the SSM calls were slow; the lock is still held"
    );
    Ok(true)
}

/// How the heartbeat task ended (CONC-4 review, 2026-10-11). Until this date
/// the task returned `()`, so the shutdown release counted "the task ended"
/// as "the lock was released", including a failed `DeleteParameter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeartbeatExit {
    /// Shutdown: our SSM parameter was deleted.
    Released,
    /// Shutdown: there was nothing of ours to delete (already gone, or held
    /// by another process).
    NothingToRelease,
    /// Shutdown: the release failed (SSM error, or a value that is not a
    /// lock), so the parameter may still be in SSM until the TTL clears it.
    ReleaseFailed,
    /// No shutdown: Parameter Store answered and this process is not the
    /// holder (another holder, or the value is gone or unreadable), or it
    /// refused this process on permissions for a whole TTL. Never an outage
    /// (2026-12-24).
    LostOwnership,
}

/// Set by the heartbeat's shutdown arm just before it clears the held flag
/// (CONC-4 review, 2026-10-11). Process-wide: one heartbeat per process.
static RELEASED_AT_SHUTDOWN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Notified when the heartbeat loses SSM lock ownership to another holder.
/// Stores one permit so a loss observed before `main` enters its shutdown wait
/// still triggers immediate graceful shutdown instead of running split-brain.
static OWNERSHIP_LOST: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Resolves once the instance-lock heartbeat exits with
/// [`HeartbeatExit::LostOwnership`]. Cancel-safe, O(1), zero allocation.
pub async fn ownership_lost() {
    OWNERSHIP_LOST.notified().await;
}

/// True once the heartbeat has given the lock up because this process is
/// stopping, not because a peer took it. The RESILIENCE-03 mint tripwire
/// reads it so a renewal that lands during the last seconds of a clean stop
/// refuses the mint without paging "another instance holds the lock".
///
/// # Complexity
/// O(1): one atomic load.
#[must_use]
pub fn lock_released_at_shutdown() -> bool {
    RELEASED_AT_SHUTDOWN.load(std::sync::atomic::Ordering::Acquire)
}

/// Spawns the instance-lock heartbeat task.
///
/// The returned `JoinHandle` is held by the boot code so a clean shutdown
/// can wait for the final release to settle. The `shutdown` `Notify`
/// flows from the same source as every other tokio task. When notified,
/// the heartbeat exits its loop, performs ONE last `release_instance_lock`
/// so the next boot sees a clean slate immediately (instead of waiting
/// 90 s for the next instance to consider the slot stale), and returns.
///
/// Heartbeat loss-of-ownership policy: if `renew_instance_lock` returns
/// `Ok(false)` — meaning a foreign instance has stolen our slot — the
/// task logs `RESILIENCE-01` at ERROR level, flips `held_flag` to
/// `false` (so the RESILIENCE-03 mint tripwire in
/// `TokenManager::acquire_token` refuses any further
/// `generateAccessToken` calls — dual-instance lock hardening
/// 2026-07-04), and EXITS. The boot code that owns this `JoinHandle`
/// MUST observe the exit (e.g. via a watchdog or by treating lock-loss
/// as a HALT signal).
///
/// Parameter Store outage (owner decision 2026-12-24, runbook
/// `dual-instance-lock-2026-07-04.md`, last section; replaces the Wave-12
/// 90 s self-stop): each renewal runs under
/// [`INSTANCE_LOCK_RENEW_TIMEOUT_SECS`]; an SSM error or a timeout is counted
/// (`tv_instance_lock_renew_failed_total{reason}`,
/// `tv_instance_lock_renew_consecutive_failures`, local Prometheus only),
/// retried every [`INSTANCE_LOCK_FAST_RETRY_SECS`], and never clears
/// `held_flag`, so sockets, re-dials and token renewal keep working however
/// long the outage lasts. One coded RESILIENCE-01 `error!`
/// (`stage = "renew_failing"`) per episode. The first answer after the
/// outage is a READ of the holder: ours is renewed, anyone else's ends the
/// task before anything is written. There is no deadline arm in the loop: a
/// process that was frozen for minutes asks SSM first. See `heartbeat_tick`,
/// also for the one case that still stops after a TTL (permission refusals).
///
/// Limitation: while SSM is unreachable two processes cannot see each other.
/// A second one cannot take the lock either if SSM is down for it too.
///
/// Covered by `test_instance_lock_heartbeat_shutdown_releases_and_exits` and
/// `test_instance_lock_heartbeat_pages_and_exits_on_lost_ownership` (both
/// against a loopback SSM stub), and by the `heartbeat_tick` tests.
pub fn spawn_instance_lock_heartbeat(
    ssm: Arc<SsmClient>,
    env: String,
    host_id: String,
    shutdown: Arc<Notify>,
    held_flag: Arc<std::sync::atomic::AtomicBool>,
) -> JoinHandle<HeartbeatExit> {
    let path = compute_instance_lock_path(&env);
    // Wave-33: seed `RenewFailureTracker` from the pre-Put/pre-eval monotonic
    // timestamp captured during `try_acquire_instance_lock` (when present for
    // this runtime/path/host_id) so a 10–30 s settle/RTT never delays the
    // first renewal. Falls back to `Instant::now()` for direct callers/tests.
    let acquired_mono =
        take_acquired_mono(&path, &host_id).unwrap_or_else(tokio::time::Instant::now);
    spawn_instance_lock_heartbeat_from(ssm, env, host_id, shutdown, held_flag, acquired_mono)
}

/// Like [`spawn_instance_lock_heartbeat`], with an explicit monotonic acquire
/// instant (`acquired_mono`) captured before the lock's SSM write (Wave-33).
pub fn spawn_instance_lock_heartbeat_from(
    ssm: Arc<SsmClient>,
    env: String,
    host_id: String,
    shutdown: Arc<Notify>,
    held_flag: Arc<std::sync::atomic::AtomicBool>,
    acquired_mono: tokio::time::Instant,
) -> JoinHandle<HeartbeatExit> {
    tokio::spawn(async move {
        info!(
            target: "tickvault::instance_lock",
            env = %env,
            host_id = %host_id,
            interval_secs = INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS,
            fast_retry_secs = INSTANCE_LOCK_FAST_RETRY_SECS,
            ttl_secs = INSTANCE_LOCK_TTL_SECS,
            "instance-lock heartbeat task started (SSM backend)"
        );
        let mut tracker = RenewFailureTracker::starting_at(acquired_mono);
        // First-sample baseline: both series exist at 0 before any failure.
        metrics::gauge!("tv_instance_lock_renew_consecutive_failures").set(0.0);
        metrics::counter!("tv_instance_lock_renew_failed_total", "reason" => "error").increment(0);
        metrics::counter!("tv_instance_lock_renew_failed_total", "reason" => "timeout")
            .increment(0);
        metrics::counter!("tv_instance_lock_renew_slow_total").increment(0);
        loop {
            let next_renew = tracker.next_renew_deadline(tokio::time::Instant::now());
            tokio::select! {
                biased;
                () = shutdown.notified() => {
                    info!(
                        target: "tickvault::instance_lock",
                        "shutdown signalled — releasing instance lock"
                    );
                    // We are about to give the lock up — refuse any
                    // further mint from this process (fail-closed;
                    // RESILIENCE-03 tripwire). The shutdown latch goes
                    // first, so a mint refused from here on reads as a
                    // stopping process, not a peer (CONC-4 review).
                    RELEASED_AT_SHUTDOWN.store(true, std::sync::atomic::Ordering::Release);
                    held_flag.store(false, std::sync::atomic::Ordering::Release);
                    let path = compute_instance_lock_path(&env);
                    return match release_lock_at_path(&ssm, &path, &host_id).await {
                        Ok(ReleaseFound::Deleted) => HeartbeatExit::Released,
                        Ok(ReleaseFound::AlreadyGone | ReleaseFound::HeldByOther) => {
                            HeartbeatExit::NothingToRelease
                        }
                        Ok(ReleaseFound::Unparseable | ReleaseFound::SkippedUnsafe) => {
                            HeartbeatExit::ReleaseFailed
                        }
                        Err(err) => {
                            warn!(
                                target: "tickvault::instance_lock",
                                code = ErrorCode::Resilience01DualInstanceDetected.code_str(),
                                stage = "release_at_shutdown_failed",
                                error = %err,
                                "instance-lock release on shutdown failed (slot will be \
                                 considered stale within {}s by the next booting instance)",
                                INSTANCE_LOCK_TTL_SECS
                            );
                            HeartbeatExit::ReleaseFailed
                        }
                    };
                }
                () = tokio::time::sleep_until(next_renew) => {
                    // A successful renewal is silent (SELFTEST-01 gives the
                    // daily positive ping); an answer that names another
                    // holder exits; a failure or a renewal past its timeout
                    // is counted and fast-retried, with capture untouched. A
                    // stop during the renewal's settle ends the settle; the
                    // next loop turn takes the shutdown arm.
                    let step = heartbeat_tick(
                        renew_instance_lock_until_stop(
                            &ssm,
                            &env,
                            &host_id,
                            tracker.consecutive > 0,
                            &shutdown,
                        ),
                        &mut tracker,
                        &held_flag,
                        &env,
                        &host_id,
                    )
                    .await;
                    if step == HeartbeatStep::Exit {
                        OWNERSHIP_LOST.notify_one();
                        return HeartbeatExit::LostOwnership;
                    }
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// SSM transport helpers (thin async wrappers — kept private so the public
// surface stays small and the error mapping is centralised).
// ---------------------------------------------------------------------------

/// Puts the lock value and returns the parameter VERSION SSM assigned to
/// this write (2026-10-01, R7: read by [`classify_write`]; the SDK reads 0
/// when the field is absent, which classifies as `Inconclusive`).
async fn put_parameter(ssm: &SsmClient, path: &str, value: &str, overwrite: bool) -> Result<i64> {
    let out = ssm
        .put_parameter()
        .name(path)
        .value(value)
        .r#type(ParameterType::String)
        .overwrite(overwrite)
        .send()
        .await
        // DisplayErrorContext (fix 2026-07-04): `SdkError`'s bare Display is
        // just "service error" — the error CODE never reached the anyhow
        // message, so `is_already_exists` could NEVER match and a genuine
        // dual boot fail-closed Err'd instead of returning the typed
        // `AlreadyHeld` (the RESILIENCE-01 / GROWW-SCALE-05 page path).
        // The full-context formatter preserves "ParameterAlreadyExists"
        // in the chain. Pinned by
        // `test_try_acquire_instance_lock_already_held_by_fresh_peer`.
        .map_err(|err| anyhow!("{}", aws_sdk_ssm::error::DisplayErrorContext(&err)))?;
    Ok(out.version())
}

/// Value-only read — a thin wrapper over [`get_parameter_versioned`] for
/// the paths that make no write decision (release, force takeover).
async fn get_parameter(ssm: &SsmClient, path: &str) -> Result<Option<String>> {
    Ok(get_parameter_versioned(ssm, path).await?.map(|(v, _)| v))
}

/// Reads the lock value together with its parameter VERSION (2026-10-01,
/// R7). `Ok(None)` = the parameter is absent; the version reads 0 when SSM
/// omits it.
async fn get_parameter_versioned(ssm: &SsmClient, path: &str) -> Result<Option<(String, i64)>> {
    let result = ssm.get_parameter().name(path).send().await;
    match result {
        Ok(out) => Ok(out
            .parameter()
            .and_then(|p| p.value().map(|v| (v.to_string(), p.version())))),
        Err(err) => {
            // DisplayErrorContext (fix 2026-07-04): same as put_parameter —
            // the bare Display hid "ParameterNotFound", so an absent
            // parameter surfaced as a generic Err instead of Ok(None)
            // (release-after-expiry became a spurious failure). Pinned by
            // `test_renew_instance_lock_false_when_parameter_not_found_error`.
            let msg = format!("{}", aws_sdk_ssm::error::DisplayErrorContext(&err));
            if msg.contains("ParameterNotFound") {
                Ok(None)
            } else {
                Err(anyhow!("{msg}"))
            }
        }
    }
}

fn is_already_exists(err: &anyhow::Error) -> bool {
    let msg = format!("{err:?}");
    // SSM returns `ParameterAlreadyExists` when PutParameter with
    // overwrite=false hits an existing parameter.
    msg.contains("ParameterAlreadyExists")
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // AcquireOutcome — pure enum invariants (the async fns themselves are
    // TEST-EXEMPT because they need a real SSM endpoint, but the value
    // type the boot path pattern-matches on is unit-testable in isolation).
    // -----------------------------------------------------------------------

    #[test]
    fn test_acquire_outcome_acquired_and_already_held_are_distinct() {
        let a = AcquireOutcome::Acquired;
        let b = AcquireOutcome::AlreadyHeld {
            holder: "other".into(),
        };
        assert_ne!(a, b);
    }

    #[test]
    fn test_acquire_outcome_already_held_carries_holder() {
        let outcome = AcquireOutcome::AlreadyHeld {
            holder: "i-0123abc:42:0000000000000001".into(),
        };
        match outcome {
            AcquireOutcome::AlreadyHeld { holder } => assert!(holder.contains("i-0123abc")),
            AcquireOutcome::Acquired => panic!("expected AlreadyHeld"),
        }
    }

    #[test]
    fn test_acquire_outcome_already_held_empty_holder_is_valid() {
        let outcome = AcquireOutcome::AlreadyHeld {
            holder: String::new(),
        };
        match outcome {
            AcquireOutcome::AlreadyHeld { holder } => assert!(holder.is_empty()),
            AcquireOutcome::Acquired => panic!("expected AlreadyHeld"),
        }
    }

    #[test]
    fn test_crashed_holder_stale_after_ttl_is_takeover_eligible() {
        // Dual-instance lock hardening 2026-07-04: a holder that hard-crashed
        // (heartbeat stopped, no release) MUST become takeover-eligible once
        // its last heartbeat is older than the TTL — this is the automatic
        // self-heal that makes the --force-instance-takeover flag a
        // wedged-lock-only tool, never a routine one.
        let crashed = LockValue::new("i-dead:1:0000000000000001", 1_000);
        // One heartbeat interval later: still fresh — NOT takeover-eligible.
        assert!(!crashed.is_stale(
            1_000 + INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS,
            INSTANCE_LOCK_TTL_SECS
        ));
        // Just past the TTL: stale — the next booting instance takes over
        // WITHOUT any operator flag.
        assert!(crashed.is_stale(1_000 + INSTANCE_LOCK_TTL_SECS + 1, INSTANCE_LOCK_TTL_SECS));
    }

    // -----------------------------------------------------------------------
    // Constants
    // -----------------------------------------------------------------------

    #[test]
    fn test_instance_lock_constants_pinned() {
        assert_eq!(INSTANCE_LOCK_TTL_SECS, 90);
        assert_eq!(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS, 30);
        assert_eq!(INSTANCE_LOCK_SSM_PATH_PREFIX, "/tickvault");
    }

    #[test]
    fn test_heartbeat_is_one_third_of_ttl() {
        assert!(
            INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS * 3 <= INSTANCE_LOCK_TTL_SECS,
            "heartbeat must allow at least two retries before TTL expiry"
        );
    }

    // -----------------------------------------------------------------------
    // Renewal failure counting + escalation (2026-10-11, audit SUP-9)
    // -----------------------------------------------------------------------

    #[test]
    fn test_renew_failure_tracker_escalates_once_at_threshold() {
        let mut tracker = RenewFailureTracker::default();
        let mut escalations = 0;
        for attempt in 1..=10u32 {
            let escalated = tracker.on_failure();
            if escalated {
                escalations += 1;
                assert_eq!(attempt, INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR);
            }
            assert_eq!(tracker.consecutive, attempt);
        }
        assert_eq!(escalations, 1, "escalation is edge-latched per episode");
    }

    #[test]
    fn test_renew_failure_tracker_success_resets_and_rearms() {
        let mut tracker = RenewFailureTracker::default();
        assert_eq!(
            tracker.on_success(tokio::time::Instant::now()),
            None,
            "no failure run to end"
        );
        for _ in 0..INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR {
            tracker.on_failure();
        }
        assert_eq!(
            tracker.on_success(tokio::time::Instant::now()),
            Some(INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR)
        );
        assert_eq!(tracker.consecutive, 0);
        // A new episode escalates again.
        let escalated: Vec<bool> = (0..INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR)
            .map(|_| tracker.on_failure())
            .collect();
        assert_eq!(escalated.last(), Some(&true));
        assert_eq!(escalated.iter().filter(|e| **e).count(), 1);
    }

    #[test]
    fn test_renew_failure_tracker_saturates() {
        let mut tracker = RenewFailureTracker {
            consecutive: u32::MAX,
            escalated: true,
            ..RenewFailureTracker::default()
        };
        assert!(!tracker.on_failure());
        assert_eq!(tracker.consecutive, u32::MAX);
    }

    #[test]
    fn test_renew_failures_escalate_before_the_ttl_lapses() {
        let worst_case_escalation_secs = u64::from(INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR)
            * INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS
            + INSTANCE_LOCK_RENEW_TIMEOUT_SECS;
        assert!(
            worst_case_escalation_secs < INSTANCE_LOCK_TTL_SECS,
            "escalation at {worst_case_escalation_secs}s must land before the \
             {INSTANCE_LOCK_TTL_SECS}s TTL"
        );
        assert!(
            INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR >= 2,
            "one blip must not escalate"
        );
    }

    #[test]
    fn test_renew_timeout_is_below_the_heartbeat_interval() {
        assert!(INSTANCE_LOCK_RENEW_TIMEOUT_SECS < INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
        assert!(INSTANCE_LOCK_RENEW_TIMEOUT_SECS > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_tick_counts_a_hung_renewal_as_a_failure() {
        let mut tracker = RenewFailureTracker::default();
        let held = AtomicBool::new(true);
        let started = tokio::time::Instant::now();
        // Outer bound: if the timeout wrapper inside heartbeat_tick were
        // removed, this fails fast instead of hanging the test job.
        let step = tokio::time::timeout(
            Duration::from_secs(INSTANCE_LOCK_RENEW_TIMEOUT_SECS * 2),
            heartbeat_tick(
                std::future::pending::<Result<bool>>(),
                &mut tracker,
                &held,
                "test",
                "host-a",
            ),
        )
        .await
        .expect("heartbeat_tick must bound a hung renewal by its own timeout");
        assert_eq!(step, HeartbeatStep::Continue);
        assert_eq!(
            tracker.consecutive, 1,
            "a hung renewal is a counted failure"
        );
        assert!(
            held.load(Ordering::Acquire),
            "a failure never drops the lock"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(INSTANCE_LOCK_RENEW_TIMEOUT_SECS),
            "the renewal is cut off at the local timeout"
        );
    }

    #[tokio::test]
    async fn test_heartbeat_tick_second_failure_escalates_and_success_recovers() {
        let mut tracker = RenewFailureTracker::default();
        let held = AtomicBool::new(true);
        for _ in 0..INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR {
            let step = heartbeat_tick(
                async { Err(anyhow!("ssm unreachable")) },
                &mut tracker,
                &held,
                "test",
                "host-a",
            )
            .await;
            assert_eq!(step, HeartbeatStep::Continue);
        }
        assert_eq!(
            tracker.consecutive,
            INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR
        );
        assert!(tracker.escalated, "the threshold failure escalates");
        assert!(held.load(Ordering::Acquire));

        let step = heartbeat_tick(async { Ok(true) }, &mut tracker, &held, "test", "host-a").await;
        assert_eq!(step, HeartbeatStep::Continue);
        assert_eq!(tracker.consecutive, 0);
        assert!(!tracker.escalated, "a success re-arms the escalation");
        assert!(held.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn test_heartbeat_tick_lost_clears_flag_and_exits() {
        let mut tracker = RenewFailureTracker::default();
        let held = AtomicBool::new(true);
        let step = heartbeat_tick(async { Ok(false) }, &mut tracker, &held, "test", "host-a").await;
        assert_eq!(step, HeartbeatStep::Exit);
        assert!(
            !held.load(Ordering::Acquire),
            "lock loss arms the mint tripwire"
        );
    }

    /// A `Write` sink the heartbeat log-capture tests log into.
    #[derive(Clone, Default)]
    struct HeartbeatLogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for HeartbeatLogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl HeartbeatLogSink {
        fn text(&self) -> String {
            String::from_utf8_lossy(
                &self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .into_owned()
        }

        /// Installs a thread-local subscriber writing into this sink. The
        /// current-thread test runtime polls `heartbeat_tick` on this thread.
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let writer = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .finish();
            crate::test_support::keep_callsite_interest_shared();
            tracing::subscriber::set_default(subscriber)
        }
    }

    #[tokio::test]
    async fn test_heartbeat_tick_logs_one_coded_line_and_thinned_warnings() {
        let sink = HeartbeatLogSink::default();
        let _guard = sink.install();
        let mut tracker = RenewFailureTracker::default();
        let held = AtomicBool::new(true);
        let attempts = 64_u32;
        for _ in 0..attempts {
            heartbeat_tick(
                async { Err(anyhow!("dns lookup failed").context("GetParameter failed")) },
                &mut tracker,
                &held,
                "test",
                "host-a",
            )
            .await;
        }
        let out = sink.text();
        let failing: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("renew_failing"))
            .collect();
        assert_eq!(failing.len(), 1, "one escalation per episode:\n{out}");
        assert!(failing[0].contains("ERROR"), "{}", failing[0]);
        assert!(failing[0].contains("RESILIENCE-01"), "{}", failing[0]);
        assert!(
            failing[0].contains("severity=\"high\""),
            "an SSM blip is not a critical dual-instance detection: {}",
            failing[0]
        );
        assert!(
            failing[0].contains("dns lookup failed"),
            "the whole error chain reaches the log, not only the outer context: {}",
            failing[0]
        );
        assert_eq!(
            out.matches("RESILIENCE-01").count(),
            1,
            "one coded line per episode:\n{out}"
        );
        let warned = out
            .lines()
            .filter(|l| l.contains("renew_failed") && l.contains("WARN"))
            .count();
        assert_eq!(
            warned, 6,
            "powers of two only (1, 4, 8, 16, 32, 64; 2 is the coded line):\n{out}"
        );
        assert!(
            !out.contains("renew_lapsed"),
            "no lapse without a known last success:\n{out}"
        );
    }

    #[test]
    fn test_renew_failure_tracker_lapse_edge_fires_once_per_episode() {
        let t0 = tokio::time::Instant::now();
        let ttl = Duration::from_secs(INSTANCE_LOCK_TTL_SECS);
        let mut tracker = RenewFailureTracker::starting_at(t0);
        assert_eq!(tracker.lapse_edge(t0), None);
        assert_eq!(tracker.lapse_edge(t0 + ttl), Some(INSTANCE_LOCK_TTL_SECS));
        assert_eq!(tracker.lapse_edge(t0 + ttl * 2), None, "latched");
        tracker.on_success(t0 + ttl * 2);
        assert_eq!(tracker.lapse_edge(t0 + ttl * 2), None);
        assert_eq!(
            tracker.lapse_edge(t0 + ttl * 3),
            Some(INSTANCE_LOCK_TTL_SECS),
            "a success re-arms it from that renewal's start"
        );
    }

    /// Owner decision 2026-12-24: an outage of seconds, minutes or hours
    /// never clears the held flag, logs one coded line, and the first
    /// verified renewal after it ends the episode.
    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_tick_outage_of_seconds_minutes_or_hours_keeps_the_lock() {
        for outage_secs in [5_u64, 60, 10 * 60, 6 * 3600] {
            let sink = HeartbeatLogSink::default();
            let _guard = sink.install();
            let mut tracker = RenewFailureTracker::starting_at(tokio::time::Instant::now());
            let held = AtomicBool::new(true);
            let start = tokio::time::Instant::now();
            let mut attempt = 0_u32;
            while start.elapsed() < Duration::from_secs(outage_secs) {
                attempt += 1;
                // Alternate the three outage shapes: no answer at all, a
                // refused connection, and throttling.
                let shape = attempt % 3;
                let step = heartbeat_tick(
                    async move {
                        match shape {
                            0 => std::future::pending::<Result<bool>>().await,
                            1 => Err(anyhow!("dispatch failure: connection refused")),
                            _ => Err(anyhow!("ThrottlingException: Rate exceeded")),
                        }
                    },
                    &mut tracker,
                    &held,
                    "prod",
                    "host-a",
                )
                .await;
                assert_eq!(step, HeartbeatStep::Continue, "attempt {attempt}");
                assert!(held.load(Ordering::Acquire), "attempt {attempt}");
                let next = tracker.next_renew_deadline(tokio::time::Instant::now());
                assert_eq!(
                    next.saturating_duration_since(tokio::time::Instant::now()),
                    Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS),
                    "the retry cadence never widens"
                );
                tokio::time::sleep_until(next).await;
            }
            let step =
                heartbeat_tick(async { Ok(true) }, &mut tracker, &held, "prod", "host-a").await;
            assert_eq!(step, HeartbeatStep::Continue);
            assert_eq!(tracker.consecutive, 0);
            assert!(held.load(Ordering::Acquire));

            let out = sink.text();
            let coded = out.matches("RESILIENCE-01").count();
            assert_eq!(
                coded,
                usize::from(attempt >= INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR),
                "{outage_secs}s outage, {attempt} attempts"
            );
            assert!(out.contains("renew_recovered"), "{outage_secs}s outage");
            let warned = out.lines().filter(|l| l.contains("WARN")).count();
            assert!(warned >= 1, "{outage_secs}s outage must not be silent");
            assert!(warned <= 16, "{outage_secs}s outage logged {warned} lines");
        }
    }

    /// The first answer after a long outage is acted on at once.
    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_tick_foreign_holder_after_an_outage_stops_at_once() {
        let mut tracker = RenewFailureTracker::starting_at(tokio::time::Instant::now());
        let held = AtomicBool::new(true);
        for _ in 0..40 {
            tokio::time::advance(Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS)).await;
            let step = heartbeat_tick(
                async { Err(anyhow!("ssm unreachable")) },
                &mut tracker,
                &held,
                "prod",
                "host-a",
            )
            .await;
            assert_eq!(step, HeartbeatStep::Continue);
        }
        let step = heartbeat_tick(async { Ok(false) }, &mut tracker, &held, "prod", "host-a").await;
        assert_eq!(step, HeartbeatStep::Exit);
        assert!(!held.load(Ordering::Acquire));
    }

    /// A permission refusal is an answer, not an outage: the earlier 90 s
    /// stop still applies, and any outage in between restarts the count.
    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_tick_permission_refusals_still_stop_after_a_ttl() {
        let sink = HeartbeatLogSink::default();
        let _guard = sink.install();
        let step_secs = Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS);
        let ticks_per_ttl = INSTANCE_LOCK_TTL_SECS / INSTANCE_LOCK_FAST_RETRY_SECS;
        let mut tracker = RenewFailureTracker::starting_at(tokio::time::Instant::now());
        let held = AtomicBool::new(true);
        // Refused for one tick less than a TTL, then one unreachable attempt.
        for _ in 1..ticks_per_ttl {
            tokio::time::advance(step_secs).await;
            let step = heartbeat_tick(
                async { Err(anyhow!("AccessDeniedException: not authorized")) },
                &mut tracker,
                &held,
                "prod",
                "host-a",
            )
            .await;
            assert_eq!(step, HeartbeatStep::Continue);
        }
        tokio::time::advance(step_secs).await;
        let step = heartbeat_tick(
            async { Err(anyhow!("dispatch failure")) },
            &mut tracker,
            &held,
            "prod",
            "host-a",
        )
        .await;
        assert_eq!(step, HeartbeatStep::Continue, "an outage is not a refusal");
        assert!(held.load(Ordering::Acquire));
        // A whole TTL of refusals after it stops the process.
        for tick in 1..=ticks_per_ttl {
            tokio::time::advance(step_secs).await;
            let step = heartbeat_tick(
                async { Err(anyhow!("AccessDeniedException: not authorized")) },
                &mut tracker,
                &held,
                "prod",
                "host-a",
            )
            .await;
            let last = tick == ticks_per_ttl;
            assert_eq!(step == HeartbeatStep::Exit, last, "refusal {tick}");
            assert_eq!(held.load(Ordering::Acquire), !last, "refusal {tick}");
        }
        let out = sink.text();
        let lapsed: Vec<&str> = out.lines().filter(|l| l.contains("renew_lapsed")).collect();
        assert_eq!(lapsed.len(), 1, "{out}");
        assert!(lapsed[0].contains("ERROR") && lapsed[0].contains("severity=\"high\""));
    }

    #[test]
    fn test_is_ssm_refusal_only_for_permission_answers() {
        for refused in [
            "AccessDeniedException: User is not authorized to perform ssm:GetParameter",
            "UnrecognizedClientException: The security token is invalid",
            "InvalidClientTokenId",
        ] {
            assert!(is_ssm_refusal(refused), "{refused}");
        }
        for outage in [
            "dispatch failure: io error: connection refused",
            "renewal did not finish within 20s",
            "ThrottlingException: Rate exceeded",
            "TooManyUpdates",
            "InternalServerError",
            "ExpiredTokenException: The security token included in the request is expired",
            "InvalidSignatureException: Signature not yet current",
            "",
        ] {
            assert!(!is_ssm_refusal(outage), "{outage}");
        }
    }

    #[test]
    fn test_renew_failure_tracker_lapse_needs_a_known_success() {
        let mut tracker = RenewFailureTracker::default();
        let far_later =
            tokio::time::Instant::now() + Duration::from_secs(10 * INSTANCE_LOCK_TTL_SECS);
        assert_eq!(tracker.lapse_edge(far_later), None);
    }

    // -----------------------------------------------------------------------
    // compute_instance_lock_path
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // compute_named_lock_path (Session-B fix 2026-07-04 — the named-lock knob)
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_named_lock_path_groww_scale() {
        assert_eq!(
            compute_named_lock_path("prod", GROWW_SCALE_FLEET_LOCK_NAME),
            "/tickvault/prod/instance-lock-groww-scale"
        );
        assert_eq!(
            compute_named_lock_path("dev", GROWW_SCALE_FLEET_LOCK_NAME),
            "/tickvault/dev/instance-lock-groww-scale"
        );
    }

    #[test]
    fn test_groww_scale_lock_name_is_outside_groww_namespace() {
        // Token-minter lock (2026-07-02): TickVault must NEVER write any
        // /tickvault/<env>/groww/* parameter. The fleet lock parameter is
        // written (Put/Delete) by the lock machinery, so its path must NOT
        // sit under the groww/ namespace.
        let path = compute_named_lock_path("prod", GROWW_SCALE_FLEET_LOCK_NAME);
        assert!(
            !path.contains("/groww/"),
            "fleet lock path must be OUTSIDE /tickvault/<env>/groww/*: {path}"
        );
        assert!(path.starts_with("/tickvault/prod/"), "path={path}");
    }

    #[test]
    fn test_named_lock_path_dhan_name_matches_legacy_path() {
        // The named-lock knob must keep the Dhan lock path BYTE-IDENTICAL
        // to the pre-knob implementation (`/tickvault/<env>/instance-lock`).
        for env in ["prod", "dev", "sandbox", "", "  ", "prod\nX"] {
            assert_eq!(
                compute_named_lock_path(env, DHAN_INSTANCE_LOCK_NAME),
                compute_instance_lock_path(env),
                "env={env:?}"
            );
        }
        assert_eq!(DHAN_INSTANCE_LOCK_NAME, "instance-lock");
        assert_eq!(GROWW_SCALE_FLEET_LOCK_NAME, "instance-lock-groww-scale");
    }

    #[test]
    fn test_compute_named_lock_path_sanitises_env() {
        let path = compute_named_lock_path("prod\nMALICIOUS", GROWW_SCALE_FLEET_LOCK_NAME);
        assert!(!path.contains('\n'), "newline must not survive: {path}");
        assert!(
            path.ends_with("/instance-lock-groww-scale"),
            "suffix must stay intact: {path}"
        );
        // Empty env falls back to "unknown" — same as the Dhan path fn.
        assert_eq!(
            compute_named_lock_path("", GROWW_SCALE_FLEET_LOCK_NAME),
            "/tickvault/unknown/instance-lock-groww-scale"
        );
    }

    #[test]
    fn test_compute_named_lock_path_strips_path_separators() {
        // 2026-07-04 adversarial-review LOW: a '/'-bearing env must NOT
        // inject a path break — nothing may escape /tickvault/<env>/ into
        // the token-minter-banned groww/* subtree.
        let path = compute_named_lock_path("prod/groww", GROWW_SCALE_FLEET_LOCK_NAME);
        assert_eq!(path, "/tickvault/prodgroww/instance-lock-groww-scale");
        assert!(!path.contains("/groww/"), "namespace escape: {path}");
        // '.' is stripped too (defense-in-depth).
        assert_eq!(
            compute_named_lock_path("pr.od", GROWW_SCALE_FLEET_LOCK_NAME),
            "/tickvault/prod/instance-lock-groww-scale"
        );
        // A '/'-bearing lock NAME cannot escape either.
        let name_path = compute_named_lock_path("prod", "groww/evil");
        assert_eq!(name_path, "/tickvault/prod/growwevil");
        // An env that becomes empty after stripping falls back to "unknown".
        assert_eq!(
            compute_named_lock_path("///", GROWW_SCALE_FLEET_LOCK_NAME),
            "/tickvault/unknown/instance-lock-groww-scale"
        );
    }

    #[test]
    fn test_compute_instance_lock_path_smoke() {
        // Smoke check that pins the public symbol
        // `compute_instance_lock_path` is callable; the named cases
        // below exercise every branch.
        assert_eq!(
            compute_instance_lock_path("prod"),
            "/tickvault/prod/instance-lock"
        );
    }

    #[test]
    fn test_lock_path_prod() {
        assert_eq!(
            compute_instance_lock_path("prod"),
            "/tickvault/prod/instance-lock"
        );
    }

    #[test]
    fn test_lock_path_dev() {
        assert_eq!(
            compute_instance_lock_path("dev"),
            "/tickvault/dev/instance-lock"
        );
    }

    #[test]
    fn test_lock_path_empty_env_falls_back_to_unknown() {
        assert_eq!(
            compute_instance_lock_path(""),
            "/tickvault/unknown/instance-lock"
        );
        assert_eq!(
            compute_instance_lock_path("   "),
            "/tickvault/unknown/instance-lock"
        );
    }

    #[test]
    fn test_lock_path_strips_surrounding_whitespace() {
        assert_eq!(
            compute_instance_lock_path("prod  "),
            "/tickvault/prod/instance-lock"
        );
        assert_eq!(
            compute_instance_lock_path("  prod"),
            "/tickvault/prod/instance-lock"
        );
    }

    #[test]
    fn test_lock_path_sanitises_newlines() {
        let path = compute_instance_lock_path("prod\nMALICIOUS");
        assert!(!path.contains('\n'), "newline must not survive: {path}");
        assert!(
            path.starts_with("/tickvault/"),
            "prefix must stay intact: {path}"
        );
        assert!(
            path.ends_with("/instance-lock"),
            "suffix must stay intact: {path}"
        );
    }

    // -----------------------------------------------------------------------
    // generate_host_id (unchanged from the Valkey-era module — kept as-is
    // for binary-compat with the audit log host_id field).
    // -----------------------------------------------------------------------

    #[test]
    fn test_host_id_with_aws_instance_id() {
        let id = generate_host_id(12345, 0xDEAD_BEEF_CAFE_F00D, Some("i-0123abc"));
        assert_eq!(id, "i-0123abc:12345:deadbeefcafef00d");
    }

    #[test]
    fn test_host_id_without_aws_uses_local_prefix() {
        let id = generate_host_id(12345, 0xDEAD_BEEF_CAFE_F00D, None);
        assert_eq!(id, "local:12345:deadbeefcafef00d");
    }

    #[test]
    fn test_host_id_empty_aws_falls_back_to_local() {
        let id = generate_host_id(99, 1, Some(""));
        assert_eq!(id, "local:99:0000000000000001");
        let id_ws = generate_host_id(99, 1, Some("   "));
        assert_eq!(id_ws, "local:99:0000000000000001");
    }

    #[test]
    fn test_host_id_random_is_zero_padded_16_hex() {
        let id = generate_host_id(1, 0x1, Some("i-test"));
        assert!(
            id.ends_with("0000000000000001"),
            "boot_random must be 16-hex zero-padded: {id}"
        );
    }

    #[test]
    fn test_host_id_strips_aws_whitespace() {
        let dirty = "i-0123abc\n";
        let id = generate_host_id(1, 1, Some(dirty));
        assert!(!id.contains('\n'), "newline must be stripped: {id}");
        assert!(id.starts_with("i-0123abc:"), "id={id}");
    }

    #[test]
    fn test_host_id_different_pids_produce_different_ids() {
        let a = generate_host_id(100, 42, Some("i-test"));
        let b = generate_host_id(101, 42, Some("i-test"));
        assert_ne!(a, b);
    }

    #[test]
    fn test_host_id_different_random_seeds_produce_different_ids() {
        let a = generate_host_id(100, 42, Some("i-test"));
        let b = generate_host_id(100, 43, Some("i-test"));
        assert_ne!(a, b);
    }

    #[test]
    fn test_host_id_is_ilp_safe() {
        let id = generate_host_id(1, 1, Some("i-test,with,commas\nand newlines"));
        assert!(!id.contains(','), "comma must be stripped: {id}");
        assert!(!id.contains('\n'), "newline must be stripped: {id}");
    }

    #[test]
    fn test_generate_host_id_smoke() {
        let id = generate_host_id(1, 1, Some("i-test"));
        assert!(id.contains("i-test"));
    }

    // -----------------------------------------------------------------------
    // LockValue (JSON ser/de + staleness — these are the new SSM-specific
    // pure-logic primitives. End-to-end SSM behaviour is TEST-EXEMPT.)
    // -----------------------------------------------------------------------

    #[test]
    fn test_lock_value_to_json_smoke() {
        // Pin the public symbol `LockValue::to_json` is callable. The
        // round-trip test below exercises the full serialisation path;
        // this exists so the pub-fn-test-guard's `test.*to_json`
        // matcher finds a hit.
        let v = LockValue::new("x", 1);
        assert!(v.to_json().is_ok());
    }

    #[test]
    fn test_lock_value_roundtrips_through_json() {
        let v = LockValue::new("i-abc:1:00000000deadbeef", 1_700_000_000);
        let json = v.to_json().expect("serialise");
        let back = LockValue::from_json(&json).expect("parse");
        assert_eq!(back, v);
    }

    #[test]
    fn test_lock_value_new_initialises_heartbeat_equal_to_started() {
        let v = LockValue::new("x", 12345);
        assert_eq!(v.started_at_unix, 12345);
        assert_eq!(v.last_heartbeat_unix, 12345);
    }

    #[test]
    fn test_lock_value_is_stale_fresh_returns_false() {
        let v = LockValue::new("x", 1000);
        // 30s after the heartbeat with a 90s TTL → fresh.
        assert!(!v.is_stale(1030, INSTANCE_LOCK_TTL_SECS));
    }

    #[test]
    fn test_lock_value_is_stale_at_exact_ttl_returns_false() {
        // is_stale uses strict greater-than, so exactly TTL secs old
        // is still fresh (operator-locked: prefer false-fresh over
        // false-stale to avoid takeover thrash).
        let v = LockValue::new("x", 1000);
        assert!(!v.is_stale(1000 + INSTANCE_LOCK_TTL_SECS, INSTANCE_LOCK_TTL_SECS));
    }

    #[test]
    fn test_lock_value_is_stale_past_ttl_returns_true() {
        let v = LockValue::new("x", 1000);
        assert!(v.is_stale(1000 + INSTANCE_LOCK_TTL_SECS + 1, INSTANCE_LOCK_TTL_SECS));
    }

    #[test]
    fn test_lock_value_is_stale_clock_skew_backwards_does_not_panic() {
        // saturating_sub handles backwards clock skew without panic.
        let v = LockValue::new("x", 1000);
        assert!(!v.is_stale(500, INSTANCE_LOCK_TTL_SECS));
    }

    // -----------------------------------------------------------------------
    // LockValue::freshness — the 2026-08-09 skew-aware acquire classifier.
    //
    // The two clocks being compared live on two different boxes and there is
    // no fencing token, so these tests pin BOTH skew directions plus the
    // ordinary fresh/stale split.
    // -----------------------------------------------------------------------

    #[test]
    fn test_freshness_constants_pinned() {
        assert_eq!(INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS, 5);
        // The tolerance must stay far below the TTL, or a skew allowance
        // could swallow the entire staleness window.
        assert!(INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS < INSTANCE_LOCK_TTL_SECS);
    }

    #[test]
    fn test_lock_freshness_as_str_labels_are_stable() {
        // These strings ride log fields an operator greps — pin them.
        assert_eq!(LockFreshness::Fresh { age_secs: 0 }.as_str(), "fresh");
        assert_eq!(LockFreshness::Stale { age_secs: 91 }.as_str(), "stale");
        assert_eq!(
            LockFreshness::ClockSkewFuture { skew_secs: 6 }.as_str(),
            "clock_skew_future"
        );
    }

    #[test]
    fn test_lock_freshness_allows_takeover_only_for_stale() {
        assert!(!LockFreshness::Fresh { age_secs: 0 }.allows_takeover());
        assert!(LockFreshness::Stale { age_secs: 91 }.allows_takeover());
        assert!(!LockFreshness::ClockSkewFuture { skew_secs: 6 }.allows_takeover());
    }

    #[test]
    fn test_freshness_normal_case_is_fresh() {
        // The everyday path: a healthy holder heartbeating every 30s.
        let v = LockValue::new("holder", 1_000);
        let verdict = v.freshness(
            1_000 + INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS,
            INSTANCE_LOCK_TTL_SECS,
            INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
        );
        assert_eq!(
            verdict,
            LockFreshness::Fresh {
                age_secs: INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS
            }
        );
        assert!(!verdict.allows_takeover());
        assert_eq!(verdict.as_str(), "fresh");
    }

    #[test]
    fn test_freshness_at_exact_ttl_is_fresh_not_stale() {
        // Strict greater-than, matching is_stale — the boundary belongs to
        // the holder (fail-closed direction).
        let v = LockValue::new("holder", 1_000);
        assert_eq!(
            v.freshness(
                1_000 + INSTANCE_LOCK_TTL_SECS,
                INSTANCE_LOCK_TTL_SECS,
                INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS
            ),
            LockFreshness::Fresh {
                age_secs: INSTANCE_LOCK_TTL_SECS
            }
        );
    }

    #[test]
    fn test_freshness_one_second_past_ttl_is_stale_and_allows_takeover() {
        let v = LockValue::new("crashed", 1_000);
        let verdict = v.freshness(
            1_000 + INSTANCE_LOCK_TTL_SECS + 1,
            INSTANCE_LOCK_TTL_SECS,
            INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
        );
        assert_eq!(
            verdict,
            LockFreshness::Stale {
                age_secs: INSTANCE_LOCK_TTL_SECS + 1
            }
        );
        assert!(verdict.allows_takeover());
        assert_eq!(verdict.as_str(), "stale");
    }

    #[test]
    fn test_freshness_backward_skew_holder_ahead_is_refused_not_deadlocked() {
        // BUG (backward direction): the holder's heartbeat sits in OUR
        // future. `is_stale` floors the age at 0 via saturating_sub, so it
        // returns false FOREVER — boot refuses against a long-dead holder
        // and only self-heals once wall clock catches up. `freshness`
        // classifies it as a distinct, loud, counted condition instead.
        let v = LockValue::new("holder", 10_000);
        let now = 10_000 - (INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS + 1);

        // The old predicate: silently "not stale", indistinguishable from
        // a healthy holder.
        assert!(!v.is_stale(now, INSTANCE_LOCK_TTL_SECS));

        let verdict = v.freshness(
            now,
            INSTANCE_LOCK_TTL_SECS,
            INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
        );
        assert_eq!(
            verdict,
            LockFreshness::ClockSkewFuture {
                skew_secs: INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS + 1
            }
        );
        // Fail-closed intent preserved: skew NEVER authorises a takeover.
        assert!(!verdict.allows_takeover());
        assert_eq!(verdict.as_str(), "clock_skew_future");
    }

    #[test]
    fn test_freshness_small_backward_skew_within_tolerance_stays_fresh() {
        // NTP-disciplined hosts routinely differ by a fraction of a second;
        // that must not be reported as a skew incident.
        let v = LockValue::new("holder", 10_000);
        for skew in 0..=INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS {
            let verdict = v.freshness(
                10_000 - skew,
                INSTANCE_LOCK_TTL_SECS,
                INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
            );
            assert_eq!(
                verdict,
                LockFreshness::Fresh { age_secs: 0 },
                "skew of {skew}s is inside tolerance and must stay Fresh"
            );
        }
    }

    #[test]
    fn test_freshness_skew_check_wins_over_staleness_arithmetic() {
        // Ordering matters: when the clocks disagree, the age arithmetic is
        // meaningless and must never be allowed to produce Stale. Here the
        // heartbeat is far in our future — an is_stale-style read would say
        // "age 0, fresh"; either way a takeover verdict would be a lie.
        let v = LockValue::new("holder", 1_000_000);
        let verdict = v.freshness(1, INSTANCE_LOCK_TTL_SECS, INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS);
        assert!(matches!(verdict, LockFreshness::ClockSkewFuture { .. }));
        assert!(!verdict.allows_takeover());
    }

    #[test]
    fn test_freshness_forward_skew_steals_from_healthy_holder_is_stale_and_counted() {
        // BUG (forward direction, CRITICAL): our clock jumped forward past
        // the TTL, so a holder that heartbeated one second ago in real time
        // looks dead. With no fencing token this is NOT distinguishable
        // from a real crash — the honest contract is that it classifies as
        // Stale (takeover proceeds, so an overnight crash still recovers)
        // and the call site COUNTS + WARNS on every takeover.
        let v = LockValue::new("healthy-holder", 1_000);
        let jumped_forward = 1_000 + INSTANCE_LOCK_TTL_SECS + 1;
        let verdict = v.freshness(
            jumped_forward,
            INSTANCE_LOCK_TTL_SECS,
            INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
        );
        assert!(verdict.allows_takeover());
        assert_eq!(verdict.as_str(), "stale");
    }

    #[test]
    fn test_freshness_extremes_do_not_panic() {
        // u64 saturation on both ends — no overflow, no panic, always a
        // verdict.
        let far_future = LockValue::new("h", u64::MAX);
        assert!(matches!(
            far_future.freshness(0, INSTANCE_LOCK_TTL_SECS, INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS),
            LockFreshness::ClockSkewFuture { .. }
        ));
        let epoch = LockValue::new("h", 0);
        assert!(matches!(
            epoch.freshness(
                u64::MAX,
                INSTANCE_LOCK_TTL_SECS,
                INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS
            ),
            LockFreshness::Stale { .. }
        ));
        // Zero tolerance degenerates safely: any future-dating is skew.
        let v = LockValue::new("h", 10);
        assert_eq!(
            v.freshness(9, INSTANCE_LOCK_TTL_SECS, 0),
            LockFreshness::ClockSkewFuture { skew_secs: 1 }
        );
        assert_eq!(
            v.freshness(10, INSTANCE_LOCK_TTL_SECS, 0),
            LockFreshness::Fresh { age_secs: 0 }
        );
    }

    #[test]
    fn test_freshness_agrees_with_is_stale_whenever_clocks_agree() {
        // The classifier must be a strict refinement: for every non-skewed
        // (now, heartbeat) pair its Stale verdict matches the old
        // predicate exactly, so no existing behaviour silently changed.
        let base = 100_000_u64;
        for age in [0_u64, 1, 30, 89, 90, 91, 200, 86_400] {
            let v = LockValue::new("h", base);
            let now = base + age;
            let stale_by_predicate = v.is_stale(now, INSTANCE_LOCK_TTL_SECS);
            let verdict = v.freshness(
                now,
                INSTANCE_LOCK_TTL_SECS,
                INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS,
            );
            assert_eq!(
                verdict.allows_takeover(),
                stale_by_predicate,
                "age {age}s: freshness and is_stale must agree when clocks agree"
            );
        }
    }

    #[test]
    fn test_lock_value_from_json_rejects_malformed_payload() {
        assert!(LockValue::from_json("not-json").is_err());
        assert!(LockValue::from_json("{}").is_err());
        assert!(LockValue::from_json(r#"{"host_id":"x"}"#).is_err());
    }

    #[test]
    fn test_lock_value_json_contains_expected_field_names() {
        let v = LockValue::new("i-abc", 42);
        let json = v.to_json().expect("serialise");
        // The JSON schema is operator-facing (it shows up in CloudWatch
        // logs + the SSM console). Pin the field names so a rename
        // doesn't silently break audit dashboards.
        assert!(json.contains("\"host_id\""));
        assert!(json.contains("\"started_at_unix\""));
        assert!(json.contains("\"last_heartbeat_unix\""));
    }

    // -----------------------------------------------------------------------
    // Local SSM stub — serves canned aws-json responses over loopback so the
    // acquire / renew / release / heartbeat SSM code paths execute
    // end-to-end WITHOUT a real AWS endpoint. House pattern: the
    // token_manager mock server (`start_mock_server`) + the notification
    // service's `endpoint_url("http://127.0.0.1:1")` SDK client.
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// Starts a local stub that answers one queued `(status, body)`
    /// response per connection, in order, then stops accepting (later
    /// connects fail once the listener drops — deliberately, so tests can
    /// prove a code path issues NO further SSM call).
    async fn start_ssm_stub(
        responses: Vec<(u16, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ssm stub");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("local addr").port()
        );
        let handle = tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                // Consume (part of) the request — the SDK tolerates the
                // server responding without draining the full body.
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 {status} STUB\r\nContent-Type: application/x-amz-json-1.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, handle)
    }

    /// Like [`start_ssm_stub`], but counts accepted requests and sleeps each
    /// response's configured `delay` (after reading the request) so paused-clock
    /// tests can hit exact virtual latency boundaries.
    async fn start_ssm_stub_with_delays(
        responses: Vec<(Duration, (u16, String))>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind delayed ssm stub");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("local addr").port()
        );
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            for (delay, (status, body)) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                hits_task.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let response = format!(
                    "HTTP/1.1 {status} STUB\r\nContent-Type: application/x-amz-json-1.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, hits, handle)
    }

    /// Real `aws-sdk-ssm` client pointed at the stub (or at a
    /// connection-refused port for transport-error paths). Retries are
    /// DISABLED so each SSM call maps to exactly one stub connection.
    fn stub_ssm_client(endpoint: &str) -> SsmClient {
        let config = aws_sdk_ssm::Config::builder()
            .endpoint_url(endpoint)
            .region(aws_sdk_ssm::config::Region::new("ap-south-1"))
            .behavior_version_latest()
            .retry_config(aws_sdk_ssm::config::retry::RetryConfig::disabled())
            .credentials_provider(aws_sdk_ssm::config::Credentials::new(
                "fake-access-key",
                "fake-secret-key",
                None,
                None,
                "test",
            ))
            .build();
        SsmClient::from_conf(config)
    }

    fn put_ok_response() -> (u16, String) {
        put_ok_v(1)
    }

    /// A successful PutParameter that assigned version `v` (R7 write check).
    fn put_ok_v(v: i64) -> (u16, String) {
        (200, serde_json::json!({ "Version": v }).to_string())
    }

    /// A GetParameter returning `value` at version `v` (R7 write check).
    fn get_v(value: &str, v: i64) -> (u16, String) {
        (
            200,
            serde_json::json!({
                "Parameter": {
                    "Name": "/tickvault/testenv/instance-lock",
                    "Type": "String",
                    "Value": value,
                    "Version": v
                }
            })
            .to_string(),
        )
    }

    fn lock_json(host: &str, heartbeat_unix: u64) -> String {
        LockValue::new(host, heartbeat_unix)
            .to_json()
            .expect("serialise lock value")
    }

    fn parameter_already_exists_response() -> (u16, String) {
        (
            400,
            r#"{"__type":"ParameterAlreadyExists","message":"The parameter already exists."}"#
                .to_string(),
        )
    }

    fn get_parameter_response(value: &str) -> (u16, String) {
        (
            200,
            serde_json::json!({
                "Parameter": {
                    "Name": "/tickvault/testenv/instance-lock-groww-scale",
                    "Type": "String",
                    "Value": value,
                    "Version": 1
                }
            })
            .to_string(),
        )
    }

    /// A 200 with NO `Parameter` field — `get_parameter` maps this to
    /// `Ok(None)` (parameter absent).
    fn get_parameter_absent_response() -> (u16, String) {
        (200, "{}".to_string())
    }

    // -----------------------------------------------------------------------
    // try_acquire_instance_lock — end-to-end against the stub (exercises the
    // shared try_acquire_lock_at_path body; rewired from the DELETED named-lock
    // wrappers, dead-code batch 2, 2026-07-18)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_try_acquire_instance_lock_acquired_on_clean_slate() {
        // PutParameter(overwrite=false) succeeds → atomic claim.
        let (url, _stub) = start_ssm_stub(vec![put_ok_response()]).await;
        let ssm = stub_ssm_client(&url);
        let outcome = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("acquire against stub");
        assert_eq!(outcome, AcquireOutcome::Acquired);
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_already_held_by_fresh_peer() {
        // Put rejected (ParameterAlreadyExists) → Get returns a FRESH
        // holder → AlreadyHeld carrying the peer's host_id.
        let fresh = LockValue::new("peer-host", now_unix_secs())
            .to_json()
            .expect("serialise fresh peer");
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_parameter_response(&fresh),
        ])
        .await;
        let ssm = stub_ssm_client(&url);
        let outcome = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("acquire path");
        assert_eq!(
            outcome,
            AcquireOutcome::AlreadyHeld {
                holder: "peer-host".to_string()
            }
        );
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_stale_takeover() {
        // Put rejected → Get returns a holder whose heartbeat is ancient
        // → stale takeover via PutParameter(overwrite=true) → read-back
        // (R7, 2026-10-01) confirms ours at our put version → Acquired.
        // The private body is called with a zero settle so the test does
        // not wait the production 10 s.
        let stale = lock_json("dead-host", 1);
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale, 3),
            put_ok_v(4),
            get_v(&ours, 4),
        ])
        .await;
        let ssm = stub_ssm_client(&url);
        let outcome = try_acquire_lock_at_path(
            &ssm,
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect("stale takeover path");
        assert_eq!(outcome, AcquireOutcome::Acquired);
    }

    // -----------------------------------------------------------------------
    // R7 (2026-10-01) — write verdicts: the pure classifier, and the renew /
    // takeover paths that read their own write back.
    // -----------------------------------------------------------------------

    #[test]
    fn test_classify_write_held_when_read_back_is_ours_at_next_version() {
        assert_eq!(
            classify_write(5, 6, Some(("host-a", 6)), "host-a"),
            WriteVerdict::Held
        );
    }

    #[test]
    fn test_classify_write_gap_is_held_after_contention() {
        // put 7 after reading 5: one write landed between our read and put.
        assert_eq!(
            classify_write(5, 7, Some(("host-a", 7)), "host-a"),
            WriteVerdict::HeldAfterContention
        );
    }

    #[test]
    fn test_classify_write_foreign_or_newer_read_back_is_lost() {
        assert_eq!(
            classify_write(5, 6, Some(("peer", 7)), "host-a"),
            WriteVerdict::Lost
        );
        assert_eq!(
            classify_write(5, 6, Some(("peer", 6)), "host-a"),
            WriteVerdict::Lost
        );
        assert_eq!(
            classify_write(5, 6, Some(("host-a", 7)), "host-a"),
            WriteVerdict::Lost
        );
    }

    #[test]
    fn test_classify_write_deleted_after_put_is_lost() {
        assert_eq!(classify_write(5, 6, None, "host-a"), WriteVerdict::Lost);
    }

    #[test]
    fn test_classify_write_lagging_read_back_is_inconclusive() {
        assert_eq!(
            classify_write(5, 6, Some(("host-a", 5)), "host-a"),
            WriteVerdict::Inconclusive
        );
        // A lagging read is inconclusive even when it names a peer.
        assert_eq!(
            classify_write(5, 6, Some(("peer", 5)), "host-a"),
            WriteVerdict::Inconclusive
        );
    }

    #[test]
    fn test_classify_write_absent_or_non_monotonic_versions_are_inconclusive() {
        assert_eq!(
            classify_write(0, 6, Some(("host-a", 6)), "host-a"),
            WriteVerdict::Inconclusive
        );
        assert_eq!(
            classify_write(5, 0, Some(("host-a", 0)), "host-a"),
            WriteVerdict::Inconclusive
        );
        assert_eq!(
            classify_write(-1, 6, Some(("host-a", 6)), "host-a"),
            WriteVerdict::Inconclusive
        );
        // A put version at or below the read version cannot happen on SSM.
        assert_eq!(
            classify_write(5, 5, Some(("host-a", 5)), "host-a"),
            WriteVerdict::Inconclusive
        );
        assert_eq!(
            classify_write(i64::MAX, i64::MAX, None, "host-a"),
            WriteVerdict::Inconclusive
        );
    }

    #[test]
    fn test_write_verdict_labels_are_stable() {
        assert_eq!(WriteVerdict::Held.as_str(), "held");
        assert_eq!(
            WriteVerdict::HeldAfterContention.as_str(),
            "held_after_contention"
        );
        assert_eq!(WriteVerdict::Lost.as_str(), "lost");
        assert_eq!(WriteVerdict::Inconclusive.as_str(), "inconclusive");
    }

    #[test]
    fn test_takeover_settle_covers_the_max_window() {
        const {
            assert!(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS < INSTANCE_LOCK_TAKEOVER_SETTLE_SECS);
        }
        assert_eq!(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS, 10);
        assert_eq!(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_renew_true_when_read_back_confirms() {
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 6)]).await;
        let renewed = renew_instance_lock(&stub_ssm_client(&url), "testenv", "host-a", false)
            .await
            .expect("renew against stub");
        assert!(renewed);
    }

    #[tokio::test(start_paused = true)]
    async fn test_renew_false_when_peer_writes_after_our_put() {
        let ours = lock_json("host-a", now_unix_secs());
        let peer = lock_json("peer", now_unix_secs());
        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&peer, 7)]).await;
        let renewed = renew_instance_lock(&stub_ssm_client(&url), "testenv", "host-a", false)
            .await
            .expect("lost-race renewal is Ok(false), not Err");
        assert!(!renewed, "a write after ours = lost ownership");
    }

    #[tokio::test(start_paused = true)]
    async fn test_renew_true_after_clobbering_interleaved_write() {
        // put version 7 after reading 5 — a peer wrote version 6 in between
        // and we overwrote it. Our value is stored: still held (counted +
        // RESILIENCE-01 `renew_contention`).
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(7), get_v(&ours, 7)]).await;
        let renewed = renew_instance_lock(&stub_ssm_client(&url), "testenv", "host-a", false)
            .await
            .expect("contention renewal");
        assert!(renewed);
    }

    #[tokio::test(start_paused = true)]
    async fn test_renew_err_when_read_back_lags() {
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 5)]).await;
        let err = renew_instance_lock(&stub_ssm_client(&url), "testenv", "host-a", false)
            .await
            .expect_err("a lagging read-back must never read as held");
        assert!(
            format!("{err:#}").contains("inconclusive"),
            "error must say inconclusive: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_renew_err_when_read_back_fails() {
        // Get + put served, the read-back finds the stub closed → Err with
        // the renewal context (transient-retry path, never "held").
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6)]).await;
        let err = renew_instance_lock(&stub_ssm_client(&url), "testenv", "host-a", false)
            .await
            .expect_err("failed read-back must Err");
        assert!(
            format!("{err:#}").contains("read-back"),
            "error must name the read-back: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_takeover_lost_race_reports_peer() {
        let stale = lock_json("dead-host", 1);
        let peer = lock_json("peer", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale, 3),
            put_ok_v(4),
            get_v(&peer, 5),
        ])
        .await;
        let outcome = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect("lost takeover is an outcome, not Err");
        assert_eq!(
            outcome,
            AcquireOutcome::AlreadyHeld {
                holder: "peer".to_string()
            }
        );
    }

    #[tokio::test]
    async fn test_takeover_after_contention_is_acquired() {
        // Read 3, our put lands at 5: someone wrote 4 in between, and our
        // value survived the settle → Acquired (counted + RESILIENCE-01).
        let stale = lock_json("dead-host", 1);
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale, 3),
            put_ok_v(5),
            get_v(&ours, 5),
        ])
        .await;
        let outcome = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect("contention takeover");
        assert_eq!(outcome, AcquireOutcome::Acquired);
    }

    #[tokio::test]
    async fn test_takeover_unverified_when_read_back_lags() {
        let stale = lock_json("dead-host", 1);
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale, 3),
            put_ok_v(4),
            get_v(&stale, 3),
        ])
        .await;
        let err = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect_err("an unverified takeover is a transient Err, never held or a peer");
        assert!(
            format!("{err:#}").contains("takeover unverified"),
            "error must say the takeover is unverified: {err:#}"
        );
    }

    /// R7 review (2026-10-01): an earlier attempt of THIS process left its
    /// own value stored (an unverified takeover). The next attempt must not
    /// read it as a live peer — that spends the boot loop's patience and
    /// pages a dual instance against ourselves. It re-verifies instead.
    #[tokio::test]
    async fn test_own_fresh_value_is_reverified_not_read_as_a_peer() {
        let ours = lock_json("host-a", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&ours, 4),
            put_ok_v(5),
            get_v(&ours, 5),
        ])
        .await;
        let outcome = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect("own value re-verifies");
        assert_eq!(outcome, AcquireOutcome::Acquired);
    }

    /// The same own-value arm still refuses when a peer wrote after us.
    #[tokio::test]
    async fn test_own_fresh_value_lost_to_a_later_peer_write_is_already_held() {
        let ours = lock_json("host-a", now_unix_secs());
        let peer = lock_json("peer", now_unix_secs());
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&ours, 4),
            put_ok_v(5),
            get_v(&peer, 6),
        ])
        .await;
        let outcome = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect("lost is an outcome");
        assert_eq!(
            outcome,
            AcquireOutcome::AlreadyHeld {
                holder: "peer".to_string()
            }
        );
    }

    #[tokio::test]
    async fn test_takeover_read_back_transport_error_is_err() {
        // The takeover put is served, the read-back finds the stub closed:
        // Err (the boot loop's transport-retry path), never Acquired.
        let stale = lock_json("dead-host", 1);
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale, 3),
            put_ok_v(4),
        ])
        .await;
        let err = try_acquire_lock_at_path(
            &stub_ssm_client(&url),
            &compute_instance_lock_path("testenv"),
            "host-a",
            Duration::ZERO,
        )
        .await
        .expect_err("unreadable takeover must not acquire");
        assert!(
            format!("{err:#}").contains("takeover read-back"),
            "error must name the takeover read-back: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_corrupt_json_refuses_boot() {
        // Put rejected → Get returns garbage JSON → refuse boot with the
        // corrupt payload surfaced in the holder diagnostic (operator must
        // clean the parameter up manually — never silent auto-recovery).
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_parameter_response("not-json"),
        ])
        .await;
        let ssm = stub_ssm_client(&url);
        let outcome = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("corrupt-json path");
        match outcome {
            AcquireOutcome::AlreadyHeld { holder } => {
                assert!(
                    holder.contains("corrupt-json"),
                    "holder must surface the corrupt payload: {holder}"
                );
            }
            AcquireOutcome::Acquired => panic!("corrupt JSON must NEVER acquire"),
        }
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_vanished_after_put_rejection() {
        // Rare race: parameter deleted between the rejected Put and the
        // diagnostic Get → refuse boot with an empty holder.
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_parameter_absent_response(),
        ])
        .await;
        let ssm = stub_ssm_client(&url);
        let outcome = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("vanished-parameter race path");
        assert_eq!(
            outcome,
            AcquireOutcome::AlreadyHeld {
                holder: String::new()
            }
        );
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_get_error_refuses_boot() {
        // Stub serves ONLY the Put rejection then stops accepting, so the
        // Get fails. The lock is not acquired (fail-closed) and, since
        // 2026-12-24, it is an Err: SSM named no holder, so the boot loop
        // must retry, not spend its peer patience and park for the day.
        let (url, _stub) = start_ssm_stub(vec![parameter_already_exists_response()]).await;
        let ssm = stub_ssm_client(&url);
        let err = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect_err("an unreadable holder must not acquire and must not read as a peer");
        assert!(format!("{err:#}").contains("holder unknown"), "{err:#}");
    }

    #[tokio::test]
    async fn test_try_acquire_instance_lock_fail_closed_on_transport_error() {
        // Connection-refused endpoint: the overwrite=false Put fails with
        // a NON-already-exists error → fail-closed Err (cannot prove there
        // is no peer).
        let ssm = stub_ssm_client("http://127.0.0.1:1");
        let err = try_acquire_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect_err("transport error must fail closed");
        assert!(
            format!("{err:#}").contains("PutParameter(overwrite=false)"),
            "error context must name the failing SSM call: {err:#}"
        );
    }

    // -----------------------------------------------------------------------
    // renew_instance_lock — ownership-checked renewal against the stub
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_renew_instance_lock_true_when_owned() {
        let ours = LockValue::new("host-a", now_unix_secs())
            .to_json()
            .expect("serialise our value");
        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 6)]).await;
        let ssm = stub_ssm_client(&url);
        let renewed = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect("renew against stub");
        assert!(renewed, "owned lock must renew to true");
    }

    #[tokio::test]
    async fn test_renew_instance_lock_false_when_lock_vanished() {
        let (url, _stub) = start_ssm_stub(vec![get_parameter_absent_response()]).await;
        let ssm = stub_ssm_client(&url);
        let renewed = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect("vanished-lock renewal");
        assert!(!renewed, "vanished lock = lost ownership");
    }

    #[tokio::test]
    async fn test_renew_instance_lock_false_when_foreign_holder() {
        let foreign = LockValue::new("intruder-host", now_unix_secs())
            .to_json()
            .expect("serialise foreign value");
        let (url, _stub) = start_ssm_stub(vec![get_parameter_response(&foreign)]).await;
        let ssm = stub_ssm_client(&url);
        let renewed = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect("foreign-holder renewal");
        assert!(!renewed, "foreign holder = lost ownership");
    }

    #[tokio::test]
    async fn test_renew_instance_lock_false_when_corrupt_json() {
        let (url, _stub) = start_ssm_stub(vec![get_parameter_response("not-json")]).await;
        let ssm = stub_ssm_client(&url);
        let renewed = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect("corrupt-json renewal");
        assert!(!renewed, "corrupt value = treat as lost ownership");
    }

    #[tokio::test]
    async fn test_renew_instance_lock_false_when_parameter_not_found_error() {
        // SSM's typed ParameterNotFound error (as opposed to a 200 with no
        // Parameter field) must ALSO classify as Ok(None) → lost ownership,
        // not a transport Err. Pins the DisplayErrorContext classification
        // fix in `get_parameter` (2026-07-04).
        let (url, _stub) = start_ssm_stub(vec![(
            400,
            r#"{"__type":"ParameterNotFound","message":"Parameter not found."}"#.to_string(),
        )])
        .await;
        let ssm = stub_ssm_client(&url);
        let renewed = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect("ParameterNotFound must be Ok(false), not Err");
        assert!(!renewed, "ParameterNotFound = lost ownership");
    }

    #[tokio::test]
    async fn test_renew_instance_lock_errors_on_transport_failure() {
        let ssm = stub_ssm_client("http://127.0.0.1:1");
        let err = renew_instance_lock(&ssm, "testenv", "host-a", false)
            .await
            .expect_err("transport failure must Err (WARN + retry at caller)");
        assert!(
            format!("{err:#}").contains("during renewal"),
            "error context must name the renewal stage: {err:#}"
        );
    }

    // -----------------------------------------------------------------------
    // release_instance_lock — ownership-checked delete against the stub
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_release_instance_lock_deletes_when_owned() {
        let ours = LockValue::new("host-a", now_unix_secs())
            .to_json()
            .expect("serialise our value");
        let (url, hits, _stub) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_parameter_response(&ours)),
            (Duration::ZERO, (200, "{}".to_string())), // DeleteParameter OK
        ])
        .await;
        let ssm = stub_ssm_client(&url);
        release_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("owned release must delete cleanly");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "release_instance_lock must issue both GetParameter and DeleteParameter"
        );

        // 500 error from SSM must propagate as Err (not swallowed as Ok(())).
        let (err_url, err_hits, _err_stub) = start_ssm_stub_with_delays(vec![(
            Duration::ZERO,
            (
                500,
                r#"{"__type":"InternalServerError","message":"ssm failure"}"#.to_string(),
            ),
        )])
        .await;
        let err = release_instance_lock(&stub_ssm_client(&err_url), "testenv", "host-a")
            .await
            .expect_err("SSM 500 during release_instance_lock must propagate Err");
        assert!(format!("{err:#}").contains("GetParameter failed"));
        assert_eq!(err_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_release_instance_lock_ok_when_already_gone() {
        let (url, _stub) = start_ssm_stub(vec![get_parameter_absent_response()]).await;
        let ssm = stub_ssm_client(&url);
        release_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("already-gone release is not an error");
    }

    #[tokio::test]
    async fn test_release_instance_lock_leaves_foreign_lock_intact() {
        // Only ONE stub response is queued: if release attempted a
        // DeleteParameter the second SSM call would fail and the fn would
        // Err — Ok() therefore PROVES no delete was issued for a foreign
        // holder.
        let foreign = LockValue::new("intruder-host", now_unix_secs())
            .to_json()
            .expect("serialise foreign value");
        let (url, _stub) = start_ssm_stub(vec![get_parameter_response(&foreign)]).await;
        let ssm = stub_ssm_client(&url);
        release_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("foreign lock must be left intact, not an error");
    }

    #[tokio::test]
    async fn test_release_instance_lock_leaves_corrupt_value_alone() {
        let (url, _stub) = start_ssm_stub(vec![get_parameter_response("not-json")]).await;
        let ssm = stub_ssm_client(&url);
        release_instance_lock(&ssm, "testenv", "host-a")
            .await
            .expect("corrupt value is left alone, not an error");
    }

    #[tokio::test]
    async fn test_release_lock_skips_delete_when_near_ttl_or_future_skewed() {
        // Only ONE stub response per case proves zero DeleteParameter calls.
        let near_expiry = LockValue::new(
            "host-a",
            now_unix_secs()
                .saturating_sub(INSTANCE_LOCK_TTL_SECS - INSTANCE_LOCK_RELEASE_TTL_MARGIN_SECS + 1),
        )
        .to_json()
        .expect("serialise near-expiry value");
        let (url1, _s1) = start_ssm_stub(vec![get_parameter_response(&near_expiry)]).await;
        let found1 = release_lock_at_path(
            &stub_ssm_client(&url1),
            "/tickvault/testenv/instance-lock",
            "host-a",
        )
        .await
        .expect("near-expiry release returns Ok(SkippedUnsafe)");
        assert_eq!(found1, ReleaseFound::SkippedUnsafe);

        let future_skewed = LockValue::new(
            "host-a",
            now_unix_secs().saturating_add(INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS + 30),
        )
        .to_json()
        .expect("serialise future-skewed value");
        let (url2, _s2) = start_ssm_stub(vec![get_parameter_response(&future_skewed)]).await;
        let found2 = release_lock_at_path(
            &stub_ssm_client(&url2),
            "/tickvault/testenv/instance-lock",
            "host-a",
        )
        .await
        .expect("future-skewed release returns Ok(SkippedUnsafe)");
        assert_eq!(found2, ReleaseFound::SkippedUnsafe);
    }

    // -----------------------------------------------------------------------
    // Legacy Dhan wrappers + force takeover — delegate to the same shared
    // bodies; exercised once each so the thin wrappers stay covered.
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_legacy_dhan_wrappers_delegate_to_shared_bodies() {
        // Acquire (clean slate).
        let (url, _s1) = start_ssm_stub(vec![put_ok_response()]).await;
        let acquired = try_acquire_instance_lock(&stub_ssm_client(&url), "testenv", "host-a")
            .await
            .expect("legacy acquire");
        assert_eq!(acquired, AcquireOutcome::Acquired);

        // Renew (owned).
        let ours = LockValue::new("host-a", now_unix_secs())
            .to_json()
            .expect("serialise our value");
        let (url2, _s2) = start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 6)]).await;
        assert!(
            renew_instance_lock(&stub_ssm_client(&url2), "testenv", "host-a", false)
                .await
                .expect("legacy renew")
        );

        // Release (already gone — WARN + Ok).
        let (url3, _s3) = start_ssm_stub(vec![get_parameter_absent_response()]).await;
        release_instance_lock(&stub_ssm_client(&url3), "testenv", "host-a")
            .await
            .expect("legacy release");
    }

    #[tokio::test]
    async fn test_force_takeover_instance_lock_overwrites_and_names_displaced_holder() {
        // Displaced holder present: best-effort read for the audit line,
        // then unconditional PutParameter(overwrite=true).
        let displaced = LockValue::new("victim-host", now_unix_secs())
            .to_json()
            .expect("serialise displaced value");
        let (url, hits1, _s1) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_parameter_response(&displaced)),
            (Duration::ZERO, put_ok_response()),
        ])
        .await;
        force_takeover_instance_lock(&stub_ssm_client(&url), "testenv", "host-b")
            .await
            .expect("force takeover with displaced holder");
        assert_eq!(hits1.load(Ordering::SeqCst), 2);

        // Lock absent: still overwrites (audit line says lock absent).
        let (url2, hits2, _s2) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_parameter_absent_response()),
            (Duration::ZERO, put_ok_response()),
        ])
        .await;
        force_takeover_instance_lock(&stub_ssm_client(&url2), "testenv", "host-b")
            .await
            .expect("force takeover with absent lock");
        assert_eq!(hits2.load(Ordering::SeqCst), 2);

        // PutParameter 500 error must propagate as Err (never swallowed as Ok(())).
        let (url3, hits3, _s3) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_parameter_absent_response()),
            (
                Duration::ZERO,
                (
                    500,
                    r#"{"__type":"InternalServerError","message":"put failed"}"#.to_string(),
                ),
            ),
        ])
        .await;
        let err = force_takeover_instance_lock(&stub_ssm_client(&url3), "testenv", "host-b")
            .await
            .expect_err("SSM 500 during force_takeover_instance_lock must propagate Err");
        assert!(format!("{err:#}").contains("force-takeover failed"));
        assert_eq!(hits3.load(Ordering::SeqCst), 2);
    }

    // -----------------------------------------------------------------------
    // spawn_instance_lock_heartbeat — lifecycle against the stub
    // -----------------------------------------------------------------------

    static SHUTDOWN_LATCH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct ShutdownLatchResetGuard;
    impl Drop for ShutdownLatchResetGuard {
        fn drop(&mut self) {
            RELEASED_AT_SHUTDOWN.store(false, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn test_spawn_instance_lock_heartbeat_shutdown_releases_and_exits() {
        let _guard = SHUTDOWN_LATCH_TEST_LOCK.lock().await;
        RELEASED_AT_SHUTDOWN.store(false, Ordering::Release);
        let _reset = ShutdownLatchResetGuard;
        assert!(
            !lock_released_at_shutdown(),
            "lock_released_at_shutdown() must be false before shutdown is signalled"
        );
        // Shutdown before the first 30s renewal tick: the select! takes
        // the shutdown arm (permit stored by notify_one), flips the flag,
        // performs the final ownership-checked release, and returns.
        let ours = LockValue::new("host-a", now_unix_secs())
            .to_json()
            .expect("serialise our value");
        let (url, _stub) = start_ssm_stub(vec![
            get_parameter_response(&ours),
            (200, "{}".to_string()), // DeleteParameter OK
        ])
        .await;
        let ssm = Arc::new(stub_ssm_client(&url));
        let shutdown = Arc::new(Notify::new());
        let held = Arc::new(AtomicBool::new(true));
        let handle = spawn_instance_lock_heartbeat(
            ssm,
            "testenv".to_string(),
            "host-a".to_string(),
            Arc::clone(&shutdown),
            Arc::clone(&held),
        );
        shutdown.notify_one();
        let exit = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("heartbeat must exit promptly on shutdown")
            .expect("heartbeat task must not panic");
        assert_eq!(exit, HeartbeatExit::Released, "our parameter was deleted");
        assert!(
            !held.load(Ordering::Acquire),
            "held_flag must flip false on shutdown"
        );
        assert!(lock_released_at_shutdown());
    }

    /// CONC-4 review (2026-10-11): the heartbeat reports what its shutdown
    /// release found, so the caller never counts a release that did not
    /// happen as `released`.
    #[tokio::test]
    async fn test_instance_lock_heartbeat_shutdown_reports_a_release_that_did_not_delete() {
        let _guard = SHUTDOWN_LATCH_TEST_LOCK.lock().await;
        let _reset = ShutdownLatchResetGuard;
        for (response, expected) in [
            (
                get_parameter_response("not a lock value"),
                HeartbeatExit::ReleaseFailed,
            ),
            (
                get_parameter_absent_response(),
                HeartbeatExit::NothingToRelease,
            ),
        ] {
            let (url, _stub) = start_ssm_stub(vec![response]).await;
            let shutdown = Arc::new(Notify::new());
            let held = Arc::new(AtomicBool::new(true));
            let handle = spawn_instance_lock_heartbeat(
                Arc::new(stub_ssm_client(&url)),
                "testenv".to_string(),
                "host-a".to_string(),
                Arc::clone(&shutdown),
                Arc::clone(&held),
            );
            shutdown.notify_one();
            let exit = tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("heartbeat must exit promptly on shutdown")
                .expect("heartbeat task must not panic");
            assert_eq!(exit, expected);
            assert!(!held.load(Ordering::Acquire));
        }
    }

    /// CONC-4 review (2026-10-11): the shutdown latch is set by the
    /// heartbeat's shutdown arm only; a lost lock does not set it. Process
    /// wide, so this checks only the direction a parallel test cannot undo.
    #[test]
    fn test_lock_released_at_shutdown_is_set_only_by_the_shutdown_arm() {
        let src = include_str!("instance_lock.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert_eq!(
            prod.matches("RELEASED_AT_SHUTDOWN.store(true").count(),
            1,
            "exactly one store, in the shutdown arm"
        );
        let arm = prod
            .find("() = shutdown.notified() =>")
            .expect("shutdown arm");
        let store = prod.find("RELEASED_AT_SHUTDOWN.store(true").expect("store");
        let held = prod[arm..]
            .find("held_flag.store(false")
            .map(|i| i + arm)
            .expect("held flag cleared in the arm");
        assert!(
            arm < store && store < held,
            "latch set before the held flag"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_instance_lock_heartbeat_pages_and_exits_on_lost_ownership() {
        let _guard = OWNERSHIP_LOST_TEST_LOCK.lock().await;
        // Paused clock — the 30s renewal ticks auto-advance. Renewal #1
        // succeeds (Ok(true) re-arms the failure episode); renewal #2
        // observes a foreign holder → Ok(false) → flag flips false, the
        // RESILIENCE-01 loss page fires, and the task exits on its own
        // (NO shutdown signal sent).
        let ours = LockValue::new("host-a", now_unix_secs())
            .to_json()
            .expect("serialise our value");
        let foreign = LockValue::new("intruder-host", now_unix_secs())
            .to_json()
            .expect("serialise foreign value");
        let (url, _stub) = start_ssm_stub(vec![
            get_v(&ours, 5),
            put_ok_v(6),
            get_v(&ours, 6),
            get_parameter_response(&foreign),
        ])
        .await;
        let ssm = Arc::new(stub_ssm_client(&url));
        let shutdown = Arc::new(Notify::new());
        let held = Arc::new(AtomicBool::new(true));
        let handle = spawn_instance_lock_heartbeat(
            ssm,
            "testenv".to_string(),
            "host-a".to_string(),
            Arc::clone(&shutdown),
            Arc::clone(&held),
        );
        let exit = tokio::time::timeout(Duration::from_secs(3600), handle)
            .await
            .expect("heartbeat must exit after losing ownership")
            .expect("heartbeat task must not panic");
        assert_eq!(exit, HeartbeatExit::LostOwnership);
        assert!(
            !held.load(Ordering::Acquire),
            "held_flag must flip false when ownership is lost"
        );
        // Drain the stored permit emitted by HeartbeatExit::LostOwnership.
        tokio::time::timeout(Duration::from_secs(1), ownership_lost())
            .await
            .expect("ownership_lost() must resolve once heartbeat exits with LostOwnership");
    }

    static OWNERSHIP_LOST_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn test_ownership_lost_resolves_when_notified() {
        use futures_util::FutureExt as _;

        let _guard = OWNERSHIP_LOST_TEST_LOCK.lock().await;
        let fut = ownership_lost();
        tokio::pin!(fut);
        assert!(
            fut.as_mut().now_or_never().is_none(),
            "ownership_lost() must remain pending BEFORE OWNERSHIP_LOST.notify_one()"
        );
        OWNERSHIP_LOST.notify_one();
        tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .expect("ownership_lost() must resolve when notified");
    }

    #[test]
    fn test_release_ttl_margin_secs_is_exact_20() {
        assert_eq!(INSTANCE_LOCK_RELEASE_TTL_MARGIN_SECS, 20);
    }

    #[tokio::test]
    async fn test_stale_takeover_logs_acquired_only_when_outcome_is_acquired() {
        let stale = lock_json("dead-host", 1);
        let ours = lock_json("host-a", now_unix_secs());
        let peer = lock_json("peer", now_unix_secs());

        // Acquired: must log "RESILIENCE-01 lock acquired (stale takeover)".
        let acquired_sink = HeartbeatLogSink::default();
        let acquired_outcome = {
            let _log_guard = acquired_sink.install();
            let (url, _stub) = start_ssm_stub(vec![
                parameter_already_exists_response(),
                get_v(&stale, 3),
                put_ok_v(4),
                get_v(&ours, 4),
            ])
            .await;
            try_acquire_lock_at_path(
                &stub_ssm_client(&url),
                &compute_instance_lock_path("testenv"),
                "host-a",
                Duration::ZERO,
            )
            .await
            .expect("acquired stale takeover")
        };
        assert_eq!(acquired_outcome, AcquireOutcome::Acquired);
        let acquired_logs = acquired_sink.text();
        assert!(
            acquired_logs.contains("RESILIENCE-01 lock acquired (stale takeover)"),
            "Acquired stale takeover must emit acquired info log: {acquired_logs}"
        );

        // AlreadyHeld (lost race): must NOT log "RESILIENCE-01 lock acquired (stale takeover)".
        let lost_sink = HeartbeatLogSink::default();
        let lost_outcome = {
            let _log_guard = lost_sink.install();
            let (url, _stub) = start_ssm_stub(vec![
                parameter_already_exists_response(),
                get_v(&stale, 3),
                put_ok_v(4),
                get_v(&peer, 5),
            ])
            .await;
            try_acquire_lock_at_path(
                &stub_ssm_client(&url),
                &compute_instance_lock_path("testenv"),
                "host-a",
                Duration::ZERO,
            )
            .await
            .expect("lost stale takeover")
        };
        assert_eq!(
            lost_outcome,
            AcquireOutcome::AlreadyHeld {
                holder: "peer".to_string()
            }
        );
        let lost_logs = lost_sink.text();
        assert!(
            !lost_logs.contains("RESILIENCE-01 lock acquired (stale takeover)"),
            "AlreadyHeld stale takeover must NOT log acquired: {lost_logs}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_10s_settle_and_5s_ok_vs_6s_inconclusive() {
        let ours = lock_json("host-a", now_unix_secs());

        // 1. 10s Fischer settle must actually advance virtual time by >= 10s.
        let (url_settle, _s_settle) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 6)]).await;
        let t0 = tokio::time::Instant::now();
        let renewed =
            renew_instance_lock(&stub_ssm_client(&url_settle), "testenv", "host-a", false)
                .await
                .expect("renew with 10s settle");
        assert!(renewed);
        assert!(
            t0.elapsed() >= Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS),
            "renew_instance_lock must sleep the 10s Fischer settle, elapsed {:?}",
            t0.elapsed()
        );

        // 2. Exact 5s get->put window is within bound -> Ok(true).
        let (url_5s, _hits_5s, _s_5s) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_v(&ours, 5)),
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS),
                put_ok_v(6),
            ),
            (Duration::ZERO, get_v(&ours, 6)),
        ])
        .await;
        let ok_5s = renew_lock_at_path(
            &stub_ssm_client(&url_5s),
            "/tickvault/testenv/instance-lock",
            "host-a",
            Duration::ZERO,
            false,
        )
        .await
        .expect("exact 5s get->put window must be Ok(true)");
        assert!(ok_5s);

        // 3. 6s get->put window exceeds 5s bound -> Err("inconclusive").
        let (url_6s, _hits_6s, _s_6s) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_v(&ours, 5)),
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + 1),
                put_ok_v(6),
            ),
            (Duration::ZERO, get_v(&ours, 6)),
        ])
        .await;
        let err_6s = renew_lock_at_path(
            &stub_ssm_client(&url_6s),
            "/tickvault/testenv/instance-lock",
            "host-a",
            Duration::ZERO,
            false,
        )
        .await
        .expect_err("6s get->put window must fail as inconclusive");
        assert!(
            format!("{err_6s:#}").contains("inconclusive"),
            "6s renew failure must name inconclusive: {err_6s:#}"
        );
        assert!(
            err_6s.downcast_ref::<SlowRenewalLanded>().is_some(),
            "our write is stored at the next version: typed as landed"
        );

        // 4. The same slow window with a peer's write clobbered (a version
        // gap) or a lagging read-back proves nothing: a plain failure.
        for (put_v, post_v) in [(7, 7), (6, 5)] {
            let (url, _hits, _stub) = start_ssm_stub_with_delays(vec![
                (Duration::ZERO, get_v(&ours, 5)),
                (
                    Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + 1),
                    put_ok_v(put_v),
                ),
                (Duration::ZERO, get_v(&ours, post_v)),
            ])
            .await;
            let err = renew_lock_at_path(
                &stub_ssm_client(&url),
                "/tickvault/testenv/instance-lock",
                "host-a",
                Duration::ZERO,
                false,
            )
            .await
            .expect_err("a slow renewal that is not proven stored must fail");
            assert!(err.downcast_ref::<SlowRenewalLanded>().is_none(), "{err:#}");
        }
    }

    /// Slow SSM, each call inside its own limit: the write landed, so it is a
    /// good renewal and never counts as a failure.
    #[tokio::test(start_paused = true)]
    async fn test_regression_accept_slow_renewal_is_a_good_renewal() {
        let mut tracker = RenewFailureTracker::starting_at(tokio::time::Instant::now());
        let held = AtomicBool::new(true);
        tokio::time::advance(Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS)).await;
        let started = tokio::time::Instant::now();
        let slow = async { Err(anyhow::Error::new(SlowRenewalLanded { window_ms: 6_000 })) };
        let step = heartbeat_tick(slow, &mut tracker, &held, "prod", "host-a").await;
        assert_eq!(step, HeartbeatStep::Continue);
        assert_eq!(tracker.consecutive, 0);
        assert_eq!(tracker.last_success, Some(started));
        assert!(held.load(Ordering::Acquire));

        // Any other result is untouched.
        assert!(accept_slow_renewal(Err(anyhow!("lagging")), "prod", "host-a").is_err());
        assert_eq!(
            accept_slow_renewal(Ok(false), "prod", "host-a").ok(),
            Some(false)
        );
    }

    /// A stop 1 s into the 10 s settle must release the lock inside the 3 s
    /// `main` allows. The heartbeat used to finish the settle first, so the
    /// next boot waited out the 90 s TTL.
    #[tokio::test(start_paused = true)]
    async fn test_regression_renew_instance_lock_until_stop_ends_the_settle_early() {
        let ours = lock_json("host-a", now_unix_secs());
        let (url, hits, _stub) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_v(&ours, 5)),
            (Duration::ZERO, put_ok_v(6)),
            (Duration::ZERO, get_v(&ours, 6)),
        ])
        .await;
        let ssm = Arc::new(stub_ssm_client(&url));
        let stop = Arc::new(Notify::new());
        let (ssm_task, stop_task) = (Arc::clone(&ssm), Arc::clone(&stop));
        let renewal = tokio::spawn(async move {
            renew_instance_lock_until_stop(&ssm_task, "testenv", "host-a", false, &stop_task).await
        });
        while hits.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let signalled = tokio::time::Instant::now();
        stop.notify_one();
        let renewed = renewal
            .await
            .expect("renewal task must not panic")
            .expect("the write is stored");
        assert!(renewed);
        assert!(
            signalled.elapsed() < Duration::from_secs(3),
            "the settle must end on the stop, took {:?}",
            signalled.elapsed()
        );
        // The stop is still there for the heartbeat loop's release arm.
        tokio::time::timeout(Duration::from_millis(1), stop.notified())
            .await
            .expect("the stop permit must be put back");
    }

    #[tokio::test(start_paused = true)]
    async fn test_write_and_verify_5s_exact_ok_vs_6s_err() {
        let ours = lock_json("host-a", now_unix_secs());
        let path = "/tickvault/testenv/instance-lock";

        // Exact 5s window -> Ok(AcquireOutcome::Acquired).
        let (url_5s, _hits_5s, _s_5s) = start_ssm_stub_with_delays(vec![
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS),
                put_ok_v(4),
            ),
            (Duration::ZERO, get_v(&ours, 4)),
        ])
        .await;
        let read_at_5s = tokio::time::Instant::now();
        let outcome_5s = write_and_verify(
            &stub_ssm_client(&url_5s),
            path,
            &ours,
            "host-a",
            3,
            read_at_5s,
            Duration::ZERO,
        )
        .await
        .expect("exact 5s takeover window must succeed");
        assert_eq!(outcome_5s, AcquireOutcome::Acquired);

        // 6s window -> Err("takeover unverified").
        let (url_6s, _hits_6s, _s_6s) = start_ssm_stub_with_delays(vec![
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + 1),
                put_ok_v(4),
            ),
            (Duration::ZERO, get_v(&ours, 4)),
        ])
        .await;
        let read_at_6s = tokio::time::Instant::now();
        let err_6s = write_and_verify(
            &stub_ssm_client(&url_6s),
            path,
            &ours,
            "host-a",
            3,
            read_at_6s,
            Duration::ZERO,
        )
        .await
        .expect_err("6s takeover window must fail as unverified");
        assert!(
            format!("{err_6s:#}").contains("takeover unverified"),
            "6s write_and_verify error must name takeover unverified: {err_6s:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_release_lock_at_path_2s_exact_deleted_vs_3s_skipped_unsafe() {
        let ours = lock_json("host-a", now_unix_secs());
        let path = "/tickvault/testenv/instance-lock";

        // Exact 2s GetParameter latency -> Deleted (2 requests: Get + Delete).
        let (url_2s, hits_2s, _s_2s) = start_ssm_stub_with_delays(vec![
            (
                Duration::from_secs(INSTANCE_LOCK_RELEASE_MAX_GET_SECS),
                get_parameter_response(&ours),
            ),
            (Duration::ZERO, (200, "{}".to_string())),
        ])
        .await;
        let found_2s = release_lock_at_path(&stub_ssm_client(&url_2s), path, "host-a")
            .await
            .expect("exact 2s get latency must delete");
        assert_eq!(found_2s, ReleaseFound::Deleted);
        assert_eq!(hits_2s.load(Ordering::SeqCst), 2);

        // 3s GetParameter latency -> SkippedUnsafe (1 request: Get only, no Delete).
        let (url_3s, hits_3s, _s_3s) = start_ssm_stub_with_delays(vec![(
            Duration::from_secs(INSTANCE_LOCK_RELEASE_MAX_GET_SECS + 1),
            get_parameter_response(&ours),
        )])
        .await;
        let found_3s = release_lock_at_path(&stub_ssm_client(&url_3s), path, "host-a")
            .await
            .expect("3s get latency must skip delete safely");
        assert_eq!(found_3s, ReleaseFound::SkippedUnsafe);
        assert_eq!(hits_3s.load(Ordering::SeqCst), 1);
    }

    // -----------------------------------------------------------------------
    // Outage past the TTL (2026-12-24, replaces the Wave-12 90 s self-stop),
    // and post-GetParameter wall-clock re-read
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_tick_gives_a_full_attempt_after_the_ttl() {
        // The attempt that ends an outage must have its whole window: a cut
        // to the remaining TTL would leave it 0 s once the TTL has passed,
        // and a recovered Parameter Store could then never be read.
        let mut tracker = RenewFailureTracker::starting_at(tokio::time::Instant::now());
        let held = AtomicBool::new(true);
        tokio::time::advance(Duration::from_secs(10 * INSTANCE_LOCK_TTL_SECS)).await;
        let started = tokio::time::Instant::now();
        let step = heartbeat_tick(
            async {
                tokio::time::sleep(Duration::from_secs(INSTANCE_LOCK_RENEW_TIMEOUT_SECS - 1)).await;
                Ok(true)
            },
            &mut tracker,
            &held,
            "prod",
            "host-a",
        )
        .await;
        assert_eq!(step, HeartbeatStep::Continue);
        assert!(held.load(Ordering::Acquire));
        assert_eq!(tracker.last_success, Some(started));
    }

    fn throttled_response() -> (u16, String) {
        (
            400,
            r#"{"__type":"ThrottlingException","message":"Rate exceeded"}"#.to_string(),
        )
    }

    /// Twenty failed renewals, 30 s to 125 s after the acquire, so past the
    /// 90 s TTL: a mix of throttling and server errors.
    fn outage_past_the_ttl() -> Vec<(Duration, (u16, String))> {
        (0..20)
            .map(|i| {
                let response = if i % 2 == 0 {
                    throttled_response()
                } else {
                    (500, r#"{"__type":"InternalServerError"}"#.to_string())
                };
                (Duration::ZERO, response)
            })
            .collect()
    }

    /// Outage past the TTL, then Parameter Store answers with our own value:
    /// the flag never dropped, the task never ended, the lock is renewed.
    #[tokio::test(start_paused = true)]
    async fn test_spawn_instance_lock_heartbeat_from_outage_then_own_value_keeps_capturing() {
        let _guard = SHUTDOWN_LATCH_TEST_LOCK.lock().await;
        let _reset = ShutdownLatchResetGuard;
        let sink = HeartbeatLogSink::default();
        let _log_guard = sink.install();
        let ours = lock_json("host-outage", now_unix_secs());
        let mut responses = outage_past_the_ttl();
        responses.extend([
            (Duration::ZERO, get_v(&ours, 5)),
            (Duration::ZERO, put_ok_v(6)),
            (Duration::ZERO, get_v(&ours, 6)),
            // The clean stop: read, then delete.
            (Duration::ZERO, get_v(&ours, 6)),
            (Duration::ZERO, (200, "{}".to_string())),
        ]);
        let (url, hits, _stub) = start_ssm_stub_with_delays(responses).await;
        let shutdown = Arc::new(Notify::new());
        let held = Arc::new(AtomicBool::new(true));
        let handle = spawn_instance_lock_heartbeat_from(
            Arc::new(stub_ssm_client(&url)),
            "testenv".to_string(),
            "host-outage".to_string(),
            Arc::clone(&shutdown),
            Arc::clone(&held),
            tokio::time::Instant::now(),
        );
        tokio::time::sleep(Duration::from_secs(INSTANCE_LOCK_TTL_SECS + 10)).await;
        assert!(held.load(Ordering::Acquire), "held past the TTL");
        assert!(!handle.is_finished(), "still running past the TTL");
        tokio::time::sleep(Duration::from_secs(45)).await;
        assert!(held.load(Ordering::Acquire));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            23,
            "20 failures + get, put, get"
        );
        let out = sink.text();
        assert!(out.contains("renew_recovered"), "{out}");
        assert_eq!(out.matches("RESILIENCE-01").count(), 1, "{out}");
        shutdown.notify_one();
        let exit = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("heartbeat must exit on shutdown")
            .expect("heartbeat must not panic");
        assert_eq!(exit, HeartbeatExit::Released);
    }

    /// Outage past the TTL, then Parameter Store names another holder: the
    /// process stops on that read and writes nothing over the other holder.
    #[tokio::test(start_paused = true)]
    async fn test_spawn_instance_lock_heartbeat_outage_then_foreign_holder_stops_without_a_write() {
        let _guard = OWNERSHIP_LOST_TEST_LOCK.lock().await;
        let foreign = lock_json("other-box", now_unix_secs());
        let mut responses = outage_past_the_ttl();
        responses.push((Duration::ZERO, get_v(&foreign, 9)));
        // Would accept a stray put, so a write over the peer is counted.
        responses.push((Duration::ZERO, put_ok_v(10)));
        let (url, hits, _stub) = start_ssm_stub_with_delays(responses).await;
        let held = Arc::new(AtomicBool::new(true));
        let start = tokio::time::Instant::now();
        let handle = spawn_instance_lock_heartbeat(
            Arc::new(stub_ssm_client(&url)),
            "testenv".to_string(),
            "host-outage-foreign".to_string(),
            Arc::new(Notify::new()),
            Arc::clone(&held),
        );
        let exit = tokio::time::timeout(Duration::from_secs(300), handle)
            .await
            .expect("a foreign holder ends the heartbeat")
            .expect("heartbeat must not panic");
        assert_eq!(exit, HeartbeatExit::LostOwnership);
        assert!(!held.load(Ordering::Acquire));
        assert!(start.elapsed() > Duration::from_secs(INSTANCE_LOCK_TTL_SECS));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            21,
            "20 failures + one read, no put"
        );
        tokio::time::timeout(Duration::from_secs(1), ownership_lost())
            .await
            .expect("the process must be told to stop");
    }

    /// A process frozen for ten minutes asks Parameter Store before anything
    /// else; it does not stop on elapsed time alone.
    #[tokio::test(start_paused = true)]
    async fn test_spawn_instance_lock_heartbeat_from_after_a_freeze_reads_first() {
        let ours = lock_json("host-frozen", now_unix_secs());
        let (url, hits, _stub) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_v(&ours, 5)),
            (Duration::ZERO, put_ok_v(6)),
            (Duration::ZERO, get_v(&ours, 6)),
        ])
        .await;
        let acquired = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(600)).await;
        let held = Arc::new(AtomicBool::new(true));
        let handle = spawn_instance_lock_heartbeat_from(
            Arc::new(stub_ssm_client(&url)),
            "testenv".to_string(),
            "host-frozen".to_string(),
            Arc::new(Notify::new()),
            Arc::clone(&held),
            acquired,
        );
        tokio::time::sleep(Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS + 5)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert!(held.load(Ordering::Acquire));
        assert!(!handle.is_finished());
        handle.abort();
    }

    /// Slow answers are still answers: a read-back naming another holder
    /// stops the process even when the round trip was too slow to trust our
    /// own write, and our own late-landing put is not another holder.
    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_slow_foreign_read_back_is_lost_and_own_late_put_is_not() {
        let path = "/tickvault/testenv/instance-lock";
        let ours = lock_json("host-a", now_unix_secs());
        let foreign = lock_json("other-box", now_unix_secs());
        let (url, _hits, _stub) = start_ssm_stub_with_delays(vec![
            (Duration::ZERO, get_v(&ours, 5)),
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + 1),
                put_ok_v(6),
            ),
            (Duration::ZERO, get_v(&foreign, 7)),
        ])
        .await;
        let renewed = renew_lock_at_path(
            &stub_ssm_client(&url),
            path,
            "host-a",
            Duration::ZERO,
            false,
        )
        .await
        .expect("a foreign read-back is an answer, not an error");
        assert!(!renewed, "another holder was named");

        let (url, _stub) =
            start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 7)]).await;
        let err = renew_lock_at_path(
            &stub_ssm_client(&url),
            path,
            "host-a",
            Duration::ZERO,
            false,
        )
        .await
        .expect_err("our own newer value is retried, never read as a loss");
        assert!(format!("{err:#}").contains("inconclusive"), "{err:#}");
    }

    /// A read-back that names another holder is a loss even when its version
    /// is older than our own put, or missing: nothing continues after it.
    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_foreign_read_back_is_lost_at_any_version() {
        let ours = lock_json("host-a", now_unix_secs());
        let foreign = lock_json("other-box", now_unix_secs());
        for foreign_v in [0, 6, 7, 8] {
            let (url, _stub) = start_ssm_stub(vec![
                get_v(&ours, 5),
                put_ok_v(7),
                get_v(&foreign, foreign_v),
            ])
            .await;
            let renewed = renew_lock_at_path(
                &stub_ssm_client(&url),
                "/tickvault/testenv/instance-lock",
                "host-a",
                Duration::ZERO,
                true,
            )
            .await
            .expect("a named holder is an answer");
            assert!(!renewed, "read-back version {foreign_v}");
        }
    }

    /// The holder read is compared and then written on within the 5 s bound.
    /// An older read (slow answer, frozen process) writes nothing.
    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_writes_nothing_on_an_old_read() {
        let ours = lock_json("host-a", now_unix_secs());
        let (url, hits, _stub) = start_ssm_stub_with_delays(vec![
            (
                Duration::from_secs(INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS + 1),
                get_v(&ours, 5),
            ),
            // Would accept a stray put, so a write is counted.
            (Duration::ZERO, put_ok_v(6)),
        ])
        .await;
        let err = renew_lock_at_path(
            &stub_ssm_client(&url),
            "/tickvault/testenv/instance-lock",
            "host-a",
            Duration::ZERO,
            true,
        )
        .await
        .expect_err("an old read is retried");
        assert!(format!("{err:#}").contains("nothing written"), "{err:#}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one read, no put");
    }

    /// Our own unanswered put landing between the read and the put after an
    /// outage is not reported as a second process.
    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_version_gap_after_a_failure_is_not_coded() {
        let ours = lock_json("host-a", now_unix_secs());
        for (after_failure, coded) in [(true, 0), (false, 1)] {
            let sink = HeartbeatLogSink::default();
            let _guard = sink.install();
            let (url, _stub) =
                start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(7), get_v(&ours, 7)]).await;
            let renewed = renew_lock_at_path(
                &stub_ssm_client(&url),
                "/tickvault/testenv/instance-lock",
                "host-a",
                Duration::ZERO,
                after_failure,
            )
            .await
            .expect("our value is stored");
            assert!(renewed);
            let out = sink.text();
            assert_eq!(out.matches("\"RESILIENCE-01\"").count(), coded, "{out}");
            assert_eq!(out.contains("renew_version_gap"), after_failure, "{out}");
        }
    }

    /// Clock change: renewal compares the holder, never this machine's
    /// clock, so a step in either direction does not end it.
    #[tokio::test(start_paused = true)]
    async fn test_renew_lock_at_path_ignores_a_clock_step() {
        let day = 86_400;
        for stored_at in [now_unix_secs() + day, now_unix_secs().saturating_sub(day)] {
            let ours = lock_json("host-a", stored_at);
            let (url, _stub) =
                start_ssm_stub(vec![get_v(&ours, 5), put_ok_v(6), get_v(&ours, 6)]).await;
            let renewed = renew_lock_at_path(
                &stub_ssm_client(&url),
                "/tickvault/testenv/instance-lock",
                "host-a",
                Duration::ZERO,
                false,
            )
            .await
            .expect("our own value renews whatever its date");
            assert!(renewed, "stored_at={stored_at}");
        }
    }

    /// Clock change at a first start: this process's own earlier write, dated
    /// in its future after a backward step, is re-verified; another holder's
    /// is still refused.
    #[tokio::test]
    async fn test_try_acquire_lock_at_path_with_clock_own_future_value_is_reverified() {
        let path = "/tickvault/testenv/instance-lock";
        let now = 1_700_000_000_u64;
        for (holder, acquired) in [("host-a", true), ("other-box", false)] {
            let stored = lock_json(holder, now + 3_600);
            let ours = lock_json("host-a", now);
            let (url, _stub) = start_ssm_stub(vec![
                parameter_already_exists_response(),
                get_v(&stored, 3),
                put_ok_v(4),
                get_v(&ours, 4),
            ])
            .await;
            let outcome = try_acquire_lock_at_path_with_clock(
                &stub_ssm_client(&url),
                path,
                "host-a",
                Duration::ZERO,
                move || now,
            )
            .await
            .expect("both cases are answers");
            assert_eq!(outcome == AcquireOutcome::Acquired, acquired, "{holder}");
        }
    }

    /// First start with no lock: throttling and an unreachable service are
    /// errors the boot loop retries. Nothing is acquired, so nothing dials.
    #[tokio::test]
    async fn test_try_acquire_instance_lock_first_start_in_an_outage_acquires_nothing() {
        let (url, _stub) = start_ssm_stub(vec![throttled_response()]).await;
        for endpoint in [url.as_str(), "http://127.0.0.1:1"] {
            let outcome =
                try_acquire_instance_lock(&stub_ssm_client(endpoint), "testenv", "host-a").await;
            assert!(outcome.is_err(), "{endpoint}: {outcome:?}");
        }
        // The claim was rejected and the read throttled: still no holder.
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            throttled_response(),
        ])
        .await;
        let outcome = try_acquire_instance_lock(&stub_ssm_client(&url), "testenv", "host-a").await;
        assert!(outcome.is_err(), "{outcome:?}");
    }

    #[tokio::test]
    async fn test_try_acquire_lock_at_path_rereads_clock_after_get_avoids_false_clock_skew() {
        use std::sync::atomic::AtomicU64;

        let path = "/tickvault/testenv/instance-lock";

        // 1. Slow round-trip (+7s > INSTANCE_LOCK_MAX_CLOCK_SKEW_SECS=5s):
        //    Call 1 (pre-Put) returns base=1_700_000_000; during slow SSM
        //    round-trip the live holder refreshes its heartbeat to base+7;
        //    Call 2 (post-Get) returns base+7. Must classify Fresh -> AlreadyHeld
        //    WITHOUT emitting a false ClockSkewFuture error log!
        let base: u64 = 1_700_000_000;
        let peer_refreshed = lock_json("live-peer", base + 7);
        let calls = Arc::new(AtomicU64::new(0));
        let calls_ref = Arc::clone(&calls);
        let sink_fresh = HeartbeatLogSink::default();
        let outcome_fresh = {
            let _log_guard = sink_fresh.install();
            let (url, _stub) = start_ssm_stub(vec![
                parameter_already_exists_response(),
                get_v(&peer_refreshed, 10),
            ])
            .await;
            try_acquire_lock_at_path_with_clock(
                &stub_ssm_client(&url),
                path,
                "host-a",
                Duration::ZERO,
                move || {
                    if calls_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                        base
                    } else {
                        base + 7
                    }
                },
            )
            .await
            .expect("fresh peer after slow round-trip")
        };
        assert_eq!(
            outcome_fresh,
            AcquireOutcome::AlreadyHeld {
                holder: "live-peer".to_string()
            }
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "clock must be read pre-Put and post-Get"
        );
        let fresh_logs = sink_fresh.text();
        assert!(
            !fresh_logs.contains("CLOCK SKEW") && !fresh_logs.contains("clock_skew_future"),
            "slow SSM round-trip must NOT trigger false ClockSkewFuture:\n{fresh_logs}"
        );

        // 2. Genuine future clock skew even AFTER re-read (holder is +8s ahead
        //    of post-Get eval_now) MUST still refuse loudly with CLOCK SKEW.
        let skewed_peer = lock_json("ahead-peer", base + 15);
        let sink_skew = HeartbeatLogSink::default();
        let outcome_skew = {
            let _log_guard = sink_skew.install();
            let (url, _stub) = start_ssm_stub(vec![
                parameter_already_exists_response(),
                get_v(&skewed_peer, 10),
            ])
            .await;
            let c2 = AtomicU64::new(0);
            try_acquire_lock_at_path_with_clock(
                &stub_ssm_client(&url),
                path,
                "host-a",
                Duration::ZERO,
                move || {
                    if c2.fetch_add(1, Ordering::SeqCst) == 0 {
                        base
                    } else {
                        base + 7
                    }
                },
            )
            .await
            .expect("genuine skew refuses cleanly")
        };
        assert_eq!(
            outcome_skew,
            AcquireOutcome::AlreadyHeld {
                holder: "ahead-peer".to_string()
            }
        );
        let skew_logs = sink_skew.text();
        assert!(
            skew_logs.contains("CLOCK SKEW") && skew_logs.contains("clock_skew_future"),
            "genuine holder-ahead skew must still emit ClockSkewFuture:\n{skew_logs}"
        );

        // 3. Slow round-trip across TTL boundary: at pre-Put `base` the holder's
        //    heartbeat (base - 86) was Fresh (age 86 <= 90), but after a 7s slow
        //    Get at `base + 7` age is 93 > 90 -> Stale -> takeover succeeds.
        let borderline_stale = lock_json("dead-peer", base - 86);
        let ours_after = lock_json("host-a", base + 7);
        let (url_stale, _stub_stale) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&borderline_stale, 3),
            put_ok_v(4),
            get_v(&ours_after, 4),
        ])
        .await;
        let c3 = AtomicU64::new(0);
        let outcome_stale = try_acquire_lock_at_path_with_clock(
            &stub_ssm_client(&url_stale),
            path,
            "host-a",
            Duration::ZERO,
            move || {
                if c3.fetch_add(1, Ordering::SeqCst) == 0 {
                    base
                } else {
                    base + 7
                }
            },
        )
        .await
        .expect("stale takeover after slow get");
        assert_eq!(outcome_stale, AcquireOutcome::Acquired);
    }

    // -----------------------------------------------------------------------
    // Wave-33 — pre-Put acquired_mono (zero settle TTL skew) & fast-retry
    // -----------------------------------------------------------------------

    #[test]
    fn test_renew_failure_tracker_next_renew_deadline_switches_to_fast_retry() {
        let base = tokio::time::Instant::now();
        let mut tracker = RenewFailureTracker::starting_at(base);

        // Healthy: next renewal is last_success + 30s (clamped to >= now).
        assert_eq!(
            tracker.next_renew_deadline(base),
            base + Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS)
        );
        let after_settle = base + Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS);
        assert_eq!(
            tracker.next_renew_deadline(after_settle),
            base + Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS),
            "10s acquire settle must shorten wait until first renewal to 20s"
        );
        let after_slow_acquire =
            base + Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS + 5);
        assert_eq!(
            tracker.next_renew_deadline(after_slow_acquire),
            after_slow_acquire,
            "acquire slower than 30s must trigger immediate renewal"
        );

        // Consecutive failure > 0: fast-retry cadence (INSTANCE_LOCK_FAST_RETRY_SECS).
        let fail_at = base + Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS);
        let _ = tracker.on_failure();
        assert_eq!(
            tracker.next_renew_deadline(fail_at),
            fail_at + Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS),
            "failing heartbeat must switch to fast-retry cadence"
        );

        // Recovery resets back to regular 30s cadence anchored at renewal start.
        let recover_start = fail_at + Duration::from_secs(INSTANCE_LOCK_FAST_RETRY_SECS);
        let ended = tracker.on_success(recover_start);
        assert_eq!(ended, Some(1));
        assert_eq!(
            tracker.next_renew_deadline(recover_start + Duration::from_secs(10)),
            recover_start + Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_try_acquire_stale_takeover_seeds_pre_put_acquired_mono_zero_ttl_skew() {
        let _guard = OWNERSHIP_LOST_TEST_LOCK.lock().await;
        // Stale takeover spends 10s in Fischer settle before returning Acquired.
        // Because `acquired_mono` is captured BEFORE `eval_now` / PutParameter +
        // 10s settle + GetParameter, the first renewal MUST start at t0 + 30s
        // (20s after acquire returns), NOT t0 + 40s.
        let now_u64 = now_unix_secs();
        let stale_peer = lock_json("dead-peer", now_u64.saturating_sub(200));
        let ours = lock_json("host-w33-preput", now_u64);
        let (url, _stub) = start_ssm_stub(vec![
            parameter_already_exists_response(),
            get_v(&stale_peer, 1),
            put_ok_v(2),
            get_v(&ours, 2),
            // The first renewal finds another holder, which ends the task at
            // the instant that renewal ran.
            get_v(&lock_json("other-box", now_u64), 3),
        ])
        .await;
        let ssm = Arc::new(stub_ssm_client(&url));
        let t0 = tokio::time::Instant::now();
        let acquired = try_acquire_instance_lock(&ssm, "w33-preput", "host-w33-preput")
            .await
            .expect("stale takeover must succeed");
        assert_eq!(acquired, AcquireOutcome::Acquired);
        let acquire_elapsed = t0.elapsed();
        assert_eq!(
            acquire_elapsed,
            Duration::from_secs(INSTANCE_LOCK_TAKEOVER_SETTLE_SECS),
            "stale takeover must include the 10s Fischer settle"
        );

        let shutdown = Arc::new(Notify::new());
        let held = Arc::new(AtomicBool::new(true));
        let hb_start = tokio::time::Instant::now();
        let handle = spawn_instance_lock_heartbeat(
            ssm,
            "w33-preput".to_string(),
            "host-w33-preput".to_string(),
            Arc::clone(&shutdown),
            Arc::clone(&held),
        );
        let exit = tokio::time::timeout(Duration::from_secs(300), handle)
            .await
            .expect("the first renewal must end the heartbeat")
            .expect("heartbeat must not panic");
        assert_eq!(exit, HeartbeatExit::LostOwnership);
        assert!(!held.load(Ordering::Acquire));
        assert_eq!(
            t0.elapsed(),
            Duration::from_secs(INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS),
            "the first renewal must start at t0 + 30s (zero 10s settle skew)"
        );
        assert_eq!(
            hb_start.elapsed(),
            Duration::from_secs(
                INSTANCE_LOCK_HEARTBEAT_INTERVAL_SECS - INSTANCE_LOCK_TAKEOVER_SETTLE_SECS
            ),
            "the 10s takeover settle must come out of the first interval"
        );
        tokio::time::timeout(Duration::from_secs(1), ownership_lost())
            .await
            .expect("OWNERSHIP_LOST notified on the foreign holder");
    }

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_fast_retry_recovers_after_two_transient_blips_without_fencing() {
        let _guard = SHUTDOWN_LATCH_TEST_LOCK.lock().await;
        RELEASED_AT_SHUTDOWN.store(false, Ordering::Release);
        let _reset = ShutdownLatchResetGuard;
        let sink = HeartbeatLogSink::default();
        let _log_guard = sink.install();

        // Two 50ms transient SSM 500 blips starting at t=30s and fast-retrying
        // at t=35.05s, followed by a clean renewal on fast-retry #2 at t=40.1s
        // (finishing at t=50.1s after the 10s settle). Without fast-retry the
        // 3rd attempt would have waited until t=90s.
        let ours = lock_json("host-w33-fast", now_unix_secs());
        let (url, hits, _stub) = start_ssm_stub_with_delays(vec![
            (
                Duration::from_millis(50),
                (500, r#"{"__type":"InternalServerError"}"#.to_string()),
            ),
            (
                Duration::from_millis(50),
                (500, r#"{"__type":"InternalServerError"}"#.to_string()),
            ),
            (Duration::ZERO, get_v(&ours, 10)),
            (Duration::ZERO, put_ok_v(11)),
            (Duration::ZERO, get_v(&ours, 11)),
            // Clean shutdown release calls:
            (Duration::ZERO, get_v(&ours, 11)),
            (Duration::ZERO, (200, "{}".to_string())),
        ])
        .await;
        let ssm = Arc::new(stub_ssm_client(&url));
        let shutdown = Arc::new(Notify::new());
        let held = Arc::new(AtomicBool::new(true));
        let t0 = tokio::time::Instant::now();
        let handle = spawn_instance_lock_heartbeat_from(
            ssm,
            "w33-fast".to_string(),
            "host-w33-fast".to_string(),
            Arc::clone(&shutdown),
            Arc::clone(&held),
            t0,
        );

        // Advance to t=55s: both 50ms blips (30s, 35.05s) and recovery renewal
        // (40.1s..50.1s) must have completed well before t=60s while held=true.
        tokio::time::sleep(Duration::from_secs(55)).await;
        assert!(
            held.load(Ordering::Acquire),
            "held_flag must stay true after fast-retry recovery"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            5,
            "expected 2 failed blips + 3 calls of successful fast-retry renewal by t=55s"
        );
        let logs = sink.text();
        assert!(
            logs.contains("renew_recovered"),
            "expected renew_recovered log after fast-retry recovery:\n{logs}"
        );

        shutdown.notify_one();
        let exit = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("heartbeat must exit cleanly on shutdown")
            .expect("heartbeat must not panic");
        assert_eq!(exit, HeartbeatExit::Released);
    }

    #[tokio::test(start_paused = true)]
    async fn test_record_acquired_mono_bounded_multi_entry_isolation_and_cap() {
        let _guard = OWNERSHIP_LOST_TEST_LOCK.lock().await;
        let t1 = tokio::time::Instant::now();
        let t2 = t1 + Duration::from_secs(5);
        let t3 = t1 + Duration::from_secs(10);

        // Distinct (path, host_id) entries must not clobber one another.
        record_acquired_mono("/w33/cap/a", "host-a", t1);
        record_acquired_mono("/w33/cap/b", "host-b", t2);
        assert_eq!(take_acquired_mono("/w33/cap/a", "host-a"), Some(t1));
        assert_eq!(take_acquired_mono("/w33/cap/a", "host-a"), None);
        assert_eq!(take_acquired_mono("/w33/cap/b", "host-b"), Some(t2));

        // Upsert updates an existing key in place without duplicating it.
        record_acquired_mono("/w33/cap/upsert", "host-u", t1);
        record_acquired_mono("/w33/cap/upsert", "host-u", t3);
        assert_eq!(take_acquired_mono("/w33/cap/upsert", "host-u"), Some(t3));
        assert_eq!(take_acquired_mono("/w33/cap/upsert", "host-u"), None);

        // Exceeding MAX_ACQUIRED_STAMPS keeps the table bounded and evicts oldest.
        let total = MAX_ACQUIRED_STAMPS + 4;
        for idx in 0..total {
            record_acquired_mono(
                &format!("/w33/cap/overflow-{idx}"),
                "host-cap",
                t1 + Duration::from_secs(u64::try_from(idx).unwrap_or(0)),
            );
        }
        {
            let guard = LAST_ACQUIRED_STAMP
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                guard.len() <= MAX_ACQUIRED_STAMPS,
                "LAST_ACQUIRED_STAMP exceeded cap: {}",
                guard.len()
            );
        }
        assert_eq!(take_acquired_mono("/w33/cap/overflow-0", "host-cap"), None);
        let newest_idx = total - 1;
        assert_eq!(
            take_acquired_mono(&format!("/w33/cap/overflow-{newest_idx}"), "host-cap"),
            Some(t1 + Duration::from_secs(u64::try_from(newest_idx).unwrap_or(0)))
        );
        // Clean up remaining test entries.
        for idx in 1..newest_idx {
            let _ = take_acquired_mono(&format!("/w33/cap/overflow-{idx}"), "host-cap");
        }
    }
}
