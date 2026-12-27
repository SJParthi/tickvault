//! Telegram webhook — Z+ L1 DETECT layer (Rust port of
//! `deploy/aws/lambda/telegram-webhook/handler.py`, phase 2b-2 wave 1).
//!
//! Receives SNS messages from `tv-alerts` (CloudWatch alarms OR direct
//! `aws sns publish` from the deploy-aws workflow) and forwards them to
//! the operator's Telegram chat via the bot API.
//!
//! House style (2026-07-07 Telegram UX overhaul, judge final contract):
//! every CloudWatch alarm renders as `{emoji} {plain-English line}` +
//! an IST 12-hour timestamp. The raw CloudWatch `NewStateReason`
//! ("Threshold Crossed: 1 datapoint ...") NEVER reaches Telegram — it is
//! logged to CloudWatch Logs only (tracing), for forensics. ALARM+OK
//! pairs inside one SNS batch fold to a single recovered line; lone OK
//! flips fold into ONE recovered line; ALARM records are NEVER folded,
//! digested, or suppressed. Messages are sent as plain text (no
//! markup-parsing payload field) so an alarm name containing '*' or '_'
//! can never trigger a silent Markdown-parse 400 drop.
//!
//! Environment variables (set by Terraform — unchanged from the legacy runtime):
//!   TELEGRAM_BOT_TOKEN_SSM_PARAM  — SSM path holding the bot token
//!   TELEGRAM_CHAT_ID_SSM_PARAM    — SSM path holding the chat ID
//!   OPERATOR_PORTAL_URL           — canonical HTTPS portal used by the private Mini App button
//!   LOG_LEVEL                     — INFO (default) / DEBUG / WARNING
//!
//! Parity ledger (every deliberate deviation from the legacy original):
//! - legacy `print()` forensics → `tracing::info!` (same CloudWatch Logs
//!   destination; the crate denies print_stdout).
//! - legacy edge-dated timestamps (year 0001/9999) raised OverflowError on
//!   the tz conversion and fell back to the invocation time; chrono
//!   converts those dates without overflow, so the rendered clock is the
//!   real converted time — both satisfy the `H:MM AM|PM` format contract.
//! - legacy `str(dict)` renders `{'k': 'v'}`; Rust renders the serde_json
//!   representation `{"k":"v"}` for non-string SNS Message bodies (only
//!   reachable on crafted/malformed publishes).
//! - serde_json enforces a 128-level recursion limit that the legacy runtime's
//!   `json.loads` did not share at moderate depth: a VALID alarm JSON
//!   carrying a >128-deep irrelevant nested field parsed in legacy
//!   (depth ~200 → house line; extreme ~1000+ depth raised
//!   RecursionError → the fail-open generic safe line — oracle-verified
//!   2026-07-18 against the recovered handler.py) but fails
//!   `parse_alarm` here and takes the plain-SNS fallback instead. That
//!   fallback is therefore REDACTED (`redact_new_state_reason` blanks
//!   every `"NewStateReason"` value, escape-aware) and length-capped
//!   (`PLAIN_FALLBACK_BODY_MAX_CHARS`), so raw forensic text still
//!   NEVER reaches the Telegram body — a fail-safe divergence,
//!   unreachable from real CloudWatch publishes (real alarm JSON is
//!   shallow; reaching this arm requires a crafted `sns:Publish`).
//! - legacy `_fold_records(cache=None)` optionality collapsed: every call
//!   site (lambda handler + all tests) passes a cache, so the Rust fn
//!   takes `&mut HashMap` unconditionally.
//! - legacy truthy-non-dict records / Sns values raised AttributeError →
//!   generic safe line; Rust maps every non-object, non-null shape to the
//!   same generic safe line (exotic FALSY non-dicts like `""`/`[]`/`0`
//!   would have rendered "🔔 " in the legacy runtime — no test pins that; documented).
//! - the legacy runtime wrapped the render loop + the whole fold in `except Exception`
//!   fail-open arms; the Rust render chain has no panicking path, so those
//!   arms are structurally unreachable and not reproduced.
//! - reqwest errors are stripped of their URL (`Error::without_url`)
//!   before entering the failures list — the URL embeds the bot token
//!   (hardening beyond legacy; urllib error strings never carried it).
//! - env vars are read per invocation instead of at module import — same
//!   effective behavior inside a Lambda container.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, NaiveDateTime, Offset, Timelike, Utc};
use lambda_runtime::Error;
use serde_json::{Value, json};
use tracing::{error, info, warn};

mod credentials;

use credentials::{Credentials, credentials_refused, current_credentials, reread_credentials};

pub const TELEGRAM_API_BASE: &str = "https://api.telegram.org"; // APPROVED: infrastructure constant — the Telegram Bot API base (Lambda-side, legacy webhook parity)
pub const TELEGRAM_TIMEOUT_SECONDS: u64 = 8;

/// Warm-container duplicate-OK guard (judge contract, robustness graft):
/// suppress a repeat SAME-state OK for the same alarm within this window.
/// ALARM-state records are NEVER consulted against this cache — a dropped
/// 🆘 is unacceptable; a duplicate ✅ after a cold start is accepted.
pub const OK_REPEAT_SUPPRESS_SECS: f64 = 300.0;

/// Window within which a REPEAT ALARM for the SAME alarm, in the SAME state,
/// is rendered as a one-line "still down" page instead of the full two-line
/// house line.
///
/// # This is COALESCING, never suppression
///
/// The never-drop law above is correct and is unchanged: an ALARM record is
/// ALWAYS delivered. A recorded incident produced 25 pages from one flapping
/// alarm in a single session, and the fix for that is NOT to start dropping
/// 🆘 — a dropped page is unrecoverable, a verbose page is merely annoying.
/// What this does is make the 2nd and later pages of one ongoing episode
/// SHORT and self-labelling ("3rd page in 10 min"), so a burst reads as one
/// event rather than as three unrelated emergencies.
///
/// # The key is the exact alarm name AND state — never anything coarser
///
/// Coalescing is keyed on the alarm NAME (the cache key) plus its cached
/// STATE. It must never be widened to a category, a prefix, a severity or a
/// time bucket. A second, DIFFERENT alarm firing while a noisy first one is
/// active has to arrive as its own full page: several alarms in this account
/// are the only signal for their condition anywhere — the unrecovered-frames
/// alarm says so in its own description — so swallowing one inside another's
/// streak would lose the only notification that condition will ever produce.
/// `alarm_coalescing_is_never_widened_across_different_alarms` pins this.
///
/// 600 s = ten minutes, chosen to match the longest evaluation cadence in the
/// alarm set (5-minute periods x 2 evaluation periods), so one ongoing
/// condition re-notifying on its natural schedule reads as one episode.
pub const ALARM_REPEAT_COALESCE_SECS: f64 = 600.0;

/// Per-alarm memory carried across a warm Lambda container: the last state
/// delivered for that alarm name, the epoch seconds it was delivered at, and
/// how many consecutive ALARM pages the current episode has produced.
///
/// # Honest limit: this is WARM-CONTAINER ONLY
///
/// AWS keeps a Lambda container warm for roughly fifteen minutes of idle time
/// and may recycle it at any moment, and concurrent invocations get separate
/// containers with separate copies of this map. So the streak count is a
/// best-effort convenience, not a guarantee: after a cold start, or on a
/// second concurrent container, an ongoing episode's next page renders as a
/// FULL first page again. That direction is deliberate — losing the "3rd page"
/// label costs nothing, whereas persisting this state anywhere would put a
/// storage dependency between an emergency and the operator's phone.
pub type AlertCache = std::collections::HashMap<String, (String, f64, u32)>;

/// Maximum Unicode characters per Telegram `sendMessage` payload (strictly
/// under Telegram's hard 4096-char HTTP 400 cap, leaving room for framing).
pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 3800;

/// Hard upper bound on warm-container `LAST_SENT` entries so long-lived Lambda
/// containers stay O(1) bounded in memory even under arbitrary alarm names.
pub const MAX_LAST_SENT_ENTRIES: usize = 512;

pub const GENERIC_SAFE_LINE: &str = "🔔 Alert received — details are in the server log";

/// Known alarm → auto-driver plain English (charter §D: no library names,
/// no file paths, no jargon). Keys are alarm names AFTER the tv-<env>-
/// prefix strip. Unknown names fall back to a humanized form — never a
/// lookup panic, never raw JSON.
///
/// # Why this table must be COMPLETE, and is now guarded
///
/// It carried 29 entries, of which 8 named alarms that no longer exist and 21
/// matched a live one — so 83 of the 102 live alarms rendered as a humanized
/// slug ("Errcode ws gap 03 xverify vacuous"), which is the alarm name with
/// the hyphens taken out, not plain English. The errcode family is the entire
/// coded-error route to the operator's phone and had NO entries at all.
///
/// The alternative considered and REJECTED was delivering each alarm's
/// terraform `AlarmDescription` into the message. It is forensic free text a
/// future engineer could paste anything into, and the house contract — stated
/// at the `NewStateReason` redactor below — is that free-text forensic fields
/// never reach Telegram. Writing the phrases by hand keeps every word that
/// reaches the phone reviewed in this file.
///
/// Staleness is what made this table useless, so it is now MECHANICALLY
/// pinned in both directions by
/// `crates/aws-lambdas/tests/alarm_phrase_coverage_guard.rs`: every live alarm
/// must have an entry, and every entry must name a live alarm.
///
/// O(n) scan per lookup — cold path (a handful of alarm renders per SNS
/// batch), deliberately not a hash map so the table stays a reviewable literal.
pub const ALARM_PHRASES: [(&str, &str); 65] = [
    // ---- capacity + candle building ----
    (
        "seal-writer-dropped",
        "Finished candles were thrown away instead of being saved",
    ),
    // ---- app + host health ----
    (
        "app-log-ingestion-silent",
        "🖥️ HOST: the app has stopped writing any log lines",
    ),
    (
        "errcode-stream-silent",
        "The error feed the alarms read has stopped arriving — the app is still reporting errors, so the other alarms are now blind until this is fixed",
    ),
    (
        "binary-sha-stale",
        "The running app is more than a day behind the latest approved code",
    ),
    (
        "deploy-provenance-blind",
        "the check that tells you the box is running the latest code cannot run — it is not saying the code is fine, it is saying it does not know",
    ),
    (
        "boot-heartbeat-missing",
        "The app did not start on time this morning",
    ),
    (
        "system-status-failed",
        "The cloud hardware is failing its health checks",
    ),
    (
        "market-hours-liveness-missing",
        "🖥️ HOST: the app has gone silent during market hours",
    ),
    // ---- disk ----
    ("disk-used-high", "Server disk is almost full"),
    (
        "spill-dir-free-low",
        "Disk space is nearly gone — rescued prices will stop fitting soon",
    ),
    // ---- database ----
    (
        "questdb-disconnected",
        "The database has been unreachable for too long",
    ),
    (
        "questdb-wal-suspended",
        "A database table has stopped storing rows while still accepting them — the app retries it by itself once the disk has room; the server log line names the table",
    ),
    (
        "wal-suspension-probe-blind",
        "The check that watches for stuck database tables cannot see anything — a stuck table would not page right now",
    ),
    // ---- market data capture + loss ----
    (
        "market-data-persistence-loss",
        "Market prices were LOST — dropped without being rescued to disk",
    ),
    (
        "durable-floor-breach",
        "The backup copy of incoming prices could not be saved or read back — the prices usually still reach the database; check the free disk space on the server now",
    ),
    (
        "ticks-dropped",
        "Live prices were dropped before they could be saved",
    ),
    ("ticks-lost-spill", "Rescued prices were lost for good"),
    (
        "tick-spill-quarantined",
        "A rescue file of prices was set aside because the database refused it — those prices are not in the database until someone re-sends them",
    ),
    (
        "cold-backup-failing",
        "Copies of captured market data are not reaching cloud storage — the files are kept on the server, but the disk will fill",
    ),
    (
        "log-lines-dropped",
        "Log lines were dropped because the log writer fell behind — part of the record is missing",
    ),
    // ---- loss groups (noise lock §2.10, 2026-10-05; +10 folded Tier-2 2026-12-03) ----
    (
        "market-data-refused",
        "🔷 DHAN: some received market data could not be saved and was set aside or refused — part of the record is missing",
    ),
    (
        "subscription-coverage-lost",
        "🔷 DHAN: some planned price or depth connections did not start or did not take their contracts — those contracts are getting no data",
    ),
    (
        "audit-rows-lost",
        "Some audit history rows could not be saved, or have waited on the server's disk for over 30 minutes — check the database; if rows were lost there is a gap in the record",
    ),
    (
        "durability-sync-failing",
        "The server could not confirm saved data to disk — a power cut now could lose the newest data",
    ),
    (
        "order-path-dropped",
        "🔷 DHAN: an order update, fill or price meant for the order system was dropped or refused — check the order book",
    ),
    (
        "safety-bound-or-monitor-blind",
        "A size limit was reached or a health check could not read the server — something may be going unwatched",
    ),
    // ---- Dhan live feed ----
    (
        "dhan-live-lane-down",
        "🔷 DHAN: the live market data feed is not running",
    ),
    (
        "dhan-no-ticks-flowing",
        "🔷 DHAN: connected, but no live prices are arriving",
    ),
    (
        "dhan-socket-parked",
        "🔷 DHAN: a market data connection has stopped. The app may be testing it again by itself, so check the log before restarting",
    ),
    (
        "dhan-wal-dropped",
        "🔷 DHAN: the backup copy of some live prices could not be saved — the prices usually still reach the database; check the free disk space on the server now",
    ),
    (
        "ws-no-alive-connections",
        "🔷 DHAN: no live market data connections are up",
    ),
    (
        "live-universe-fallback",
        "🔷 DHAN: the live feed is not using today's full instrument list — some instruments are not being watched",
    ),
    (
        "token-remaining-low",
        "🔷 DHAN: access token expires soon — the live price feed stops if it is not renewed",
    ),
    // ---- orders + risk ----
    ("order-audit-chain-loss", "Order history rows were lost"),
    // ---- helper Lambdas: is it erroring? ----
    (
        "budget-killswitch-errors",
        "The cost kill-switch helper is failing",
    ),
    (
        "hard-stop-guard-errors",
        "The cost stop-switch helper is failing",
    ),
    (
        "daily-budget-digest-errors",
        "The daily cost summary helper is failing",
    ),
    (
        "market-hours-gate-errors",
        "The market-hours alarm switch is failing",
    ),
    (
        "market-hours-gate-not-invoked",
        "The market-hours alarm switch did not run — its schedule was dropped",
    ),
    (
        "start-watchdog-errors",
        "The morning start helper is failing",
    ),
    (
        "start-watchdog-not-invoked",
        "The morning start helper did not run — its schedule was dropped",
    ),
    (
        "instance-status-failed",
        "The cloud server is failing its health checks",
    ),
    (
        "api-auth-failed",
        "Someone is repeatedly failing the password check on the operator web pages",
    ),
    (
        "orders-placed-storm",
        "Far more orders are being placed than expected",
    ),
    (
        "daily-loss-breach",
        "Today's trading loss has crossed the limit you set",
    ),
    (
        "boot-heartbeat-gate-errors",
        "The morning start-up alarm switch is failing",
    ),
    (
        "dhan-token-minter-errors",
        "🔷 DHAN: the daily access-key helper is failing",
    ),
    (
        "dhan-depth-token-minter-errors",
        "🔷 DHAN: the second (depth-only) account's daily access-key helper is failing — only its extra depth sockets are affected",
    ),
    (
        "telegram-webhook-errors",
        "The Telegram alert relay itself is failing",
    ),
    (
        "telegram-drops",
        "Some alerts could not be delivered to this chat",
    ),
    // ---- helper Lambdas: did it run at all? ----
    (
        "hard-stop-guard-not-invoked",
        "The cost stop-switch did not run — its schedule was dropped",
    ),
    (
        "daily-budget-digest-not-invoked",
        "The daily cost summary did not run — its schedule was dropped",
    ),
    (
        "boot-heartbeat-gate-not-invoked",
        "The morning start-up alarm switch did not run — its schedule was dropped",
    ),
    (
        "aws-waste-check-not-invoked",
        "The daily AWS waste check did not run — its schedule was dropped",
    ),
    (
        "dhan-token-minter-not-invoked",
        "🔷 DHAN: the daily access-key helper did not run — its schedule was dropped",
    ),
    (
        "dhan-depth-token-minter-not-invoked",
        "🔷 DHAN: the second (depth-only) account's daily access-key helper did not run — its schedule was dropped",
    ),
    // ---- coded error families (Quote 66, 2026-12-14: all 21 filters kept, grouped into 6 operator-triage alarms; since 2026-12-25, noise lock §2.26 row 3, three once-only codes have their own again) ----
    (
        "errcode-recoverable",
        "🔷 DHAN / HOST: a recoverable error fired (broker sign-in check, rotated login code, or disk high-water mark) — check the server log line to see which; on a broker 5xx error do not replace the key, and if the login code rotated verify the app is running before trusting a recovery",
    ),
    (
        "errcode-data-loss",
        "A permanent data-loss error fired (a dropped candle or a failed write to the database) — check the server log line right away",
    ),
    (
        "errcode-proc-01",
        "🖥️ HOST: the server ran out of memory and a program was stopped — check that the trading app is running and what used the memory",
    ),
    (
        "errcode-spill-deferral",
        "A disk-backup or replay-deferral alert fired (a writer restarted, memory stand-down ran, replay was deferred to disk, or a frame could not be saved). The server log line names which — EITHER real loss or a safe deferral that loses nothing occurred; on its own this does NOT mean anything was lost, check the log before assuming loss",
    ),
    (
        "errcode-live-feed",
        "🔷 DHAN / HOST: a live market data stall, a silent price connection, or silent instruments — check the server log line for which one",
    ),
    (
        "errcode-clock-skew-01",
        "🖥️ HOST: the server clock has been more than 1 millisecond off for 5 minutes — signal and order times may be slightly wrong; check the clock service",
    ),
    (
        "errcode-dhan-feed-time-01",
        "🔷 DHAN: live trade times look wrong, or prices arrive and no candles are being made — today may be held for repair while the raw data is kept; check the server log line for which one",
    ),
    (
        "errcode-boot-auth-oms",
        "🔷 DHAN / HOST: start-up blocked (database unreachable or clock drift), forced access-key renewal failed, or the paper order runtime restarted — check the server log line to see which",
    ),
    (
        "errcode-universe-xverify",
        "🔷 DHAN: the live feed fell back to four indices, or the end-of-day price cross-check failed, compared nothing, or disagreed badly with the broker's record (today's backup to S3 may be on hold) — check the server log line",
    ),
];

/// Warm-container OK-suppression cache — legacy parity: `_LAST_SENT`.
static LAST_SENT: Mutex<Option<AlertCache>> = Mutex::new(None);

/// The fixed IST offset (+05:30). `east_opt` is statically in range; the
/// fallback arm is unreachable (kept to avoid `unwrap` per crate lints).
fn ist() -> FixedOffset {
    FixedOffset::east_opt(crate::time::IST_OFFSET_SECS).unwrap_or_else(|| Utc.fix())
}

/// Legacy `str(value or default)` over a JSON field: falsy (missing /
/// null / "" / false) → default; other non-strings stringify (ledger:
/// serde_json repr, not legacy repr — unreachable on real alarm JSON).
fn value_str_or(value: Option<&Value>, default: &str) -> String {
    match value {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(s)) if s.is_empty() => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => default.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Alarms whose CONDITION is a self-healing degrade, not an emergency.
///
/// Every one of these fires while the system is doing exactly what it was
/// built to do: a flush could not reach the database, so the rows went to the
/// spill file and will be replayed. Their own message bodies say so — "nothing
/// is lost, they are replayed", "check it before assuming loss".
///
/// WHY THIS LIST EXISTS (2026-09-08, from a real operator complaint with a
/// screenshot). Between 08:32 and 09:21 IST the operator's phone took FOURTEEN
/// alerts. Nine of them contained the words "nothing is lost" in their own
/// body, three were the SAME message re-sent at 08:34, 09:04 and 09:21 — and
/// every single one rendered as a red 🆘, because the line below returned 🆘
/// for `state == "ALARM"` unconditionally. The declared `Severity` in
/// `error_code.rs` never reached the phone at all: `HOT-PATH-02` is declared
/// **Low** and arrived looking identical to a Critical.
///
/// The measured truth for that session: dropped == spilled on both the tick
/// and the depth path (every rescued row re-ingestable), WAL-dropped zero,
/// sockets parked zero. Nothing was lost. The ONE alert that mattered — the
/// contract universe failing at 09:13 — sat eleventh of fourteen, wearing the
/// same emoji as the nine that said nothing was wrong.
///
/// FAIL-LOUD BY DEFAULT: an alarm not named here keeps 🆘. This list downgrades
/// only conditions whose own text says nothing is lost, and adding to it is a
/// deliberate act with a reason attached — never a way to quieten something
/// inconvenient.
//
// ⚠ 2026-11-11 (operator Quote 53, docs/audits/2026-11-alarm-review.md): BOTH
// alarms named below were REMOVED from terraform, so in production this list
// matches nothing today and every page renders 🆘 (fail-loud, the default).
// The two entries are kept so the downgrade mechanism and its tests stay
// exercised; an alarm restored under a fresh dated quote gets its downgrade
// back without a code change. Kept stale on purpose and stated here, rather
// than read as live coverage.
const DEGRADE_NOT_EMERGENCY: &[&str] = &[
    // The tick spill tier engaging. `dropped == spilled` is the proof the
    // rescue worked, and this alarm fires on exactly that path.
    "ticks-spilling",
    // Ticks the per-minute candle summary skipped. The ROWS ARE WRITTEN; only
    // the candle is missed, and the emit site says so in capitals.
    "aggregator-refusal-rate-high",
    // ⚠ TWO ENTRIES REMOVED 2026-09-08, hours after this list was written, by
    // an observability audit that read each alarm's EMIT SITES rather than
    // its phrase:
    //
    // - `errcode-ws-spill-02` is declared `Severity::Critical`, its terraform
    //   entry says "discrete PERMANENT data loss", and its three emit sites in
    //   `ws_frame_spill.rs` all read "frame dropped (durable floor lost)". The
    //   ring-took-it degrade path emits WS-GAP-03, not this code, so this code
    //   has NO nothing-lost arm. Downgrading it hid the one alarm that means
    //   bytes are gone.
    // - `errcode-hot-path-02` is declared Low, but its alarm covers the
    //   `dropped` + `spill_error` arm ("permanently gone") and the DEPTH
    //   `dropped` arm, which has no spill tier at all. Mixed is not "nothing
    //   lost", and a mixed alarm downgraded is a permanent loss wearing a
    //   warning.
    //
    // The list is ONLY for alarms whose EVERY arm is a rescue. The flood the
    // operator screenshotted was four `ticks-spilling` repeats, which are
    // still covered; the two removed here fired zero times that morning.
];

/// True when this alarm's condition is a self-healing degrade.
///
/// Matched on the alarm NAME fragment, which is stable across environments
/// (`tv-prod-…` / `tv-dev-…` share the fragment), rather than on the message
/// body, which is prose and would drift.
#[must_use]
pub fn is_degrade_not_emergency(subject: &str) -> bool {
    let lower = subject.to_lowercase();
    DEGRADE_NOT_EMERGENCY
        .iter()
        .any(|fragment| lower.contains(fragment))
}

/// Map alarm severity / subject to a leading emoji per charter §D rule
/// 5+10. Legacy parity: `_severity_emoji` (the legacy `"deploy ok" in`
/// clause is a subset of the `"ok" in` clause — one contains-check here).
pub fn severity_emoji(subject: &str, alarm_state: Option<&str>) -> &'static str {
    let subject_lower = subject.to_lowercase();
    let state = alarm_state.unwrap_or("").to_uppercase();
    // Checked BEFORE the ALARM arm, and only for the ALARM state: a degrade
    // returning to OK is still a ✅, and an alarm that is not in the list is
    // still an emergency. The order is the whole safety property — moving this
    // below the 🆘 return makes it unreachable and silently restores the flood.
    if state == "ALARM" && is_degrade_not_emergency(subject) {
        return "⚠️";
    }
    if subject_lower.contains("fail") || subject_lower.contains("critical") || state == "ALARM" {
        return "🆘";
    }
    if state == "INSUFFICIENT_DATA" {
        return "⚠️";
    }
    if state == "OK" {
        return "✅";
    }
    if subject_lower.contains("ok") {
        return "✅";
    }
    "🔔"
}

/// Parse the CloudWatch StateChangeTime shapes
/// ("2026-07-07T04:31:12.345+0000", "...Z", with/without fractional
/// seconds, tz-naive treated as UTC). Legacy parity: `fromisoformat`
/// with the `Z`→`+00:00` replace + the strptime fallbacks (the legacy runtime also
/// accepted date-only / space-separated ISO shapes CloudWatch never
/// emits; not reproduced — malformed input degrades identically).
fn parse_state_change_time(raw: &str) -> Option<DateTime<FixedOffset>> {
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('Z', "+00:00");
    // %.f matches an optional fractional-seconds group; %z matches both
    // "+0000" and "+00:00" — one format covers every CloudWatch shape.
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt);
    }
    // tz-naive input — legacy `parsed.replace(tzinfo=timezone.utc)`.
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(naive.and_utc().fixed_offset());
    }
    None
}

/// Render a CloudWatch StateChangeTime as an IST 12-hour clock string.
///
/// Legacy parity: `_ist_12h`. Malformed / missing input falls back to
/// the invocation time — the timestamp line degrades, never crashes
/// (fail-open: malformed / edge-dated inputs degrade to the invocation
/// time; chrono has no OverflowError class — see the module ledger).
pub fn ist_12h(state_change_time: &str) -> String {
    let raw = state_change_time.trim();
    let parsed = parse_state_change_time(raw).unwrap_or_else(|| Utc::now().with_timezone(&ist()));
    let ist_time = parsed.with_timezone(&ist());
    let hour24 = ist_time.hour();
    let hour = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if hour24 < 12 { "AM" } else { "PM" };
    format!("{hour}:{:02} {ampm}", ist_time.minute())
}

/// Strip the `tv-<env>-` prefix off an alarm name so the phrase table is
/// environment-agnostic. Legacy parity: `_ENV_PREFIX_RE = ^tv-[a-z0-9]+-`
/// (leftmost-anchored substitution, implemented without a regex dep).
fn strip_env_prefix(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("tv-") {
        let run = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .count();
        if run > 0
            && let Some(tail) = rest[run..].strip_prefix('-')
        {
            return tail;
        }
    }
    name
}

/// Map an alarm name to plain English; humanize unknown names (fail-open).
/// Legacy parity: `_alarm_phrase`.
pub fn alarm_phrase(alarm_name: &str) -> String {
    let key = strip_env_prefix(alarm_name.trim());
    if let Some((_, phrase)) = ALARM_PHRASES.iter().find(|(k, _)| *k == key) {
        return (*phrase).to_string();
    }
    let spaced = key.replace(['-', '_'], " ");
    let words = spaced.trim();
    if words.is_empty() {
        return "A cloud alarm changed state".to_string();
    }
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "A cloud alarm changed state".to_string(),
    }
}

/// Format one CloudWatch alarm object into the house-style Telegram text.
///
/// `{emoji} {plain-English line}` + newline + `{IST 12-hour} IST`.
/// The raw NewStateReason NEVER enters this string. Legacy parity:
/// `_house_line`.
pub fn house_line(alarm: &Value) -> String {
    let name = value_str_or(alarm.get("AlarmName"), "unknown-alarm");
    let state = value_str_or(alarm.get("NewStateValue"), "ALARM").to_uppercase();
    let phrase = alarm_phrase(&name);
    let when = value_str_or(alarm.get("StateChangeTime"), "");
    let ist_time = ist_12h(&when);
    if state == "OK" {
        return format!("✅ Recovered: {phrase} — {ist_time} IST");
    }
    let emoji = if state.is_empty() {
        "🔔"
    } else {
        severity_emoji(&name, Some(&state))
    };
    format!("{emoji} {phrase}\n{ist_time} IST")
}

/// ONE green line covering one or more recovered alarms.
/// Legacy parity: `_recovered_line`.
pub fn recovered_line(phrases: &[String], ist_time: &str) -> String {
    format!("✅ Recovered: {} — {ist_time} IST", phrases.join("; "))
}

/// Evict the oldest entries by recorded timestamp (`entry.1`) so the
/// warm-container `LAST_SENT` cache stays bounded at `max_entries`.
pub fn prune_alert_cache(cache: &mut AlertCache, max_entries: usize) {
    if cache.len() <= max_entries {
        return;
    }
    let overflow = cache.len() - max_entries;
    let mut by_age: Vec<(String, f64)> = cache
        .iter()
        .map(|(k, (_, ts, _))| (k.clone(), *ts))
        .collect();
    // Sort oldest first with deterministic key tie-break; NaN sorts first so
    // corrupted timestamps are evicted ahead of valid ones.
    by_age.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    for (key, _) in by_age.into_iter().take(overflow) {
        cache.remove(&key);
    }
}

/// Split an oversized Telegram message into chunks each `<= max_chars` Unicode
/// scalar characters (strictly under Telegram's 4096-char HTTP 400 cap),
/// preferring clean `\n` line boundaries, then `"; "` phrase boundaries, then
/// space boundaries, before hard-splitting on a char boundary.
pub fn chunk_telegram_message(text: &str, max_chars: usize) -> Vec<String> {
    let cap = max_chars.max(1);
    if text.chars().count() <= cap {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.chars().count() <= cap {
            chunks.push(rest.to_string());
            break;
        }
        let hard_byte = rest
            .char_indices()
            .nth(cap)
            .map_or(rest.len(), |(idx, _)| idx);
        let window = &rest[..hard_byte];
        let (split_at, skip_len) = if let Some(nl) = window.rfind('\n') {
            if nl > 0 {
                (nl, 1)
            } else {
                rest = &rest[1..];
                continue;
            }
        } else if let Some(semi) = window.rfind("; ") {
            if semi > 0 { (semi, 2) } else { (hard_byte, 0) }
        } else if let Some(sp) = window.rfind(' ') {
            if sp > 0 { (sp, 1) } else { (hard_byte, 0) }
        } else {
            (hard_byte, 0)
        };
        let piece = rest[..split_at].trim_end();
        if !piece.is_empty() {
            chunks.push(piece.to_string());
        }
        let next = &rest[split_at + skip_len..];
        rest = if skip_len > 0 {
            next.trim_start_matches('\n')
        } else {
            next
        };
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// Pack lone-OK recovery phrases into complete `"✅ Recovered: ... — {ist_time} IST"`
/// messages each `<= max_chars` (unless a single phrase itself exceeds `max_chars`,
/// in which case `chunk_telegram_message` splits it afterward). Each batch keeps
/// ONLY the alarm names it actually carries so per-2xx cache commits stay exact.
fn pack_recovered_batches(
    entries: &[(String, String)],
    ist_time: &str,
    max_chars: usize,
) -> Vec<(String, Vec<String>)> {
    if entries.is_empty() {
        return Vec::new();
    }
    let cap = max_chars.max(1);
    let overhead = "✅ Recovered: ".chars().count()
        + " — ".chars().count()
        + ist_time.chars().count()
        + " IST".chars().count();
    let mut batches: Vec<(String, Vec<String>)> = Vec::new();
    let mut cur_phrases: Vec<String> = Vec::new();
    let mut cur_names: Vec<String> = Vec::new();
    let mut cur_phrases_chars: usize = 0;
    for (name, phrase) in entries {
        let p_len = phrase.chars().count();
        let sep = if cur_phrases.is_empty() { 0 } else { 2 }; // "; "
        let next_total = overhead
            .saturating_add(cur_phrases_chars)
            .saturating_add(sep)
            .saturating_add(p_len);
        if !cur_phrases.is_empty() && next_total > cap {
            batches.push((
                recovered_line(&cur_phrases, ist_time),
                std::mem::take(&mut cur_names),
            ));
            cur_phrases.clear();
            cur_phrases_chars = 0;
        }
        if !cur_phrases.is_empty() {
            cur_phrases_chars = cur_phrases_chars.saturating_add(2);
        }
        cur_phrases_chars = cur_phrases_chars.saturating_add(p_len);
        cur_phrases.push(phrase.clone());
        cur_names.push(name.clone());
    }
    if !cur_phrases.is_empty() {
        batches.push((recovered_line(&cur_phrases, ist_time), cur_names));
    }
    batches
}

/// Return the CloudWatch alarm object if `message` is an alarm JSON
/// string, else None. Legacy parity: `_parse_alarm`.
pub fn parse_alarm(message: &Value) -> Option<Value> {
    let Value::String(s) = message else {
        return None;
    };
    let parsed: Value = serde_json::from_str(s).ok()?;
    if parsed.is_object() && parsed.get("AlarmName").is_some() {
        return Some(parsed);
    }
    None
}

/// Character cap on the plain-SNS fallback body (Telegram's hard message
/// limit is 4096 chars; cap + marker stays well under it). The legacy runtime had no
/// cap — the fallback arm is already a divergence-documented fail-safe
/// (module ledger), and ordinary deploy/operator publishes are far
/// shorter, so byte-parity for them is unaffected.
pub const PLAIN_FALLBACK_BODY_MAX_CHARS: usize = 3500;

/// Blank the VALUE of every unescaped `"NewStateReason"` JSON field in
/// `text` (MED-1 fix): the plain-SNS fallback can receive a VALID alarm
/// JSON that serde_json refused on its 128-level recursion limit, and the
/// house contract is that `NewStateReason` forensic text NEVER reaches
/// the Telegram body — on ANY input, parse-failure fallbacks included.
///
/// Hand scanner, escape-aware: a string value is scanned with `\`
/// consuming the next byte, so `\"` inside the value never terminates
/// the redaction early. A non-string or unterminated value (never
/// emitted by real CloudWatch — crafted input only) is redacted to the
/// end of the text, fail-safe. Ordinary non-JSON messages contain no
/// `"NewStateReason"` key, so this is a byte-exact no-op for them
/// (legacy plain-fallback parity preserved; oracle-verified).
pub fn redact_new_state_reason(text: &str) -> String {
    const KEY: &str = "\"NewStateReason\"";
    if !text.contains(KEY) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(KEY) {
        let after_key = pos + KEY.len();
        out.push_str(&rest[..after_key]);
        rest = &rest[after_key..];
        let b = rest.as_bytes();
        let mut j = 0usize;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < b.len() && b[j] == b':' {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            out.push_str(&rest[..j]);
            if j < b.len() && b[j] == b'"' {
                // JSON string value — blank its content, honoring escapes.
                let mut k = j + 1;
                let mut closed = false;
                while k < b.len() {
                    match b[k] {
                        b'\\' => k += 2, // escape consumes the next byte
                        b'"' => {
                            closed = true;
                            break;
                        }
                        _ => k += 1,
                    }
                }
                out.push_str("\"[redacted]");
                if closed {
                    out.push('"');
                    rest = &rest[k + 1..];
                } else {
                    // Unterminated string — redact to the end, fail-safe.
                    rest = "";
                }
            } else {
                // Non-string value (crafted input only): redact to the
                // end rather than attempt balanced-JSON skipping.
                out.push_str("[redacted]");
                rest = "";
            }
        }
        // No colon after the key: a bare occurrence (e.g. the literal
        // key name as a string VALUE) — nothing to redact; the loop
        // continues scanning the remainder.
    }
    out.push_str(rest);
    out
}

/// Cap the fallback body at [`PLAIN_FALLBACK_BODY_MAX_CHARS`] chars
/// (char-boundary safe). Ordinary publishes never reach the cap.
fn cap_fallback_body(body: String) -> String {
    match body.char_indices().nth(PLAIN_FALLBACK_BODY_MAX_CHARS) {
        None => body,
        Some((cut, _)) => format!("{}…[truncated]", &body[..cut]),
    }
}

/// Format a non-CloudWatch SNS publish (e.g., from the deploy-aws
/// workflow). Legacy parity: `_format_plain_sns` — byte-identical for
/// ordinary messages; diverges ONLY when the text carries a
/// `"NewStateReason"` field (redacted) or exceeds the fallback cap
/// (truncated) — both fail-safe, module-ledger documented.
pub fn format_plain_sns(subject: Option<&Value>, message: &Value) -> String {
    let subject_s: Option<String> = match subject {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    };
    let emoji = severity_emoji(subject_s.as_deref().unwrap_or(""), None);
    let raw_body = match message {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let body = cap_fallback_body(redact_new_state_reason(&raw_body));
    match subject_s {
        Some(s) => {
            let s = redact_new_state_reason(&s);
            format!("{emoji} {s}\n{body}")
        }
        None => format!("{emoji} {body}"),
    }
}

/// True when an OK for `name` repeats a recent OK (warm-container dedupe).
///
/// ONLY ever called for OK-state records — ALARM records are never
/// routed through this cache (never-drop law). Legacy parity:
/// `_should_suppress_ok`.
pub fn should_suppress_ok(name: &str, now_epoch: f64, cache: &AlertCache) -> bool {
    let Some((last_state, last_epoch, _)) = cache.get(name) else {
        return false;
    };
    last_state == "OK" && (now_epoch - last_epoch) < OK_REPEAT_SUPPRESS_SECS
}

/// How many consecutive ALARM pages the current episode has produced for
/// `name`, counting the one about to be sent. `1` means "first page of a new
/// episode" — render it in full.
///
/// The match arm is the whole safety property of this feature, so read it
/// literally: the cache is keyed by the EXACT alarm name, and the arm fires
/// only when THAT key's cached state is also `ALARM` and the previous page for
/// THAT key landed inside the window. A different alarm has a different key and
/// therefore always returns 1 — it can never be folded into a neighbour's
/// streak, which matters because several alarms in this account are the ONLY
/// signal their condition will ever produce.
///
/// Never returns 0 and never suppresses: the caller sends on every value.
pub fn alarm_repeat_streak(name: &str, now_epoch: f64, cache: &AlertCache) -> u32 {
    match cache.get(name) {
        Some((last_state, last_epoch, streak))
            if last_state == "ALARM" && (now_epoch - last_epoch) < ALARM_REPEAT_COALESCE_SECS =>
        {
            streak.saturating_add(1)
        }
        _ => 1,
    }
}

/// Alarms one name of which covers several different errors: the coded-error
/// families and the loss groups. A repeat page of one of these may be a new
/// and different error, so it is never shortened to "Still down".
///
/// 2026-12-24: the families were folded together on 14 December and send no
/// recovery message, so a feed error at 10:08 arrived as the silent-stock
/// error of 10:00 "still down". A new family belongs in this list, and so does
/// a coded error with its own alarm: it logs once, so a second page is new.
const MANY_CAUSE_ALARMS: [&str; 15] = [
    "errcode-recoverable",
    "errcode-data-loss",
    "errcode-proc-01",
    "errcode-spill-deferral",
    "errcode-live-feed",
    "errcode-clock-skew-01",
    "errcode-dhan-feed-time-01",
    "errcode-boot-auth-oms",
    "errcode-universe-xverify",
    "market-data-refused",
    "subscription-coverage-lost",
    "audit-rows-lost",
    "durability-sync-failing",
    "order-path-dropped",
    "safety-bound-or-monitor-blind",
];

/// True when `alarm_name` covers several different errors.
fn covers_many_causes(alarm_name: &str) -> bool {
    MANY_CAUSE_ALARMS.contains(&strip_env_prefix(alarm_name.trim()))
}

/// A repeat page of a [`MANY_CAUSE_ALARMS`] alarm: the full page plus one line
/// saying that this is another error, not the earlier one going on.
fn another_error_page(alarm: &Value, streak: u32) -> String {
    let window_mins = (ALARM_REPEAT_COALESCE_SECS / 60.0).round() as u64;
    format!(
        "{}\nAnother error of this kind fired ({} page in {window_mins} min) — it may be a different one",
        house_line(alarm),
        ordinal(streak)
    )
}

/// English ordinal for a page number — "2nd", "3rd", "4th", "11th", "21st".
/// Plain English is a Telegram commandment; "page #4" reads like a machine.
fn ordinal(n: u32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// The SHORT render for a repeat ALARM inside the coalescing window.
///
/// One line, emoji first (commandment 5), the same plain-English phrase the
/// full page used, and an explicit count so the operator can see at a glance
/// that this is an ongoing episode rather than a new emergency. The alarm is
/// still DELIVERED — only its length changes.
pub fn repeat_alarm_line(alarm: &Value, streak: u32) -> String {
    let name = value_str_or(alarm.get("AlarmName"), "unknown-alarm");
    let state = value_str_or(alarm.get("NewStateValue"), "ALARM").to_uppercase();
    let phrase = alarm_phrase(&name);
    let ist_time = ist_12h(&value_str_or(alarm.get("StateChangeTime"), ""));
    let emoji = severity_emoji(&name, Some(&state));
    let window_mins = (ALARM_REPEAT_COALESCE_SECS / 60.0).round() as u64;
    format!(
        "{emoji} Still down: {phrase} ({} page in {window_mins} min) — {ist_time} IST",
        ordinal(streak)
    )
}

/// Fold one SNS batch into the final list of Telegram texts.
///
/// Rules (judge final contract, Module 5) — legacy parity: `_fold_records`:
/// - ALARM records stay INDIVIDUAL house lines — never digested,
///   never suppressed (a later ALARM for the same alarm supersedes an
///   earlier one in the same batch: still exactly one 🆘 delivered).
/// - An ALARM followed by OK for the same alarm inside this batch
///   folds to ONLY the recovered line. An OK followed by a re-ALARM
///   keeps the ALARM — the final state per alarm decides, so a 🆘
///   can never be dropped by an older ✅.
/// - All lone-OK records fold into ONE recovered line.
/// - Repeat OK within OK_REPEAT_SUPPRESS_SECS of a sent OK for the
///   same alarm is suppressed (warm cache); ALARM is never consulted.
/// - A malformed record folds to a safe generic line — never a crash,
///   never raw JSON.
pub fn fold_records(records: &[Value], now_epoch: f64, cache: &mut AlertCache) -> Vec<String> {
    fold_for_delivery(records, now_epoch, cache)
        .into_iter()
        .map(|delivery| delivery.text)
        .collect()
}

#[derive(Clone)]
enum OperatorNotice {
    Portal,
    MorningNotice { sns_message_id: Option<String> },
}

type CacheUpdate = (String, (String, f64, u32));

#[derive(Clone)]
struct Delivery {
    text: String,
    operator_notice: Option<OperatorNotice>,
    button_requested: bool,
    group_id: usize,
    cache_updates: Vec<CacheUpdate>,
}

impl Delivery {
    fn prepare(&self, chat_id: &str, configured_url: Option<&str>) -> (String, bool) {
        let markup = if self.button_requested {
            operator_button(chat_id, configured_url)
        } else {
            None
        };
        (
            telegram_body(chat_id, &self.text, markup.as_deref()),
            markup.is_some(),
        )
    }

    async fn post(
        self,
        client: &reqwest::Client,
        url: &str,
        chat_id: &str,
        configured_url: Option<&str>,
    ) -> Result<(u16, String), String> {
        let (request, button_attached) = self.prepare(chat_id, configured_url);
        let reply = post_telegram_body(client, url, request).await;
        if let Some(OperatorNotice::MorningNotice { sns_message_id }) = &self.operator_notice {
            record_morning_relay_result(sns_message_id.as_deref(), button_attached, &reply);
        }
        let (status, mut response) = reply?;
        if self.operator_notice.is_some() && status >= 400 {
            // An error body can echo private request data into the batch's failure log.
            response = "operator notice response body omitted".to_string();
        }
        Ok((status, response))
    }
}

fn push_chunked_delivery(
    out: &mut Vec<Delivery>,
    next_group_id: &mut usize,
    text: String,
    operator_notice: Option<OperatorNotice>,
    button_requested: bool,
    cache_updates: Vec<CacheUpdate>,
) {
    let group_id = *next_group_id;
    *next_group_id = next_group_id.saturating_add(1);
    let chunks = chunk_telegram_message(&text, TELEGRAM_MAX_MESSAGE_CHARS);
    let last_idx = chunks.len().saturating_sub(1);
    let mut notice = operator_notice;
    let mut updates = Some(cache_updates);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let is_last = idx == last_idx;
        out.push(Delivery {
            text: chunk,
            operator_notice: if is_last { notice.take() } else { None },
            button_requested: is_last && button_requested,
            group_id,
            cache_updates: if is_last {
                updates.take().unwrap_or_default()
            } else {
                Vec::new()
            },
        });
    }
}

fn commit_confirmed_deliveries(deliveries: &[Delivery], outcomes: &[bool], cache: &mut AlertCache) {
    let mut group_ok: HashMap<usize, bool> = HashMap::new();
    for (delivery, &ok) in deliveries.iter().zip(outcomes.iter()) {
        group_ok
            .entry(delivery.group_id)
            .and_modify(|all_ok| *all_ok = *all_ok && ok)
            .or_insert(ok);
    }
    for delivery in deliveries {
        if group_ok.get(&delivery.group_id).copied().unwrap_or(false) {
            for (name, entry) in &delivery.cache_updates {
                cache.insert(name.clone(), entry.clone());
            }
        }
    }
    prune_alert_cache(cache, MAX_LAST_SENT_ENTRIES);
}

fn record_morning_relay_result(
    sns_message_id: Option<&str>,
    button_attached: bool,
    reply: &Result<(u16, String), String>,
) {
    let relay_outcome = match reply {
        Err(_) => "transport_error",
        Ok(_) if !button_attached => "private_button_omitted",
        Ok(_) if sns_message_id.is_none() => "sns_message_id_unavailable",
        Ok((status, body)) if !telegram_accepted_message(*status, body) => {
            "bot_response_unconfirmed"
        }
        Ok(_) => {
            info!(
                sns_message_id,
                relay_outcome = "telegram_accepted",
                "Telegram accepted the private morning start notice"
            );
            return;
        }
    };
    let http_status = reply.as_ref().ok().map(|(status, _)| *status);
    warn!(
        sns_message_id,
        relay_outcome,
        button_attached,
        http_status,
        "Private morning start notice receipt incomplete"
    );
}

fn telegram_accepted_message(status: u16, response: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct SentMessage {
        message_id: i64,
    }
    #[derive(serde::Deserialize)]
    struct SendMessageResponse {
        ok: bool,
        result: SentMessage,
    }
    (200..300).contains(&status)
        && serde_json::from_str::<SendMessageResponse>(response)
            .is_ok_and(|reply| reply.ok && reply.result.message_id > 0)
}

fn fold_for_delivery_staged(
    records: &[Value],
    now_epoch: f64,
    cache_snapshot: &AlertCache,
) -> Vec<Delivery> {
    let now = now_epoch;
    let mut plain_specs: Vec<(String, Option<OperatorNotice>, bool)> = Vec::new();
    // Per alarm name (first-appearance order): the LAST record wins,
    // remembering whether an ALARM was seen anywhere in the batch.
    let mut name_order: Vec<String> = Vec::new();
    let mut last_by_name: HashMap<String, Value> = HashMap::new();
    let mut saw_alarm: HashMap<String, bool> = HashMap::new();

    let empty_message = Value::String(String::new());
    for record in records {
        // Legacy parity: a truthy non-dict record / Sns value raised
        // AttributeError → caught → generic safe line (fail-open).
        let sns_obj = match record {
            Value::Null => None,
            Value::Object(map) => match map.get("Sns") {
                None | Some(Value::Null) => None,
                Some(Value::Object(sns)) => Some(sns),
                Some(_) => {
                    warn!("Malformed SNS record — sending safe generic line");
                    plain_specs.push((GENERIC_SAFE_LINE.to_string(), None, false));
                    continue;
                }
            },
            _ => {
                warn!("Malformed SNS record — sending safe generic line");
                plain_specs.push((GENERIC_SAFE_LINE.to_string(), None, false));
                continue;
            }
        };
        let message = sns_obj
            .and_then(|s| s.get("Message"))
            .unwrap_or(&empty_message);
        if let Some(alarm) = parse_alarm(message) {
            // Forensics stay in CloudWatch Logs — NEVER in Telegram text.
            let forensics_reason = alarm.get("NewStateReason");
            info!(
                name = ?alarm.get("AlarmName"),
                state = ?alarm.get("NewStateValue"),
                reason = ?forensics_reason,
                "alarm-forensics"
            );
            let name = value_str_or(alarm.get("AlarmName"), "unknown-alarm");
            let state = value_str_or(alarm.get("NewStateValue"), "ALARM").to_uppercase();
            if !last_by_name.contains_key(&name) {
                name_order.push(name.clone());
            }
            let seen = saw_alarm.get(&name).copied().unwrap_or(false);
            saw_alarm.insert(name.clone(), seen || state == "ALARM");
            last_by_name.insert(name, alarm);
        } else {
            let subject = sns_obj.and_then(|s| s.get("Subject"));
            // The subject identifies sensitive notices, including a notice sent without
            // a marker. Only an explicit, valid marker may request an operator button.
            let operator_notice = match subject.and_then(Value::as_str) {
                Some(START_NOTICE_SUBJECT) => Some(OperatorNotice::MorningNotice {
                    sns_message_id: crate::logging::sns_message_id(
                        sns_obj.and_then(|sns| sns.get("MessageId")?.as_str()),
                    )
                    .map(str::to_owned),
                }),
                Some("Operator portal ready" | "Operator console key replaced") => {
                    Some(OperatorNotice::Portal)
                }
                _ => None,
            };
            let marker = sns_obj
                .and_then(|s| s.get("MessageAttributes"))
                .and_then(|attrs| attrs.get(PORTAL_MARKER));
            let button_requested = operator_notice.is_some()
                && marker.is_some_and(|attr| {
                    attr["Type"] == "String" && attr["Value"] == PORTAL_MARKER_VALUE
                });
            plain_specs.push((
                format_plain_sns(subject, message),
                operator_notice,
                button_requested,
            ));
        }
    }

    let mut out: Vec<Delivery> = Vec::new();
    let mut next_group_id: usize = 0;
    let mut lone_ok_entries: Vec<(String, String)> = Vec::new();
    let mut lone_ok_ist: Option<String> = None;

    // (the legacy runtime wrapped this loop in a per-record fail-open `except` —
    //  the Rust render chain has no panicking path; ledger.)
    for name in &name_order {
        let Some(alarm) = last_by_name.get(name) else {
            continue;
        };
        let final_state = value_str_or(alarm.get("NewStateValue"), "ALARM").to_uppercase();

        if final_state == "OK" && saw_alarm.get(name).copied().unwrap_or(false) {
            // ALARM→OK inside one batch: ONLY the recovered line.
            push_chunked_delivery(
                &mut out,
                &mut next_group_id,
                house_line(alarm),
                None,
                false,
                vec![(name.clone(), ("OK".to_string(), now, 0))],
            );
            continue;
        }

        if final_state == "OK" {
            // Lone OK flip — warm-cache dedupe, then pack into <= 3800-char lines.
            if should_suppress_ok(name, now, cache_snapshot) {
                info!("ok-repeat-suppressed name={name}");
                continue;
            }
            lone_ok_entries.push((name.clone(), alarm_phrase(name)));
            let when = value_str_or(alarm.get("StateChangeTime"), "");
            lone_ok_ist = Some(ist_12h(&when));
            continue;
        }

        // ALARM / INSUFFICIENT_DATA final state — individual house line,
        // NEVER suppressed, NEVER folded away by an earlier OK.
        //
        // COALESCING (2026-09-01): a repeat ALARM for the SAME name in the
        // SAME state, inside ALARM_REPEAT_COALESCE_SECS, is still SENT but
        // rendered as one short "still down" line carrying its page number.
        // The streak is scoped to ALARM only — an INSUFFICIENT_DATA render is
        // a different state and always starts a fresh, full page, so a
        // flapping-to-unknown alarm can never quietly ride an ALARM streak.
        let streak = if final_state == "ALARM" {
            alarm_repeat_streak(name, now, cache_snapshot)
        } else {
            1
        };
        let rendered = if streak > 1 && covers_many_causes(name) {
            another_error_page(alarm, streak)
        } else if streak > 1 {
            info!("alarm-repeat-coalesced name={name} page={streak}");
            repeat_alarm_line(alarm, streak)
        } else {
            house_line(alarm)
        };
        push_chunked_delivery(
            &mut out,
            &mut next_group_id,
            rendered,
            None,
            false,
            vec![(name.clone(), (final_state, now, streak))],
        );
    }

    if !lone_ok_entries.is_empty() {
        let ist_time = lone_ok_ist.unwrap_or_else(|| ist_12h(""));
        for (batch_text, batch_names) in
            pack_recovered_batches(&lone_ok_entries, &ist_time, TELEGRAM_MAX_MESSAGE_CHARS)
        {
            let updates: Vec<CacheUpdate> = batch_names
                .into_iter()
                .map(|alarm_name| (alarm_name, ("OK".to_string(), now, 0)))
                .collect();
            push_chunked_delivery(
                &mut out,
                &mut next_group_id,
                batch_text,
                None,
                false,
                updates,
            );
        }
    }

    for (text, operator_notice, button_requested) in plain_specs {
        push_chunked_delivery(
            &mut out,
            &mut next_group_id,
            text,
            operator_notice,
            button_requested,
            Vec::new(),
        );
    }

    out
}

fn fold_for_delivery(records: &[Value], now_epoch: f64, cache: &mut AlertCache) -> Vec<Delivery> {
    let deliveries = fold_for_delivery_staged(records, now_epoch, cache);
    let all_ok = vec![true; deliveries.len()];
    commit_confirmed_deliveries(&deliveries, &all_ok, cache);
    deliveries
}

/// The exact Telegram sendMessage form pairs. Plain-text mode is
/// load-bearing: there is NO markup-parsing field in this payload, so an
/// alarm name containing '*', '`' or '[' can never cause a silent
/// Markdown-parse 400 drop (the `test_post_payload_has_no_parse_mode`
/// ratchet asserts over these keys — the Rust analog of the legacy runtime's
/// `inspect.getsource` scan).
pub fn telegram_form_pairs(chat_id: &str, text: &str) -> [(&'static str, String); 3] {
    [
        ("chat_id", chat_id.to_string()),
        ("text", text.to_string()),
        ("disable_web_page_preview", "true".to_string()),
    ]
}

pub(crate) const PORTAL_MARKER: &str = "TickvaultEntry";
pub(crate) const PORTAL_MARKER_VALUE: &str = "operator-portal";
pub(crate) const START_NOTICE_SUBJECT: &str = "Instance start triggered";

pub(crate) fn portal_web_app_url(configured_url: Option<&str>) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(configured_url?).ok()?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
}

/// Telegram permits inline Web Apps in a private user/bot chat over HTTPS.
fn operator_button(chat_id: &str, configured_url: Option<&str>) -> Option<String> {
    if !chat_id.bytes().all(|c| c.is_ascii_digit()) || chat_id.parse::<i64>().ok()? <= 0 {
        return None;
    }
    let url = portal_web_app_url(configured_url)?;
    Some(
        json!({"inline_keyboard": [[{"text":"Open Tickvault","web_app":{"url":url.as_str()}}]]})
            .to_string(),
    )
}

fn telegram_body(chat_id: &str, text: &str, reply_markup: Option<&str>) -> String {
    let mut fields = telegram_form_pairs(chat_id, text).to_vec();
    if let Some(markup) = reply_markup {
        fields.push(("reply_markup", markup.to_owned()));
    }
    form_urlencode(&fields)
}

/// application/x-www-form-urlencoded encoding — legacy parity:
/// `urllib.parse.urlencode` (quote_plus: space → '+', unreserved
/// `A-Za-z0-9_.-~` pass through, everything else %XX per UTF-8 byte).
pub fn form_urlencode(pairs: &[(&str, String)]) -> String {
    fn encode_into(out: &mut String, s: &str) {
        for byte in s.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                    out.push(byte as char);
                }
                b' ' => out.push('+'),
                _ => {
                    out.push('%');
                    out.push_str(&format!("{byte:02X}"));
                }
            }
        }
    }
    let mut out = String::new();
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        encode_into(&mut out, key);
        out.push('=');
        encode_into(&mut out, value);
    }
    out
}

/// Deliver the encoded message, including any private-chat button.
async fn post_telegram_body(
    client: &reqwest::Client,
    url: &str,
    body: String,
) -> Result<(u16, String), String> {
    const TELEGRAM_MAX_RESPONSE_BYTES: usize = 64 * 1024;
    // The Bot API URL contains the token. Strip it from send and body errors
    // before either can reach the batch result or Lambda logs.
    let redact_url = |err: reqwest::Error| {
        crate::dhan_token_minter::sanitize_error_text(&err.without_url().to_string())
    };
    let mut resp = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(redact_url)?;
    let status = resp.status().as_u16();
    // Wave-27: cap response reads at 64 KiB on this 128 MiB Lambda so a
    // hostile/corrupt upstream cannot OOM the worker.
    let mut raw = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(redact_url)? {
        let remaining = TELEGRAM_MAX_RESPONSE_BYTES.saturating_sub(raw.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        raw.extend_from_slice(&chunk[..take]);
        if raw.len() >= TELEGRAM_MAX_RESPONSE_BYTES {
            break;
        }
    }
    let body_text = String::from_utf8_lossy(&raw).into_owned();
    Ok((status, body_text))
}

async fn send_texts_with_outcomes_by_deadline<T: Clone, F, Fut>(
    texts: &[T],
    records_len: usize,
    send_deadline: Option<tokio::time::Instant>,
    mut post: F,
) -> (Value, Vec<bool>)
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
{
    let mut sent: u64 = 0;
    let mut failures: Vec<String> = Vec::new();
    let mut outcomes: Vec<bool> = Vec::with_capacity(texts.len());
    for (idx, text) in texts.iter().enumerate() {
        if let Some(deadline) = send_deadline
            && deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero()
        {
            let msg = "invocation send deadline exhausted before Telegram POST".to_string();
            error!(
                code = "LAMBDA-NOTIFY-01",
                error = %msg,
                remaining = texts.len().saturating_sub(idx),
                "Skipping remaining Telegram deliveries after invocation send deadline"
            );
            for _ in idx..texts.len() {
                failures.push(msg.clone());
                outcomes.push(false);
            }
            break;
        }
        let reply = match send_deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, post(text.clone())).await {
                    Ok(res) => res,
                    Err(_) => {
                        Err("invocation send deadline exhausted during Telegram POST".to_string())
                    }
                }
            }
            None => post(text.clone()).await,
        };
        match reply {
            Ok((status, body)) => {
                if !(200..300).contains(&status) {
                    let safe_body = crate::dhan_token_minter::sanitize_error_text(&body);
                    let head: String = safe_body.chars().take(200).collect();
                    failures.push(format!("http {status}: {head}"));
                    error!(code = "LAMBDA-NOTIFY-01", status, body = %head, "Telegram POST returned an error status");
                    outcomes.push(false);
                } else {
                    sent += 1;
                    outcomes.push(true);
                }
            }
            Err(err) => {
                let safe_err = crate::dhan_token_minter::sanitize_error_text(&err);
                failures.push(safe_err.clone());
                error!(code = "LAMBDA-NOTIFY-01", error = %safe_err, "Failed to relay one message to Telegram");
                outcomes.push(false);
            }
        }
        // Cheap rate-limit cushion. Telegram allows ~30 msg/sec per bot;
        // if 5+ alarms fire in the same SNS batch we don't want to flirt
        // with their throttle. Legacy parity: `time.sleep(0.05)`, skipped
        // after the final message and clamped to any remaining send deadline.
        if idx + 1 < texts.len() {
            const INTER_MESSAGE_THROTTLE_MS: u64 = 50;
            let cushion = Duration::from_millis(INTER_MESSAGE_THROTTLE_MS);
            let sleep_for = match send_deadline {
                Some(deadline) => {
                    cushion.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
                }
                None => cushion,
            };
            if !sleep_for.is_zero() {
                tokio::time::sleep(sleep_for).await; // APPROVED: legacy-parity throttle cushion (time.sleep(0.05)) — cold Lambda path, not the tick hot path
            }
        }
    }
    (
        json!({"sent": sent, "failures": failures, "records": records_len}),
        outcomes,
    )
}

async fn send_texts_with_outcomes<T: Clone, F, Fut>(
    texts: &[T],
    records_len: usize,
    post: F,
) -> (Value, Vec<bool>)
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
{
    send_texts_with_outcomes_by_deadline(texts, records_len, None, post).await
}

/// Send every folded text into the Telegram POST — the single delivery
/// choke point (no filtering between the fold and the POST). Legacy
/// parity: the `for text in texts:` loop of `lambda_handler`. `post` is
/// the injected transport so tests exercise the full never-drop boundary
/// without HTTP (the Rust analog of the legacy runtime's `mock.patch`).
pub async fn send_texts<T: Clone, F, Fut>(texts: &[T], records_len: usize, post: F) -> Value
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
{
    send_texts_with_outcomes(texts, records_len, post).await.0
}

/// True when the batch had messages to send and NOT ONE reached Telegram.
///
/// Operator sweep row 24 (2026-09-08): `handle` returned `Ok` on this shape,
/// so a dead bot token, a revoked chat, or a Telegram outage produced ZERO
/// Lambda errors — the `*-errors` alarm on this function stayed green while
/// every page in the account was being dropped on the floor. A partial
/// failure stays `Ok` (SNS would otherwise redeliver the whole batch and
/// re-page the ones that landed); a TOTAL failure is the one shape where a
/// redelivery costs nothing and an error is the only signal that survives,
/// because the alarm's own Telegram leg is the thing that is broken and its
/// email fan-out is not.
#[must_use]
pub fn nothing_was_delivered(result: &Value) -> bool {
    let sent = result.get("sent").and_then(Value::as_u64).unwrap_or(0);
    let failures = result
        .get("failures")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    sent == 0 && failures > 0
}

/// Fold + send composed — the testable end-to-end delivery seam the
/// LambdaHandlerDelivery tests drive (the legacy runtime patched `lambda_handler`'s
/// collaborators; the Rust seam injects the cache + transport instead).
///
/// Wave-33 H6: stages against `cache` read-only and commits ONLY entries whose
/// delivery (and every chunk of it) returned HTTP 2xx, then prunes to
/// `MAX_LAST_SENT_ENTRIES`.
pub async fn deliver<F, Fut>(
    records: &[Value],
    now_epoch: f64,
    cache: &mut AlertCache,
    mut post: F,
) -> Value
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
{
    let deliveries = fold_for_delivery_staged(records, now_epoch, cache);
    let (result, outcomes) =
        send_texts_with_outcomes(&deliveries, records.len(), |delivery| post(delivery.text)).await;
    commit_confirmed_deliveries(&deliveries, &outcomes, cache);
    result
}

static HTTP_CLIENT: tokio::sync::OnceCell<reqwest::Client> = tokio::sync::OnceCell::const_new();
static SSM_CLIENT: tokio::sync::OnceCell<aws_sdk_ssm::Client> = tokio::sync::OnceCell::const_new();

fn build_telegram_http_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(TELEGRAM_TIMEOUT_SECONDS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| Error::from(err.to_string()))
}

async fn cached_http_client() -> Result<&'static reqwest::Client, Error> {
    HTTP_CLIENT
        .get_or_try_init(|| async { build_telegram_http_client() })
        .await
}

fn validate_ssm_sdk_config(config: &aws_config::SdkConfig) -> Result<(), Error> {
    if config.region().is_none() {
        return Err(Error::from(
            "AWS SDK config missing region — refusing to cache invalid SSM client",
        ));
    }
    if config.credentials_provider().is_none() {
        return Err(Error::from(
            "AWS SDK config missing credentials provider — refusing to cache invalid SSM client",
        ));
    }
    Ok(())
}

async fn cached_ssm_client() -> Result<&'static aws_sdk_ssm::Client, Error> {
    SSM_CLIENT
        .get_or_try_init(|| async {
            let config = crate::clients::sdk_config().await;
            validate_ssm_sdk_config(&config)?;
            Ok(crate::clients::ssm(&config))
        })
        .await
}

async fn fetch_ssm_secret(parameter_name: &str) -> Result<String, Error> {
    let ssm = cached_ssm_client().await?;
    let resp = ssm
        .get_parameter()
        .name(parameter_name)
        .with_decryption(true)
        .send()
        .await?;
    resp.parameter()
        .and_then(|p| p.value())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::from("SSM parameter has no value"))
}

async fn send_with_credential_reread_by_deadline<T, F, Fut, R, RFut>(
    texts: &[T],
    records_len: usize,
    credentials: Credentials,
    send_deadline: Option<tokio::time::Instant>,
    mut post: F,
    reread: R,
) -> (Value, Vec<bool>)
where
    T: Clone,
    F: FnMut(T, Credentials) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Option<Credentials>>,
{
    let (first, mut outcomes) =
        send_texts_with_outcomes_by_deadline(texts, records_len, send_deadline, |text| {
            post(text, credentials.clone())
        })
        .await;
    if !credentials_refused(&first) {
        return (first, outcomes);
    }
    let reread_result = if let Some(deadline) = send_deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return (first, outcomes);
        }
        match tokio::time::timeout(remaining, reread()).await {
            Ok(opt) => opt,
            Err(_) => {
                warn!("Telegram credential reread timed out at invocation send deadline");
                return (first, outcomes);
            }
        }
    } else {
        reread().await
    };
    if let Some(deadline) = send_deadline
        && deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .is_zero()
    {
        return (first, outcomes);
    }
    let Some(fresh) = reread_result.filter(|c| *c != credentials) else {
        return (first, outcomes);
    };
    info!("Telegram refused the saved credentials; sending again with the ones just read");
    let failed: Vec<usize> = (0..texts.len()).filter(|&i| !outcomes[i]).collect();
    let retry: Vec<T> = failed.iter().map(|&i| texts[i].clone()).collect();
    let (second, resent) =
        send_texts_with_outcomes_by_deadline(&retry, records_len, send_deadline, |text| {
            post(text, fresh.clone())
        })
        .await;
    for (&i, ok) in failed.iter().zip(resent) {
        outcomes[i] = ok;
    }
    let sent = outcomes.iter().filter(|ok| **ok).count();
    (
        json!({"sent": sent, "failures": second["failures"], "records": records_len}),
        outcomes,
    )
}

/// SNS-triggered entry point — legacy parity: `lambda_handler`.
///
/// UNPROVEN until deploy: the live SSM + Telegram HTTP legs run only in
/// a real Lambda. Credential errors are propagated (`?`) so SNS marks
/// the delivery failed and retries per its default policy — the legacy
/// re-raise semantics (without retry the alert is lost forever).
pub async fn handle(event: Value) -> Result<Value, Error> {
    let started_at = tokio::time::Instant::now();
    let records: Vec<Value> = event
        .get("Records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if records.is_empty() {
        warn!("No SNS Records in event — skipping");
        return Ok(json!({"sent": 0, "skipped": 1}));
    }

    let credentials = match current_credentials().await {
        Ok(credentials) => credentials,
        Err(err) => {
            error!(
                code = "LAMBDA-NOTIFY-01",
                "Failed to fetch Telegram credentials from SSM"
            );
            return Err(err);
        }
    };

    let client = cached_http_client().await?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    // Wave-33 H6: stage deliveries against a read-only snapshot (never holding
    // LAST_SENT across an await) and commit ONLY per-2xx confirmed deliveries,
    // pruning LAST_SENT to MAX_LAST_SENT_ENTRIES (512). A failed message in a
    // partial or total batch failure is never recorded as sent.
    let deliveries = {
        let mut guard = LAST_SENT.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = guard.get_or_insert_with(HashMap::new);
        fold_for_delivery_staged(&records, now, snapshot)
    };
    // (legacy backstopped a fold crash with one generic line per record;
    //  the Rust fold has no panicking path — ledger.)

    let configured_url = std::env::var("OPERATOR_PORTAL_URL").ok();
    let portal = configured_url.as_deref();
    let retry_deadline = resend::resend_deadline_from(started_at);
    let send_deadline = resend::invocation_send_deadline_from(started_at);
    let (result, outcomes) = send_with_credential_reread_by_deadline(
        &deliveries,
        records.len(),
        credentials,
        Some(send_deadline),
        |delivery, saved| async move {
            let send_url = format!("{TELEGRAM_API_BASE}/bot{}/sendMessage", saved.token);
            let (url, chat_id) = (send_url.as_str(), saved.chat_id.as_str());
            resend::post_until_accepted(retry_deadline, send_deadline, || {
                delivery.clone().post(client, url, chat_id, portal)
            })
            .await
        },
        reread_credentials,
    )
    .await;

    if nothing_was_delivered(&result) {
        error!(
            code = "LAMBDA-NOTIFY-01",
            records = records.len(),
            "not one message of this batch reached Telegram — failing the invocation so the \
             function's Errors alarm can say so through its email leg"
        );
        return Err(Error::from(format!(
            "telegram delivery failed for every message in the batch: {}",
            result["failures"]
        )));
    }

    {
        let mut guard = LAST_SENT.lock().unwrap_or_else(|e| e.into_inner());
        let live_cache = guard.get_or_insert_with(HashMap::new);
        commit_confirmed_deliveries(&deliveries, &outcomes, live_cache);
    }

    Ok(result)
}

mod resend;

/// Send every message; when Telegram refuses the token or the chat id, read
/// both again and send the refused batch's failures once more with the new
/// ones.
///
/// 2026-12-24: a warm container kept the first token it read for its whole
/// life, so after a rotation every page failed until AWS recycled it. Nothing
/// is sent twice: only messages Telegram refused are retried, once, and only
/// when the re-read actually returned something different.
#[cfg(test)]
async fn send_with_credential_reread<T, F, Fut, R, RFut>(
    texts: &[T],
    records_len: usize,
    credentials: Credentials,
    post: F,
    reread: R,
) -> (Value, Vec<bool>)
where
    T: Clone,
    F: FnMut(T, Credentials) -> Fut,
    Fut: Future<Output = Result<(u16, String), String>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Option<Credentials>>,
{
    send_with_credential_reread_by_deadline(texts, records_len, credentials, None, post, reread)
        .await
}

#[cfg(test)]
mod relay_tests;

#[cfg(test)]
mod tests {
    use super::{is_degrade_not_emergency, severity_emoji};

    /// The exact alerts from the operator's 2026-09-08 screenshot.
    ///
    /// Nine of fourteen carried "nothing is lost" in their own body and every
    /// one rendered 🆘. These TWO are the repeat offenders whose bodies are
    /// honest about it; each must now render ⚠️ so the ones that mean
    /// something can be seen. (hot-path-02 and ws-spill-02 were on this list
    /// for one evening and were removed: ws-spill-02 is Critical permanent
    /// loss, and hot-path-02 has a loss arm — a name-level downgrade would
    /// have quietened both.)
    #[test]
    fn a_degrade_that_says_nothing_is_lost_is_not_an_emergency() {
        for alarm in [
            "tv-prod-ticks-spilling",
            "tv-prod-aggregator-refusal-rate-high",
        ] {
            assert_eq!(
                severity_emoji(alarm, Some("ALARM")),
                "⚠️",
                "{alarm} says nothing is lost — it must not wear the emergency emoji"
            );
        }
    }

    /// FAIL LOUD BY DEFAULT. Anything not explicitly named stays 🆘.
    ///
    /// This is the half that keeps the list honest: it must be impossible to
    /// quieten an alarm by forgetting to think about it.
    #[test]
    fn an_alarm_not_on_the_degrade_list_keeps_the_emergency_emoji() {
        for alarm in [
            // Quote 66 (2026-12-14): consolidated permanent-loss and spill-deferral
            // family alarms stay loud 🆘 (never silently downgraded).
            "tv-prod-errcode-data-loss",
            "tv-prod-errcode-spill-deferral",
            // Legacy names retained as fail-loud regression controls.
            "tv-prod-errcode-ws-spill-02",
            "tv-prod-errcode-hot-path-02",
            // The ONE that mattered on 2026-09-08, buried eleventh of fourteen.
            "tv-prod-dhan-contract-universe-failed",
            "tv-prod-dhan-live-lane-down",
            "tv-prod-wal-frames-not-recovered",
            "tv-prod-questdb-wal-suspended",
            "tv-prod-some-alarm-nobody-has-classified-yet",
        ] {
            assert_eq!(
                severity_emoji(alarm, Some("ALARM")),
                "🆘",
                "{alarm} is not a known degrade and must stay loud"
            );
        }
    }

    /// A degrade RECOVERING is still a recovery, and a degrade that is not in
    /// the ALARM state is not being downgraded by accident.
    #[test]
    fn the_degrade_downgrade_applies_only_to_the_alarm_state() {
        assert_eq!(severity_emoji("tv-prod-ticks-spilling", Some("OK")), "✅");
        assert_eq!(
            severity_emoji("tv-prod-ticks-spilling", Some("INSUFFICIENT_DATA")),
            "⚠️"
        );
    }

    /// THE TEST THAT WOULD HAVE CAUGHT THE 2026-09-08 DEAD-ON-ARRIVAL BUG.
    ///
    /// The three tests above all call `severity_emoji(alarm_name, ...)`
    /// directly — and PRODUCTION NEVER CALLS IT THAT WAY. Both CloudWatch
    /// renderers read the alarm name into a local and then passed `""`:
    ///
    /// ```text
    /// let name = value_str_or(alarm.get("AlarmName"), "unknown-alarm");
    /// let emoji = severity_emoji("", Some(&state));   // <- the name dropped
    /// ```
    ///
    /// So `is_degrade_not_emergency("")` was false for every fragment, every
    /// degrade still rendered red, and all 59 tests passed. The classifier was
    /// correct and unreachable.
    ///
    /// That is the same shape as a reader querying a different store than the
    /// writer fills: every behavioural test of the piece passes, and the
    /// system does not do the thing. The only test that catches it is one that
    /// goes through the door production goes through — so these assert on the
    /// RENDERED LINE, never on the classifier.
    #[test]
    fn the_rendered_house_line_downgrades_a_degrade_and_only_a_degrade() {
        let degrade = house_line(&serde_json::json!({
            "AlarmName": "tv-prod-ticks-spilling",
            "NewStateValue": "ALARM",
            "StateChangeTime": "2026-09-08T03:04:00.000+0000",
        }));
        assert!(
            degrade.starts_with('\u{26a0}'),
            "the rendered line for a degrade must open with the warning emoji, got: {degrade}"
        );

        // The one that MATTERED on 2026-09-08, buried eleventh of fourteen.
        let real = house_line(&serde_json::json!({
            "AlarmName": "tv-prod-dhan-contract-universe-failed",
            "NewStateValue": "ALARM",
            "StateChangeTime": "2026-09-08T03:43:00.000+0000",
        }));
        assert!(
            real.starts_with('\u{1f198}'),
            "a real failure must stay loud in the RENDERED line, got: {real}"
        );

        // A degrade recovering is still a recovery.
        let recovered = house_line(&serde_json::json!({
            "AlarmName": "tv-prod-ticks-spilling",
            "NewStateValue": "OK",
            "StateChangeTime": "2026-09-08T04:00:00.000+0000",
        }));
        assert!(
            recovered.starts_with('\u{2705}'),
            "recovery must render as a recovery, got: {recovered}"
        );
    }

    /// The repeat renderer is a SECOND door into the same classifier, and it
    /// carried the identical `severity_emoji("", ...)` defect. Three of the
    /// fourteen alerts on 2026-09-08 were repeats, so this is not a
    /// hypothetical second path — it is a third of the flood.
    #[test]
    fn the_rendered_repeat_line_downgrades_a_degrade_and_only_a_degrade() {
        let degrade = repeat_alarm_line(
            &serde_json::json!({
                "AlarmName": "tv-prod-ticks-spilling",
                "NewStateValue": "ALARM",
                "StateChangeTime": "2026-09-08T03:34:00.000+0000",
            }),
            3,
        );
        assert!(
            degrade.starts_with('\u{26a0}'),
            "a repeated degrade must not re-page as an emergency, got: {degrade}"
        );

        let real = repeat_alarm_line(
            &serde_json::json!({
                "AlarmName": "tv-prod-dhan-live-lane-down",
                "NewStateValue": "ALARM",
                "StateChangeTime": "2026-09-08T03:34:00.000+0000",
            }),
            3,
        );
        assert!(
            real.starts_with('\u{1f198}'),
            "a repeated real failure must stay loud, got: {real}"
        );
    }

    /// Source-level pin on the wiring itself, because the two tests above are
    /// behavioural and a future refactor could reintroduce the empty-subject
    /// call in a THIRD renderer that has no rendered-line test yet.
    ///
    /// The rule is narrow and mechanical: no production call site may pass an
    /// empty string literal as the subject while passing a real state. That is
    /// the exact shape that made the classifier unreachable.
    #[test]
    fn no_renderer_passes_an_empty_subject_with_a_real_state() {
        let src = include_str!("telegram_webhook.rs");
        let production = src
            .split_once("#[cfg(test)]")
            .map_or(src, |(before, _)| before);
        assert!(
            !production.contains("severity_emoji(\"\", Some("),
            "a production renderer passes an empty subject to severity_emoji \
             while passing a real alarm state.\n\
             That drops the alarm NAME, so every degrade classification is \
             dead code and the operator gets the 2026-09-08 flood back: nine \
             notices whose own bodies say nothing is lost, all rendered red."
        );
    }
    /// The classifier matches on the name FRAGMENT, so it works in every
    /// environment without a per-environment list.
    #[test]
    fn is_degrade_not_emergency_matches_across_environments() {
        assert!(is_degrade_not_emergency("tv-prod-ticks-spilling"));
        assert!(is_degrade_not_emergency("tv-dev-ticks-spilling"));
        assert!(is_degrade_not_emergency("TV-PROD-TICKS-SPILLING"));
        assert!(!is_degrade_not_emergency("tv-prod-dhan-live-lane-down"));
    }

    use super::*;

    fn ist_12h_re() -> regex_lite::Re {
        regex_lite::Re
    }

    // Minimal stand-in matcher (no regex dep): `\b\d{1,2}:\d{2} (AM|PM) IST\b`.
    mod regex_lite {
        pub struct Re;
        impl Re {
            pub fn is_match(&self, s: &str) -> bool {
                // Find "H:MM AM IST" / "HH:MM PM IST" anywhere in s.
                for (idx, _) in s.match_indices(" IST") {
                    let head = &s[..idx];
                    if Self::ends_with_clock(head) {
                        return true;
                    }
                }
                false
            }
            pub fn matches_clock_only(s: &str) -> bool {
                // `^\d{1,2}:\d{2} (AM|PM)$`
                Self::ends_with_clock(s)
                    && s.chars().next().is_some_and(|c| c.is_ascii_digit())
                    && {
                        let colon = s.find(':').unwrap_or(0);
                        (1..=2).contains(&colon)
                    }
            }
            fn ends_with_clock(head: &str) -> bool {
                let Some(rest) = head
                    .strip_suffix(" AM")
                    .or_else(|| head.strip_suffix(" PM"))
                else {
                    return false;
                };
                // rest must end with \d{1,2}:\d{2}
                let bytes = rest.as_bytes();
                let n = bytes.len();
                if n < 4 {
                    return false;
                }
                let mm = &bytes[n - 2..];
                if !mm.iter().all(u8::is_ascii_digit) {
                    return false;
                }
                if bytes[n - 3] != b':' {
                    return false;
                }
                let mut i = n - 3;
                let mut digits = 0;
                while i > 0 && digits < 2 && bytes[i - 1].is_ascii_digit() {
                    i -= 1;
                    digits += 1;
                }
                digits >= 1
            }
        }
    }

    fn alarm_record(name: &str, state: &str, when: &str) -> Value {
        json!({
            "Sns": {
                "Subject": format!("{state}: {name}"),
                "Message": json!({
                    "AlarmName": name,
                    "NewStateValue": state,
                    "NewStateReason":
                        "Threshold Crossed: 1 datapoint [1.0] was greater than the threshold (0.0).",
                    "StateChangeTime": when,
                    "Region": "ap-south-1",
                })
                .to_string(),
            }
        })
    }

    fn alarm(name: &str, state: &str) -> Value {
        alarm_record(name, state, "2026-07-07T04:31:12.345+0000")
    }

    // ---- HouseLine (legacy: 6 tests) ----

    #[test]
    fn test_house_line_no_raw_threshold_json() {
        let a = json!({
            "AlarmName": "tv-prod-questdb-wal-suspended",
            "NewStateValue": "ALARM",
            "NewStateReason": "Threshold Crossed: 1 out of the last 1 datapoints \
                 [0.0 (07/07/26 04:26:00)] was less than or equal to the \
                 threshold (0.0) (minimum 1 datapoint for OK -> ALARM transition).",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        });
        let out = house_line(&a);
        assert!(!out.contains("Threshold Crossed"));
        assert!(!out.contains("Reason:"));
        assert!(!out.contains("datapoint"));
        assert!(!out.contains('{'));
        assert!(out.starts_with("🆘 "));
        assert!(out.contains("stopped storing rows while still accepting them"));
        assert!(ist_12h_re().is_match(&out));
    }

    #[test]
    fn test_alarm_state_two_lines_emoji_first() {
        let out = house_line(&json!({
            "AlarmName": "tv-prod-disk-used-high",
            "NewStateValue": "ALARM",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        }));
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "🆘 Server disk is almost full");
        assert_eq!(lines[1], "10:01 AM IST");
    }

    #[test]
    fn test_ok_state_single_recovered_line() {
        let out = house_line(&json!({
            "AlarmName": "tv-prod-disk-used-high",
            "NewStateValue": "OK",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        }));
        assert!(!out.contains('\n'));
        assert!(out.starts_with("✅ Recovered: "));
        assert!(ist_12h_re().is_match(&out));
    }

    #[test]
    fn test_unknown_alarm_name_fallback_still_plain_english() {
        let out = house_line(&json!({
            "AlarmName": "tv-prod-some-brand-new-alarm",
            "NewStateValue": "ALARM",
            "NewStateReason": "Threshold Crossed: blah",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        }));
        assert!(out.starts_with("🆘 Some brand new alarm"));
        assert!(!out.contains("Threshold Crossed"));
        assert!(!out.contains("tv-prod-"));
    }

    #[test]
    fn test_missing_fields_never_crash() {
        let out = house_line(&json!({}));
        assert!(out.starts_with("🆘 "));
        assert!(ist_12h_re().is_match(&out));
    }

    #[test]
    fn test_insufficient_data_is_warning_emoji() {
        let out = house_line(&json!({
            "AlarmName": "tv-prod-spill-dir-free-low",
            "NewStateValue": "INSUFFICIENT_DATA",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        }));
        assert!(out.starts_with("⚠️ "));
    }

    // ---- Ist12Hour (legacy: 5 tests) ----

    #[test]
    fn test_ist_12_hour_timestamp() {
        // 04:31 UTC + 05:30 = 10:01 AM IST
        assert_eq!(ist_12h("2026-07-07T04:31:12.345+0000"), "10:01 AM");
    }

    #[test]
    fn test_pm_and_z_suffix() {
        // 10:00 UTC + 05:30 = 3:30 PM IST
        assert_eq!(ist_12h("2026-07-07T10:00:00Z"), "3:30 PM");
    }

    #[test]
    fn test_midnight_boundary_is_12_am() {
        // 18:30 UTC = 00:00 IST
        assert_eq!(ist_12h("2026-07-07T18:30:00+0000"), "12:00 AM");
    }

    #[test]
    fn test_malformed_input_falls_back_without_crash() {
        let out = ist_12h("not-a-timestamp");
        assert!(tests_clock_only(&out), "got {out:?}");
        let out2 = ist_12h("");
        assert!(tests_clock_only(&out2), "got {out2:?}");
    }

    fn tests_clock_only(s: &str) -> bool {
        regex_lite::Re::matches_clock_only(s)
    }

    #[test]
    fn test_edge_dated_timestamps_fall_back_without_crash() {
        // Legacy regression (2026-07-07 refute round 1): year-0001/9999
        // inputs OverflowError'd on the IST conversion. chrono converts
        // them without overflow (module ledger) — the contract is the
        // clock FORMAT, which must hold either way.
        for raw in ["9999-12-31T23:59:59+00:00", "0001-01-01T00:00:00+05:31"] {
            let out = ist_12h(raw);
            assert!(tests_clock_only(&out), "input {raw:?} gave {out:?}");
        }
    }

    // ---- AlarmPhrase (legacy: 3 tests) ----

    #[test]
    fn test_known_alarm_maps_to_plain_english() {
        assert_eq!(
            alarm_phrase("tv-prod-questdb-disconnected"),
            "The database has been unreachable for too long"
        );
    }

    #[test]
    fn rearmed_alarm_pages_are_each_delivered_without_an_ok_between() {
        // The seven observed 2026-11-02 OK->ALARM transitions (they were on
        // the feed-delay alarm, removed 2026-11-11 by operator Quote 53; the
        // socket-parked page has OK actions disabled the same way). The Lambda
        // sees no intervening OK, and every re-armed incident must still reach
        // the rendered output.
        let mut cache = AlertCache::new();
        let name = "tv-prod-dhan-socket-parked";
        for (now, when) in [
            (0.0, "2026-11-02T03:57:15.297+0000"),
            (6_060.0, "2026-11-02T05:38:15.297+0000"),
            (7_800.0, "2026-11-02T06:07:15.298+0000"),
            (8_640.0, "2026-11-02T06:21:15.297+0000"),
            (10_800.0, "2026-11-02T06:57:15.297+0000"),
            (12_720.0, "2026-11-02T07:29:15.297+0000"),
            (13_980.0, "2026-11-02T07:50:15.297+0000"),
            // A repeated delivery also stays visible through the short
            // renderer; wording correction must not suppress an incident.
            (14_040.0, "2026-11-02T07:50:15.297+0000"),
        ] {
            let texts = fold_records(&[alarm_record(name, "ALARM", when)], now, &mut cache);
            assert_eq!(texts.len(), 1, "an ALARM must still be delivered at {when}");
            let text = &texts[0];
            assert!(
                text.contains("DHAN") && text.contains("connection has stopped"),
                "the kept phrase must reach every re-armed page: {text}"
            );
        }
    }

    #[test]
    fn test_env_prefix_is_stripped_for_any_environment() {
        assert_eq!(
            alarm_phrase("tv-staging-disk-used-high"),
            alarm_phrase("tv-prod-disk-used-high")
        );
    }

    #[test]
    fn test_empty_name_falls_back_to_generic() {
        assert_eq!(alarm_phrase(""), "A cloud alarm changed state");
    }

    // ---- FoldRecords (legacy: 9 tests) ----

    #[test]
    fn test_ok_flip_single_line_recovered() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[alarm("tv-prod-disk-used-high", "OK")],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 1);
        assert!(!texts[0].contains('\n'));
        assert!(texts[0].starts_with("✅ Recovered: "));
        assert!(texts[0].contains("Server disk is almost full"));
        assert!(ist_12h_re().is_match(&texts[0]));
    }

    #[test]
    fn test_alarm_ok_pair_in_batch_folds_to_recovered_only() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "ALARM"),
                alarm("tv-prod-disk-used-high", "OK"),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 1);
        assert!(texts[0].starts_with('✅'));
        assert!(!texts[0].contains("🆘"));
    }

    #[test]
    fn test_ok_then_re_alarm_keeps_the_alarm() {
        // A 🆘 must NEVER be dropped by an older ✅ in the same batch.
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "OK"),
                alarm("tv-prod-disk-used-high", "ALARM"),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 1);
        assert!(texts[0].starts_with("🆘"));
    }

    #[test]
    fn test_multiple_lone_oks_fold_into_one_recovered_line() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "OK"),
                alarm("tv-prod-spill-dir-free-low", "OK"),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 1);
        assert!(texts[0].starts_with("✅ Recovered: "));
        assert!(texts[0].contains("Server disk is almost full"));
        assert!(texts[0].contains("Disk space is nearly gone"));
    }

    #[test]
    fn test_alarms_stay_individual_never_digested() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "ALARM"),
                alarm("tv-prod-questdb-disconnected", "ALARM"),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 2);
        for text in &texts {
            assert!(text.starts_with("🆘"));
        }
    }

    #[test]
    fn test_alarm_never_suppressed_by_warm_cache() {
        let mut cache = HashMap::from([
            (
                "tv-prod-disk-used-high".to_string(),
                ("ALARM".to_string(), 999_999.0, 1),
            ),
            (
                "tv-prod-questdb-disconnected".to_string(),
                ("OK".to_string(), 999_999.0, 0),
            ),
        ]);
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "ALARM"),
                alarm("tv-prod-questdb-disconnected", "ALARM"),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(texts.len(), 2);
        for text in &texts {
            assert!(text.starts_with("🆘"));
        }
    }

    #[test]
    fn test_repeat_ok_within_window_is_suppressed() {
        let mut cache = HashMap::new();
        let first = fold_records(
            &[alarm("tv-prod-disk-used-high", "OK")],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(first.len(), 1);
        let repeat = fold_records(
            &[alarm("tv-prod-disk-used-high", "OK")],
            1_000_000.0 + 30.0,
            &mut cache,
        );
        assert!(repeat.is_empty());
        // Past the window the OK flows again.
        let later = fold_records(
            &[alarm("tv-prod-disk-used-high", "OK")],
            1_000_000.0 + OK_REPEAT_SUPPRESS_SECS + 1.0,
            &mut cache,
        );
        assert_eq!(later.len(), 1);
    }

    #[test]
    fn test_malformed_sns_record_fails_open_to_generic_line() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                Value::Null,
                json!({"Sns": null}),
                json!({"Sns": {"Message": {"weird": "shape"}}}),
            ],
            1_000_000.0,
            &mut cache,
        );
        assert!(!texts.is_empty());
        for text in &texts {
            assert!(!text.contains("Threshold Crossed"));
            assert!(!text.contains("NewStateReason"));
        }
    }

    #[test]
    fn test_no_raw_reason_json_in_any_folded_text() {
        let mut cache = HashMap::new();
        let texts = fold_records(
            &[
                alarm("tv-prod-disk-used-high", "ALARM"),
                alarm("tv-prod-spill-dir-free-low", "OK"),
                json!({"Sns": {"Subject": "DLT deploy OK", "Message": "commit=abc ref=main"}}),
            ],
            1_000_000.0,
            &mut cache,
        );
        for text in &texts {
            assert!(!text.contains("Threshold Crossed"));
            assert!(!text.contains("Reason:"));
            assert!(!text.contains("NewStateReason"));
        }
    }

    // ---- FormatPlainSns (legacy: 3 tests) ----

    #[test]
    fn test_deploy_ok_subject_uses_check_emoji() {
        let out = format_plain_sns(Some(&json!("DLT deploy OK")), &json!("commit=abc ref=main"));
        assert!(out.starts_with("✅ DLT deploy OK"));
        assert!(out.contains("commit=abc"));
    }

    #[test]
    fn test_deploy_failed_subject_uses_emergency_emoji() {
        let out = format_plain_sns(
            Some(&json!("DLT deploy FAILED")),
            &json!("commit=abc run=999"),
        );
        assert!(out.starts_with("🆘 DLT deploy FAILED"));
    }

    #[test]
    fn test_no_subject_falls_back_to_bell() {
        let out = format_plain_sns(None, &json!("operator-test"));
        assert!(out.starts_with("🔔"));
    }

    // ---- DeepNestFallbackRedaction (MED-1 fix round, rust-only) ----
    //
    // A VALID alarm JSON with a >128-deep irrelevant nested field trips
    // serde_json's recursion limit → `parse_alarm` returns None → the
    // plain-SNS fallback fires. The contract: NewStateReason forensic
    // text NEVER reaches the Telegram body, on ANY input.

    fn deep_alarm_json(depth: usize) -> String {
        let deep = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        format!(
            "{{\"AlarmName\":\"tv-prod-feed-stall\",\
             \"NewStateValue\":\"ALARM\",\
             \"NewStateReason\":\"Threshold Crossed: 1 datapoint SECRETFORENSIC\",\
             \"StateChangeTime\":\"2026-07-18T10:00:00.000+0000\",\
             \"Extra\":{deep}}}"
        )
    }

    #[test]
    fn test_deep_nest_200_valid_alarm_never_leaks_new_state_reason() {
        // legacy oracle (recovered handler.py, 2026-07-18): depth-200
        // PARSES in the legacy runtime → house line '🆘 Feed stall\n3:30 PM IST'.
        // Rust diverges (ledger): redacted, capped plain fallback.
        let msg = deep_alarm_json(200);
        let mut cache = HashMap::new();
        let texts = fold_records(&[json!({"Sns": {"Message": msg}})], 0.0, &mut cache);
        assert_eq!(texts.len(), 1);
        assert!(!texts[0].contains("SECRETFORENSIC"));
        assert!(!texts[0].contains("Threshold Crossed"));
        assert!(texts[0].contains("[redacted]"));
    }

    #[test]
    fn test_deep_nest_2000_valid_alarm_never_leaks_and_never_panics() {
        // legacy oracle: depth-2000 raised RecursionError in json.loads →
        // fail-open generic safe line. Rust: fast serde_json refusal at
        // depth 128 → redacted + capped plain fallback. No panic, no
        // stack overflow, no forensic content either way.
        let msg = deep_alarm_json(2000);
        let mut cache = HashMap::new();
        let texts = fold_records(&[json!({"Sns": {"Message": msg}})], 0.0, &mut cache);
        assert_eq!(texts.len(), 1);
        assert!(!texts[0].contains("SECRETFORENSIC"));
        assert!(!texts[0].contains("Threshold Crossed"));
        assert!(texts[0].contains("[redacted]"));
        // The 4000+ bracket tail is capped under Telegram's 4096 limit.
        assert!(texts[0].chars().count() <= PLAIN_FALLBACK_BODY_MAX_CHARS + 64);
        assert!(texts[0].ends_with("…[truncated]"));
    }

    #[test]
    fn test_plain_fallback_ordinary_messages_byte_parity_with_legacy_oracle() {
        // Redaction + cap MUST be byte-exact no-ops on ordinary non-JSON
        // publishes. Oracle: the legacy runtime on the recovered handler.py
        // (git show 3a44ffd^:deploy/aws/lambda/telegram-webhook/handler.py),
        // run 2026-07-18:
        //   _format_plain_sns("DLT deploy OK", "commit=abc ref=main")
        //     == '✅ DLT deploy OK\ncommit=abc ref=main'
        //   _format_plain_sns(None, "operator-test") == '🔔 operator-test'
        //   _format_plain_sns("Deploy FAILED", "step=build exit=101")
        //     == '🆘 Deploy FAILED\nstep=build exit=101'
        assert_eq!(
            format_plain_sns(Some(&json!("DLT deploy OK")), &json!("commit=abc ref=main")),
            "✅ DLT deploy OK\ncommit=abc ref=main"
        );
        assert_eq!(
            format_plain_sns(None, &json!("operator-test")),
            "🔔 operator-test"
        );
        assert_eq!(
            format_plain_sns(Some(&json!("Deploy FAILED")), &json!("step=build exit=101")),
            "🆘 Deploy FAILED\nstep=build exit=101"
        );
    }

    #[test]
    fn test_redactor_blanks_value_with_escaped_quotes_and_keeps_siblings() {
        let s = r#"{"NewStateReason": "Threshold \"Crossed\": secret", "Other": "keep"}"#;
        let out = redact_new_state_reason(s);
        assert!(!out.contains("secret"));
        assert!(!out.contains("Crossed"));
        assert!(out.contains("\"[redacted]\""));
        assert!(out.contains(r#""Other": "keep""#));
    }

    #[test]
    fn test_redactor_is_noop_on_ordinary_text() {
        assert_eq!(
            redact_new_state_reason("commit=abc ref=main"),
            "commit=abc ref=main"
        );
        // The bare key name as a string VALUE (no colon) is left alone —
        // it carries no forensic content.
        let bare = r#"{"note": "NewStateReason"}"#;
        assert_eq!(redact_new_state_reason(bare), bare);
    }

    #[test]
    fn test_redactor_non_string_and_unterminated_values_redact_to_end() {
        let out = redact_new_state_reason(r#"{"NewStateReason": {"deep": "secret"}}"#);
        assert!(!out.contains("secret"));
        assert!(out.ends_with("[redacted]"));
        let out2 = redact_new_state_reason(r#"{"NewStateReason": "unterminated secret"#);
        assert!(!out2.contains("secret"));
        // Trailing backslash at end-of-input must not panic or overrun.
        let out3 = redact_new_state_reason("{\"NewStateReason\": \"x\\");
        assert!(!out3.contains('x') || out3.contains("[redacted]"));
        assert!(out3.contains("[redacted]"));
    }

    #[test]
    fn test_redactor_handles_multiple_occurrences() {
        let s = r#"{"NewStateReason":"one secret","Nested":{"NewStateReason":"two secret"}}"#;
        let out = redact_new_state_reason(s);
        assert!(!out.contains("secret"));
        assert_eq!(out.matches("[redacted]").count(), 2);
    }

    #[test]
    fn test_fallback_body_cap_truncates_long_bodies_only() {
        let long = "x".repeat(PLAIN_FALLBACK_BODY_MAX_CHARS + 500);
        let out = format_plain_sns(None, &json!(long));
        assert!(out.ends_with("…[truncated]"));
        assert!(out.chars().count() <= PLAIN_FALLBACK_BODY_MAX_CHARS + 64);
        let short = "y".repeat(100);
        let out2 = format_plain_sns(None, &json!(short.clone()));
        assert_eq!(out2, format!("🔔 {short}"));
    }

    // ---- LambdaHandlerDelivery (legacy: 3 tests) ----
    //
    // The legacy runtime patched lambda_handler's collaborators (`_get_credentials`,
    // `_post_to_telegram`, time.sleep); the Rust seam is `deliver` — the
    // same fold→send composition `handle` runs, with the cache + transport
    // injected. The empty-event test drives the real `handle` (it returns
    // before any credential/HTTP leg).

    async fn invoke(records: Vec<Value>) -> (Value, Vec<String>) {
        let posted = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let mut cache = HashMap::new();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let posted_in = posted.clone();
        let result = deliver(&records, now, &mut cache, move |text| {
            let posted_in = posted_in.clone();
            async move {
                posted_in
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(text);
                Ok((200, "{\"ok\":true}".to_string()))
            }
        })
        .await;
        let texts = posted.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (result, texts)
    }

    #[test]
    fn nothing_was_delivered_is_true_only_for_a_total_failure() {
        use super::nothing_was_delivered;
        use serde_json::json;
        assert!(nothing_was_delivered(
            &json!({"sent": 0, "failures": ["http 401: x"], "records": 1})
        ));
        assert!(
            !nothing_was_delivered(&json!({"sent": 1, "failures": ["http 429: y"], "records": 2})),
            "a partial failure stays Ok — SNS would redeliver and re-page the ones that landed"
        );
        assert!(!nothing_was_delivered(
            &json!({"sent": 2, "failures": [], "records": 2})
        ));
        assert!(
            !nothing_was_delivered(&json!({"sent": 0, "failures": [], "records": 0})),
            "an empty batch delivered nothing and failed nothing — not an error"
        );
        assert!(!nothing_was_delivered(&json!({"sent": 0, "skipped": 1})));
    }

    #[tokio::test]
    async fn test_alarm_record_reaches_telegram_post_through_lambda_handler() {
        let (result, posted) =
            invoke(vec![alarm("tv-prod-ws-no-alive-connections", "ALARM")]).await;
        assert_eq!(result["sent"], json!(1));
        assert_eq!(result["failures"], json!([]));
        assert_eq!(posted.len(), 1);
        assert!(posted[0].starts_with("🆘"));
        assert!(posted[0].contains("no live market data connections are up"));
    }

    #[tokio::test]
    async fn test_poisoned_timestamp_record_never_drops_genuine_alarm_in_batch() {
        // Legacy regression (2026-07-07 refute round 1): a batch containing
        // one edge-dated StateChangeTime crashed the ENTIRE invocation
        // before any send — the genuine 🆘 in the same batch was dropped.
        let (result, posted) = invoke(vec![
            alarm("tv-prod-ws-no-alive-connections", "ALARM"),
            alarm_record(
                "tv-prod-disk-used-high",
                "ALARM",
                "9999-12-31T23:59:59+00:00",
            ),
        ])
        .await;
        assert_eq!(result["failures"], json!([]));
        assert_eq!(result["sent"], json!(2));
        let genuine: Vec<&String> = posted
            .iter()
            .filter(|t| t.contains("no live market data connections are up"))
            .collect();
        assert_eq!(genuine.len(), 1);
        assert!(genuine[0].starts_with("🆘"));
        // The edge-dated alarm still pages (degraded timestamp, not dropped).
        let poisoned: Vec<&String> = posted
            .iter()
            .filter(|t| t.contains("Server disk is almost full"))
            .collect();
        assert_eq!(poisoned.len(), 1);
        assert!(poisoned[0].starts_with("🆘"));
    }

    #[tokio::test]
    async fn test_empty_event_skips_cleanly_without_credentials() {
        let result = handle(json!({})).await.unwrap();
        assert_eq!(result, json!({"sent": 0, "skipped": 1}));
    }

    // ---- SeverityEmojiHeuristic (legacy: 3 tests) ----

    #[test]
    fn test_alarm_state_beats_subject() {
        // State=ALARM wins even if Subject says "ok"
        assert_eq!(severity_emoji("ok thing", Some("ALARM")), "🆘");
    }

    #[test]
    fn test_insufficient_data_is_warning() {
        assert_eq!(severity_emoji("anything", Some("INSUFFICIENT_DATA")), "⚠️");
    }

    #[test]
    fn test_unknown_falls_back_to_bell() {
        assert_eq!(severity_emoji("hello", None), "🔔");
    }

    // ---- PlainTextTransport (legacy: 5 tests) ----

    #[test]
    fn test_portal_web_app_url_preserves_stage_and_rejects_credential_fields() {
        let stage = "https://portal.example.org/prod/";
        assert_eq!(portal_web_app_url(Some(stage)).unwrap().as_str(), stage);
        for invalid in [
            None,
            Some("http://portal.example.org/prod/"),
            Some("https://operator:x@portal.example.org/"),
            Some("https://portal.example.org/?key=x"),
            Some("https://portal.example.org/#key=x"),
        ] {
            assert!(portal_web_app_url(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn portal_button_uses_only_its_configured_https_url_and_a_private_chat() {
        let portal = "https://example.execute-api.ap-south-1.amazonaws.com/";
        let button = operator_button("123456789", Some(portal)).expect("private user button");
        assert_eq!(
            serde_json::from_str::<Value>(&button).expect("valid reply markup"),
            json!({"inline_keyboard":[[{"text":"Open Tickvault","web_app":{"url":portal}}]]})
        );
        for recipient in [
            "",
            "0",
            "-7",
            "-100123",
            "@channel",
            "+123",
            "123abc",
            "9223372036854775808",
        ] {
            assert!(
                operator_button(recipient, Some(portal)).is_none(),
                "{recipient}"
            );
        }
        for configured in [
            None,
            Some(""),
            Some("http://example.org"),
            Some("not a URL"),
            Some("https://name@example.org/"),
            Some("https://name:x@example.org/"),
            Some("https://example.org/?key=x"),
            Some("https://example.org/#key=x"),
        ] {
            assert!(
                operator_button("123", configured).is_none(),
                "{configured:?}"
            );
        }
    }

    #[test]
    fn mixed_sns_batch_only_decorates_tagged_portal_announcements() {
        let subject = "Operator portal ready";
        let marked = |subject: &str| {
            json!({"Sns":{"Subject":subject,
            "Message":"https://elsewhere.invalid/ URL in alert content",
            "MessageAttributes":{"TickvaultEntry":{"Type":"String","Value":"operator-portal"}}}})
        };
        let mut markerless = marked(subject);
        markerless["Sns"]["MessageAttributes"] = json!({});
        let mut wrong_type = marked(subject);
        wrong_type["Sns"]["MessageAttributes"]["TickvaultEntry"]["Type"] = json!("Binary");
        let mut wrong_value = marked(subject);
        wrong_value["Sns"]["MessageAttributes"]["TickvaultEntry"]["Value"] = json!("questdb");
        let mut alarm = marked(subject);
        alarm["Sns"]["Message"] =
            json!(json!({"AlarmName":"alarm","NewStateValue":"ALARM"}).to_string());
        let mixed = vec![
            markerless,
            marked(subject),
            wrong_type,
            alarm,
            marked("Operator console key replaced"),
            marked("QuestDB console ready"),
            marked(START_NOTICE_SUBJECT),
            wrong_value,
        ];
        let deliveries = fold_for_delivery(&mixed, 1.0, &mut HashMap::new());
        // CloudWatch alarm is emitted first; plain publishes retain their own order.
        assert_eq!(
            deliveries
                .iter()
                .map(|d| d.button_requested)
                .collect::<Vec<_>>(),
            [false, false, true, false, true, false, true, false]
        );
        let canonical = "https://portal.example.org/";
        for delivery in &deliveries {
            let (form, _) = delivery.prepare("123", Some(canonical));
            // Decode the exact form that the HTTP client sends to Telegram.
            let decoded = reqwest::Url::parse(&format!("https://example.org/?{form}")).unwrap();
            let fields: HashMap<_, _> = decoded.query_pairs().collect();
            assert_eq!(fields["chat_id"], "123");
            assert_eq!(fields["text"], delivery.text);
            assert_eq!(fields["disable_web_page_preview"], "true");
            match fields.get("reply_markup") {
                Some(value) => {
                    assert!(delivery.button_requested);
                    assert_eq!(fields.len(), 4);
                    let markup: Value = serde_json::from_str(value).unwrap();
                    assert_eq!(markup["inline_keyboard"][0][0]["web_app"]["url"], canonical);
                }
                None => {
                    assert!(!delivery.button_requested);
                    assert_eq!(fields.len(), 3);
                }
            }
            assert_eq!(
                delivery.prepare("-123", Some(canonical)).0,
                telegram_body("-123", &delivery.text, None)
            );
        }
    }

    #[test]
    fn test_post_payload_has_no_parse_mode() {
        // Plain-text mode is load-bearing: an alarm name containing '*'
        // must never cause a silent Markdown-parse 400 drop. (the legacy runtime used
        // inspect.getsource; the Rust payload is a pure fn — assert over
        // its exact keys.)
        let pairs = telegram_form_pairs("chat", "text *with* markup");
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["chat_id", "text", "disable_web_page_preview"]);
        for (key, _) in &pairs {
            assert_ne!(*key, "parse_mode");
        }
    }

    #[test]
    fn test_alarm_phrases_pass_telegram_commandments() {
        let banned = [
            "rkyv", "papaya", "mpsc", ".rs", "data/", "QuestDB", "SSM", "WAL",
        ];
        for (_, phrase) in &ALARM_PHRASES {
            for word in banned {
                assert!(
                    !phrase.contains(word),
                    "banned token {word:?} in {phrase:?}"
                );
            }
        }
    }

    #[test]
    fn the_spill_phrases_never_assert_a_drop_they_cannot_know_happened() {
        // MEASURED 2026-09-03, 08:32 IST: the operator was paged
        // "An incoming market data frame was dropped before it could be safely
        // stored" and "The safety file for incoming market data could not be
        // written". Neither had happened. The real events were a replay
        // DEFERRAL (deferred_segments 91, consumed_segments 5, on the byte
        // budget) and the catch-up drain standing DOWN for memory at 9.1 GB
        // against a 15 GiB ceiling -- both safety mechanisms working. Every
        // row was accounted for: dropped == spilled exactly, 405,422 ticks
        // and 22,538,490 depth rows.
        //
        // These two codes are emitted by MANY sites with different meanings --
        // a genuinely dropped frame (channel full / writer dead), a writer
        // respawn, a replay deferral, a memory stand-down. The phrase is keyed
        // on the ALARM name, so it cannot see which one fired. It must
        // therefore state what is true of ALL of them and never assert loss.
        //
        // Alarming in the wrong direction is not the safe direction: an
        // operator taught that "dropped" sometimes means "deferred" stops
        // believing the word on the day it is real.
        // Quote 66 (2026-12-14): WS-SPILL-01 and WS-SPILL-02 route to dedicated
        // `errcode-spill-deferral` (isolated from `errcode-data-loss` so benign
        // deferrals never mask OOM/candle-drop alarms), preserving both honesty
        // guarantees and never asserting an unconditional drop.
        let phrase = alarm_phrase("errcode-spill-deferral");
        assert!(
            phrase.contains("log line names which"),
            "errcode-spill-deferral: the phrase must point at the payload that says which \
             emitter fired, since the alarm name alone cannot -- got {phrase:?}"
        );
        assert!(
            phrase.contains("does NOT mean anything was lost"),
            "errcode-spill-deferral covers WS-SPILL-01 writer restart and memory stand-down \
             as well as loss; it must not read as an unconditional loss report"
        );
        assert!(
            phrase.contains("EITHER") && phrase.contains("loses nothing"),
            "errcode-spill-deferral covers WS-SPILL-02 and must name BOTH outcomes -- a real \
             drop and a deferral -- so it cannot collapse back into an unconditional drop claim"
        );
    }

    #[test]
    fn test_broker_scoped_alarm_phrases_carry_dhan_tag() {
        // Operator directive 2026-07-14: broker-specific alarm phrases lead
        // with the broker tag; the OK flip reuses the phrase so recoveries
        // inherit the tag automatically. Ratchet — removing a tag fails here.
        // token-remaining-low wording is coordinator-ruled EXACT (2026-07-14).
        assert_eq!(
            alarm_phrase("token-remaining-low"),
            "🔷 DHAN: access token expires soon — the live price feed stops if it is not renewed"
        );
        // Live Dhan-scoped alarms (Quote 66 consolidated errcode-risk-gap-03
        // into errcode-live-feed and xverify/collapse into errcode-universe-xverify).
        for key in [
            "ws-no-alive-connections",
            "dhan-live-lane-down",
            "dhan-no-ticks-flowing",
            "errcode-universe-xverify",
        ] {
            let phrase = alarm_phrase(key);
            assert!(
                phrase.starts_with("🔷 DHAN: "),
                "{key} must lead with the DHAN tag: {phrase:?}"
            );
        }
        assert!(
            alarm_phrase("errcode-live-feed").starts_with("🔷 DHAN / HOST: "),
            "errcode-live-feed covers both Dhan feed silence and host disk/runtime stalls and must lead with DHAN / HOST"
        );
    }

    #[test]
    fn test_host_scoped_liveness_phrase_carries_host_tag() {
        // The app-silent alarm is the whole PROCESS (not one broker feed) —
        // it must read as host/system-level, never broker-ambiguous.
        let phrase = alarm_phrase("market-hours-liveness-missing");
        assert!(phrase.starts_with("🖥️ HOST: "), "got: {phrase:?}");
    }

    #[test]
    fn test_recovered_line_inherits_broker_tag_from_phrase() {
        // OK flip renders "✅ Recovered: {phrase} — {IST} IST" — the tag
        // rides inside the phrase, so the recovery names the same broker.
        let out = house_line(&json!({
            "AlarmName": "tv-prod-token-remaining-low",
            "NewStateValue": "OK",
            "StateChangeTime": "2026-07-14T04:31:12.345+0000",
        }));
        assert!(out.starts_with("✅ Recovered: "));
        assert!(out.contains("🔷 DHAN:"));
    }

    // ---- ALARM repeat coalescing (2026-09-01) ----

    #[test]
    fn test_repeat_alarm_is_coalesced_but_still_sent() {
        // The never-drop law is intact: every ALARM is delivered. Only the
        // 2nd and later pages of ONE ongoing episode get the short render.
        let mut cache = HashMap::new();
        let first = fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0,
            &mut cache,
        );
        assert_eq!(first.len(), 1);
        assert!(
            first[0].starts_with("🆘 Server disk"),
            "got: {:?}",
            first[0]
        );
        assert!(!first[0].contains("Still down"));

        let second = fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0 + 60.0,
            &mut cache,
        );
        assert_eq!(second.len(), 1, "a repeat ALARM must still be SENT");
        assert!(
            second[0].starts_with("🆘 Still down: "),
            "got: {:?}",
            second[0]
        );
        assert!(second[0].contains("2nd page in 10 min"));
        assert!(!second[0].contains('\n'), "the repeat render is ONE line");

        let third = fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0 + 120.0,
            &mut cache,
        );
        assert!(
            third[0].contains("3rd page in 10 min"),
            "got: {:?}",
            third[0]
        );
    }

    #[test]
    fn alarm_coalescing_is_never_widened_across_different_alarms() {
        // THE safety property. Several alarms in this account are the ONLY
        // signal their condition will ever produce — wal-frames-not-recovered
        // says so in its own description — so a second, DIFFERENT alarm firing
        // while a noisy first one is active must arrive as its own FULL page.
        // If the coalescing key is ever widened past (alarm name, state), this
        // test is what fails.
        let mut cache = HashMap::new();
        for tick in 0..4 {
            let out = fold_records(
                &[alarm("tv-prod-disk-used-high", "ALARM")],
                1_000_000.0 + f64::from(tick) * 30.0,
                &mut cache,
            );
            assert_eq!(out.len(), 1);
        }

        // A different alarm, deep inside the first one's active streak.
        let other = fold_records(
            &[alarm("tv-prod-market-data-refused", "ALARM")],
            1_000_000.0 + 121.0,
            &mut cache,
        );
        assert_eq!(other.len(), 1, "a different alarm must never be swallowed");
        assert!(
            !other[0].contains("Still down"),
            "a DIFFERENT alarm must render as a full FIRST page, never as a repeat of \
             its neighbour's episode: {:?}",
            other[0]
        );
        assert!(
            other[0].contains("some received market data could not be saved"),
            "the second alarm must carry its OWN phrase: {:?}",
            other[0]
        );
        assert!(other[0].contains('\n'), "a full page is two lines");
    }

    /// 2026-12-24: RISK-GAP-03 at 10:00 and DHAN-FEED-TIME-01 at 10:08 turned
    /// one alarm red; the second arrived as the first one "Still down".
    #[test]
    fn test_regression_a_family_alarm_repeat_is_a_full_page_not_still_down() {
        for name in MANY_CAUSE_ALARMS {
            assert!(
                ALARM_PHRASES.iter().any(|(key, _)| *key == name),
                "{name} is not a live alarm"
            );
            let full_name = format!("tv-prod-{name}");
            let mut cache = HashMap::new();
            let first = fold_records(&[alarm(&full_name, "ALARM")], 1_000_000.0, &mut cache);
            let second = fold_records(
                &[alarm(&full_name, "ALARM")],
                1_000_000.0 + 480.0,
                &mut cache,
            );
            assert_eq!(second.len(), 1, "{name}");
            assert!(!second[0].contains("Still down"), "{:?}", second[0]);
            assert!(second[0].starts_with(&first[0]), "{:?}", second[0]);
            assert!(
                second[0].contains("Another error of this kind fired (2nd page in 10 min)"),
                "{:?}",
                second[0]
            );
        }
        // Every coded-error family is listed; the silent-stream alarm has one
        // cause and keeps the short repeat.
        for (key, _) in ALARM_PHRASES {
            if key.starts_with("errcode-") && key != "errcode-stream-silent" {
                assert!(covers_many_causes(key), "{key}");
            }
        }
        assert!(!covers_many_causes("tv-prod-errcode-stream-silent"));
        assert!(!covers_many_causes("tv-prod-disk-used-high"));
    }

    #[test]
    fn test_alarm_outside_the_coalesce_window_starts_a_fresh_full_page() {
        let mut cache = HashMap::new();
        fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0,
            &mut cache,
        );
        let later = fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0 + ALARM_REPEAT_COALESCE_SECS + 1.0,
            &mut cache,
        );
        assert!(
            !later[0].contains("Still down"),
            "past the window a new episode renders in full: {:?}",
            later[0]
        );
    }

    #[test]
    fn test_recovery_resets_the_streak() {
        // An OK ends the episode, so the NEXT ALARM is a first page again —
        // otherwise a flapping alarm would render "7th page" for what the
        // operator experiences as a new failure.
        let mut cache = HashMap::new();
        fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0,
            &mut cache,
        );
        fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0 + 30.0,
            &mut cache,
        );
        fold_records(
            &[alarm("tv-prod-disk-used-high", "OK")],
            1_000_000.0 + 60.0,
            &mut cache,
        );
        let re_alarm = fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0 + 90.0,
            &mut cache,
        );
        assert!(
            !re_alarm[0].contains("Still down"),
            "an ALARM after a recovery is a NEW episode: {:?}",
            re_alarm[0]
        );
    }

    #[test]
    fn test_insufficient_data_never_rides_an_alarm_streak() {
        // The streak is keyed on (name, state). A flip to INSUFFICIENT_DATA is
        // a different state and must render in full, or an alarm that goes
        // unknown mid-episode would be labelled as more of the same.
        let mut cache = HashMap::new();
        fold_records(
            &[alarm("tv-prod-disk-used-high", "ALARM")],
            1_000_000.0,
            &mut cache,
        );
        let unknown = fold_records(
            &[alarm("tv-prod-disk-used-high", "INSUFFICIENT_DATA")],
            1_000_000.0 + 30.0,
            &mut cache,
        );
        assert!(unknown[0].starts_with("⚠️"), "got: {:?}", unknown[0]);
        assert!(!unknown[0].contains("Still down"));
    }

    /// `alarm_repeat_streak` is the counter behind the "3rd page in 10 min"
    /// line, so its two boundaries ARE the contract: a repeat of the same
    /// ALARM inside the window increments, and everything else restarts at 1.
    ///
    /// Tested directly rather than only through `fold_records`, because a
    /// fold-level test passes just as happily when the streak is stuck at 1 —
    /// every page still goes out, so nothing looks broken, and the operator
    /// silently loses the "this is one ongoing episode" signal that the
    /// coalescing exists to give.
    #[test]
    fn test_alarm_repeat_streak_increments_only_inside_the_window() {
        let mut cache: AlertCache = HashMap::new();
        let t0 = 1_000_000.0;

        // Never seen before: this is the first page, not a repeat.
        assert_eq!(alarm_repeat_streak("a", t0, &cache), 1);

        cache.insert("a".to_string(), ("ALARM".to_string(), t0, 1));
        assert_eq!(
            alarm_repeat_streak("a", t0 + 1.0, &cache),
            2,
            "a repeat inside the window is the second page"
        );

        // The window is EXCLUSIVE at its edge, so a page landing exactly one
        // window later opens a fresh episode rather than extending the old
        // one. Pinned because an off-by-one here would let a slow flap
        // accumulate one unbroken streak all session.
        assert_eq!(
            alarm_repeat_streak("a", t0 + ALARM_REPEAT_COALESCE_SECS, &cache),
            1
        );

        // A cached OK is not a streak however recent it is — otherwise a
        // recovery followed by a genuine new failure would arrive as a terse
        // "still down" line instead of a full page.
        cache.insert("b".to_string(), ("OK".to_string(), t0, 7));
        assert_eq!(alarm_repeat_streak("b", t0 + 1.0, &cache), 1);
    }

    /// The short render must still be a real page: one line, plain English,
    /// emoji first, IST — the Telegram commandments do not relax because the
    /// message is a repeat.
    #[test]
    fn test_repeat_alarm_line_is_one_line_and_names_the_page_number() {
        let inner = json!({
            "AlarmName": "tv-prod-disk-used-high",
            "NewStateValue": "ALARM",
            "StateChangeTime": "2026-07-07T04:31:12.345+0000",
        });
        let line = repeat_alarm_line(&inner, 3);

        // One line. A "short" render that wraps to several lines is not
        // shorter than the full page and buys nothing.
        assert_eq!(line.lines().count(), 1, "got: {line:?}");

        // Plain English ordinal (commandment 1) — never "page #3".
        assert!(line.contains("3rd page"), "got: {line:?}");
        assert!(!line.contains('#'), "got: {line:?}");

        // Emoji first (commandment 5).
        assert!(line.starts_with('🆘'), "got: {line:?}");

        // The window is stated, so the operator can judge the RATE and not
        // just the count.
        assert!(line.contains("10 min"), "got: {line:?}");

        // IST (commandment 9), never a raw vendor UTC stamp — and it must be
        // the ALARM'S OWN time (04:31 UTC = 10:01 AM IST), never "now".
        // `ist_12h` falls back to the current time on an unparseable input,
        // so a weaker assertion here passes while every repeat page silently
        // claims to have just happened.
        assert!(line.contains("10:01 AM IST"), "got: {line:?}");
        assert!(!line.contains("+0000"), "got: {line:?}");

        // It carries the same plain-English phrase the full page used, so the
        // repeat is recognisable as the SAME incident.
        assert!(line.contains("disk"), "got: {line:?}");
    }

    #[test]
    fn test_ordinal_suffixes_read_as_english() {
        for (n, want) in [
            (1u32, "1st"),
            (2, "2nd"),
            (3, "3rd"),
            (4, "4th"),
            (11, "11th"),
            (12, "12th"),
            (13, "13th"),
            (21, "21st"),
            (22, "22nd"),
            (23, "23rd"),
            (101, "101st"),
            (111, "111th"),
        ] {
            assert_eq!(ordinal(n), want, "ordinal({n})");
        }
    }
    // ---- Rust-side additions beyond the legacy suite ----

    #[test]
    fn test_form_urlencode_matches_legacy_quote_plus() {
        // legacy: urlencode({"chat_id": "-100", "text": "a b&c=✅"}) —
        // space → '+', '&'/'=' → %26/%3D, UTF-8 bytes %XX uppercase.
        let pairs = [
            ("chat_id", "-100".to_string()),
            ("text", "a b&c=✅".to_string()),
        ];
        assert_eq!(
            form_urlencode(&pairs),
            "chat_id=-100&text=a+b%26c%3D%E2%9C%85"
        );
    }

    #[test]
    fn test_redact_new_state_reason_strips_raw_reason_value() {
        let raw =
            r#"{"AlarmName":"a","NewStateReason":"Threshold Crossed: 1 > 0","State":"ALARM"}"#;
        let out = redact_new_state_reason(raw);
        assert!(!out.contains("Threshold Crossed"));
        assert!(out.contains("\"AlarmName\":\"a\""));
        assert_eq!(redact_new_state_reason("plain message"), "plain message");
    }

    #[test]
    fn test_format_plain_sns_includes_subject_and_message() {
        let msg = format_plain_sns(
            Some(&json!("[INFO] Daily summary")),
            &json!("All systems healthy"),
        );
        assert!(msg.contains("Daily summary"));
        assert!(msg.contains("All systems healthy"));
    }

    #[test]
    fn test_should_suppress_ok_respects_repeat_window() {
        let mut cache = AlertCache::default();
        assert!(!should_suppress_ok("alarm-a", 1000.0, &cache));
        cache.insert("alarm-a".to_string(), ("OK".to_string(), 1000.0, 0));
        assert!(should_suppress_ok("alarm-a", 1000.0 + 60.0, &cache));
        assert!(!should_suppress_ok(
            "alarm-a",
            1000.0 + OK_REPEAT_SUPPRESS_SECS + 1.0,
            &cache
        ));
    }

    #[test]
    fn test_fold_records_formats_plain_sns_record() {
        let mut cache = AlertCache::default();
        let records = vec![json!({
            "Sns": {
                "Subject": "Test notice",
                "Message": "Hello operator"
            }
        })];
        let texts = fold_records(&records, 1_700_000_000.0, &mut cache);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Hello operator"));
    }

    #[test]
    fn test_telegram_form_pairs_sets_chat_text_and_disables_preview() {
        let pairs = telegram_form_pairs("-100123", "hello");
        assert_eq!(pairs[0], ("chat_id", "-100123".to_string()));
        assert_eq!(pairs[1], ("text", "hello".to_string()));
        assert_eq!(pairs[2], ("disable_web_page_preview", "true".to_string()));
    }

    #[tokio::test]
    async fn test_send_texts_counts_successes_and_records_failures() {
        let texts = vec!["one".to_string(), "two".to_string()];
        let out = send_texts(&texts, 2, |t| async move {
            if t == "one" {
                Ok((200, "ok".to_string()))
            } else {
                Err("network timeout".to_string())
            }
        })
        .await;
        assert_eq!(out["sent"], json!(1));
        assert_eq!(out["failures"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_is_match_and_matches_clock_only_validate_ist_clocks() {
        let re = ist_12h_re();
        assert!(re.is_match("started at 9:15 AM IST today"));
        assert!(!re.is_match("no timestamp here"));
        assert!(regex_lite::Re::matches_clock_only("12:30 PM"));
        assert!(!regex_lite::Re::matches_clock_only("12:30 PM IST"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_multi_message_outage_stops_at_80s_so_error_and_commit_run() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Total Telegram blackhole with 10-message SNS batch (each POST hangs 8s):
        //    Without the 80s invocation send deadline, 10 messages would burn past
        //    the 90s Lambda timeout and SIGKILL before nothing_was_delivered() runs.
        let started_at = tokio::time::Instant::now();
        let retry_deadline = resend::resend_deadline_from(started_at);
        let send_deadline = resend::invocation_send_deadline_from(started_at);
        let batch: Vec<String> = (0..10).map(|i| format!("alarm-{i}")).collect();
        let posts = AtomicUsize::new(0);
        let (result, outcomes) =
            send_texts_with_outcomes_by_deadline(&batch, batch.len(), Some(send_deadline), |_| {
                let posts = &posts;
                async move {
                    resend::post_until_accepted(retry_deadline, send_deadline, || async {
                        posts.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(TELEGRAM_TIMEOUT_SECONDS)).await;
                        Err("timeout".to_string())
                    })
                    .await
                }
            })
            .await;

        assert!(
            started_at.elapsed() <= Duration::from_secs(resend::INVOCATION_SEND_DEADLINE_SECS),
            "multi-message outage must stop at or before 80s send deadline (elapsed {:?})",
            started_at.elapsed()
        );
        assert!(
            nothing_was_delivered(&result),
            "nothing_was_delivered() must see total failure after 80s cutoff: {result}"
        );
        assert_eq!(outcomes.len(), 10);
        assert!(outcomes.iter().all(|ok| !ok));
        assert!(
            posts.load(Ordering::SeqCst) < 10,
            "messages after 80s send deadline must be skipped without issuing post()"
        );

        // 2. Partial outage: first alarm delivers immediately, remaining 10 blackhole.
        //    Must finish <= 80s so commit_confirmed_deliveries() commits ONLY alarm-0.
        let records: Vec<Value> = (0..10)
            .map(|i| {
                json!({
                    "Sns": {
                        "Message": json!({
                            "AlarmName": format!("tv-prod-alarm-{i}"),
                            "NewStateValue": "ALARM",
                            "StateChangeTime": "2026-12-26T04:00:00.000+0000"
                        }).to_string()
                    }
                })
            })
            .collect();
        let mut cache = AlertCache::new();
        let deliveries = fold_for_delivery_staged(&records, 1_800_000_000.0, &cache);
        let t1 = tokio::time::Instant::now();
        let retry_2 = resend::resend_deadline_from(t1);
        let send_2 = resend::invocation_send_deadline_from(t1);
        let idx = AtomicUsize::new(0);
        let (res2, out2) = send_texts_with_outcomes_by_deadline(
            &deliveries,
            records.len(),
            Some(send_2),
            |_delivery| {
                let n = idx.fetch_add(1, Ordering::SeqCst);
                async move {
                    resend::post_until_accepted(retry_2, send_2, || async move {
                        if n == 0 {
                            Ok((200, r#"{"ok":true,"result":{"message_id":1}}"#.to_string()))
                        } else {
                            tokio::time::sleep(Duration::from_secs(TELEGRAM_TIMEOUT_SECONDS)).await;
                            Err("timeout".to_string())
                        }
                    })
                    .await
                }
            },
        )
        .await;
        assert!(t1.elapsed() <= Duration::from_secs(resend::INVOCATION_SEND_DEADLINE_SECS));
        assert!(!nothing_was_delivered(&res2));
        commit_confirmed_deliveries(&deliveries, &out2, &mut cache);
        assert!(cache.contains_key("tv-prod-alarm-0"));
        assert!(!cache.contains_key("tv-prod-alarm-1"));
        assert!(!cache.contains_key("tv-prod-alarm-9"));
    }

    #[tokio::test]
    async fn test_wave44_http_and_ssm_clients_are_process_cached_with_no_proxy() {
        let c1 = cached_http_client()
            .await
            .expect("cached reqwest client builds");
        let c2 = cached_http_client()
            .await
            .expect("cached reqwest client reuses singleton");
        assert!(
            std::ptr::eq(c1, c2),
            "cached_http_client must return the same OnceCell singleton"
        );
        let src = include_str!("telegram_webhook.rs");
        let prod = src.split(concat!("#[cfg(", "test)]")).next().unwrap_or(src);
        assert!(prod.contains("static HTTP_CLIENT: tokio::sync::OnceCell<reqwest::Client>"));
        assert!(prod.contains(".no_proxy()"));
        assert!(prod.contains("static SSM_CLIENT: tokio::sync::OnceCell<aws_sdk_ssm::Client>"));
        assert!(
            prod.matches(".get_or_try_init(").count() >= 2,
            "both HTTP_CLIENT and SSM_CLIENT must use fallible get_or_try_init so cold-start failures never poison warm containers"
        );

        // Non-poisoning OnceCell proof: a transient init failure leaves the cell empty so the next call succeeds.
        let cell: tokio::sync::OnceCell<u32> = tokio::sync::OnceCell::const_new();
        let failed = cell
            .get_or_try_init(|| async { Err::<u32, Error>(Error::from("transient init err")) })
            .await;
        assert!(failed.is_err());
        let recovered = cell
            .get_or_try_init(|| async { Ok::<u32, Error>(42) })
            .await
            .expect("subsequent init must succeed after transient failure");
        assert_eq!(*recovered, 42);

        // SSM SDK config validation rejects missing region or missing credentials_provider.
        let missing_both = aws_config::SdkConfig::builder().build();
        assert!(validate_ssm_sdk_config(&missing_both).is_err());
        let missing_creds = aws_config::SdkConfig::builder()
            .region(aws_config::Region::new("ap-south-1"))
            .build();
        assert!(validate_ssm_sdk_config(&missing_creds).is_err());
        let valid_cfg = aws_config::SdkConfig::builder()
            .region(aws_config::Region::new("ap-south-1"))
            .credentials_provider(aws_sdk_ssm::config::SharedCredentialsProvider::new(
                aws_sdk_ssm::config::Credentials::new(
                    concat!("AK", "IA0000000000000001"),
                    concat!("test-dummy-", "secret-val"),
                    None,
                    None,
                    "unit-test",
                ),
            ))
            .build();
        assert!(validate_ssm_sdk_config(&valid_cfg).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave44_credential_reread_bounds_hung_reread_and_preserves_401_on_exhaustion() {
        let initial = Credentials {
            token: "old-token".to_string(),
            chat_id: "-1001".to_string(),
        };
        let rotated = Credentials {
            token: "new-token".to_string(),
            chat_id: "-1001".to_string(),
        };
        let batch = vec!["alarm-page".to_string()];

        // 1. Hung reread() after 401 times out strictly at send_deadline and preserves the 401 diagnostic.
        let t0 = tokio::time::Instant::now();
        let deadline_hung = t0 + Duration::from_secs(5);
        let (res_hung, out_hung) = send_with_credential_reread_by_deadline(
            &batch,
            1,
            initial.clone(),
            Some(deadline_hung),
            |_, _| async { Ok((401, "Unauthorized".to_string())) },
            std::future::pending::<Option<Credentials>>,
        )
        .await;
        assert_eq!(t0.elapsed(), Duration::from_secs(5));
        assert_eq!(out_hung, vec![false]);
        let hung_fail = res_hung["failures"].to_string();
        assert!(
            hung_fail.contains("401"),
            "hung reread timeout must preserve first 401 failure diagnostic: {hung_fail}"
        );

        // 2. Slow reread() that returns fresh creds right as deadline expires does NOT overwrite
        //    first["failures"] with a generic deadline error.
        let t1 = tokio::time::Instant::now();
        let deadline_exhausted = t1 + Duration::from_secs(4);
        let retry_calls = std::sync::atomic::AtomicUsize::new(0);
        let (res_ex, out_ex) = send_with_credential_reread_by_deadline(
            &batch,
            1,
            initial.clone(),
            Some(deadline_exhausted),
            |_, creds| {
                if creds.token == "new-token" {
                    retry_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                async { Ok((403, "Forbidden".to_string())) }
            },
            || {
                let rotated = rotated.clone();
                async move {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    Some(rotated)
                }
            },
        )
        .await;
        assert_eq!(retry_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(out_ex, vec![false]);
        let ex_fail = res_ex["failures"].to_string();
        assert!(
            ex_fail.contains("403"),
            "exhausted post-reread budget must preserve first 403 diagnostic: {ex_fail}"
        );

        // 3. Fast reread() with budget remaining retries with fresh creds and succeeds.
        let t2 = tokio::time::Instant::now();
        let deadline_ok = t2 + Duration::from_secs(10);
        let (res_ok, out_ok) = send_with_credential_reread_by_deadline(
            &batch,
            1,
            initial,
            Some(deadline_ok),
            |_, creds| async move {
                if creds.token == "new-token" {
                    Ok((200, "ok".to_string()))
                } else {
                    Ok((401, "Unauthorized".to_string()))
                }
            },
            || {
                let rotated = rotated.clone();
                async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Some(rotated)
                }
            },
        )
        .await;
        assert_eq!(res_ok["sent"], json!(1));
        assert_eq!(out_ok, vec![true]);
    }
}
