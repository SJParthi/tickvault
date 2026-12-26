//! Operator portal Lambda — ONE URL to run the whole product (VIEW + CONTROL).
//!
//! Rust port (rust-only phase 2b-3, 2026-07-18) of
//! `deploy/aws/lambda/operator-control/handler.py` — the legacy file is the
//! ORACLE: every constant, string, parser, gate, and response shape below is
//! byte-parity with it, and every deliberate deviation is ledger-commented at
//! the deviating line. The 150 legacy unit tests are ported 1:1 in the test
//! module(s) of this file.
//!
//! Served via BOTH the Lambda Function URL and the API-GW v2 (payload 2.0)
//! route: `GET /` returns the public portal HTML shell (zero secrets);
//! `POST /` requires `Authorization: Bearer <secret>` (constant-time compare
//! against the SSM SecureString control secret).
//!
//! SECURITY MODEL (deliberately strict — this can stop a live trading box):
//! * Disruptive box actions (stop/reboot/restart-app/stop-app/restart-questdb)
//!   are blocked 08:55-15:52 IST Mon-Fri unless `{"force": true}`, and every
//!   press of them (and of start) leaves one log record.
//! * DATA-DESTRUCTIVE actions (wipe-questdb/docker-reset/docker-nuke-bare)
//!   are HARD-LOCKED 09:00-15:45 IST every day — refused with 409 even with
//!   `{"force": true}` (operator incident 2026-07-02 15:05 IST; window widened
//!   to daily-universe Quote 25's by audit PR20, 2026-09-27).
//! * The SQL box is READ-ONLY: only SELECT/SHOW/EXPLAIN/WITH are accepted;
//!   any mutating keyword is rejected before it ever reaches QuestDB.
//!
//! Cold path only — a handful of operator clicks per day; none of the
//! hot-path (zero-alloc / O(1)) constraints apply, but the charter lints on
//! lib.rs do.

mod press_log;
mod telegram_session;
mod trading_buttons;

pub use press_log::PressRecord;

use std::sync::LazyLock;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::hmac;
use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use regex::Regex;
use serde_json::{Value, json};

// ------------------------------------------------------------------ constants
// legacy: handler.py:112 — destructive box actions blocked during market
// hours unless force=true. (wipe-groww removed 2026-07-16 — the groww-only
// wipe control retired with the live feeds.)
// 2026-12-24: `restart-questdb` joined when it began to restart a running
// database, matching the `aws-control.yml` guard's list.
pub const DESTRUCTIVE: [&str; 8] = [
    "stop",
    "reboot",
    "restart-app",
    "stop-app",
    "restart-questdb",
    "wipe-questdb",
    "docker-reset",
    "docker-nuke-bare",
];

/// What "Restart app" runs. The enable comes first (2026-12-24): "Stop app"
/// disables the service on purpose, and a restart alone left it disabled, so
/// the app ran that day and did not start by itself the next morning.
///
/// 2026-12-24 (night audit): `reset-failed` clears the unit's five starts an
/// hour; after a crash loop systemd refuses the restart without it. The last
/// command's exit status is the one the page shows, so it asks whether the
/// unit failed: `is-active` would call an app that is still booting
/// ("activating", minutes on a normal morning) a failure.
pub const RESTART_APP_COMMANDS: [&str; 3] = [
    "systemctl enable tickvault",
    "systemctl reset-failed tickvault",
    "systemctl restart tickvault --no-block&&sleep 5&&! systemctl is-failed -q tickvault",
];

// legacy: handler.py:123 — HARD LOCK: the DATA-DESTRUCTIVE subset of
// DESTRUCTIVE — actions that DELETE market data which can NEVER be
// re-fetched from upstream. During market hours these are REFUSED with 409
// EVEN WHEN force=true. Lifecycle actions (stop / reboot / restart-app /
// stop-app) deliberately KEEP the force override so emergencies stay
// possible.
pub const DATA_DESTRUCTIVE: [&str; 3] = ["wipe-questdb", "docker-reset", "docker-nuke-bare"];

/// Refusal text for [`DATA_DESTRUCTIVE`] inside the lock window.
///
/// 2026-09-27 (audit PR20): was "(09:15-15:40 IST) ... Run after 15:40" and
/// followed [`is_market_hours`]. The rule the lock enforces is wider —
/// daily-universe Quote 25 REJECTs a nuke "inside 09:00–15:45 IST" — so the
/// lock now has its own window, [`is_data_destructive_locked`].
pub const DATA_DESTRUCTIVE_LOCK_MSG: &str = "Data-destructive actions are locked 09:00-15:52 IST \
every day (market hours plus a margin either side) — a wipe then destroys data \
that can never be re-fetched. Run after 15:52.";

/// Whether the console may run a [`DATA_DESTRUCTIVE`] action at all.
///
/// `false` since 2026-10-02 (plan item 45g D10). Daily-universe Quotes 27 +
/// 28 (2026-09-29, "nothign shdou lneevr ever be missed or removed or
/// deleted") record Quotes 21-26 as SPENT and require a fresh dated quote
/// naming the data, and a verified copy, before any market-data delete. All
/// three actions delete market data outright (TRUNCATE, or the Docker volume
/// with the raw-frame WAL), so every request is refused with 409 at any hour.
/// Re-enabling one is a code change that must cite that fresh quote. The wipe
/// also skips three live market-data tables today, so it cannot be switched on
/// as it stands
/// (`test_regression_wipe_cannot_be_switched_on_while_it_skips_market_tables`).
pub const CONSOLE_DATA_WIPES_AUTHORIZED: bool = false;

/// Refusal text while [`CONSOLE_DATA_WIPES_AUTHORIZED`] is `false`.
pub const CONSOLE_DATA_WIPES_REFUSED_MSG: &str = "Data-deleting actions are switched off: \
nothing may delete market data without a verified copy and a fresh dated operator \
approval naming the data. Nothing was stopped or deleted.";

/// Start of the data-destructive lock, 09:00 IST (seconds-of-day).
///
/// Wider than [`MKT_OPEN_SECS`] on purpose: the pre-open session and the
/// boot's capture start at 09:00, and daily-universe Quote 65 (amending Quote 25)
/// names "Runs the nuke inside 09:00–15:52 IST". Pinned against that rule
/// text by `test_data_destructive_lock_window_matches_the_rule_file`.
pub const DATA_DESTRUCTIVE_LOCK_OPEN_SECS: u32 = 9 * 3600;
/// End of the data-destructive lock, 15:52 IST (seconds-of-day, exclusive).
/// Seven minutes past [`MKT_CLOSE_SECS`] (past the 15:49:05 final seal), for Quote 65.
pub const DATA_DESTRUCTIVE_LOCK_CLOSE_SECS: u32 = 15 * 3600 + 52 * 60;

/// Start of the capture window a [`DESTRUCTIVE`] action needs force in, 08:55
/// IST (seconds-of-day): five minutes before the first price.
///
/// 2026-12-24: it was 09:00, so one unforced click at 08:59:59 was let
/// through. The box may pick a command up [`SSM_DELIVERY_TIMEOUT_SECS`] later
/// and the app needs time to start and subscribe, so that click could cut the
/// first minutes, which the broker never resends. `aws-control.yml` opens at
/// the same minute. The data-destructive lock keeps its own 09:00.
pub const CAPTURE_WINDOW_OPEN_SECS: u32 = 8 * 3600 + 55 * 60;

/// How long SSM may hold a command for a box that has not picked it up
/// before it gives up on it (SSM `TimeoutSeconds`, minimum 30).
///
/// Without it the SSM default is 3,600 s: a wipe or reset sent at 08:55 to a
/// box whose agent was reconnecting could start at 09:40. The box-side
/// `ON_BOX_LOCK_GUARD` refuses that run anyway; this bounds how late any
/// console command can start, so a refused run is the rare case rather than
/// the only defence. Two minutes covers an agent reconnect; a box that is
/// down for longer gets a failed command instead of a surprise later.
pub const SSM_DELIVERY_TIMEOUT_SECS: i32 = 120;

/// legacy: `_MKT_OPEN_SECS = 9 * 3600 + 15 * 60` (09:15 IST, seconds-of-day).
pub const MKT_OPEN_SECS: u32 = 9 * 3600 + 15 * 60;
/// Market close, 15:45 IST (seconds-of-day).
///
/// 2026-08-07: moved 15:30 -> 15:40 (NSE CAS 1.0, 2026-08-03).
/// 2026-12-08 (Wave-19A): moved 15:40 -> 15:45 (SEBI CAS 2.0, 2026-12-07;
/// canonical: `tickvault_common::constants::MARKET_CLOSE_IST_NANOS`).
///
/// NOTE: unlike the in-workspace sites fixed alongside this one, there is NO
/// `const _: () = assert!(…)` drift-pin here — `aws-lambdas` deliberately does
/// not depend on `tickvault-common` (keeping the lambda binaries small), so
/// the canonical constant is not in scope. This value is therefore pinned by
/// TEST only (`market_close_matches_canonical_ist_close`), not by the
/// compiler. Stated plainly rather than implied.
pub const MKT_CLOSE_SECS: u32 = 15 * 3600 + 45 * 60;
/// legacy: `_IST_OFFSET_SECS = 19800  # +05:30`.
pub const IST_OFFSET_SECS: i64 = 19_800;

/// legacy: `_SECRET_TTL_SECS = 60.0` — control-secret SSM cache TTL.
pub const SECRET_TTL_SECS: f64 = 60.0;
/// A wrong key makes the portal and the database console read the secret again
/// only when their copy is at least this old, so guessing keys costs at most
/// one parameter read per container in this many seconds.
pub const SECRET_REREAD_MIN_AGE_SECS: f64 = 5.0;
/// legacy: `_VIEW_TIMEOUT_SECS = 6.0` — SSM RunCommand poll budget (view).
pub const VIEW_TIMEOUT_SECS: f64 = 6.0;
/// legacy: `_VIEW_POLL_SECS = 0.4` — SSM get_command_invocation poll cadence.
pub const VIEW_POLL_SECS: f64 = 0.4;
/// SSM RunCommand poll budget for the latency tab.
///
/// RE-DERIVED 2026-09-17, and the old figure is worth recording because it
/// was stale in the DANGEROUS direction. It read "one metrics scrape (3s) +
/// one QuestDB probe (3s) + chronyc + one bounded rest_fetch_audit aggregate
/// (4s); worst case ≈ 10-11s" against a 15.0 budget — but the per-socket
/// `WSLAT_RAW=` metrics curl (another 3s) was added later and never counted,
/// so the real curl sum was 13s and the true margin was 2s, not the 4-5s the
/// docstring implied.
///
/// Measured from the array itself — `LATENCY_COMMANDS` now carries THREE
/// `--max-time 3` curls (order-placement metrics, QuestDB round-trip,
/// per-socket WS lag) after the `rest_fetch_audit` aggregate was removed with
/// the per-minute REST legs (`no-rest-except-live-feed-2026-06-27.md` §12.12,
/// dated correction). `chronyc` is local and unbounded-but-instant.
///
///   3 + 3 + 3 = 9s of curl + SSM registration ≈ 10-11s worst case.
///
/// 12.0 leaves 3s over the curl sum — MORE margin than the 2s the 15.0
/// actually had, while coming down with the work it budgets for. A timeout
/// that outlives its commands is not free: it is how long an operator stares
/// at a spinner when the box is wedged.
pub const LATENCY_TIMEOUT_SECS: f64 = 12.0;

/// legacy: `_SQL_ALLOWED_PREFIXES` — read-only SQL gate: the first keyword
/// must be one of these.
pub const SQL_ALLOWED_PREFIXES: [&str; 4] = ["select", "show", "explain", "with"];

/// legacy: `_SQL_BANNED` — none of these mutating keywords may appear
/// anywhere (whole-word). The tail 12 are QuestDB-specific mutators
/// (DB-console hardening 2026-07-02) kept banned anywhere as belt-and-braces
/// on top of the single-statement rule.
pub const SQL_BANNED: [&str; 31] = [
    "insert",
    "update",
    "delete",
    "drop",
    "alter",
    "truncate",
    "create",
    "copy",
    "rename",
    "reindex",
    "vacuum",
    "grant",
    "revoke",
    "backup",
    "checkpoint",
    "snapshot",
    "cancel",
    "cancel_query",
    "set",
    "refresh",
    "detach",
    "attach",
    "dedup",
    "squash",
    "resume",
    "suspend",
    "flush_query_cache",
    "touch",
    "long_sequence",
    "read_parquet",
    "parquet_metadata",
];

/// legacy: `_SQL_MAX_ROWS = 1000` — server-side row cap for the read-only
/// SQL console (both the Data-tab query box and the DB tab share `sql`).
pub const SQL_MAX_ROWS: i64 = 1000;

// Below SSM's inline stdout ceiling; over-limit replies are errors, not CSV.
const SQL_MAX_BYTES: usize = 20_000;
const SQL_COMPLETE: &str = "\nTV_SQL_OK\n";
const SQL_HTTP_OK: &str = "\nTV_SQL_HTTP_200\n";
const SQL_TOO_LARGE: &str = "\nTV_SQL_TOO_LARGE\n";
// Match qdb_console_front / qdb_console_proxy query length ceiling before URL-quoting.
const MAX_SQL_LEN: usize = crate::qdb_console_proxy::MAX_SQL_LEN;
// Bound authenticated JSON/base64 request bodies pre-decode (ample for a MAX_SQL_LEN query).
const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024;

/// legacy: `_QDB_LINK_TTL_SECS = 90` — TTL of the one-click console link
/// token minted by the `qdb_console_url` action. The console front Lambda
/// verifies it (same control secret, HMAC over `"qdblink|<exp>"`) and swaps
/// it for a 12h session cookie — so the link in a browser history / Telegram
/// scroll dies in 90s.
pub const QDB_LINK_TTL_SECS: i64 = 90;

// ------------------------------------------------------------- pure functions

/// legacy: `_is_market_hours` (handler.py:193-199) — true during NSE market
/// hours (Mon-Fri 09:15-15:40 IST). Fixed UTC+5:30 offset exactly like the
/// oracle (India has no DST).
pub fn is_market_hours(now_utc: DateTime<Utc>) -> bool {
    let ist = now_utc + TimeDelta::seconds(IST_OFFSET_SECS);
    // legacy weekday(): Monday == 0 .. Sunday == 6; chrono mirror below.
    if ist.weekday().num_days_from_monday() >= 5 {
        return false;
    }
    let sod = ist.hour() * 3600 + ist.minute() * 60 + ist.second();
    (MKT_OPEN_SECS..MKT_CLOSE_SECS).contains(&sod)
}

/// The OPEN / closed word on the Status page: [`is_market_hours`] on an NSE
/// trading day, or inside a listed Muhurat session (`muhurat_raw` is the
/// rendered `MUHURAT_SESSIONS`). Display only; no lock or gate reads it.
///
/// 2026-12-24: the page used the weekday clock alone, so a weekday holiday
/// read OPEN beside a stopped server and a weekend session read closed.
pub fn market_open_now(now_utc: DateTime<Utc>, muhurat_raw: &str) -> bool {
    if is_market_hours(now_utc) && crate::nse_calendar::is_nse_trading_day_at(now_utc) {
        return true;
    }
    let ist = (now_utc + TimeDelta::seconds(IST_OFFSET_SECS)).naive_utc();
    crate::muhurat_window::parse_muhurat_sessions(muhurat_raw)
        .sessions
        .iter()
        .any(|s| s.date == ist.date() && (s.start_ist..s.end_ist).contains(&ist.time()))
}

/// True inside the data-destructive lock, 09:00 ≤ t < 15:52 IST, on EVERY
/// day of the week.
///
/// Every day and not Mon–Fri, unlike [`is_market_hours`]: the rule's window
/// carries no weekday qualifier, and a weekend special session (Muhurat
/// trading, a budget-day Saturday) is still a session whose data cannot be
/// re-fetched. A weekend wipe waits until 15:45, which costs an operator a
/// few hours; a wrong guess about which weekends trade costs a day's data.
pub fn is_data_destructive_locked(now_utc: DateTime<Utc>) -> bool {
    let ist = now_utc + TimeDelta::seconds(IST_OFFSET_SECS);
    let sod = ist.hour() * 3600 + ist.minute() * 60 + ist.second();
    (DATA_DESTRUCTIVE_LOCK_OPEN_SECS..DATA_DESTRUCTIVE_LOCK_CLOSE_SECS).contains(&sod)
}

#[path = "operator_control_wave42_helpers.rs"]
mod wave42_helpers;
#[path = "operator_control_wave43_helpers.rs"]
mod wave43_helpers;

pub use wave42_helpers::is_data_destructive_locked_with_muhurat;
use wave42_helpers::{ALARMS_TRUNCATED_SENTINEL, firing_alarms_from_client, store_cached_param};
#[cfg(test)]
use wave42_helpers::{MAX_ALARM_PAGES, MAX_PARAM_CACHE_ENTRIES, paginate_firing_alarms};
use wave43_helpers::{
    capture_window_with_muhurat_tail, has_supplied_auth_header, is_valid_command_id,
    scrub_command_output, ssm_shell_sync_bounded,
};

/// True while a [`DESTRUCTIVE`] action needs force: 08:55 ≤ t < 15:52 IST,
/// Mon-Fri, the capture window `aws-control.yml` guards. The live shell adds
/// the whole of a Muhurat date, as that workflow does.
///
/// 2026-12-24: the gate used [`is_market_hours`] (09:15-15:45), so a stop or
/// restart was let through while pre-open data was arriving and before the
/// day's last candles were sealed (15:49:05).
pub fn is_capture_window(now_utc: DateTime<Utc>) -> bool {
    let ist = now_utc + TimeDelta::seconds(IST_OFFSET_SECS);
    let sod = ist.hour() * 3600 + ist.minute() * 60 + ist.second();
    ist.weekday().num_days_from_monday() < 5
        && (CAPTURE_WINDOW_OPEN_SECS..DATA_DESTRUCTIVE_LOCK_CLOSE_SECS).contains(&sod)
}

/// legacy: `_http_method` (handler.py:202-206). Fail closed: a malformed
/// event is treated as an action ("POST" — hits auth), never a free page
/// serve.
pub fn http_method(event: &Value) -> String {
    if let Some(m) = event
        .pointer("/requestContext/http/method")
        .and_then(Value::as_str)
    {
        return m.to_uppercase();
    }
    // Ledger deviation: legacy `str()`-ifies a NON-STRING value found at
    // requestContext.http.method / httpMethod (e.g. str({}) → "{}"); real
    // fn-URL / API-GW v2 events always carry strings, so we fall through to
    // the same "POST" default instead of JSON-stringifying garbage.
    match event.get("httpMethod").and_then(Value::as_str) {
        Some(s) => s.to_uppercase(),
        None => "POST".to_string(),
    }
}

/// Case-insensitive lookup for the `Authorization` header in an event's
/// `headers` JSON object (`authorization`, `Authorization`, `AUTHORIZATION`,
/// etc.). Fails closed on duplicate case-variant keys by returning
/// `Some(&Value::Null)` so neither bearer verification nor the Mini App
/// unauthenticated exchange guard can be bypassed via header smuggling.
pub(crate) fn authorization_header(headers: &Value) -> Option<&Value> {
    const DUPLICATE_HEADER_SENTINEL: Value = Value::Null;
    let obj = headers.as_object()?;
    let mut matched: Option<&Value> = None;
    for (k, v) in obj {
        if k.eq_ignore_ascii_case("authorization") {
            if matched.is_some() {
                return Some(&DUPLICATE_HEADER_SENTINEL);
            }
            matched = Some(v);
        }
    }
    matched
}

/// legacy: `_authorized` (handler.py:209-216) — constant-time bearer check.
/// Header keys are matched ASCII case-insensitively so direct invokes or
/// proxies sending `Authorization` resolve identically to API Gateway v2 /
/// Function URLs. The legacy oracle read the secret via `_control_secret()`
/// inside the fn (monkeypatched in tests); the Rust core takes it as a
/// parameter and the shell passes the SSM-cached value.
pub fn authorized(headers: &Value, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let auth = authorization_header(headers)
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(presented) = auth.strip_prefix("Bearer ") else {
        return false;
    };
    // legacy `hmac.compare_digest` — constant-time for equal lengths, early
    // length check otherwise; aws-lc-rs mirrors that contract.
    verify_slices_are_equal(presented.as_bytes(), secret.as_bytes()).is_ok()
}

// ------------------------------------------------- failed-key-attempt guard
//
// Audit M4 (2026-10-04). The portal is a public URL behind one shared
// secret, and that secret can stop the trading box and run a root shell on
// it. The compare above is constant-time and fails closed; what it did not
// do was slow down a caller guessing keys. This guard refuses a source
// after `AUTH_FAILURE_LIMIT` failed attempts inside one
// `AUTH_FAILURE_WINDOW_SECS` window.
//
// HONEST LIMIT: the table lives in ONE warm Lambda container. A cold start
// begins with an empty table, and with reserved concurrency N there are at
// most N tables, so the real ceiling is `N × AUTH_FAILURE_LIMIT` attempts
// per window per source, not a global one. A caller rotating source
// addresses is not limited by it at all; the API Gateway stage throttle
// (terraform) is the only global rate bound. The defence that actually
// holds is the secret's length — rotating it is an operator action.

/// Failed attempts a single source may make inside one window before it is
/// refused (429) without the secret even being read.
pub const AUTH_FAILURE_LIMIT: u32 = 10;
/// Length of the counting window, measured from the source's first failure.
pub const AUTH_FAILURE_WINDOW_SECS: i64 = 300;
/// Sources tracked per container. A new source past this, after expired
/// windows are pruned, is not counted (and that is logged), so the table is
/// bounded in memory.
pub const AUTH_FAILURE_MAX_SOURCES: usize = 4_096;
// A first failure is never a lockout, so `record_failure` may return
// `Counted(1)` for a new source without checking the limit.
const _: () = assert!(AUTH_FAILURE_LIMIT > 1);
/// A source address longer than this is truncated before it becomes a key.
const AUTH_SOURCE_MAX_CHARS: usize = 64;

/// The caller's address as API Gateway v2 / the Function URL report it
/// (`requestContext.http.sourceIp` — set by AWS, not by a client header).
/// Missing or empty → `"unknown"`, which is one shared bucket.
pub fn source_ip(event: &Value) -> String {
    match event
        .pointer("/requestContext/http/sourceIp")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(s) if !s.is_empty() => s.chars().take(AUTH_SOURCE_MAX_CHARS).collect(),
        _ => "unknown".to_string(),
    }
}

#[derive(Debug, Clone, Copy)]
struct AuthFailures {
    window_start: i64,
    failures: u32,
}

/// Verdict of [`AuthFailureGuard::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthGate {
    /// The source may present a key.
    Allowed,
    /// The source used its attempts; refused until the window ends.
    Refused {
        /// Seconds until the source's window ends.
        retry_after_secs: i64,
    },
}

/// Outcome of [`AuthFailureGuard::record_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailureRecord {
    /// Counted; the source has this many failures in its window.
    Counted(u32),
    /// This failure reached the limit: the source is now refused.
    LockedOut,
    /// The table is full of live windows; this failure was not counted.
    /// `untracked_total` is the container's running count of such misses.
    Untracked {
        /// Running count of uncounted failures in this container.
        untracked_total: u64,
    },
}

#[derive(Debug, Default)]
struct AuthFailureState {
    table: std::collections::HashMap<String, AuthFailures>,
    // Min-heap of `(window_end, source)` for O(log N) amortized expiration when
    // the table reaches `AUTH_FAILURE_MAX_SOURCES`, preventing head-of-line
    // blocking after backward clock jumps.
    expiry_queue: std::collections::BinaryHeap<std::cmp::Reverse<(i64, String)>>,
}

impl AuthFailureState {
    fn push_expiry(&mut self, window_end: i64, source: String) {
        // Bound stale heap entries accumulated by repeated `record_success` or
        // window restarts so memory stays O(AUTH_FAILURE_MAX_SOURCES) at
        // amortized O(log N) cost; never runs on the full-table `Untracked` path.
        if self.expiry_queue.len() >= AUTH_FAILURE_MAX_SOURCES.saturating_mul(2) {
            let mut kept = std::collections::HashSet::with_capacity(self.table.len());
            self.expiry_queue
                .retain(|std::cmp::Reverse((queued_end, src))| {
                    let is_current = self.table.get(src).is_some_and(|e| {
                        e.window_start.saturating_add(AUTH_FAILURE_WINDOW_SECS) == *queued_end
                    });
                    is_current && kept.insert(src.clone())
                });
        }
        self.expiry_queue
            .push(std::cmp::Reverse((window_end, source)));
    }

    fn prune_expired_front(&mut self, now: i64) {
        while let Some(std::cmp::Reverse((window_end, src))) = self.expiry_queue.peek() {
            let window_end = *window_end;
            if window_end <= now {
                let Some(std::cmp::Reverse((_, src))) = self.expiry_queue.pop() else {
                    break;
                };
                if let Some(entry) = self.table.get(&src) {
                    let ends = entry.window_start.saturating_add(AUTH_FAILURE_WINDOW_SECS);
                    if now >= ends || now < entry.window_start {
                        self.table.remove(&src);
                    }
                }
                continue;
            }
            // Earliest window_end > now: stop in O(1) when earliest window is live.
            // Pop only if the top entry is stale (already removed/restarted)
            // or invalidated by a clock step-back (`now < entry.window_start`).
            let drop_front = match self.table.get(src) {
                None => true,
                Some(entry) => {
                    let ends = entry.window_start.saturating_add(AUTH_FAILURE_WINDOW_SECS);
                    ends != window_end || now < entry.window_start
                }
            };
            if !drop_front {
                break;
            }
            let Some(std::cmp::Reverse((_, src))) = self.expiry_queue.pop() else {
                break;
            };
            if let Some(entry) = self.table.get(&src)
                && now < entry.window_start
            {
                self.table.remove(&src);
            }
        }
    }
}

/// Per-container table of failed key attempts per source. Every operation
/// takes one lock and O(log N) amortized work: a failure arriving while the
/// table is full pops only expired minimum-`window_end` entries from a min-heap
/// and returns `Untracked` in O(1) when the earliest window is still live.
#[derive(Debug)]
pub struct AuthFailureGuard {
    state: std::sync::Mutex<AuthFailureState>,
    untracked_total: std::sync::atomic::AtomicU64,
}

impl Default for AuthFailureGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthFailureGuard {
    /// An empty table.
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(AuthFailureState::default()),
            untracked_total: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, AuthFailureState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// May `source` present a key at `now`? An expired window is dropped.
    pub fn check(&self, source: &str, now: i64) -> AuthGate {
        let mut state = self.state();
        let Some(entry) = state.table.get(source).copied() else {
            return AuthGate::Allowed;
        };
        let ends = entry.window_start.saturating_add(AUTH_FAILURE_WINDOW_SECS);
        if now >= ends || now < entry.window_start {
            // Window over (or the clock stepped back past its start): forget.
            state.table.remove(source);
            return AuthGate::Allowed;
        }
        if entry.failures >= AUTH_FAILURE_LIMIT {
            AuthGate::Refused {
                retry_after_secs: ends - now,
            }
        } else {
            AuthGate::Allowed
        }
    }

    /// Count one failed attempt by `source` at `now`.
    pub fn record_failure(&self, source: &str, now: i64) -> AuthFailureRecord {
        let mut state = self.state();
        let restarted = if let Some(entry) = state.table.get_mut(source) {
            let ends = entry.window_start.saturating_add(AUTH_FAILURE_WINDOW_SECS);
            if now >= ends || now < entry.window_start {
                *entry = AuthFailures {
                    window_start: now,
                    failures: 1,
                };
                true
            } else {
                entry.failures = entry.failures.saturating_add(1);
                return if entry.failures == AUTH_FAILURE_LIMIT {
                    AuthFailureRecord::LockedOut
                } else {
                    AuthFailureRecord::Counted(entry.failures)
                };
            }
        } else {
            false
        };
        if restarted {
            state.push_expiry(
                now.saturating_add(AUTH_FAILURE_WINDOW_SECS),
                source.to_string(),
            );
            return AuthFailureRecord::Counted(1);
        }
        if state.table.len() >= AUTH_FAILURE_MAX_SOURCES {
            state.prune_expired_front(now);
        }
        if state.table.len() >= AUTH_FAILURE_MAX_SOURCES {
            let untracked_total = self
                .untracked_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .saturating_add(1);
            return AuthFailureRecord::Untracked { untracked_total };
        }
        let key = source.to_string();
        state.table.insert(
            key.clone(),
            AuthFailures {
                window_start: now,
                failures: 1,
            },
        );
        state.push_expiry(now.saturating_add(AUTH_FAILURE_WINDOW_SECS), key);
        AuthFailureRecord::Counted(1)
    }

    /// A correct key from `source`: forget its failures.
    pub fn record_success(&self, source: &str) {
        self.state().table.remove(source);
    }

    /// Sources currently tracked (tests and diagnostics).
    pub fn tracked_sources(&self) -> usize {
        self.state().table.len()
    }
}

// The static gate regexes cannot fail to compile; the `Option` + fail-closed
// arms below exist only to satisfy the no-unwrap/no-expect charter lints.
static SQL_BANNED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let alt = SQL_BANNED.join("|");
    Regex::new(&format!(r"\b(?:{alt})\b")).ok()
});
static SQL_LIMIT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\blimit\s+(-?\d+)(\s*,\s*-?\d+)?\s*$").ok());

/// First SQL identifier token of an already-lowercased query (letters, digits,
/// underscores) so `select_foo` / `select1` cannot match `select`.
fn first_word(q: &str) -> &str {
    let end = q
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(q.len(), |(i, _)| i);
    &q[..end]
}

/// legacy: `_is_safe_sql` (handler.py:220-253) — read-only gate (hardened
/// 2026-07-02; Wave-42 single-quote, control-char, dollar-quote & `files(...)`
/// hardening). Rules, all fail-closed:
/// 1. NO CONTROL CHARS outside `\t`, `\n`, `\r`, and SINGLE STATEMENT: one
///    trailing ';' is stripped; ANY remaining ';' rejects (closes the
///    "select 1; <unlisted mutator>" chaining gap).
/// 2. NO SQL COMMENTS ('--' or '/*'): keeps the banned-word scan honest.
/// 3. First WORD must be an allowed read-only keyword (not just a prefix,
///    so "explainx ..." / "selector ..." are rejected).
/// 4. No core SQL mutator (`SQL_BANNED[..16]`) anywhere (even inside quotes),
///    and no operational mutator (`SQL_BANNED[16..]`) or QuestDB `files(...)`
///    filesystem enumeration call outside single-quoted string literals
///    (unclosed `'`/`"` quotes, backticks, or bare `$` dollar-quotes fail
///    closed).
pub fn is_safe_sql(query: &str) -> bool {
    static SQL_CORE_BANNED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let alt = SQL_BANNED[..16].join("|");
        Regex::new(&format!(r"\b(?:{alt})\b")).ok()
    });

    /// Replace single-quoted SQL string literals (handling `''` escapes) with
    /// spaces so data values like `'resume'` do not trip operational keyword
    /// bans, while explicitly lexing double-quoted SQL identifiers (`"..."`,
    /// handling `""` escapes) so a `'` inside `"'"` can NEVER enter
    /// single-quoted string mode and hide real SQL tokens. Emits double-quoted
    /// identifier contents delimited by spaces so `"files"('/')` and
    /// `"flush_query_cache"()` remain visible. Returns `None` (fail closed) on
    /// unterminated `'` / `"` quotes, backticks, or bare `$` dollar-quotes
    /// (`$$` / `$tag$`).
    fn strip_single_quoted_literals(input: &str) -> Option<String> {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\'' => {
                    out.push(' ');
                    let mut closed = false;
                    while let Some(inner) = chars.next() {
                        if inner == '\'' {
                            if matches!(chars.peek(), Some('\'')) {
                                chars.next();
                            } else {
                                closed = true;
                                break;
                            }
                        }
                    }
                    if !closed {
                        return None;
                    }
                    out.push(' ');
                }
                '"' => {
                    out.push(' ');
                    let mut closed = false;
                    while let Some(inner) = chars.next() {
                        if inner == '"' {
                            if matches!(chars.peek(), Some('"')) {
                                chars.next();
                                out.push(' ');
                            } else {
                                closed = true;
                                break;
                            }
                        } else {
                            out.push(inner);
                        }
                    }
                    if !closed {
                        return None;
                    }
                    out.push(' ');
                }
                '`' | '$' => return None,
                _ => out.push(ch),
            }
        }
        Some(out)
    }

    /// True when `unquoted` (already lowercased) invokes QuestDB's `files(...)`
    /// table function (`\bfiles[\s\p{Cc}]*\(`), preventing host filesystem
    /// enumeration via ASCII, Unicode NBSP, or control-char separators.
    fn calls_files_table_fn(unquoted: &str) -> bool {
        let mut start = 0;
        while let Some(rel) = unquoted[start..].find("files") {
            let at = start + rel;
            let end = at + "files".len();
            let before_ok = unquoted[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            if before_ok
                && unquoted[end..]
                    .chars()
                    .find(|c| !(c.is_whitespace() || c.is_control()))
                    .is_some_and(|c| c == '(')
            {
                return true;
            }
            start = end;
        }
        false
    }

    // Fail closed on any control character outside ordinary SQL whitespace
    // (`\t`, `\n`, `\r`) before `.trim()` could strip leading/trailing `\x0b`.
    if query
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return false;
    }
    let mut q = query.trim().to_lowercase();
    if q.is_empty() {
        return false;
    }
    // Rule 1 — single statement: strip ONE trailing ';', reject any other.
    if let Some(stripped) = q.strip_suffix(';') {
        q = stripped.trim_end().to_string();
    }
    if q.is_empty() || q.contains(';') {
        return false;
    }
    // Rule 2 — no comments.
    if q.contains("--") || q.contains("/*") {
        return false;
    }
    // Rule 3 — allowed first word.
    if !SQL_ALLOWED_PREFIXES.contains(&first_word(&q)) {
        return false;
    }
    // Rule 4 — balanced quotes + no `files(...)` + no banned keywords.
    // Core SQL DML/DDL mutators (`SQL_BANNED[..16]`) remain fail-closed even
    // inside single-quoted literals (defense in depth matching
    // `qdb_console_proxy`), while operational keywords (`SQL_BANNED[16..]`,
    // e.g. `'resume'`) and `files(...)` are scanned outside single-quoted
    // literals.
    let Some(unquoted) = strip_single_quoted_literals(&q) else {
        return false;
    };
    if calls_files_table_fn(&unquoted) {
        return false;
    }
    match (SQL_CORE_BANNED_RE.as_ref(), SQL_BANNED_RE.as_ref()) {
        (Some(core_re), Some(all_re)) => !core_re.is_match(&q) && !all_re.is_match(&unquoted),
        _ => false,
    }
}

/// legacy: `_cap_sql_rows` (handler.py:256-278) — enforce a server-side row
/// cap on an already-validated read-only query. A trailing `LIMIT n` above
/// the cap, `LIMIT -n` with `n > cap`, or `LIMIT lo, hi` with `hi - lo > cap`
/// is clamped to the cap; a SELECT/WITH query with no trailing LIMIT gets
/// `LIMIT <cap>` appended. SHOW/EXPLAIN are left untouched.
pub fn cap_sql_rows_with(query: &str, cap: i64) -> String {
    let cap = cap.max(1);
    let mut q = query.trim();
    if let Some(stripped) = q.strip_suffix(';') {
        q = stripped.trim_end();
    }
    if let Some(re) = SQL_LIMIT_RE.as_ref()
        && let Some(m) = re.captures(q)
    {
        let start = m.get(0).map_or(q.len(), |g| g.start());
        let lo_str = m.get(1).map_or("", |g| g.as_str());
        let hi_opt = m.get(2).map(|g| {
            g.as_str()
                .trim_start_matches(|c: char| c == ',' || c.is_whitespace())
        });
        if let Some(hi_str) = hi_opt {
            // Range form `LIMIT lo, hi`: only same-sign ranges have a bounded
            // row span (QuestDB treats positive lo + negative hi as [lo, N+hi),
            // which would dump the whole table). Rewrite mixed-sign to `LIMIT cap`.
            let clamped = match (lo_str.parse::<i64>(), hi_str.parse::<i64>()) {
                (Ok(lo), Ok(hi)) if (lo >= 0) == (hi >= 0) && hi.saturating_sub(lo) <= cap => {
                    return q.to_string();
                }
                (Ok(lo), Ok(hi)) if (lo >= 0) == (hi >= 0) => {
                    format!("{}LIMIT {lo}, {}", &q[..start], lo.saturating_add(cap))
                }
                _ => format!("{}LIMIT {cap}", &q[..start]),
            };
            return clamped;
        }
        if lo_str.starts_with('-') {
            // Negative tail form `LIMIT -n`: keep when |n| <= cap, else clamp to -cap.
            let over = lo_str.parse::<i64>().map_or(true, |n| n < -cap);
            if over {
                return format!("{}LIMIT -{cap}", &q[..start]);
            }
            return q.to_string();
        }
        // Positive `LIMIT n`: clamp when n > cap (or overflow).
        let over = lo_str.parse::<i64>().map_or(true, |n| n > cap);
        if over {
            return format!("{}LIMIT {cap}", &q[..start]);
        }
        return q.to_string();
    }
    let lowered = q.to_lowercase();
    if matches!(first_word(&lowered), "select" | "with") {
        return format!("{q} LIMIT {cap}");
    }
    q.to_string()
}

/// legacy default-arg form: `_cap_sql_rows(query)` with `cap=_SQL_MAX_ROWS`.
pub fn cap_sql_rows(query: &str) -> String {
    cap_sql_rows_with(query, SQL_MAX_ROWS)
}

/// legacy: `_mint_qdb_link_token` (handler.py:281-291).
///
/// hmac token wire contract (byte-exact with the legacy oracle,
/// handler.py:281-291, and with the sibling `questdb-console-front` Lambda
/// which VERIFIES this token constant-time against the SAME SSM control
/// secret):
///   * `exp = now_epoch + ttl` — integer unix seconds, base-10, no padding;
///   * message = `"qdblink|<exp>"` (ASCII, pipe separator, decimal exp);
///   * sig = HMAC-SHA256(key = UTF-8 secret bytes, message) hex-encoded in
///     LOWERCASE (legacy `.hexdigest()`);
///   * token = `"<exp>.<sig>"`.
///
/// One-click console link: dies in `QDB_LINK_TTL_SECS` (90s); the console
/// front swaps it for a 12h session cookie.
pub fn mint_qdb_link_token(secret: &str, now_epoch: i64, ttl: i64) -> String {
    let exp = now_epoch + ttl;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, format!("qdblink|{exp}").as_bytes());
    let mut sig = String::with_capacity(64);
    for byte in tag.as_ref() {
        // Cold path — per-byte formatting is fine here.
        sig.push_str(&format!("{byte:02x}"));
    }
    format!("{exp}.{sig}")
}

/// legacy default-arg form: `_mint_qdb_link_token(secret, now_epoch)` with
/// `ttl=_QDB_LINK_TTL_SECS`.
pub fn mint_qdb_link_token_default_ttl(secret: &str, now_epoch: i64) -> String {
    mint_qdb_link_token(secret, now_epoch, QDB_LINK_TTL_SECS)
}

// -------------------------------------------------------------- more constants

// ---- `REST_LAT_QUERY_MAX_SECS` is RETIRED 2026-09-17 ----
//
// The 4-second `--max-time` budget on the ONE `rest_fetch_audit` percentile
// curl in `LATENCY_COMMANDS`. That curl is gone (the ninth retired-table read
// in `operator_control_commands.rs`; full record in
// `no-rest-except-live-feed-2026-06-27.md` §12.12's dated correction), so a
// budget sized for it is a number that no longer bounds anything.
//
// The rule it encoded is KEPT and is why this tombstone exists rather than a
// silent deletion: every on-box curl in a command array carries its own
// `--max-time`, and the tab's `LATENCY_TIMEOUT_SECS` must stay above their sum
// plus SSM registration. Adding a query back means adding a budget back and
// re-deriving that total — never reusing this figure, which was fitted to a
// query nobody will write again.

/// legacy: `_FEED_API_UNREACHABLE` (handler.py:636-638) — verbatim.
pub const FEED_API_UNREACHABLE: &str =
    "app API unreachable on the box (curl to 127.0.0.1:3001 failed — is the app running?)";

/// legacy: `_BOX_UNREACHABLE` (handler.py:639) — verbatim.
pub const BOX_UNREACHABLE: &str = "box unreachable (SSM offline or instance stopped)";

// ---- `REST_AUDIT_UNPARSEABLE` / `REST_AUDIT_ABSENT` are RETIRED 2026-09-17 ----
//
// The two sentences that kept the console's pull line honest, by separating
// THREE outcomes the console had once folded into one: the query ran and
// returned nothing (a real zero), the query answered with something
// unreadable (a shape failure), and the snapshot carried no line at all (a
// malformed answer). Only the first was ever "zero pulls today".
//
// They retire with the pull line itself — `rest_fetch_audit` has no writer
// after the operator's SOCKETS-ONLY narrowing (§12.10; §12.11 names the reads
// REMOVE; the console decision is §12.12).
//
// The THREE-OUTCOME RULE they encoded is NOT retired and is the durable part:
// an absent field, an unparseable field and a genuinely empty one are three
// different facts, and collapsing them into a confident zero is the exact
// false-OK that produced the 2026-09-08 false alarm recorded in
// `parse_feeds_view` below. Any future surface that reports a count read off
// the box owes the same three-way split.

/// SSM RunCommand poll budget for the feeds tab.
///
/// RE-DERIVED 2026-09-17. The superseded 28.0 was correct arithmetic for a
/// four-curl array: 8s + 8s (app `/api/feeds` + `/api/feeds/health`) + 4s + 4s
/// (the two `rest_fetch_audit` reads) = 24s, plus SSM registration → 28s.
/// Both audit reads were removed with the per-minute REST legs
/// (`no-rest-except-live-feed-2026-06-27.md` §12.12), leaving:
///
///   8 + 8 = 16s of curl + SSM registration ≈ 18-20s worst case.
///
/// 20.0 keeps the SAME 4s margin over the curl sum that the 28.0 had over 24.
/// The budget MUST exceed the sum of every `--max-time` in
/// `FEEDS_VIEW_COMMANDS`, and the test parses them rather than copying a
/// number — adding a curl without raising the budget fails the build.
pub const FEEDS_TIMEOUT_SECS: f64 = 20.0;

/// legacy: `_MAIN_SHA_TTL_SECS = 60.0` (handler.py:875).
pub const MAIN_SHA_TTL_SECS: f64 = 60.0;
/// legacy: `_MAIN_SHA_MAX_AGE_SECS = 600.0` (handler.py:879) — on sustained
/// GitHub failure the cached main-HEAD value must not be served forever; past
/// this hard max-age a failed refresh degrades to "unknown".
pub const MAIN_SHA_MAX_AGE_SECS: f64 = 600.0;

/// The single-page operator portal — BYTE-IDENTICAL to the RAW pre-footer
/// legacy `_console_html()` template (handler.py:1510+; extracted verbatim
/// from the running oracle before the legacy source is deleted in this PR —
/// sha256 identity is ratcheted in the test module). The provenance footer is
/// spliced in at serve time by [`html_resp`], mirroring legacy
/// `_html_resp()`'s `html.replace("</body>", footer + "\n</body>", 1)`.
pub const CONSOLE_HTML: &str = include_str!("operator_control_console.html");

// --------------------------------------------------------- legacy-parity glue

/// legacy `bool(x)` truthiness for JSON values (`bool(payload.get("force",
/// False))`): null/absent → false, numbers → != 0, strings/arrays/objects →
/// non-empty.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// legacy `str(payload.get(key, "")).strip()` for the string fields the
/// router reads (action / confirm / command_id / query). Ledger deviation: a
/// NON-STRING value (e.g. a JSON number) falls to "" instead of the legacy runtime's
/// `str()`-ification ("5" / "True") — untested edge, every real caller sends
/// strings.
fn payload_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
}

/// legacy `urllib.parse.quote(s)` with the default `safe='/'`: unreserved
/// ALPHA / DIGIT / `_.-~` plus `/` pass through; every other byte of the
/// UTF-8 encoding is `%XX` (uppercase hex) — pinned by the captured
/// `sql_commands_example` oracle golden.
fn url_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                // Cold path — per-byte formatting is fine here.
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// legacy `round(x, 1)` byte-parity: both operate on the same IEEE double
/// with round-half-to-even of the true decimal expansion (verified vectors:
/// 5200.55 → 5200.6, 1450.04 → 1450.0).
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

/// legacy `html.escape(s)` (quote=True): `&` first, then `< > " '`.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Last `n` CHARS of a string — legacy `s[-1500:]` slicing semantics
/// (char-boundary safe on UTF-8).
fn last_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

/// First `n` CHARS — legacy `s[:500]` slicing semantics.
fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// The hex gate regex cannot fail to compile; the `Option` + fail-closed arm
// exists only to satisfy the no-unwrap/no-expect lints.
static HEX_SHA_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{7,40}$").ok());

// ---- `TOKEN_RE` / `is_token` / `parse_num` are RETIRED 2026-09-17 ----
//
// All three existed for `parse_rest_lat_row` and the `rest_fetch_audit`
// parsers above it, which went with the per-minute REST legs
// (`no-rest-except-live-feed-2026-06-27.md` §12.12 and its dated correction).
// `is_token` gated `<feed>`/`<leg>` symbols and `parse_num` turned
// `""`/`null`/`NaN` into `None` so a percentile that the database could not
// compute never became a plausible number.
//
// What holds in their place:
//   * the page escapes every feed name it renders (`esc()`), and since
//     2026-12-24 no feed name reaches a shell line (the on/off action and its
//     `FEED_NAME_RE` gate are gone).
//   * `parse_ws_lag_rows` drops a malformed Prometheus line rather than
//     defaulting it, and `prom_label` returns `None` instead of falling back
//     to connection 0.
//
// A future parser needing either must re-derive it against its own input.
// Reviving these verbatim would import a charset fitted to a wire format
// (the on-box CSV) that no longer exists.

// ------------------------------------------------------------------ view snap

/// legacy: `_parse_feed_counts` (handler.py:357-372) — parse a *_BY_FEED
/// value (';'-joined QuestDB CSV rows like `"dhan",123;"groww",45;`) into
/// {feed: count_str}. Malformed fragments are skipped; an empty/absent value
/// yields {} (the UI then shows nothing rather than fabricated zeros).
///
/// The `"groww"` in that example and in this module's parser fixtures is NOT
/// stale after the 2026-08-21 feed removal: the `feed` column is part of every
/// persisted DEDUP key, and the historical `feed='groww'` rows are retained
/// (SEBI never-delete), so a GROUP BY feed genuinely still returns them. The
/// parser must keep handling any feed label it is handed, known or retired.
pub fn parse_feed_counts(raw: &str) -> Value {
    let mut out = serde_json::Map::new();
    for part in raw.split(';') {
        let part = part.trim();
        let Some((name, cnt)) = part.split_once(',') else {
            continue;
        };
        let name = name.trim().trim_matches('"');
        let cnt = cnt.trim().trim_matches('"');
        if !name.is_empty() && !cnt.is_empty() {
            out.insert(name.to_string(), Value::String(cnt.to_string()));
        }
    }
    Value::Object(out)
}

/// legacy: `_sum_counts` (handler.py:375-380) — sum the parseable
/// non-negative integer count strings; "" when NONE parsed (box stopped /
/// QuestDB down) — the hero then shows nothing rather than a fabricated 0.
pub fn sum_counts(vals: &[&str]) -> String {
    let mut sum: u128 = 0;
    let mut any = false;
    for v in vals {
        let t = v.trim();
        // legacy `.isdigit()` then arbitrary-precision int(); u128 covers any
        // real count (ledger deviation: a >u128 digit string is skipped).
        if !t.is_empty()
            && t.chars().all(|c| c.is_ascii_digit())
            && let Ok(n) = t.parse::<u128>()
        {
            sum = sum.saturating_add(n);
            any = true;
        }
    }
    if any { sum.to_string() } else { String::new() }
}

/// legacy: `_parse_view` (handler.py:383-418) — parse the labeled snapshot
/// stdout into the structured view dict.
pub fn parse_view(stdout: &str) -> Value {
    let mut fields: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut in_errors = false;
    for line in stdout.lines() {
        if line == "ERRORS_BEGIN" {
            in_errors = true;
            continue;
        }
        if line == "ERRORS_END" {
            in_errors = false;
            continue;
        }
        if in_errors {
            if !line.trim().is_empty() {
                errors.push(Value::String(line.trim_end().to_string()));
            }
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            fields.insert(key.trim().to_string(), val.trim().to_string());
        }
    }
    let get = |k: &str| fields.get(k).cloned().unwrap_or_default();
    let (ticks, depth) = (get("TICKS_TODAY"), get("DEPTH_TODAY"));
    let dedup_keys = get("DEDUP_KEYS");
    let dedup_keys = if !dedup_keys.is_empty() && dedup_keys.bytes().all(|b| b.is_ascii_digit()) {
        dedup_keys
    } else {
        String::new()
    };
    json!({
        "app": get("APP"),
        // Rows captured today by the LIVE socket lane — the two live tables,
        // per table + per feed. See VIEW_COMMANDS.
        //
        // 2026-09-03: `contracts` is GONE from all three fields, not zeroed.
        // `rest_option_contract_1m` has had no DDL caller and no writer since
        // the 2026-08-21 Groww removal, so a "contracts: 0" bar would have
        // said *the leg captured nothing today* about a leg that no longer
        // exists — and a zero an operator cannot distinguish from a real
        // outage is worse than an absent field. Rationale + the measurement
        // live on VIEW_COMMANDS in operator_control_commands.rs.
        //
        // ⚠ 2026-09-17: these fields are RE-POINTED, not merely renamed. They
        // read `rest_spot_1m` / `rest_option_chain_1m` until the operator's
        // SOCKETS-ONLY narrowing removed both writers
        // (`no-rest-except-live-feed-2026-06-27.md` §12.10; the decision and
        // its alternatives are §12.12). Both tables are RETAINED and hold real
        // history, so these queries did not ERROR — they returned a permanent
        // zero for `today()`, which is the 2026-09-03 paragraph above arriving
        // a second time and in its worse form. The names move WITH the
        // queries: a re-pointed read under its old name is the stale-name trap
        // §12.8(a)/§12.9(a) record, and an operator reading "spot" would
        // believe they were looking at the retired REST leg.
        "rows_today": {"ticks": ticks, "depth": depth},
        "rows_today_total": sum_counts(&[&ticks, &depth]),
        "rows_by_feed": {
            "ticks": parse_feed_counts(&get("TICKS_BY_FEED")),
        },
        // Upsert-key count for `ticks` — FIVE columns
        // (ts, security_id, segment, capture_seq, feed), per
        // `tick_persistence::DEDUP_KEY_TICKS` and pinned by
        // `questdb_init_script_guard.rs`. The expectation moves 4 → 5 with the
        // re-point; keeping the 4 would have shown a red "DEDUP disabled /
        // schema drift" shield on a perfectly healthy box, every day.
        "dedup_key_columns": dedup_keys,
        "recent_errors": errors,
    })
}

// --------------------------------------------------------------- latency snap

/// legacy: `_avg_ns` (handler.py:486-493) — sum/count → average nanoseconds,
/// or None if no samples or any operand/result is non-finite.
pub fn avg_ns(sum_v: &str, count_v: &str) -> Option<f64> {
    let s: f64 = sum_v.trim().parse().ok()?;
    let c: f64 = count_v.trim().parse().ok()?;
    if !s.is_finite() || !c.is_finite() || c <= 0.0 {
        return None;
    }
    let avg = s / c;
    avg.is_finite().then_some(avg)
}

// ---- `parse_rest_lat_row` is RETIRED 2026-09-17 ----
//
// It parsed one `<feed>,<leg>,<ok_rows>,<p50>,<p99>` line out of the
// `RESTLAT_ROW=` stream. Its producer — the `rest_fetch_audit` percentile
// curl — was removed with the per-minute REST legs
// (`no-rest-except-live-feed-2026-06-27.md` §12.12, dated correction), so
// nothing emits that prefix any more.
//
// The DISCIPLINE it carried is preserved by its siblings and is restated here
// because it is the durable half: a malformed on-box line yielded `None` and
// the row was DROPPED — never defaulted, never half-parsed into a plausible
// wrong number. `parse_ws_lag_rows` and `parse_feed_counts` still hold that
// line, and any future latency parser must.

/// legacy: `sec_to_ms` inside `_parse_latency` (handler.py:567-571) —
/// `f"{float(s) * 1000:.1f}"`, "" on unparseable.
fn sec_to_ms(s: &str) -> String {
    s.trim()
        .parse::<f64>()
        .ok()
        .map(|seconds| seconds * 1000.0)
        .filter(|milliseconds| milliseconds.is_finite())
        .map(|milliseconds| format!("{milliseconds:.1}"))
        .unwrap_or_default()
}

/// Extract a label's value from a Prometheus series line.
///
/// `tv_dhan_ws_lag_ms_bucket{connection="3",le="250"} 17` → `("3")` for
/// `connection`. Returns `None` when the label is absent, which is how a
/// malformed or unexpected line is DROPPED rather than defaulted into
/// connection 0 and silently merged with a real socket's samples.
fn prom_label<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let needle = format!("{label}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// The finite numeric sample at the end of a Prometheus series line.
fn prom_value(line: &str) -> Option<f64> {
    line.rsplit_once(' ')
        .and_then(|(_, v)| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// Parse a Prometheus histogram `le` bucket label: accepts exact `"+Inf"`
/// (`f64::INFINITY`) or a finite `f64`, rejecting `NaN`, `-Inf`, and garbage.
fn parse_prom_le(le: &str) -> Option<f64> {
    if le == "+Inf" {
        return Some(f64::INFINITY);
    }
    let bound = le.parse::<f64>().ok()?;
    bound.is_finite().then_some(bound)
}

/// Per-connection `{connection, samples, p50_ms, p99_ms}` rows from the raw
/// `tv_dhan_ws_lag_ms` histogram lines.
///
/// # Why the percentiles are computed here and not in shell
///
/// A histogram is exposed as cumulative `_bucket{le=…}` series plus `_sum` and
/// `_count`. Deriving a percentile means finding the first bucket whose
/// cumulative count reaches `q × total`. Doing that in awk on the box would
/// produce a number that LOOKS right when the bucket walk is subtly wrong —
/// precisely the failure this panel exists to end.
///
/// # The resolution limit, which the panel must state
///
/// The value returned is the bucket's UPPER BOUND, so it OVER-estimates within
/// a bucket: a p99 of 250 means "at or below 250 ms", not "250 ms". Combined
/// with the ±1 s floor from Dhan's whole-second timestamps, this is an outage
/// and drift signal, never a precision instrument. `+Inf` is reported as-is
/// rather than as a number, because a p99 in the overflow bucket means the true
/// value is unbounded above and printing the largest finite bound would be a
/// lie in the safe direction.
fn parse_ws_lag_rows(raw: &[String]) -> Vec<Value> {
    use std::collections::BTreeMap;
    /// One socket's raw series, gathered before any arithmetic.
    #[derive(Default)]
    struct Conn {
        buckets: BTreeMap<String, f64>,
        count: f64,
        endpoint: Option<String>,
        instruments: Option<f64>,
        frames: Option<f64>,
        tick_age_secs: Option<f64>,
        never_received: bool,
        receive_buffer_bytes: Option<u32>,
    }
    let mut per_conn: BTreeMap<u32, Conn> = BTreeMap::new();

    for line in raw {
        let Some(conn) = prom_label(line, "connection") else {
            continue;
        };
        // A numeric slot, never a string key: "10" must sort AFTER "9", and
        // the `unknown` bucket the drain degrades into is not a socket.
        let Ok(slot) = conn.parse::<u32>() else {
            continue;
        };
        let Some(value) = prom_value(line) else {
            continue;
        };
        let entry = per_conn.entry(slot).or_default();
        if let Some(endpoint) = prom_label(line, "endpoint") {
            entry.endpoint = Some(endpoint.to_string());
        }
        if line.starts_with("tv_dhan_ws_lag_ms_bucket") {
            if let Some(le) = prom_label(line, "le")
                && parse_prom_le(le).is_some()
            {
                entry.buckets.insert(le.to_string(), value);
            }
        } else if line.starts_with("tv_dhan_ws_lag_ms_count") {
            entry.count = value;
        } else if line.starts_with("tv_dhan_ws_conn_instruments") {
            entry.instruments = Some(value);
        } else if line.starts_with("tv_dhan_ws_conn_frames") {
            entry.frames = Some(value);
        } else if line.starts_with("tv_dhan_ws_receive_buffer_bytes{") {
            // Linux SO_RCVBUF returns a positive signed integer, or the
            // emitter reports -1 when the socket cannot be sampled.
            entry.receive_buffer_bytes =
                (value >= 1.0 && value <= f64::from(i32::MAX) && value.fract() == 0.0)
                    .then_some(value as u32);
        } else if line.starts_with("tv_dhan_ws_conn_tick_age_secs") {
            // The drain publishes -1 for "never delivered"; that is an
            // absence, not a negative age, and must not render as a number.
            entry.never_received = value == -1.0;
            entry.tick_age_secs = (value.is_finite() && value >= 0.0).then_some(value);
        }
    }

    per_conn
        .into_iter()
        // A socket with measured ticks OR published stats gets a row. A bare
        // zero-count histogram with nothing else is a series the exporter
        // pre-registered, not a socket that exists.
        .filter(|(_, c)| {
            c.count > 0.0
                || c.instruments.is_some()
                || c.frames.is_some()
                || c.endpoint.is_some()
                || c.receive_buffer_bytes.is_some()
        })
        .map(|(slot, c)| {
            // Sort by numeric bound with a strict total order; `+Inf` sorts last.
            let mut bounds: Vec<(f64, &String, f64)> = c
                .buckets
                .iter()
                .filter_map(|(le, cum)| parse_prom_le(le).map(|bound| (bound, le, *cum)))
                .collect();
            bounds.sort_by(|a, b| a.0.total_cmp(&b.0));

            let count = c.count;
            let quantile = |q: f64| -> Value {
                if count <= 0.0 {
                    // No ticks measured: there is no percentile, and a zero
                    // here would read as "instant delivery".
                    return Value::Null;
                }
                let target = q * count;
                // The bucket's `le` STRING is deliberately unused here — the
                // decision below is made on the PARSED value's finiteness, for
                // the reason spelled out in the comment inside the branch. It
                // stays in the tuple because `bounds` is also the sort key
                // carrier; binding it as `_le` keeps that shape while telling
                // the compiler (and `-D warnings`, which `Build & Verify` runs)
                // that the omission is deliberate rather than an oversight.
                for (bound, _le, cum) in &bounds {
                    if *cum >= target {
                        // NOT `le.parse().is_err()`: Rust parses "+Inf" as a
                        // VALID f64 infinity, so an Err branch here never
                        // fires — and `serde_json` cannot encode infinity, so
                        // the overflow bucket would silently render as `null`
                        // and the panel would show a blank cell for the worst
                        // case it exists to expose. Test the finiteness of the
                        // parsed value instead.
                        return if bound.is_finite() {
                            json!(*bound)
                        } else {
                            // Unbounded above. A string so the page cannot
                            // render it as a finite number.
                            json!("+Inf")
                        };
                    }
                }
                Value::Null
            };

            json!({
                "connection": slot.to_string(),
                "endpoint": c.endpoint,
                "instruments": c.instruments,
                "frames": c.frames,
                "tick_age_secs": c.tick_age_secs,
                "never_received": c.never_received,
                "receive_buffer_bytes": c.receive_buffer_bytes,
                "samples": count,
                "p50_ms": quantile(0.50),
                "p99_ms": quantile(0.99),
            })
        })
        .collect()
}

/// legacy: `_parse_latency` (handler.py:535-585) — parse the labeled latency
/// snapshot. WSLAT_RAW lines carry the per-socket live delivery-lag histogram
/// and gauges; the METRICS block carries the dormant order-placement
/// histogram. Empty stdout (box stopped) degrades to an empty table + blank
/// shields — the page says so honestly instead of fabricating numbers.
///
/// 2026-09-17: the `RESTLAT_ROW=` aggregate is no longer parsed — its
/// `rest_fetch_audit` producer went with the per-minute REST legs.
pub fn parse_latency(stdout: &str) -> Value {
    let mut metrics: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut fields: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut ws_raw: Vec<String> = Vec::new();
    let mut in_metrics = false;
    for line in stdout.lines() {
        // 2026-09-17: the `RESTLAT_ROW=` arm is GONE with its producer. An
        // older Lambda build still emitting the prefix now falls through to
        // the generic `k=v` arm below and lands in `fields`, where nothing
        // reads it — ignored, never rendered, and never surfaced as a
        // latency row sourced from a table with no writer.
        if let Some(raw) = line.strip_prefix("WSLAT_RAW=") {
            ws_raw.push(raw.to_string());
            continue;
        }
        if line == "METRICS_BEGIN" {
            in_metrics = true;
            continue;
        }
        if line == "METRICS_END" {
            in_metrics = false;
            continue;
        }
        if in_metrics {
            let bits: Vec<&str> = line.split_whitespace().collect();
            if bits.len() == 2 {
                metrics.insert(bits[0].to_string(), bits[1].to_string());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let questdb_ms = fields
        .get("QDB_PROBE")
        .and_then(|body| serde_json::from_str::<Value>(body).ok())
        .filter(|reply| reply.get("error").is_none() && reply["dataset"] == json!([[1]]))
        .and_then(|_| fields.get("QDB"))
        .filter(|seconds| seconds.parse::<f64>().is_ok_and(|value| value >= 0.0))
        .map(|seconds| sec_to_ms(seconds))
        .unwrap_or_default();
    let order_avg = avg_ns(
        metrics
            .get("tv_order_placement_duration_ns_sum")
            .map_or("", String::as_str),
        metrics
            .get("tv_order_placement_duration_ns_count")
            .map_or("", String::as_str),
    );
    json!({
        // 2026-09-17: the `rest_latency` field is GONE, not emptied. It
        // carried per-(feed, leg) "how fast after each minute closed"
        // percentiles from `rest_fetch_audit`; with no per-minute fetch left
        // to time, an always-`[]` field would read as "the pulls ran and were
        // never late" — the zero-an-operator-cannot-distinguish class this
        // file records twice above.
        // Per-SOCKET live-feed delivery lag. Empty list = the lane produced no
        // ticks (feed off, box stopped, or /metrics unreachable) — the page
        // says that rather than showing a comforting zero.
        "ws_latency": parse_ws_lag_rows(&ws_raw),
        "questdb_ms": questdb_ms,
        "clock_skew_ms": sec_to_ms(fields.get("SKEW").map_or("", String::as_str)),
        "order_place_avg_ns": order_avg.map(round1),
    })
}

// --------------------------------------------------------------- storage snap

/// legacy: `_parse_storage` (handler.py:598-614) — parse df/du output into
/// disk_used/free/pct + db_size.
pub fn parse_storage(stdout: &str) -> Value {
    let mut fields: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let g = |k: &str| {
        fields
            .get(k)
            .map_or(String::new(), |v| v.replace('G', "").trim().to_string())
    };
    json!({
        "disk_used_gb": g("DISK_USED"),
        "disk_free_gb": g("DISK_FREE"),
        "disk_pct": fields.get("DISK_PCT").cloned().unwrap_or_default(),
        "db_size_gb": g("DB_SIZE"),
    })
}

// ----------------------------------------------------------------- feeds card

/// legacy: `_extract_marked_json` (handler.py:688-699) — extract + parse the
/// JSON between two marker lines. Returns (parsed_or_Null, error_str); never
/// fabricates a payload.
pub fn extract_marked_json(stdout: &str, begin: &str, end: &str) -> (Value, String) {
    let mut raw = "";
    if stdout.contains(begin)
        && stdout.contains(end)
        && let Some((_, after)) = stdout.split_once(begin)
    {
        // legacy `.split(end, 1)[0]` of a string WITHOUT `end` (marker before
        // begin) returns the whole remainder — mirrored by map_or below.
        raw = after.split_once(end).map_or(after, |(mid, _)| mid).trim();
    }
    if raw.is_empty() || raw.contains("TV_CURL_FAILED") {
        return (Value::Null, FEED_API_UNREACHABLE.to_string());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => (v, String::new()),
        Err(_) => (Value::Null, "app API returned invalid JSON".to_string()),
    }
}

// ---- `parse_rest_audit` and `parse_rest_lat_hour` are RETIRED 2026-09-17 ----
//
// They turned the two `rest_fetch_audit` snapshot lines into
// `{feed: {outcome: count}}` and `{feed: {p50_ms, p99_ms}}`. Both sources are
// gone with the per-minute REST legs (§12.10 / §12.11 / §12.12).
//
// Their shared DISCIPLINE is not retired and binds every future snapshot
// parser here: charset-validate each fragment, SKIP anything malformed, and
// let an empty input yield an empty map — never a fabricated zero row. The
// caller, not the parser, decides what an empty map MEANS.
//
// `parse_feed_counts` below is the surviving example of that shape and is
// still in use by the Data tab.

/// legacy: `_parse_feeds_view` (handler.py:758-798) — parse the marked
/// feeds-view snapshot. On any failure the matching *_error field carries a
/// structured reason and the payload is Null — the UI renders the error
/// verbatim instead of defaulting to zeros. The REST-lane pulse rides the
/// same snapshot as labeled lines OUTSIDE the marker blocks.
pub fn parse_feeds_view(stdout: &str) -> Value {
    if stdout.trim().is_empty() {
        return json!({
            "feeds": null,
            "feeds_error": BOX_UNREACHABLE,
            "health": null,
            "health_error": BOX_UNREACHABLE,
            // Both fields are `null` + a STRUCTURED error, never an empty map.
            //
            // That shape is the 2026-09-08 lesson, kept after the third field
            // that taught it was retired with the REST legs: an empty map
            // renders as a SENTENCE ("no ... recorded today"), so a blind read
            // and a genuinely idle lane produce identical words. The operator
            // read that sentence for a whole morning while the lane was
            // healthy and flushing every minute.
            //
            // A false ALARM manufactured by an unreadable data path costs the
            // same thing a false OK does: trust in the surface. Any field
            // added here owes the same three-way split — see the retired
            // feeds-card tests in this file's test module for the full record.
        });
    }
    let (feeds, feeds_error) = extract_marked_json(stdout, "FEEDS_BEGIN", "FEEDS_END");
    let (health, health_error) =
        extract_marked_json(stdout, "FEEDS_HEALTH_BEGIN", "FEEDS_HEALTH_END");
    // ⚠ 2026-09-17: the labeled-line scan that stood here is REMOVED with the
    // only two lines it ever read — `REST_AUDIT=` and `REST_LAT_HOUR=`, both
    // sourced from `rest_fetch_audit`, whose writer went with the per-minute
    // REST legs (`no-rest-except-live-feed-2026-06-27.md` §12.12). Every
    // command in `FEEDS_VIEW_COMMANDS` now emits marker-delimited JSON and
    // nothing else, so the scan had no input and its output had no reader:
    // a `HashMap` built on every call and dropped unread.
    //
    // TWO RULES it encoded, restated because re-adding a labeled line means
    // re-adding the scan and both are easy to miss the second time:
    //
    //   1. The scan MUST skip between the BEGIN/END markers. A '=' inside a
    //      JSON body is not a labeled line, and a body carrying one would
    //      otherwise register a phantom field.
    //   2. A field read that way owes the three-way ABSENT / UNPARSEABLE /
    //      GENUINELY-EMPTY split — see the unreachable arm above.
    json!({
        "feeds": feeds,
        "feeds_error": feeds_error,
        "health": health,
        "health_error": health_error,
    })
}

/// The SSM curl for one keyed `POST /api/{path}` on the box, its answer read
/// by [`parse_feed_toggle`]. `path` and `body` go into a shell line, so a
/// caller passes only text it has charset-checked: no quote, no space in
/// `path`, no `'` in `body`.
fn app_post_commands(path: &str, body: &str) -> Vec<String> {
    vec![
        "set +e".to_string(),
        // Wave-25: the app's POST routes require API bearer auth (`require_bearer_auth`).
        // Read `/tickvault/<env>/api/bearer-token` on-box (EC2 IAM role already grants
        // read-only SSM access) with bounded timeout, escape for curl `-K`, use unique
        // `chmod 600` temp files with EXIT trap so neither secret nor response leaks.
        "HDR=$(mktemp /tmp/tv-ft-hdr.XXXXXX); BODY=$(mktemp /tmp/tv-ft-body.XXXXXX); chmod 600 \"$HDR\" \"$BODY\"; trap 'rm -f \"$HDR\" \"$BODY\"' EXIT".to_string(),
        "ENV_NAME=\"${TV_ENVIRONMENT:-${ENVIRONMENT:-${TICKVAULT_ENV:-prod}}}\"; TOK=$(timeout 8 aws ssm get-parameter --region \"${AWS_REGION:-ap-south-1}\" --name \"/tickvault/${ENV_NAME}/api/bearer-token\" --with-decryption --query Parameter.Value --output text 2>/dev/null); TOK=${TOK//\\\\/\\\\\\\\}; TOK=${TOK//\\\"/\\\\\\\"}; [ -n \"$TOK\" ] && printf 'header = \"Authorization: Bearer %s\"\\n' \"$TOK\" > \"$HDR\"".to_string(),
        // -w %{http_code} captures the app's status; the body goes to a temp
        // file so status + body are cleanly separable in the labeled output.
        format!(
            "echo \"FEED_TOGGLE_STATUS=$(curl -sS --max-time 8 -K \"$HDR\" -o \"$BODY\" \
-w %{{http_code}} -X POST -H 'content-type: application/json' -d '{body}' \
http://127.0.0.1:3001/api/{path} 2>/dev/null)\""
        ),
        "rm -f \"$HDR\"".to_string(),
        "echo \"FEED_TOGGLE_BODY_BEGIN\"".to_string(),
        "cat \"$BODY\" 2>/dev/null; echo".to_string(),
        "echo \"FEED_TOGGLE_BODY_END\"".to_string(),
        "rm -f \"$BODY\"".to_string(),
    ]
}

/// legacy: `_parse_feed_toggle` (handler.py:838-861) — parse the toggle
/// result: the app's HTTP status + its JSON body passed through VERBATIM
/// (incl. the 409 Dhan-guard message). curl prints 000 when it could not
/// connect — reported as unreachable, never success.
pub fn parse_feed_toggle(stdout: &str) -> Value {
    if stdout.trim().is_empty() {
        return json!({"app_status": null, "app_response": null, "error": BOX_UNREACHABLE});
    }
    let mut status: Option<i64> = None;
    for line in stdout.lines() {
        if let Some(raw) = line.strip_prefix("FEED_TOGGLE_STATUS=") {
            let raw = raw.trim();
            if !raw.is_empty()
                && raw.chars().all(|c| c.is_ascii_digit())
                && let Ok(n) = raw.parse::<i64>()
            {
                status = Some(n);
            }
        }
    }
    let mut body_raw = "";
    if stdout.contains("FEED_TOGGLE_BODY_BEGIN")
        && stdout.contains("FEED_TOGGLE_BODY_END")
        && let Some((_, after)) = stdout.split_once("FEED_TOGGLE_BODY_BEGIN")
    {
        body_raw = after
            .split_once("FEED_TOGGLE_BODY_END")
            .map_or(after, |(mid, _)| mid)
            .trim();
    }
    let body: Value = if body_raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body_raw)
            .unwrap_or_else(|_| json!({"raw": first_chars(body_raw, 500)}))
    };
    if status.is_none() || status == Some(0) {
        return json!({"app_status": null, "app_response": body, "error": FEED_API_UNREACHABLE});
    }
    json!({"app_status": status, "app_response": body, "error": ""})
}

// --------------------------------------------------------- deploy provenance

/// legacy: `_safe_provenance_sha` (handler.py:935-945) — hex-validate one
/// provenance sha (7-40 lowercase hex, else "unknown"), so a poisoned SSM
/// param / GitHub response can never smuggle markup into the footer.
pub fn safe_provenance_sha(sha: &Value) -> String {
    match sha.as_str() {
        Some(s) if HEX_SHA_RE.as_ref().is_some_and(|re| re.is_match(s)) => s.to_string(),
        _ => "unknown".to_string(),
    }
}

/// legacy: `_provenance_line` (handler.py:948-954) — pure formatter: short-7
/// provenance triple; every input hex-validated first.
pub fn provenance_line(binary_sha: &str, portal_sha: &str, main_sha: &str) -> String {
    let b = safe_provenance_sha(&Value::String(binary_sha.to_string()));
    let p = safe_provenance_sha(&Value::String(portal_sha.to_string()));
    let m = safe_provenance_sha(&Value::String(main_sha.to_string()));
    // Validated shas are ASCII (hex or "unknown") — byte slicing is safe.
    format!(
        "binary {} · portal {} · main {}",
        &b[..b.len().min(7)],
        &p[..p.len().min(7)],
        &m[..m.len().min(7)]
    )
}

/// legacy: `_provenance_footer_html` (handler.py:957-966) — defense in
/// depth: the line is already hex-validated per sha, and the assembled
/// string is ALSO html-escaped before splicing into the page.
pub fn provenance_footer_html(binary_sha: &str, portal_sha: &str, main_sha: &str) -> String {
    let line = html_escape(&provenance_line(binary_sha, portal_sha, main_sha));
    format!(
        "<footer style=\"margin-top:26px;text-align:center;font-size:11px;\
color:var(--mut);opacity:.75\">{line}</footer>"
    )
}

/// Pure half of the legacy `_main_sha` cache policy (handler.py:898-932):
/// is the cached value fresh enough to skip the GitHub fetch entirely?
pub fn main_sha_cache_fresh(cached: &str, age_secs: f64) -> bool {
    !cached.is_empty() && age_secs <= MAIN_SHA_TTL_SECS
}

/// Pure half of the legacy `_main_sha` failure arm (handler.py:927-932): on
/// a FAILED refresh, serve the cached value only while it is younger than
/// the 600s hard max-age; a sustained GitHub outage degrades to "unknown"
/// instead of an unboundedly stale sha.
pub fn resolve_main_sha_after_failed_fetch(cached: &str, age_secs: f64) -> String {
    if !cached.is_empty() && age_secs <= MAIN_SHA_MAX_AGE_SECS {
        cached.to_string()
    } else {
        "unknown".to_string()
    }
}

// --------------------------------------------------------------------- responses

/// legacy: `_resp` (handler.py:970-971). Ledger deviation: legacy
/// `json.dumps` emits `", "` / `": "` separators in insertion order; serde
/// emits compact separators in sorted key order — semantically identical
/// JSON (every consumer `JSON.parse`s / `json.loads`es the body; the ported
/// tests compare PARSED values, exactly like the legacy tests).
pub fn resp(status: u16, body: &Value) -> Value {
    json!({
        "statusCode": status,
        "headers": {
            "content-type": "application/json",
            "cache-control": "no-store",
        },
        "body": body.to_string(),
    })
}

/// The page's Content-Security-Policy, the one the app's `/feeds` page sends:
/// this origin only, so an injected script could not send the key or a reply
/// to another site. Inline script stays allowed (the page is one file with
/// inline handlers), so it does not stop an injected script from running.
pub const CONSOLE_CSP: &str = "default-src 'self'; script-src 'unsafe-inline'; \
     style-src 'unsafe-inline'; img-src 'self'; connect-src 'self'; \
     frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

/// legacy: `_html_resp` (handler.py:974-991) — B9 deploy provenance: inject
/// the footer just before `</body>` so the giant static console template
/// stays untouched. (The legacy try/except fail-soft around the replace is
/// structurally unnecessary here — the Rust footer render is pure and
/// infallible.)
pub fn html_resp(footer_html: &str) -> Value {
    let html = CONSOLE_HTML.replacen("</body>", &format!("{footer_html}\n</body>"), 1);
    json!({
        "statusCode": 200,
        "headers": {
            "content-type": "text/html; charset=utf-8",
            "cache-control": "no-store",
            "referrer-policy": "no-referrer",
            "content-security-policy": CONSOLE_CSP,
            "x-content-type-options": "nosniff",
            "x-frame-options": "SAMEORIGIN",
        },
        "body": html,
    })
}

// ------------------------------------------------------------------ the shell

/// Side-effect surface of the router — the legacy oracle's monkeypatch seams
/// (`_control_secret` / `_is_market_hours` / `_ssm_shell` / `_ssm_shell_sync`
/// / `_client(...)` / env reads) as ONE trait, so [`route`] is a pure
/// function of (event, shell). Tests implement a MockShell mirroring the
/// legacy monkeypatching; production uses [`AwsShell`].
// APPROVED: handler is generic over the trait (no dyn); futures awaited inline.
#[allow(async_fn_in_trait)]
pub trait OpsShell {
    fn stock_movers_cache(&self) -> Option<&crate::operator_stock_movers::MoversCache> {
        None
    }
    async fn stock_movers_payload(
        &self,
        filter: &crate::operator_stock_movers_wire::Filter,
    ) -> Result<String, crate::operator_movers_wire::BridgeError> {
        let encoded = filter
            .to_hex()
            .ok_or(crate::operator_movers_wire::BridgeError::InvalidResponse)?;
        crate::operator_stock_movers::strict_read_payload(
            self,
            format!(
                "{} --filter {}",
                crate::operator_control_action_commands::MOVERS_COMMAND,
                encoded
            ),
        )
        .await
    }
    /// Plan PR MV (2026-11-06): the published movers universe object
    /// (`s3://<LIVE_VIEW_BUCKET>/movers/universe.json`), at most
    /// `MAX_UNIVERSE_BYTES`. `Err` on any failure; the caller then falls back
    /// to the box. Test shells default to "absent".
    async fn movers_universe_object(&self) -> Result<bytes::Bytes, String> {
        Err("absent".to_string())
    }
    /// Plan PR MV review: writes the viewer heartbeat
    /// (`s3://<LIVE_VIEW_BUCKET>/movers/viewer.json`) that keeps the box
    /// publishing. `Err` on any failure. Test shells default to "absent".
    async fn put_viewer_heartbeat(&self, _body: Vec<u8>) -> Result<(), String> {
        Err("absent".to_string())
    }
    /// Per-container bounded read cache; test shells may opt out.
    fn movers_cache(&self) -> Option<&crate::operator_movers::MoversCache> {
        None
    }
    /// Fixed read-only Rust helper, dispatched through the existing shell sender.
    async fn movers_payload(&self) -> String {
        match crate::operator_stock_movers::strict_read_payload(
            self,
            crate::operator_control_action_commands::MOVERS_COMMAND.to_owned(),
        )
        .await
        {
            Ok(output) => output,
            Err(code) => serde_json::to_string(&crate::operator_movers_wire::Reply::error(
                code,
                self.now_epoch(),
            ))
            .unwrap_or_default(),
        }
    }
    /// Server-side Telegram bot token and configured private operator chat ID.
    async fn telegram_identity_parameters(&self) -> Option<(String, String)> {
        None
    }
    /// legacy `_control_secret()` — SSM SecureString, 60s-cached.
    async fn control_secret(&self) -> String;
    /// The secret re-read after a credential failed against `used`, when it
    /// is a different one: the key was replaced while this container still
    /// held the old copy. `None` keeps `used`.
    async fn newer_control_secret(&self, _used: &str) -> Option<String> {
        None
    }
    /// [`market_open_now`] at the current instant.
    fn market_hours_now(&self) -> bool;
    /// [`is_capture_window`], or a Muhurat date, at the current instant.
    fn capture_window_now(&self) -> bool;
    /// [`is_data_destructive_locked`] at the current instant.
    fn data_destructive_locked_now(&self) -> bool;
    /// [`CONSOLE_DATA_WIPES_AUTHORIZED`] in production.
    fn data_wipes_authorized(&self) -> bool;
    /// legacy `int(time.time())`.
    fn now_epoch(&self) -> i64;
    /// Records one finished box-control press.
    fn record_press(&self, record: &PressRecord) {
        record.log();
    }
    /// legacy `os.environ.get(key, "")`.
    fn env(&self, key: &str) -> String;
    /// legacy `_client("ec2").start_instances(...)`.
    async fn ec2_start(&self) -> Result<(), String>;
    /// legacy `_client("ec2").stop_instances(...)`.
    async fn ec2_stop(&self) -> Result<(), String>;
    /// Stores the stopped-by-owner note (`owner_stop`).
    async fn write_owner_stop(&self, value: &str) -> Result<(), String>;
    /// legacy `_client("ec2").reboot_instances(...)`.
    async fn ec2_reboot(&self) -> Result<(), String>;
    /// legacy `describe_instances(...)["Reservations"][0]["Instances"][0]["State"]["Name"]`.
    async fn instance_state(&self) -> Result<String, String>;
    /// legacy `_ssm_shell(commands)` → CommandId (Err → the 500 arm).
    async fn ssm_shell(&self, commands: &[String]) -> Result<String, String>;
    /// legacy `_ssm_shell_sync(commands, timeout)` → stdout+stderr, "" on
    /// any failure (box stopped / SSM offline) — callers degrade to an empty
    /// snapshot, never a 500.
    async fn ssm_shell_sync(&self, commands: &[String], timeout_secs: f64) -> String;
    /// legacy `get_command_invocation(...)` → (Status, StdOut, StdErr);
    /// Err → the Pending 200 arm (not registered yet / box offline).
    async fn command_invocation(
        &self,
        command_id: &str,
    ) -> Result<(String, String, String), String>;
    /// `describe_alarms(StateValue="ALARM", MaxRecords=100)` paginated up to
    /// `MAX_ALARM_PAGES` → alarm names; None on failure (fail-soft — the UI shows null).
    async fn firing_alarms(&self) -> Option<Vec<String>>;
    /// Paginated alarm names plus a `truncated` flag when pages remain past the cap.
    async fn firing_alarms_paged(&self) -> Option<(Vec<String>, bool)> {
        self.firing_alarms().await.map(|names| (names, false))
    }
    /// legacy `_month_to_date_cost()` — "" on any failure.
    async fn month_to_date_cost(&self) -> String;
    /// legacy `_binary_sha()` — fail-soft to "unknown".
    async fn binary_sha(&self) -> String;
    /// legacy `_portal_sha()` — env PORTAL_GIT_SHA or "unknown".
    fn portal_sha(&self) -> String;
    /// legacy `_main_sha()` — GitHub main HEAD, 60s cache / 600s max-age,
    /// fail-soft to "unknown".
    async fn main_sha(&self) -> String;
    /// Audit M4: this container's failed-key table.
    fn auth_failures(&self) -> &AuthFailureGuard;
}

// Deliberate parity correction: a failed query must never look like zero rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlQueryError {
    Unavailable,
    Failed,
    TimedOut,
    Incomplete,
    TooLarge,
    InvalidCsv,
}

const SQL_MAX_DOWNLOAD_BYTES: usize = 1_048_576;

fn sql_query_command(query: &str) -> String {
    let enc = url_quote(query);
    // Keep the existing read-only SQL/row gates. Capture into a temp file
    // (cleaned up via EXIT/INT/TERM trap and bounded by --max-filesize) so HTTP
    // status and byte-size checks never truncate the status trailer
    // (csv.len() >= SQL_MAX_BYTES + 2) or trigger SIGPIPE under pipefail
    // (> 64 KiB pipe buffer). Non-200 replies emit only their status marker so
    // upstream bodies are never leaked.
    format!(
        "f=$(mktemp)||exit 1;trap 'rm -f \"$f\"' EXIT INT TERM;c=$(curl -sS --max-time 5 -o \"$f\" --max-filesize {SQL_MAX_DOWNLOAD_BYTES} -w '%{{http_code}}' 'http://127.0.0.1:9000/exp?query={enc}&limit={SQL_MAX_ROWS}')||exit 1;if [ \"$c\" != 200 ];then printf '\\nTV_SQL_HTTP_%s\\n\\nTV_SQL_OK\\n' \"$c\";else n=$(wc -c < \"$f\")||exit 1;if [ $((n)) -gt {SQL_MAX_BYTES} ];then printf '\\nTV_SQL_TOO_LARGE\\n\\nTV_SQL_OK\\n';else cat \"$f\"&&printf '\\nTV_SQL_HTTP_200\\n\\nTV_SQL_OK\\n';fi;fi"
    )
}

fn completed_sql_csv(stdout: String, stderr: &str) -> Result<String, SqlQueryError> {
    if !stderr.is_empty() {
        return Err(SqlQueryError::Failed);
    }
    let framed = stdout
        .strip_suffix(SQL_COMPLETE)
        .ok_or(SqlQueryError::Incomplete)?;
    if framed == SQL_TOO_LARGE {
        return Err(SqlQueryError::TooLarge);
    }
    // Only an exact HTTP 200 is data; non-200 replies carry only their status marker.
    let csv = framed
        .strip_suffix(SQL_HTTP_OK)
        .ok_or(SqlQueryError::Failed)?;
    if csv.is_empty() {
        return Err(SqlQueryError::Incomplete);
    }
    if csv.len() > SQL_MAX_BYTES {
        return Err(SqlQueryError::TooLarge);
    }
    Ok(csv.to_string())
}

// The existing, workspace-pinned csv crate owns field interpretation. Its
// parser intentionally accepts some malformed quoting, so reject those forms
// before parsing rather than silently repairing forensic data.
fn sql_csv_syntax_valid(text: &str) -> bool {
    let mut state = 0; // 0 field start, 1 plain, 2 quoted, 3 after quote
    let mut record_started = false;
    let mut bytes = text.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if state != 2 && matches!(byte, b'\r' | b'\n') {
            // csv::Reader skips blank records. Their meaning could be one
            // null/empty field, so reject rather than invent a zero-row result.
            if !record_started {
                return false;
            }
            if byte == b'\r' && bytes.peek() == Some(&b'\n') {
                bytes.next();
            }
            state = 0;
            record_started = false;
            continue;
        }
        record_started = true;
        state = match (state, byte) {
            (2, b'"') => 3,
            (2, _) => 2,
            (3, b'"') => 2,
            (3, b',') => 0,
            (3, _) => return false,
            (0, b'"') => 2,
            (_, b'"') => return false,
            (_, b',') => 0,
            _ => 1,
        };
    }
    state != 2
}

#[derive(Debug, PartialEq, Eq)]
struct SqlQueryData {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn parse_sql_csv(text: &str) -> Result<SqlQueryData, SqlQueryError> {
    if text.len() > SQL_MAX_BYTES {
        return Err(SqlQueryError::TooLarge);
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !sql_csv_syntax_valid(text) {
        return Err(SqlQueryError::InvalidCsv);
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(text.as_bytes());
    let header = reader.headers().map_err(|_| SqlQueryError::InvalidCsv)?;
    if header.is_empty() {
        return Err(SqlQueryError::InvalidCsv);
    }
    let columns = header.iter().map(str::to_owned).collect();
    let row_limit = usize::try_from(SQL_MAX_ROWS).map_err(|_| SqlQueryError::TooLarge)?;
    let mut rows = Vec::new();
    for record in reader.records() {
        if rows.len() == row_limit {
            return Err(SqlQueryError::TooLarge);
        }
        let record = record.map_err(|_| SqlQueryError::InvalidCsv)?;
        rows.push(record.iter().map(str::to_owned).collect());
    }
    Ok(SqlQueryData { columns, rows })
}

async fn read_sql_csv<S: OpsShell>(
    shell: &S,
    commands: &[String],
    budget: std::time::Duration,
) -> Result<String, SqlQueryError> {
    // Bound the complete operation, including sending and polling AWS calls.
    tokio::time::timeout(budget, async {
        let cid = shell
            .ssm_shell(commands)
            .await
            .map_err(|_| SqlQueryError::Unavailable)?;
        loop {
            match shell.command_invocation(&cid).await {
                Ok((status, stdout, stderr)) if status == "Success" => {
                    return completed_sql_csv(stdout, &stderr);
                }
                Ok((status, _, _))
                    if !matches!(status.as_str(), "Pending" | "InProgress" | "Delayed") =>
                {
                    return Err(SqlQueryError::Failed);
                }
                // SSM may not have registered the invocation immediately.
                Ok(_) | Err(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_secs_f64(VIEW_POLL_SECS)).await;
        }
    })
    .await
    .unwrap_or(Err(SqlQueryError::TimedOut))
}

/// legacy 500 arm: `except Exception: _resp(500, {"error": "action failed",
/// "action": action})`.
fn action_failed(action: &str) -> Value {
    resp(500, &json!({"error": "action failed", "action": action}))
}

/// Merge `extra`'s object fields into `base` (legacy `{**a, **b}` splat).
fn merged(base: Value, extra: &Value) -> Value {
    let mut m = base.as_object().cloned().unwrap_or_default();
    if let Some(e) = extra.as_object() {
        for (k, v) in e {
            m.insert(k.clone(), v.clone());
        }
    }
    Value::Object(m)
}

/// legacy: `lambda_handler` (handler.py:994-1489) — the full router, ported
/// branch-for-branch (same gate order, same response bodies, same status
/// codes). Generic over the shell so the ported routing tests drive it with
/// a mock exactly like the legacy tests monkeypatched the module globals.
///
/// A box-control press leaves one record whatever the answer was
/// (`press_log`).
pub async fn route<S: OpsShell>(event: &Value, shell: &S) -> Value {
    let mut press = None;
    let answer = answer_request(event, shell, &mut press).await;
    if let Some(press) = press {
        shell.record_press(&press.finished(&answer));
    }
    answer
}

/// The router body. Notes a box-control press in `press` before the
/// market-hours guard can refuse it.
async fn answer_request<S: OpsShell>(
    event: &Value,
    shell: &S,
    press: &mut Option<press_log::BoxPress>,
) -> Value {
    if http_method(event) == "GET" {
        let footer = provenance_footer_html(
            &shell.binary_sha().await,
            &shell.portal_sha(),
            &shell.main_sha().await,
        );
        return html_resp(&footer);
    }

    // Audit M4: a source that used up its failed attempts is refused before
    // the secret is read or compared.
    let source = source_ip(event);
    let guard = shell.auth_failures();
    if let AuthGate::Refused { retry_after_secs } = guard.check(&source, shell.now_epoch()) {
        return resp(
            429,
            &json!({
                "error": "too many wrong keys from this address — try again later",
                "retry_after_secs": retry_after_secs,
            }),
        );
    }

    let headers = event.get("headers").cloned().unwrap_or(Value::Null);
    let mut secret = shell.control_secret().await;
    // 2026-11-17 (owner card "Remember 30 days"): the page now remembers the
    // key in the browser and forgets it on a 401. An unreadable secret is our
    // failure, not a wrong key, so it answers 503: a 401 here would make the
    // browser forget a correct key.
    if secret.is_empty() {
        return resp(
            503,
            &json!({"error": "control secret unreadable on the server — try again shortly"}),
        );
    }
    let mut admin = authorized(&headers, &secret);
    let now = shell.now_epoch();
    let mut session_expiry = if admin {
        None
    } else {
        telegram_session::signed_expiry(&headers, &secret)
    };
    // 2026-12-24: right after a key rotation the cached copy can be the old
    // key for a minute. Look again before calling the new one wrong (or
    // signing a Telegram session with the old one).
    if !admin
        && session_expiry.is_none()
        && has_supplied_auth_header(&headers)
        && let Some(newer) = shell.newer_control_secret(&secret).await
    {
        secret = newer;
        admin = authorized(&headers, &secret);
        if !admin {
            session_expiry = telegram_session::signed_expiry(&headers, &secret);
        }
    }
    if session_expiry.is_some_and(|exp| exp <= now) {
        return resp(401, &json!({"error":"Telegram session expired"}));
    }
    let scoped = session_expiry.is_some_and(|exp| telegram_session::active(exp, now));
    if !admin && !scoped {
        if authorization_header(&headers).is_none()
            && let Some(raw) = telegram_session::exchange_input(event)
            && let Some(response) = telegram_session::exchange(&raw, &secret, now, shell).await
        {
            return response;
        }

        // An unreadable secret was answered 503 above, so every refusal here
        // is a wrong key and counts against the source.
        {
            match guard.record_failure(&source, shell.now_epoch()) {
                AuthFailureRecord::LockedOut => {
                    tracing::error!(
                        code = "LAMBDA-PORTAL-01",
                        action = "auth",
                        %source,
                        failures = AUTH_FAILURE_LIMIT,
                        window_secs = AUTH_FAILURE_WINDOW_SECS,
                        "operator-portal: source refused after repeated wrong keys (per-container count)"
                    );
                }
                AuthFailureRecord::Untracked { untracked_total }
                    if untracked_total.is_power_of_two() =>
                {
                    tracing::error!(
                        code = "LAMBDA-PORTAL-01",
                        action = "auth",
                        %source,
                        untracked_total,
                        max_sources = AUTH_FAILURE_MAX_SOURCES,
                        "operator-portal: failed-key table full, wrong key not counted"
                    );
                }
                AuthFailureRecord::Counted(_) | AuthFailureRecord::Untracked { .. } => {}
            }
        }
        return resp(401, &json!({"error": "unauthorized"}));
    }
    // A lower-privilege session cannot reset the full operator key failure budget.
    if admin {
        guard.record_success(&source);
    }

    // legacy: `raw = event.get("body") or "{}"`; dict passthrough, else
    // json.loads (fail → 400). Ledger deviation: a parsed NON-OBJECT payload
    // (e.g. `[1]`) is treated as {} — the legacy runtime would AttributeError → 502
    // (untested edge, no real caller sends one).
    let is_b64 = event
        .get("isBase64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let payload: Value = match event.get("body") {
        Some(Value::Object(o)) => Value::Object(o.clone()),
        Some(Value::String(s)) if !s.is_empty() => {
            let decoded_owned;
            let json_str: &str = if is_b64 {
                if s.len() > MAX_REQUEST_BODY_BYTES.div_ceil(3) * 4 {
                    return resp(413, &json!({"error": "request body too large"}));
                }
                use base64::Engine as _;
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(s) else {
                    return resp(400, &json!({"error": "invalid base64 body"}));
                };
                if bytes.len() > MAX_REQUEST_BODY_BYTES {
                    return resp(413, &json!({"error": "request body too large"}));
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    return resp(400, &json!({"error": "invalid UTF-8 body"}));
                };
                decoded_owned = text;
                &decoded_owned
            } else {
                if s.len() > MAX_REQUEST_BODY_BYTES {
                    return resp(413, &json!({"error": "request body too large"}));
                }
                s.as_str()
            };
            match serde_json::from_str::<Value>(json_str) {
                Ok(Value::Object(o)) => Value::Object(o),
                Ok(_) => json!({}),
                Err(_) => return resp(400, &json!({"error": "invalid JSON body"})),
            }
        }
        _ => json!({}),
    };

    let action = payload_str(&payload, "action").to_string();
    if scoped
        && (!telegram_session::explicit_post(event) || !telegram_session::read_allowed(&action))
    {
        return resp(
            403,
            &json!({"error":"this read-only session cannot perform that action"}),
        );
    }
    // Launch proofs belong only on the unauthenticated exchange. An
    // authenticated request must never forward one to an operation.
    if payload.get("init_data").is_some() {
        return resp(
            400,
            &json!({"error":"launch data is accepted only during Telegram sign-in"}),
        );
    }
    let force = truthy(payload.get("force").unwrap_or(&Value::Bool(false)));
    *press = press_log::BoxPress::of(&action, force, &source, shell.now_epoch());

    // HARD gate first: data-destructive actions have NO force escape inside
    // the lock window (audit fix #2 — see DATA_DESTRUCTIVE above; the window
    // is 09:00-15:45 every day since audit PR20). Must run BEFORE the soft
    // gate below because DATA_DESTRUCTIVE ⊂ DESTRUCTIVE.
    if DATA_DESTRUCTIVE.contains(&action.as_str()) && shell.data_destructive_locked_now() {
        return resp(
            409,
            &json!({
                "error": DATA_DESTRUCTIVE_LOCK_MSG,
                "action": action,
                "market_hours_locked": true,
            }),
        );
    }
    // Zero-loss gate (plan item 45g D10): no data-deleting action runs at any
    // hour while CONSOLE_DATA_WIPES_AUTHORIZED is false.
    if DATA_DESTRUCTIVE.contains(&action.as_str()) && !shell.data_wipes_authorized() {
        tracing::warn!(
            %action,
            "operator-portal: data-deleting action refused (zero-loss lock)"
        );
        return resp(
            409,
            &json!({
                "error": CONSOLE_DATA_WIPES_REFUSED_MSG,
                "action": action,
                "data_wipes_disabled": true,
            }),
        );
    }
    if DESTRUCTIVE.contains(&action.as_str()) && shell.capture_window_now() && !force {
        return resp(
            409,
            &json!({
                "error": "blocked during market hours (08:55-15:52 IST Mon-Fri, or all of a Muhurat date). Re-send with {\"force\": true} to override.",
                "action": action,
            }),
        );
    }

    match action.as_str() {
        // ---- box control ----
        "start" => {
            // Quote 69 row 10: the owner's Start ends his own stop. First, so a
            // start AWS refuses is left to the helpers to repeat.
            note_owner_stop(shell, crate::owner_stop::OWNER_STARTED).await;
            match shell.ec2_start().await {
                Ok(()) => resp(200, &json!({"ok": true, "action": action})),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        "stop" => match shell.ec2_stop().await {
            // Quote 69 row 10: noted once AWS has taken the stop. When the
            // note could not be stored, a helper may start the box again, so
            // the answer is not a 200: the page shows `error` only then. Short,
            // because its message is gone after 2.6 seconds. Not "press Stop
            // now": once the box is stopping, that button reads Start.
            Ok(()) => {
                let now = DateTime::from_timestamp(shell.now_epoch(), 0).unwrap_or_else(Utc::now);
                if note_owner_stop(shell, &crate::owner_stop::stop_day(now)).await {
                    resp(
                        200,
                        &json!({"ok": true, "action": action, "stays_off": true}),
                    )
                } else {
                    resp(
                        500,
                        &json!({
                            "error": "⚠️ Stopping. If it starts again by itself, press Stop again.",
                            "action": action,
                            "stays_off": false,
                        }),
                    )
                }
            }
            Err(exc) => {
                tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                action_failed(&action)
            }
        },
        "reboot" => match shell.ec2_reboot().await {
            Ok(()) => resp(200, &json!({"ok": true, "action": action})),
            Err(exc) => {
                tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                action_failed(&action)
            }
        },
        "restart-app" => {
            match shell
                .ssm_shell(&RESTART_APP_COMMANDS.map(str::to_string))
                .await
            {
                Ok(cid) => resp(
                    200,
                    &json!({"ok": true, "action": action, "command_id": cid}),
                ),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        "stop-app" => {
            // The stop comes last: the page shows the last command's result.
            let cmds = [
                "systemctl disable tickvault".to_string(),
                "systemctl stop tickvault".to_string(),
            ];
            match shell.ssm_shell(&cmds).await {
                Ok(cid) => resp(
                    200,
                    &json!({"ok": true, "action": action, "command_id": cid}),
                ),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        "restart-questdb" => {
            // Restarts the container, then runs the on-box self-heal, which
            // recreates a missing one: robust to docker-compose v1/v2
            // absence, with SSM creds (incident 2026-06-08); the
            // `ensure-questdb` subcommand of the installed binary (audit D6d).
            let cmds =
                [crate::operator_control_action_commands::RESTART_QUESTDB_COMMAND.to_string()];
            match shell.ssm_shell(&cmds).await {
                Ok(cid) => resp(
                    200,
                    &json!({"ok": true, "action": action, "command_id": cid}),
                ),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        "command-status" => {
            // READ-ONLY (not in DESTRUCTIVE, allowed off-hours, no force).
            // Lets the UI poll the REAL outcome of an async SSM command
            // (e.g. the docker-reset nuke) instead of showing a fake "done"
            // the instant it is dispatched — no more false-OK.
            let cid = payload_str(&payload, "command_id").to_string();
            if cid.is_empty() {
                return resp(
                    400,
                    &json!({"error": "command-status requires command_id", "action": action}),
                );
            }
            if !is_valid_command_id(&cid) {
                return resp(
                    400,
                    &json!({"error": "invalid command_id format", "action": action}),
                );
            }
            match shell.command_invocation(&cid).await {
                // Not an error: the command may not have propagated to SSM yet.
                Err(_) => resp(
                    200,
                    &json!({"ok": true, "action": action, "status": "Pending", "stdout_tail": ""}),
                ),
                Ok((status, stdout, stderr)) => {
                    let out = scrub_command_output(&format!("{stdout}{stderr}"));
                    resp(
                        200,
                        &json!({
                            "ok": true,
                            "action": action,
                            "status": status,
                            "stdout_tail": last_chars(&out, 1500),
                        }),
                    )
                }
            }
        }
        "wipe-questdb" => {
            // DESTRUCTIVE: empties the market-data tables + EVERY feed's
            // capture/replay files for a fresh start (feed-agnostic
            // resurrect-proof rewrite — operator incident 2026-07-02).
            // Requires force=true (even off-hours) + the typed confirm token
            // (PR-5 H-1: a scripted call with a stolen bearer can no longer
            // fire this). Command list: WIPE_QUESTDB_COMMANDS (oracle golden).
            if !force {
                return resp(
                    409,
                    &json!({
                        "error": "wipe is destructive — re-send with {\"force\": true}",
                        "action": action,
                    }),
                );
            }
            if payload_str(&payload, "confirm") != "WIPE" {
                return resp(
                    409,
                    &json!({
                        "error": "wipe-questdb deletes every tick and candle — re-send with {\"confirm\": \"WIPE\"}",
                        "action": action,
                    }),
                );
            }
            let cmds: Vec<String> = crate::operator_control_action_commands::WIPE_QUESTDB_COMMANDS
                .iter()
                .map(|c| (*c).to_string())
                .collect();
            match shell.ssm_shell(&cmds).await {
                Ok(cid) => resp(
                    200,
                    &json!({"ok": true, "action": action, "command_id": cid}),
                ),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        // (wipe-groww removed 2026-07-16 — the groww-only wipe retired with
        // the Groww live feed; a POST now falls through to unknown-action 400.)
        "docker-reset" => {
            // MOST DESTRUCTIVE: the FULL DOCKER NUKE — full Docker teardown +
            // fresh rebuild (operator Option B, 2026-06-04). Unlike
            // wipe-questdb (TRUNCATE rows, keeps audit tables for SEBI),
            // this DELETES the Docker volumes + images entirely — EVERY
            // table incl. the SEBI-retention audit tables. The operator
            // explicitly chose this; the UI asks the operator to TYPE the
            // confirm phrase and spells out the audit-data loss.
            if !force {
                return resp(
                    409,
                    &json!({
                        "error": "docker-reset is destructive — re-send with {\"force\": true}",
                        "action": action,
                    }),
                );
            }
            if payload_str(&payload, "confirm") != "NUKE-DOCKER" {
                return resp(
                    409,
                    &json!({
                        "error": "docker-reset is the FULL DOCKER NUKE (deletes containers + volumes + images = ALL data incl. SEBI audit tables, then fresh start) — re-send with {\"confirm\": \"NUKE-DOCKER\"}",
                        "action": action,
                    }),
                );
            }
            let cmds: Vec<String> = crate::operator_control_action_commands::DOCKER_RESET_COMMANDS
                .iter()
                .map(|c| (*c).to_string())
                .collect();
            match shell.ssm_shell(&cmds).await {
                Ok(cid) => {
                    // Audit line → CloudWatch (legacy `print` → tracing; the
                    // charter bans print macros; same log-group destination).
                    tracing::info!(
                        command_id = cid,
                        force,
                        "operator-portal AUDIT: docker-reset (FULL DOCKER NUKE) dispatched"
                    );
                    resp(
                        200,
                        &json!({"ok": true, "action": action, "command_id": cid}),
                    )
                }
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        "docker-nuke-bare" => {
            // TRUE BARE WIPE (operator request 2026-06-12): like deleting all
            // containers + images + volumes by hand — everything GONE and it
            // STAYS gone; no rebuild, no app restart.
            if !force {
                return resp(
                    409,
                    &json!({
                        "error": "docker-nuke-bare deletes ALL containers+images+volumes and LEAVES THE BOX DEAD (no rebuild, no app). re-send with {\"force\": true}",
                        "action": action,
                    }),
                );
            }
            if payload_str(&payload, "confirm") != "ERASE" {
                return resp(
                    409,
                    &json!({
                        "error": "docker-nuke-bare leaves the box BARE and DEAD — re-send with {\"confirm\": \"ERASE\"}",
                        "action": action,
                    }),
                );
            }
            let cmds: Vec<String> =
                crate::operator_control_action_commands::DOCKER_NUKE_BARE_COMMANDS
                    .iter()
                    .map(|c| (*c).to_string())
                    .collect();
            match shell.ssm_shell(&cmds).await {
                Ok(cid) => resp(
                    200,
                    &json!({"ok": true, "action": action, "command_id": cid}),
                ),
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    action_failed(&action)
                }
            }
        }
        // ---- overview / data ----
        "status" | "view" => {
            let state = match shell.instance_state().await {
                Ok(s) => s,
                Err(exc) => {
                    tracing::error!(code = "LAMBDA-PORTAL-01", %action, %exc, "operator-portal action failed");
                    return action_failed(&action);
                }
            };
            // The on-box snapshot needs the SSM agent, only reachable while
            // the instance is RUNNING; off-hours we skip SSM entirely and
            // return a clean "stopped" view instead of 500ing.
            let stdout = if state == "running" {
                let cmds: Vec<String> = crate::operator_control_commands::VIEW_COMMANDS
                    .iter()
                    .map(|c| (*c).to_string())
                    .collect();
                shell.ssm_shell_sync(&cmds, VIEW_TIMEOUT_SECS).await
            } else {
                String::new()
            };
            let mut snap = parse_view(&stdout);
            // A running box always prints its APP line, so no app state means
            // the read failed or timed out. Say so: the page rendered the
            // empty state as "down" and "Offline".
            if state == "running" && snap["app"] == "" {
                tracing::warn!("operator-portal: box status read failed or timed out");
                snap["app"] = json!("unknown");
            }
            let mh = shell.market_hours_now();
            let dl = shell.data_destructive_locked_now();
            resp(
                200,
                &merged(
                    json!({"ok": true, "action": "view", "instance_state": state, "market_hours": mh, "data_destructive_locked": dl}),
                    &snap,
                ),
            )
        }
        "sql" => {
            // READ-ONLY console query (Data tab box + DB tab). Length is capped
            // before regex/URL-quoting; writes are blocked server-side by
            // is_safe_sql; cap_sql_rows clamps/appends LIMIT; the /exp `limit=`
            // param + temp-file size check bound the output regardless.
            let q = payload_str(&payload, "query").to_string();
            if q.chars().count() > MAX_SQL_LEN {
                return resp(
                    400,
                    &json!({"error": format!("query too long (max {MAX_SQL_LEN} chars)")}),
                );
            }
            if !is_safe_sql(&q) {
                return resp(
                    400,
                    &json!({"error": "only read-only single-statement SELECT/SHOW/EXPLAIN/WITH queries are allowed (no ';' chaining, no comments)"}),
                );
            }
            let q = cap_sql_rows(&q);
            let cmds = [sql_query_command(&q)];
            match read_sql_csv(
                shell,
                &cmds,
                std::time::Duration::from_secs_f64(VIEW_TIMEOUT_SECS),
            )
            .await
            .and_then(|csv| parse_sql_csv(&csv).map(|data| (csv, data)))
            {
                Ok((csv, data)) => resp(
                    200,
                    &json!({"ok": true, "action": "sql", "csv": csv, "columns": data.columns, "rows": data.rows}),
                ),
                Err(error) => {
                    tracing::warn!(?error, "operator-portal SQL result unavailable");
                    let (status, reason) = match error {
                        SqlQueryError::TimedOut => {
                            (504, "query timed out; no result was confirmed")
                        }
                        SqlQueryError::TooLarge => (
                            502,
                            "query result is too large; select fewer rows or columns",
                        ),
                        _ => (502, "query failed or returned an incomplete result"),
                    };
                    resp(
                        status,
                        &json!({"ok": false, "action": "sql", "error": reason}),
                    )
                }
            }
        }
        "qdb_console_url" => {
            // READ-ONLY: mint a one-click 90s HMAC link to the B4 QuestDB
            // console (questdb-console-front Lambda). Same control secret
            // signs the token; the console verifies it constant-time and
            // swaps it for a 12h session cookie. Env QDB_CONSOLE_URL is
            // injected by Terraform only when var.enable_questdb_console.
            let base_env = shell.env("QDB_CONSOLE_URL");
            let base = base_env.trim_end_matches('/');
            if base.is_empty() {
                return resp(
                    400,
                    &json!({"error": "console not enabled", "action": action}),
                );
            }
            let tok = mint_qdb_link_token_default_ttl(&secret, shell.now_epoch());
            resp(
                200,
                &json!({"ok": true, "action": action, "url": format!("{base}/open?tok={tok}")}),
            )
        }
        "logs" => {
            // KEPT even though its tab is gone: the tickvault-logs MCP
            // server's cloudwatch_logs tool POSTs {"action":"logs"} here.
            let cmds: Vec<String> = crate::operator_control_action_commands::LOGS_COMMANDS
                .iter()
                .map(|c| (*c).to_string())
                .collect();
            let out = shell.ssm_shell_sync(&cmds, VIEW_TIMEOUT_SECS).await;
            resp(200, &json!({"ok": true, "action": "logs", "raw": out}))
        }
        "latency" => {
            let cmds: Vec<String> = crate::operator_control_commands::LATENCY_COMMANDS
                .iter()
                .map(|c| (*c).to_string())
                .collect();
            let out = shell.ssm_shell_sync(&cmds, LATENCY_TIMEOUT_SECS).await;
            resp(
                200,
                &merged(
                    json!({"ok": true, "action": "latency"}),
                    &parse_latency(&out),
                ),
            )
        }
        // (cross_verify removed 2026-07-16 — the 15:31 IST Dhan live-vs-
        // historical comparer was deleted in PR-C3 2026-07-14; unknown-action
        // 400 now.)
        "stock-movers" => {
            let filter = match payload.get("filter") {
                Some(value) => serde_json::from_value::<crate::operator_stock_movers_wire::Filter>(
                    value.clone(),
                ),
                None => Ok(crate::operator_stock_movers_wire::Filter::default()),
            };
            let Ok(filter) = filter else {
                return resp(400, &json!({"error":"Invalid movers filter"}));
            };
            if !filter.valid() {
                return resp(400, &json!({"error":"Invalid movers filter"}));
            }
            let reply = crate::operator_stock_movers::read(shell, &filter).await;
            resp(
                200,
                &json!({"ok":true,"action":action,"movers":reply,"observed_at_epoch_secs":shell.now_epoch()}),
            )
        }
        "fno-stocks" => {
            let reply = crate::operator_movers::read(shell).await;
            resp(
                200,
                &json!({"ok": true, "action": action, "movers": reply,
                "observed_at_epoch_secs": shell.now_epoch()}),
            )
        }
        "feeds-view" => {
            // READ-ONLY: current per-feed enabled/lane state + per-feed
            // health, via SSM-curl of the app's local API (SG keeps :3001
            // closed).
            let cmds: Vec<String> = crate::operator_control_commands::FEEDS_VIEW_COMMANDS
                .iter()
                .map(|c| (*c).to_string())
                .collect();
            let out = shell.ssm_shell_sync(&cmds, FEEDS_TIMEOUT_SECS).await;
            resp(
                200,
                &merged(
                    json!({"ok": true, "action": action}),
                    &parse_feeds_view(&out),
                ),
            )
        }
        "trading-control" => {
            // The owner's stop, pause, close and resume buttons (practice
            // trading only). Never on the market-hours `force` list: a stop
            // has to work while the market is open. The app decides and
            // refuses; no answer is UNKNOWN, never ok.
            let (path, body) = match trading_buttons::request(&payload) {
                Ok(r) => r,
                // 200, so the page shows the reason on the card: its reader
                // drops the body of an error status and says "no answer".
                Err(why) => {
                    let said = json!({"message": format!("Not sent: {why}")});
                    return resp(
                        200,
                        &json!({"ok": false, "action": action, "error": why, "app_response": said}),
                    );
                }
            };
            let cmds = app_post_commands(&path, &body);
            let out = shell.ssm_shell_sync(&cmds, FEEDS_TIMEOUT_SECS).await;
            let r = parse_feed_toggle(&out);
            let ok = trading_buttons::accepted(&r);
            resp(200, &merged(json!({"ok": ok, "action": action}), &r))
        }
        // ---- aws ----
        "aws_status" => {
            // Each read is independently fail-soft so a throttle on one
            // doesn't 500 the whole tab.
            let (firing, alarms_truncated) = match shell.firing_alarms_paged().await {
                Some((mut names, truncated)) => {
                    if truncated {
                        names.push(ALARMS_TRUNCATED_SENTINEL.to_string());
                    }
                    (json!(names), truncated)
                }
                None => (Value::Null, false),
            };
            // `quick` is the page's once-a-minute re-read: it leaves out the
            // `du` over every database file, so an open page adds no disk walk
            // to a capturing box. `db_size_gb` is then "" (not read).
            let quick = payload.get("quick").and_then(Value::as_bool) == Some(true);
            let cmds: Vec<String> = crate::operator_control_commands::STORAGE_COMMANDS
                .iter()
                .filter(|c| !quick || !c.contains("DB_SIZE="))
                .map(|c| (*c).to_string())
                .collect();
            let storage = parse_storage(&shell.ssm_shell_sync(&cmds, VIEW_TIMEOUT_SECS).await);
            resp(
                200,
                &merged(
                    json!({
                        "ok": true,
                        "action": action,
                        "alarms_firing": firing,
                        "alarms_firing_truncated": alarms_truncated,
                        "cost_mtd_usd": shell.month_to_date_cost().await,
                    }),
                    &storage,
                ),
            )
        }
        _ => resp(
            400,
            &json!({"error": format!("unknown action: '{action}'")}),
        ),
    }
}

// ------------------------------------------------------------------ AWS shell

/// Production [`OpsShell`] backed by the real AWS SDKs — UNPROVEN until
/// deploy (exercised only in a live Lambda invoke; the pure router/parsers
/// it feeds are what the unit tests cover, exactly like the legacy oracle's
/// boto3 glue).
pub struct AwsShell {
    stock_movers_cache: crate::operator_stock_movers::MoversCache,
    movers_cache: crate::operator_movers::MoversCache,
    ec2: aws_sdk_ec2::Client,
    /// Plan PR MV: reads the published movers universe.
    s3: aws_sdk_s3::Client,
    /// `LIVE_VIEW_BUCKET` (terraform); empty or invalid = no published universe.
    live_view_bucket: String,
    /// `BUDGET_ACCOUNT_ID` (terraform), the live-view bucket's expected owner;
    /// empty or invalid = no published universe.
    live_view_owner: String,
    ssm: aws_sdk_ssm::Client,
    cloudwatch: aws_sdk_cloudwatch::Client,
    /// AWS Budgets (free) for the month-to-date cost, since 2026-10-22
    /// (plan item 63, Quote 37; was Cost Explorer).
    budgets: aws_sdk_budgets::Client,
    budget_coords: Result<crate::budget_spend::BudgetCoordinates, String>,
    /// None when the client build failed (HTTP-CLIENT-01 class — logged
    /// loudly at build; provenance then degrades to "unknown", never a
    /// panic-class `Client::new()` fallback).
    http: Option<reqwest::Client>,
    instance_id: String,
    secret_param: String,
    binary_sha_param: String,
    gh_repo: String,
    gh_token_param: String,
    /// legacy `_cache` — 60s-TTL SSM param cache.
    param_cache: std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    /// legacy `_main_sha_cache` — (value, fetched_at).
    main_sha_cache: std::sync::Mutex<(String, Option<std::time::Instant>)>,
    /// Audit M4: failed key attempts per source, this container only.
    auth_failures: AuthFailureGuard,
}

/// The live-view bucket and its expected owner, when both are configured
/// and well formed (plan PR MV review: a mis-set name or account is refused,
/// never sent). O(len).
fn live_view_target<'a>(bucket: &'a str, owner: &'a str) -> Result<(&'a str, &'a str), String> {
    if !crate::operator_movers_universe::valid_live_view_bucket_name(bucket) {
        return Err("no valid live-view bucket".to_string());
    }
    if !crate::operator_movers_universe::valid_account_id(owner) {
        return Err("no valid bucket owner account".to_string());
    }
    Ok((bucket, owner))
}

/// Reads an S3 body, refusing more than `limit` bytes even when no length was
/// sent. A one-chunk body is returned as is (no copy). O(bytes).
async fn read_body_bounded(
    mut body: aws_sdk_s3::primitives::ByteStream,
    limit: usize,
) -> Result<bytes::Bytes, String> {
    let mut first: Option<bytes::Bytes> = None;
    let mut joined: Vec<u8> = Vec::new();
    let mut total = 0_usize;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|err| err.to_string())?;
        total = total.saturating_add(chunk.len());
        if total > limit {
            return Err("too large".to_string());
        }
        match first.take() {
            None if joined.is_empty() => first = Some(chunk),
            None => joined.extend_from_slice(&chunk),
            Some(head) => {
                joined.reserve(total);
                joined.extend_from_slice(&head);
                joined.extend_from_slice(&chunk);
            }
        }
    }
    Ok(first.unwrap_or_else(|| bytes::Bytes::from(joined)))
}

/// Stores the stopped-by-owner note; `false` when it was not stored.
async fn note_owner_stop<S: OpsShell>(shell: &S, value: &str) -> bool {
    match shell.write_owner_stop(value).await {
        Ok(()) => true,
        Err(exc) => {
            tracing::error!(code = "LAMBDA-PORTAL-01", value, %exc, "operator-portal: the stopped-by-owner note was not stored");
            false
        }
    }
}

fn lock_unpoisoned<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AwsShell {
    /// Build the live shell from the Lambda execution-role environment —
    /// legacy module-init parity (`INSTANCE_ID` / `_SECRET_PARAM` /
    /// provenance env vars).
    pub async fn new() -> Self {
        let config = crate::clients::sdk_config().await;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3)) // APPROVED: legacy parity — urllib timeout=3 on the provenance GitHub read.
            .build()
            .map_err(|err| {
                // HTTP-CLIENT-01 class: never a panic-class Client::new()
                // fallback — provenance degrades to "unknown".
                tracing::error!(code = "HTTP-CLIENT-01", error = %err, site = "operator_control_provenance", "reqwest client build failed");
            })
            .ok();
        Self {
            ec2: crate::clients::ec2(&config),
            s3: crate::clients::s3(&config),
            live_view_bucket: std::env::var("LIVE_VIEW_BUCKET").unwrap_or_default(),
            live_view_owner: std::env::var(crate::budget_spend::BUDGET_ACCOUNT_ID_ENV)
                .unwrap_or_default()
                .trim()
                .to_string(),
            stock_movers_cache: crate::operator_stock_movers::MoversCache::default(),
            movers_cache: crate::operator_movers::MoversCache::default(),
            ssm: crate::clients::ssm(&config),
            cloudwatch: crate::clients::cloudwatch(&config),
            budgets: crate::clients::budgets_us_east_1().await,
            budget_coords: crate::budget_spend::budget_coordinates_from_env(),
            http,
            instance_id: std::env::var("TV_INSTANCE_ID").unwrap_or_default(),
            secret_param: std::env::var("OPERATOR_CONTROL_SECRET_PARAM").unwrap_or_default(),
            binary_sha_param: std::env::var("BINARY_SHA_PARAM")
                .unwrap_or_else(|_| "/tickvault/prod/deploy/binary-git-sha".to_string()),
            gh_repo: std::env::var("GH_REPO").unwrap_or_else(|_| "SJParthi/tickvault".to_string()),
            gh_token_param: std::env::var("OPERATOR_GITHUB_TOKEN_PARAM").unwrap_or_default(),
            param_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            main_sha_cache: std::sync::Mutex::new((String::new(), None)),
            auth_failures: AuthFailureGuard::new(),
        }
    }

    /// legacy `_load_param` — "" on any failure (missing ⇒ deny / disable,
    /// fail closed).
    async fn load_param(&self, param: &str) -> String {
        if param.is_empty() {
            return String::new();
        }
        match self
            .ssm
            .get_parameter()
            .name(param)
            .with_decryption(true)
            .send()
            .await
        {
            Ok(out) => out
                .parameter
                .and_then(|p| p.value)
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            Err(err) => {
                tracing::warn!(param, err = %crate::clients::aws_error_text(&err), "SSM get_parameter failed; failing closed with empty value");
                String::new()
            }
        }
    }

    /// legacy `_cached_param` — refetch when absent, empty, or older than
    /// `SECRET_TTL_SECS`. Empty error values are never cached, and the map is
    /// bounded at [`MAX_PARAM_CACHE_ENTRIES`].
    async fn cached_param(&self, param: &str) -> String {
        {
            let cache = lock_unpoisoned(&self.param_cache);
            if let Some((value, ts)) = cache.get(param)
                && !value.is_empty()
                && ts.elapsed().as_secs_f64() <= SECRET_TTL_SECS
            {
                return value.clone();
            }
        }
        let value = self.load_param(param).await;
        let mut cache = lock_unpoisoned(&self.param_cache);
        store_cached_param(&mut cache, param, &value, std::time::Instant::now());
        value
    }

    /// One bounded GitHub main-HEAD read (legacy `_main_sha` fetch leg).
    async fn fetch_main_sha(&self) -> Option<String> {
        const MAX_GITHUB_COMMIT_BODY_BYTES: usize = 256 * 1024;
        let http = self.http.as_ref()?;
        let url = format!(
            "https://api.github.com/repos/{}/commits/main", // APPROVED: fixed infrastructure host — legacy parity (handler.py:911), token-free URL.
            self.gh_repo
        );
        let mut req = http
            .get(url)
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "tickvault-operator-portal");
        let token = self.cached_param(&self.gh_token_param).await;
        if !token.is_empty() {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let mut resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if raw.len().saturating_add(chunk.len()) > MAX_GITHUB_COMMIT_BODY_BYTES {
                return None;
            }
            raw.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&raw).ok()?;
        let sha = body.get("sha").and_then(Value::as_str).unwrap_or("").trim();
        if sha.is_empty() {
            None
        } else {
            Some(sha.to_string())
        }
    }
}

impl OpsShell for AwsShell {
    fn stock_movers_cache(&self) -> Option<&crate::operator_stock_movers::MoversCache> {
        Some(&self.stock_movers_cache)
    }
    async fn movers_universe_object(&self) -> Result<bytes::Bytes, String> {
        let (bucket, owner) = live_view_target(&self.live_view_bucket, &self.live_view_owner)?;
        let out = self
            .s3
            .get_object()
            .bucket(bucket)
            .key(crate::operator_movers_universe::MOVERS_UNIVERSE_OBJECT_KEY)
            .expected_bucket_owner(owner)
            .send()
            .await
            .map_err(|err| aws_sdk_s3::error::DisplayErrorContext(&err).to_string())?;
        if out.content_length().is_some_and(|n| {
            n < 0 || n as u64 > crate::operator_movers_universe::MAX_UNIVERSE_BYTES as u64
        }) {
            return Err("too large".to_string());
        }
        read_body_bounded(
            out.body,
            crate::operator_movers_universe::MAX_UNIVERSE_BYTES,
        )
        .await
    }
    async fn put_viewer_heartbeat(&self, body: Vec<u8>) -> Result<(), String> {
        let (bucket, owner) = live_view_target(&self.live_view_bucket, &self.live_view_owner)?;
        self.s3
            .put_object()
            .bucket(bucket)
            .key(crate::operator_movers_universe::MOVERS_VIEWER_OBJECT_KEY)
            .expected_bucket_owner(owner)
            .content_type("application/json")
            .body(aws_sdk_s3::primitives::ByteStream::from(body))
            .send()
            .await
            .map(|_| ())
            .map_err(|err| aws_sdk_s3::error::DisplayErrorContext(&err).to_string())
    }
    fn movers_cache(&self) -> Option<&crate::operator_movers::MoversCache> {
        Some(&self.movers_cache)
    }
    fn auth_failures(&self) -> &AuthFailureGuard {
        &self.auth_failures
    }

    async fn telegram_identity_parameters(&self) -> Option<(String, String)> {
        let bot_param = std::env::var("TELEGRAM_BOT_TOKEN_SSM_PARAM").ok()?;
        let chat_param = std::env::var("TELEGRAM_CHAT_ID_SSM_PARAM").ok()?;
        let (bot, chat) = tokio::join!(
            self.cached_param(&bot_param),
            self.cached_param(&chat_param)
        );
        if bot.is_empty() || chat.is_empty() {
            return None;
        }
        Some((bot, chat))
    }

    async fn control_secret(&self) -> String {
        self.cached_param(&self.secret_param).await
    }

    async fn newer_control_secret(&self, used: &str) -> Option<String> {
        // The lock is released before the read below.
        let held = lock_unpoisoned(&self.param_cache)
            .get(&self.secret_param)
            .map(|(value, at)| (value.clone(), at.elapsed().as_secs_f64()));
        if held.is_some_and(|(value, age)| value == used && age < SECRET_REREAD_MIN_AGE_SECS) {
            return None;
        }
        let fresh = self.load_param(&self.secret_param).await;
        if fresh.is_empty() {
            return None;
        }
        let mut cache = lock_unpoisoned(&self.param_cache);
        store_cached_param(
            &mut cache,
            &self.secret_param,
            &fresh,
            std::time::Instant::now(),
        );
        (fresh != used).then_some(fresh)
    }

    fn market_hours_now(&self) -> bool {
        market_open_now(
            Utc::now(),
            &self.env(crate::muhurat_window::MUHURAT_SESSIONS_ENV),
        )
    }

    fn capture_window_now(&self) -> bool {
        let now = Utc::now();
        let muhurat =
            std::env::var(crate::muhurat_window::MUHURAT_SESSIONS_ENV).unwrap_or_default();
        let in_day =
            is_capture_window(now) || crate::muhurat_window::is_muhurat_date_raw(now, &muhurat);
        capture_window_with_muhurat_tail(in_day, now, &muhurat)
    }

    fn data_destructive_locked_now(&self) -> bool {
        is_data_destructive_locked_with_muhurat(
            Utc::now(),
            &self.env(crate::muhurat_window::MUHURAT_SESSIONS_ENV),
        )
    }

    fn data_wipes_authorized(&self) -> bool {
        CONSOLE_DATA_WIPES_AUTHORIZED
    }

    fn now_epoch(&self) -> i64 {
        Utc::now().timestamp()
    }

    fn env(&self, key: &str) -> String {
        std::env::var(key).unwrap_or_default()
    }

    async fn ec2_start(&self) -> Result<(), String> {
        self.ec2
            .start_instances()
            .instance_ids(&self.instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| crate::clients::aws_error_text(&e))
    }

    async fn ec2_stop(&self) -> Result<(), String> {
        self.ec2
            .stop_instances()
            .instance_ids(&self.instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| crate::clients::aws_error_text(&e))
    }

    async fn write_owner_stop(&self, value: &str) -> Result<(), String> {
        let param = std::env::var(crate::owner_stop::OWNER_STOP_PARAM_ENV)
            .unwrap_or_else(|_| crate::owner_stop::DEFAULT_OWNER_STOP_PARAM.to_string());
        self.ssm
            .put_parameter()
            .name(param)
            .value(value)
            .r#type(aws_sdk_ssm::types::ParameterType::String)
            .overwrite(true)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| crate::clients::aws_error_text(&e))
    }

    async fn ec2_reboot(&self) -> Result<(), String> {
        self.ec2
            .reboot_instances()
            .instance_ids(&self.instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| crate::clients::aws_error_text(&e))
    }

    async fn instance_state(&self) -> Result<String, String> {
        let out = self
            .ec2
            .describe_instances()
            .instance_ids(&self.instance_id)
            .send()
            .await
            .map_err(|e| crate::clients::aws_error_text(&e))?;
        // legacy `["Reservations"][0]["Instances"][0]["State"]["Name"]` —
        // a missing element raised (→ 500); Err mirrors that.
        out.reservations()
            .first()
            .and_then(|r| r.instances().first())
            .and_then(|i| i.state())
            .and_then(|s| s.name())
            .map(|n| n.as_str().to_string())
            .ok_or_else(|| "describe_instances: no instance state".to_string())
    }

    async fn ssm_shell(&self, commands: &[String]) -> Result<String, String> {
        let out = self
            .ssm
            .send_command()
            .instance_ids(&self.instance_id)
            .document_name("AWS-RunShellScript")
            .parameters("commands", commands.to_vec())
            .timeout_seconds(SSM_DELIVERY_TIMEOUT_SECS)
            .send()
            .await
            .map_err(|e| crate::clients::aws_error_text(&e))?;
        out.command()
            .and_then(|c| c.command_id())
            .map(ToString::to_string)
            .ok_or_else(|| "send_command: no CommandId".to_string())
    }

    async fn ssm_shell_sync(&self, commands: &[String], timeout_secs: f64) -> String {
        // legacy `_ssm_shell_sync` (handler.py:301-321): "" on any failure —
        // callers degrade to an empty snapshot, never a 500.
        ssm_shell_sync_bounded(
            timeout_secs,
            VIEW_POLL_SECS,
            || self.ssm_shell(commands),
            |cid| async move { self.command_invocation(&cid).await },
        )
        .await
    }

    async fn command_invocation(
        &self,
        command_id: &str,
    ) -> Result<(String, String, String), String> {
        let inv = self
            .ssm
            .get_command_invocation()
            .command_id(command_id)
            .instance_id(&self.instance_id)
            .send()
            .await
            .map_err(|e| crate::clients::aws_error_text(&e))?;
        Ok((
            inv.status()
                .map(|s| s.as_str().to_string())
                .unwrap_or_default(),
            inv.standard_output_content()
                .unwrap_or_default()
                .to_string(),
            inv.standard_error_content().unwrap_or_default().to_string(),
        ))
    }

    async fn firing_alarms(&self) -> Option<Vec<String>> {
        self.firing_alarms_paged()
            .await
            .map(|(mut names, truncated)| {
                if truncated {
                    names.push(ALARMS_TRUNCATED_SENTINEL.to_string());
                }
                names
            })
    }

    async fn firing_alarms_paged(&self) -> Option<(Vec<String>, bool)> {
        firing_alarms_from_client(&self.cloudwatch).await
    }

    async fn month_to_date_cost(&self) -> String {
        // legacy `_month_to_date_cost` (handler.py:1492-1507) — "" on any
        // failure. 2026-10-22 (plan item 63, operator Quote 37): read from the
        // free AWS Budgets `DescribeBudget` (was paid Cost Explorer). AWS
        // refreshes that figure about every 8 to 12 hours and does not say
        // when it last did, so the page shows "date unknown" (2026-12-24).
        let coords = match self.budget_coords.as_ref() {
            Ok(coords) => coords,
            Err(e) => {
                tracing::warn!(code = "LAMBDA-CONFIG-01", error = %e, "operator-portal month-to-date cost: budget coordinates missing");
                return String::new();
            }
        };
        match crate::budget_spend::describe_spend_reading(&self.budgets, coords).await {
            Ok(reading) => format_mtd_cost_reading(reading, chrono::Utc::now()),
            Err(e) => {
                tracing::warn!(code = "LAMBDA-AWS-01", error = %e, "operator-portal month-to-date cost unavailable");
                String::new()
            }
        }
    }

    async fn binary_sha(&self) -> String {
        let v = self.cached_param(&self.binary_sha_param).await;
        let t = v.trim();
        if t.is_empty() {
            "unknown".to_string()
        } else {
            t.to_string()
        }
    }

    fn portal_sha(&self) -> String {
        let v = std::env::var("PORTAL_GIT_SHA").unwrap_or_default();
        let t = v.trim();
        if t.is_empty() {
            "unknown".to_string()
        } else {
            t.to_string()
        }
    }

    async fn main_sha(&self) -> String {
        let now = std::time::Instant::now();
        {
            let cache = lock_unpoisoned(&self.main_sha_cache);
            let age = cache
                .1
                .map_or(f64::INFINITY, |ts| now.duration_since(ts).as_secs_f64());
            if main_sha_cache_fresh(&cache.0, age) {
                return cache.0.clone();
            }
        }
        if let Some(sha) = self.fetch_main_sha().await {
            *lock_unpoisoned(&self.main_sha_cache) = (sha.clone(), Some(now));
            return sha;
        }
        let cache = lock_unpoisoned(&self.main_sha_cache);
        let age = cache
            .1
            .map_or(f64::INFINITY, |ts| now.duration_since(ts).as_secs_f64());
        resolve_main_sha_after_failed_fetch(&cache.0, age)
    }
}

/// Format a [`crate::budget_spend::SpendReading`] for the portal's
/// `cost_mtd_usd` field: the spend, this month's stop line and the IST date
/// AWS last refreshed the figure, as `47.32 of $66 (as of 22 Dec)`; the page
/// puts the `$` in front (2026-12-24: AWS's figure can be two days old, and a
/// bare amount hid that). Returns `""` (unavailable) when AWS Budgets
/// `LastUpdatedTime` still points at an earlier UTC billing month so the
/// console does not display last month's final bill as the new month's MTD.
pub fn format_mtd_cost_reading(
    reading: crate::budget_spend::SpendReading,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> String {
    if crate::budget_spend::is_from_earlier_utc_month(reading.last_updated_unix_secs, now_utc) {
        tracing::warn!(
            actual_usd = reading.actual_usd,
            last_updated_unix_secs = ?reading.last_updated_unix_secs,
            "operator-portal month-to-date cost suppressed: AWS Budgets reading is from an earlier UTC month"
        );
        return String::new();
    }
    let line = crate::hard_stop_guard::effective_budget_kill_usd(
        crate::budget_digest::BUDGET_USD,
        chrono::Datelike::year(&now_utc),
        chrono::Datelike::month(&now_utc),
    );
    let as_of = crate::budget_spend::figure_date_ist(reading.last_updated_unix_secs, now_utc)
        .map_or_else(
            || {
                let day = chrono::Datelike::day(&now_utc);
                if day <= crate::budget_spend::LAST_MONTHS_TOTAL_LAST_DAY {
                    "may be last month's, date unknown".to_string()
                } else {
                    "date unknown".to_string()
                }
            },
            |date| format!("as of {}", date.format("%-d %b")),
        );
    format!("{:.2} of ${line:.0} ({as_of})", reading.actual_usd)
}

static AWS_SHELL: tokio::sync::OnceCell<AwsShell> = tokio::sync::OnceCell::const_new();

/// Entry point invoked by the thin `operator-control` bin — builds the live
/// AWS shell once per Lambda container and delegates to the pure router.
pub async fn handle(event: Value) -> Result<Value, lambda_runtime::Error> {
    let shell = AWS_SHELL.get_or_init(AwsShell::new).await;
    Ok(route(&event, shell).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    // ------------------------------------------------------- class HttpMethod
    #[test]
    fn test_function_url_v2_get() {
        let ev = json!({"requestContext": {"http": {"method": "get"}}});
        assert_eq!(http_method(&ev), "GET");
    }

    #[test]
    fn test_missing_method_defaults_to_post() {
        // Fail closed: a malformed event is treated as an action (hits auth),
        // never as a free page serve.
        assert_eq!(http_method(&json!({})), "POST");
    }

    #[test]
    fn test_format_mtd_cost_reading_suppresses_prior_utc_month_lag() {
        let jan_4 = chrono::Utc
            .with_ymd_and_hms(2027, 1, 4, 6, 0, 0)
            .single()
            .unwrap();
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let dec_31 = chrono::Utc
            .with_ymd_and_hms(2026, 12, 31, 22, 0, 0)
            .single()
            .unwrap()
            .timestamp() as f64;
        let stale = crate::budget_spend::SpendReading {
            actual_usd: 53.95,
            last_updated_unix_secs: Some(dec_31),
        };
        assert_eq!(format_mtd_cost_reading(stale, jan_4), "");

        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let jan_4_early = chrono::Utc
            .with_ymd_and_hms(2027, 1, 4, 1, 0, 0)
            .single()
            .unwrap()
            .timestamp() as f64;
        let fresh = crate::budget_spend::SpendReading {
            actual_usd: 6.25,
            last_updated_unix_secs: Some(jan_4_early),
        };
        assert_eq!(
            format_mtd_cost_reading(fresh, jan_4),
            "6.25 of $54 (as of 4 Jan)"
        );

        let unstamped = crate::budget_spend::SpendReading {
            actual_usd: 4.5,
            last_updated_unix_secs: None,
        };
        assert_eq!(
            format_mtd_cost_reading(unstamped, jan_4),
            "4.50 of $54 (date unknown)"
        );
        // On UTC days 1 to 3 it may still be December's total.
        assert_eq!(
            format_mtd_cost_reading(unstamped, jan_4 - TimeDelta::days(1)),
            "4.50 of $54 (may be last month's, date unknown)"
        );
    }

    /// 2026-12-24: the page showed the amount alone, so a figure two days old
    /// read as today's and the stop line was nowhere.
    #[test]
    fn test_regression_format_mtd_cost_reading_names_the_stop_line_and_the_figures_date() {
        let at = |day, hour| {
            chrono::Utc
                .with_ymd_and_hms(2026, 12, day, hour, 0, 0)
                .single()
                .unwrap()
        };
        // Refreshed 21 Dec 20:00 UTC, which is 22 Dec in India.
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let stamp = at(21, 20).timestamp() as f64;
        let reading = crate::budget_spend::SpendReading {
            actual_usd: 47.32,
            last_updated_unix_secs: Some(stamp),
        };
        assert_eq!(
            format_mtd_cost_reading(reading, at(24, 9)),
            "47.32 of $66 (as of 22 Dec)"
        );
    }

    // ------------------------------------------------- class MarketHoursGuard

    /// 2026-08-07 drift pin. `aws-lambdas` deliberately does NOT depend on
    /// `tickvault-common` (lambda binary size), so `MARKET_CLOSE_IST_NANOS` is
    /// out of scope for a `const _: () = assert!(…)`. This test is therefore
    /// the ONLY thing pinning this boundary — it is checked by TEST, not by
    /// the compiler, and that difference is stated plainly rather than implied.
    ///
    /// If the canonical NSE close moves again, this test must move with it.
    #[test]
    fn market_close_matches_canonical_ist_close() {
        // MARKET_CLOSE_IST_NANOS == 56_700_000_000_000 (15:45 IST; Wave-19A SEBI CAS 2.0).
        assert_eq!(
            MKT_CLOSE_SECS, 56_700,
            "operator-control market close drifted from the canonical NSE close"
        );
        assert_eq!(MKT_OPEN_SECS, 33_300, "market open drifted");
    }

    #[test]
    fn test_closing_auction_window_is_market_hours() {
        // 15:35 IST Mon == 10:05 UTC Mon — inside the closing auction, which
        // read as CLOSED while MKT_CLOSE_SECS was stale at 15:30.
        let utc = Utc.with_ymd_and_hms(2026, 6, 1, 10, 5, 0).unwrap();
        assert!(is_market_hours(utc));
    }

    /// 25 Dec 2026 is a Friday and an NSE holiday; 11:00 IST is 05:30 UTC.
    #[test]
    fn test_regression_market_open_now_knows_holidays_and_muhurat_sessions() {
        let at = |m, d, h, mi| Utc.with_ymd_and_hms(2026, m, d, h, mi, 0).unwrap();
        assert!(is_market_hours(at(12, 25, 5, 30)), "the old answer");
        assert!(!market_open_now(at(12, 25, 5, 30), ""));
        // The Thursday before is an ordinary session: open at 11:00 AM only.
        assert!(market_open_now(at(12, 24, 5, 30), ""));
        assert!(!market_open_now(at(12, 24, 12, 0), ""));
        // Sunday 8 Nov 2026, 18:00-19:15 IST: open inside the session only.
        let muhurat = "2026-11-08@18:00-19:15";
        assert!(market_open_now(at(11, 8, 12, 30), muhurat));
        assert!(market_open_now(at(11, 8, 13, 44), muhurat));
        assert!(!market_open_now(at(11, 8, 12, 29), muhurat));
        assert!(!market_open_now(at(11, 8, 13, 45), muhurat));
        assert!(!market_open_now(at(11, 8, 12, 30), ""));
        assert!(!market_open_now(at(11, 7, 12, 30), muhurat));
    }

    #[test]
    fn test_inside_window_monday_1100_ist_is_market_hours() {
        // 11:00 IST Mon == 05:30 UTC Mon.
        let utc = Utc.with_ymd_and_hms(2026, 6, 1, 5, 30, 0).unwrap();
        assert!(is_market_hours(utc));
    }

    #[test]
    fn test_after_close_monday_1600_ist_is_not_market_hours() {
        // 16:00 IST Mon == 10:30 UTC Mon.
        let utc = Utc.with_ymd_and_hms(2026, 6, 1, 10, 30, 0).unwrap();
        assert!(!is_market_hours(utc));
    }

    #[test]
    fn test_weekend_is_never_market_hours() {
        // 2026-06-06 is a Saturday; any time → closed.
        let utc = Utc.with_ymd_and_hms(2026, 6, 6, 5, 30, 0).unwrap();
        assert!(!is_market_hours(utc));
    }

    // ---------------------------------------------------- class Authorization
    // legacy monkeypatched `handler._control_secret`; the Rust core takes the
    // secret as a parameter, so the fixture secret is passed directly.
    const AUTH_SECRET: &str = "s3cret-token"; // test fixture, not a credential

    #[test]
    fn test_correct_bearer_is_authorized() {
        assert!(authorized(
            &json!({"authorization": "Bearer s3cret-token"}),
            AUTH_SECRET
        ));
    }

    #[test]
    fn test_wrong_bearer_is_rejected() {
        assert!(!authorized(
            &json!({"authorization": "Bearer nope"}),
            AUTH_SECRET
        ));
    }

    #[test]
    fn test_missing_header_is_rejected() {
        assert!(!authorized(&json!({}), AUTH_SECRET));
    }

    #[test]
    fn test_no_configured_secret_denies_all() {
        assert!(!authorized(
            &json!({"authorization": "Bearer anything"}),
            ""
        ));
    }

    // ---------------------------------------------------------- class SafeSql
    #[test]
    fn test_select_is_allowed() {
        assert!(is_safe_sql("SELECT count() FROM ticks"));
        assert!(is_safe_sql("  with x as (select 1) select * from x"));
        assert!(is_safe_sql("SHOW COLUMNS FROM ticks"));
    }

    #[test]
    fn test_mutations_are_rejected() {
        for q in [
            "DROP TABLE ticks",
            "delete from ticks",
            "insert into ticks values (1)",
            "update ticks set x=1",
            "truncate table ticks",
            "alter table ticks add column z int",
            "select 1; drop table ticks", // banned keyword anywhere
        ] {
            assert!(!is_safe_sql(q), "{q}");
        }
    }

    #[test]
    fn test_empty_or_non_read_is_rejected() {
        assert!(!is_safe_sql(""));
        assert!(!is_safe_sql("   "));
        // not a prefix word? still starts with 'explain'
        assert!(!is_safe_sql("explainx select 1"));
        assert!(!is_safe_sql("vacuum"));
    }

    // -------------------------------------------------- class SafeSqlHardened
    // DB-console hardening (2026-07-02): single-statement, no comments,
    // QuestDB mutators banned anywhere, server-side row cap.
    #[test]
    fn test_chained_unlisted_mutator_rejected() {
        // THE pre-hardening gap: 'backup' was not in the banned list and the
        // first-word check only saw "select", so a ';'-chained second
        // statement slipped through. Now BOTH the single-statement rule and
        // the extended banned list reject it.
        assert!(!is_safe_sql("select 1; backup table ticks"));
    }

    #[test]
    fn test_multi_statement_rejected_single_trailing_semicolon_ok() {
        assert!(!is_safe_sql("select 1; select 2"));
        assert!(!is_safe_sql("select 1;;"));
        assert!(!is_safe_sql(";"));
        assert!(is_safe_sql("select 1;")); // ONE trailing ';' stripped
    }

    #[test]
    fn test_console_shared_corpus_pins() {
        // Cross-language freeze with the console lambdas' legacy suites
        // (deploy/aws/lambda/questdb-console-{front,proxy}/test_handler.py):
        // with the legacy operator-control oracle retired, those suites pin
        // FROZEN verdicts on a shared corpus — this test pins the same three
        // entries the pre-port oracle comparison covered but the inline
        // SafeSql tests did not.
        assert!(is_safe_sql("select 1 ;")); // space before the ONE stripped ';'
        assert!(is_safe_sql("select 1 union all select 2")); // no mutator word
        assert!(!is_safe_sql("(select 1)")); // leading non-letter → empty first word
    }

    #[test]
    fn test_sql_comments_rejected() {
        assert!(!is_safe_sql("-- comment\nselect 1"));
        assert!(!is_safe_sql("select 1 -- tail comment"));
        assert!(!is_safe_sql("select /* hidden */ 1"));
    }

    #[test]
    fn test_with_insert_still_rejected() {
        assert!(!is_safe_sql(
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"
        ));
    }

    #[test]
    fn test_questdb_mutator_keywords_rejected_anywhere() {
        for kw in [
            "backup",
            "checkpoint",
            "snapshot",
            "cancel",
            "set",
            "refresh",
            "detach",
            "attach",
            "dedup",
            "squash",
            "resume",
            "suspend",
        ] {
            assert!(!is_safe_sql(&format!("select {kw} from ticks")), "{kw}");
            assert!(!is_safe_sql(&format!("{kw} table ticks")), "{kw}");
        }
    }

    #[test]
    fn test_plain_reads_still_pass() {
        assert!(is_safe_sql("SELECT * FROM ticks LIMIT 10"));
        assert!(is_safe_sql("SHOW TABLES"));
        assert!(is_safe_sql(
            "SELECT table_name FROM tables() ORDER BY table_name"
        ));
        assert!(is_safe_sql("SELECT * FROM table_columns('ticks')"));
        // word-boundary sanity: 'offset' must not trip the 'set' ban.
        assert!(is_safe_sql("select * from ticks limit 10 offset"));
    }

    // -------------------------------------------------------- class SqlRowCap
    #[test]
    fn test_oversized_user_limit_is_clamped_to_1000() {
        assert_eq!(
            cap_sql_rows("select * from ticks limit 99999"),
            "select * from ticks LIMIT 1000"
        );
    }

    #[test]
    fn test_missing_limit_is_appended_for_select() {
        assert_eq!(
            cap_sql_rows("select * from ticks"),
            "select * from ticks LIMIT 1000"
        );
    }

    #[test]
    fn test_small_user_limit_is_kept() {
        assert_eq!(
            cap_sql_rows("select * from ticks limit 50"),
            "select * from ticks limit 50"
        );
    }

    #[test]
    fn test_show_is_left_untouched() {
        // Appending LIMIT to SHOW would be a syntax error; output is tiny.
        assert_eq!(cap_sql_rows("SHOW TABLES"), "SHOW TABLES");
    }

    #[test]
    fn test_trailing_semicolon_is_stripped_before_append() {
        assert_eq!(cap_sql_rows("select 1;"), "select 1 LIMIT 1000");
    }

    #[test]
    fn test_sql_max_rows_constant_is_1000() {
        assert_eq!(SQL_MAX_ROWS, 1000);
    }

    // Rust-side parity extras for the row cap's QuestDB range/negative forms
    // (pinned by the legacy docstring; exercised here so the port cannot
    // silently diverge on them).
    #[test]
    fn parity_range_and_negative_limits_left_as_is() {
        assert_eq!(
            cap_sql_rows("select * from t limit 10,20"),
            "select * from t limit 10,20"
        );
        assert_eq!(
            cap_sql_rows("select * from t limit -5"),
            "select * from t limit -5"
        );
        // i64-overflowing positive limit still clamps (legacy bigint parity).
        assert_eq!(
            cap_sql_rows("select * from t limit 99999999999999999999999"),
            "select * from t LIMIT 1000"
        );
    }

    // ---------------------------------------- class QdbConsoleUrlAction (mint)
    // The full lambda-dispatch halves of this class are ported with the
    // routing unit; the pure mint vector + TTL ratchet live here.
    #[test]
    fn test_mint_helper_ttl_constant_is_90() {
        assert_eq!(QDB_LINK_TTL_SECS, 90);
    }

    #[test]
    fn mint_qdb_link_token_matches_legacy_hexdigest_vector() {
        // Byte-exact oracle vector: legacy
        //   hmac.new(b"s3cret-token", b"qdblink|1780000090", sha256).hexdigest()
        // == "643a1010a7594e457633d6a2ba7f0e31dd84efbb8b0bf4191a1b5bed07caa163".
        let tok = mint_qdb_link_token(AUTH_SECRET, 1_780_000_000, QDB_LINK_TTL_SECS);
        assert_eq!(
            tok,
            "1780000090.643a1010a7594e457633d6a2ba7f0e31dd84efbb8b0bf4191a1b5bed07caa163"
        );
        assert_eq!(
            mint_qdb_link_token_default_ttl(AUTH_SECRET, 1_780_000_000),
            tok
        );
    }

    // =====================================================================
    // Full 1:1 port of the remaining legacy test classes
    // (deploy/aws/lambda/operator-control/test_handler.py). Test NAMES match
    // the legacy names byte-for-byte so the parity check is mechanical.
    // =====================================================================

    use crate::operator_control_action_commands::{
        DOCKER_NUKE_BARE_COMMANDS, DOCKER_RESET_COMMANDS, WIPE_QUESTDB_COMMANDS,
    };
    use crate::operator_control_commands::{FEEDS_VIEW_COMMANDS, LATENCY_COMMANDS, VIEW_COMMANDS};

    // ------------------------------------------------------------ MockShell
    // The legacy tests monkeypatched module globals (`_control_secret`,
    // `_is_market_hours`, `_ssm_shell`, `_ssm_shell_sync`, `_client`); the
    // Rust router is generic over [`OpsShell`], so ONE mock mirrors every
    // seam. Defaults mirror the legacy fixtures: secret "s3cret-token",
    // market CLOSED (WipeGate pins the clock off-hours), instance running.
    struct MockShell {
        stock_movers_cache: crate::operator_stock_movers::MoversCache,
        movers_cache: crate::operator_movers::MoversCache,
        movers_gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
        last_movers_command: std::sync::atomic::AtomicBool,
        secret: String,
        /// The key after a rotation, returned by the second look.
        newer_secret: Option<String>,
        market_hours: bool,
        /// `None` = the data-destructive lock follows `market_hours` (every
        /// pre-PR20 test's assumption); `Some(v)` pins it independently, for
        /// the 09:00-09:15 and 15:40-15:45 edges where the two differ.
        destructive_locked: Option<bool>,
        /// `true` by default so the older tests keep exercising the gated
        /// path a future dated quote would re-open; production returns
        /// [`CONSOLE_DATA_WIPES_AUTHORIZED`] (`false`), pinned by
        /// `test_regression_console_data_wipes_are_refused_at_any_hour`.
        wipes_authorized: bool,
        now: i64,
        env: std::collections::HashMap<String, String>,
        ssm_result: Result<String, String>,
        /// `Some(msg)` = the legacy `self.fail("SSM must not be called…")`
        /// stub — any ssm_shell call panics the test.
        forbid_ssm: Option<&'static str>,
        sync_output: String,
        instance_state: Result<String, String>,
        ec2_ok: bool,
        invocation: Result<(String, String, String), String>,
        alarms: Option<Vec<String>>,
        cost: String,
        captured: std::sync::Mutex<Vec<Vec<String>>>,
        captured_sync: std::sync::Mutex<Vec<Vec<String>>>,
        auth_failures: AuthFailureGuard,
        /// Plan PR MV: the published movers universe object.
        published_universe: Result<Vec<u8>, String>,
        published_reads: std::sync::atomic::AtomicUsize,
        /// Plan PR MV: how long reading it takes (paused-clock tests).
        published_delay_ms: u64,
        /// Plan PR MV review: viewer heartbeats written.
        heartbeats: std::sync::Mutex<Vec<Vec<u8>>>,
        clock_after_heartbeat: Option<i64>,
        /// Box-control press records written.
        presses: std::sync::Mutex<Vec<PressRecord>>,
        /// Stopped-by-owner notes stored; `false` = storing them fails.
        owner_notes: std::sync::Mutex<Vec<String>>,
        owner_note_ok: bool,
    }

    impl Default for MockShell {
        fn default() -> Self {
            Self {
                stock_movers_cache: crate::operator_stock_movers::MoversCache::default(),
                movers_cache: crate::operator_movers::MoversCache::default(),
                movers_gate: None,
                last_movers_command: std::sync::atomic::AtomicBool::new(false),
                secret: AUTH_SECRET.to_string(),
                newer_secret: None,
                market_hours: false,
                destructive_locked: None,
                wipes_authorized: true,
                now: 1_780_000_000,
                env: std::collections::HashMap::new(),
                ssm_result: Ok("cid-1".to_string()),
                forbid_ssm: None,
                sync_output: String::new(),
                instance_state: Ok("running".to_string()),
                ec2_ok: true,
                invocation: Err("not registered".to_string()),
                alarms: Some(Vec::new()),
                cost: String::new(),
                captured: std::sync::Mutex::new(Vec::new()),
                captured_sync: std::sync::Mutex::new(Vec::new()),
                auth_failures: AuthFailureGuard::new(),
                published_universe: Err("absent".to_string()),
                published_reads: Default::default(),
                published_delay_ms: 0,
                heartbeats: std::sync::Mutex::new(Vec::new()),
                clock_after_heartbeat: None,
                presses: std::sync::Mutex::new(Vec::new()),
                owner_notes: std::sync::Mutex::new(Vec::new()),
                owner_note_ok: true,
            }
        }
    }

    impl MockShell {
        fn captured_joined(&self) -> String {
            self.captured
                .lock()
                .unwrap()
                .iter()
                .map(|cmds| cmds.join("\n"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    impl OpsShell for MockShell {
        fn stock_movers_cache(&self) -> Option<&crate::operator_stock_movers::MoversCache> {
            Some(&self.stock_movers_cache)
        }
        async fn movers_universe_object(&self) -> Result<bytes::Bytes, String> {
            self.published_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.published_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.published_delay_ms)).await;
            }
            self.published_universe.clone().map(bytes::Bytes::from)
        }
        async fn put_viewer_heartbeat(&self, body: Vec<u8>) -> Result<(), String> {
            self.heartbeats.lock().unwrap().push(body);
            Ok(())
        }
        fn movers_cache(&self) -> Option<&crate::operator_movers::MoversCache> {
            Some(&self.movers_cache)
        }
        fn auth_failures(&self) -> &AuthFailureGuard {
            &self.auth_failures
        }
        async fn telegram_identity_parameters(&self) -> Option<(String, String)> {
            Some((
                self.env.get("test-bot")?.clone(),
                self.env.get("test-chat")?.clone(),
            ))
        }
        async fn control_secret(&self) -> String {
            self.secret.clone()
        }
        async fn newer_control_secret(&self, used: &str) -> Option<String> {
            self.newer_secret.clone().filter(|s| s != used)
        }
        fn market_hours_now(&self) -> bool {
            self.market_hours
        }
        fn capture_window_now(&self) -> bool {
            // Same window as the data lock on a weekday, which these are.
            self.destructive_locked.unwrap_or(self.market_hours)
        }
        fn data_destructive_locked_now(&self) -> bool {
            self.destructive_locked.unwrap_or(self.market_hours)
        }
        fn data_wipes_authorized(&self) -> bool {
            self.wipes_authorized
        }
        fn now_epoch(&self) -> i64 {
            self.clock_after_heartbeat
                .filter(|_| !self.heartbeats.lock().unwrap().is_empty())
                .unwrap_or(self.now)
        }
        fn record_press(&self, record: &PressRecord) {
            self.presses.lock().unwrap().push(record.clone());
        }
        fn env(&self, key: &str) -> String {
            self.env.get(key).cloned().unwrap_or_default()
        }
        async fn ec2_start(&self) -> Result<(), String> {
            if self.ec2_ok {
                Ok(())
            } else {
                Err("ec2 down".to_string())
            }
        }
        async fn ec2_stop(&self) -> Result<(), String> {
            if self.ec2_ok {
                Ok(())
            } else {
                Err("ec2 down".to_string())
            }
        }
        async fn write_owner_stop(&self, value: &str) -> Result<(), String> {
            if !self.owner_note_ok {
                return Err("ssm down".to_string());
            }
            self.owner_notes.lock().unwrap().push(value.to_string());
            Ok(())
        }
        async fn ec2_reboot(&self) -> Result<(), String> {
            if self.ec2_ok {
                Ok(())
            } else {
                Err("ec2 down".to_string())
            }
        }
        async fn instance_state(&self) -> Result<String, String> {
            self.instance_state.clone()
        }
        async fn ssm_shell(&self, commands: &[String]) -> Result<String, String> {
            if let Some(msg) = self.forbid_ssm {
                panic!("{msg}");
            }
            let movers = commands.len() == 1
                && (commands[0] == crate::operator_control_action_commands::MOVERS_COMMAND
                    || commands[0].starts_with("/opt/tickvault/bin/tv-movers --filter "));
            self.last_movers_command
                .store(movers, std::sync::atomic::Ordering::Relaxed);
            if movers {
                self.captured_sync.lock().unwrap().push(commands.to_vec());
                if let Some(gate) = &self.movers_gate {
                    gate.acquire().await.unwrap().forget();
                }
            } else {
                self.captured.lock().unwrap().push(commands.to_vec());
            }
            self.ssm_result.clone()
        }
        async fn ssm_shell_sync(&self, commands: &[String], _timeout_secs: f64) -> String {
            self.captured_sync.lock().unwrap().push(commands.to_vec());
            if let Some(gate) = &self.movers_gate {
                gate.acquire().await.unwrap().forget();
            }
            self.sync_output.clone()
        }
        async fn command_invocation(
            &self,
            _command_id: &str,
        ) -> Result<(String, String, String), String> {
            if self
                .last_movers_command
                .load(std::sync::atomic::Ordering::Relaxed)
                && self.invocation == Err("not registered".into())
            {
                Ok(("Success".into(), self.sync_output.clone(), String::new()))
            } else {
                self.invocation.clone()
            }
        }
        async fn firing_alarms(&self) -> Option<Vec<String>> {
            self.alarms.clone()
        }
        async fn month_to_date_cost(&self) -> String {
            self.cost.clone()
        }
        async fn binary_sha(&self) -> String {
            "unknown".to_string()
        }
        fn portal_sha(&self) -> String {
            // Same 3-line resolution as AwsShell::portal_sha, fed from the
            // mock env map (the legacy runtime manipulated process env; edition-2024
            // `std::env::set_var` is unsafe + racy under parallel tests).
            let v = self.env("PORTAL_GIT_SHA");
            let t = v.trim();
            if t.is_empty() {
                "unknown".to_string()
            } else {
                t.to_string()
            }
        }
        async fn main_sha(&self) -> String {
            "unknown".to_string()
        }
    }

    include!("operator_control/telegram_route_tests.rs");

    // ------------------------------------------------------- event helpers
    fn get_event() -> Value {
        json!({"requestContext": {"http": {"method": "GET"}}})
    }

    fn post_event(body: &Value, token: Option<&str>) -> Value {
        let headers = match token {
            Some(t) => json!({"authorization": format!("Bearer {t}")}),
            None => json!({}),
        };
        json!({
            "requestContext": {"http": {"method": "POST"}},
            "headers": headers,
            "body": body.to_string(),
        })
    }

    async fn post(shell: &MockShell, body: Value) -> Value {
        route(&post_event(&body, Some(AUTH_SECRET)), shell).await
    }

    #[tokio::test]
    async fn movers_authentication_and_stopped_state_precede_any_private_request() {
        let shell = MockShell::default();
        let reply = route(&post_event(&json!({"action":"fno-stocks"}), None), &shell).await;
        assert_eq!(status_of(&reply), 401);
        assert!(shell.captured_sync.lock().unwrap().is_empty());
        let stopped = MockShell {
            instance_state: Ok("stopped".into()),
            ..Default::default()
        };
        let reply = post(&stopped, json!({"action":"fno-stocks"})).await;
        let body: Value = serde_json::from_str(reply["body"].as_str().unwrap()).unwrap();
        assert_eq!(body["movers"]["code"], "instance_stopped");
        assert!(stopped.captured_sync.lock().unwrap().is_empty());
        assert!(stopped.captured.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn movers_fixed_command_cache_expires_and_never_forwards_user_input() {
        use crate::operator_movers_wire::{BridgeError, Reply};
        let now = MockShell::default().now;
        let shell = MockShell {
            sync_output: serde_json::to_string(&Reply::error(BridgeError::AppUnauthorized, now))
                .unwrap(),
            ..Default::default()
        };
        for _ in 0..3 {
            let reply = post(&shell, json!({"action":"fno-stocks", "url":"https://invalid.example", "command":"ignored"})).await;
            let body: Value = serde_json::from_str(reply["body"].as_str().unwrap()).unwrap();
            assert_eq!(body["movers"]["code"], "app_unauthorized");
        }
        assert_eq!(
            shell.captured_sync.lock().unwrap().as_slice(),
            &[vec![
                crate::operator_control_action_commands::MOVERS_COMMAND.to_string()
            ]]
        );
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        let _reply = post(&shell, json!({"action":"fno-stocks"})).await;
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn movers_concurrent_refresh_is_bounded_and_does_not_dispatch_twice() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let shell = MockShell {
            movers_gate: Some(gate.clone()),
            ..Default::default()
        };
        let (first, second) = tokio::join!(biased; post(&shell, json!({"action":"fno-stocks"})), async {
            let response = post(&shell, json!({"action":"fno-stocks"})).await;
            gate.add_permits(1);
            response
        });
        let a: Value = serde_json::from_str(first["body"].as_str().unwrap()).unwrap();
        let b: Value = serde_json::from_str(second["body"].as_str().unwrap()).unwrap();
        assert_eq!(a["movers"]["code"], "bridge_unavailable");
        assert_eq!(b["movers"]["code"], "busy");
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn movers_stalled_bridge_times_out_and_releases_in_flight_exclusion() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let shell = MockShell {
            movers_gate: Some(gate.clone()),
            ..Default::default()
        };
        let started = tokio::time::Instant::now();
        let reply = post(&shell, json!({"action":"fno-stocks"})).await;
        assert_eq!(body_of(&reply)["movers"]["code"], "timeout");
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(18));
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
        gate.add_permits(1);
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        let retry = post(&shell, json!({"action":"fno-stocks"})).await;
        assert_eq!(body_of(&retry)["movers"]["code"], "bridge_unavailable");
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn movers_valid_snapshot_preserves_prices_clock_and_declared_coverage() {
        let now = MockShell::default().now;
        let payload = json!({"version":1,"captured_at_epoch_secs":now,"result":"snapshot",
            "snapshot":{"status":"live","market_open":true,"as_of_ist":"10:15:00",
                "data_age_secs":2,"fno_stocks_total":236,"stocks_priced":1,"window_secs":900,
                "value_basis":"day volume x average traded price / 1 crore","selection_limit":20,
                "gainers_total":1,"losers_total":0,"losers":[],"gainers":[{
                    "security_id":123,"segment":"NSE_EQ","name":"EXAMPLE","ltp":123.45,
                    "prev_close":120.0,"change":3.45,"change_pct":2.875,"volume":1000,
                    "value_cr":0.0123,"last_trade_ist":"10:15:00"}]}});
        let shell = MockShell {
            sync_output: payload.to_string(),
            ..Default::default()
        };
        let reply = post(&shell, json!({"action":"fno-stocks"})).await;
        assert_eq!(status_of(&reply), 200);
        let body = body_of(&reply);
        assert_eq!(body["movers"], payload);
        assert_eq!(body["observed_at_epoch_secs"], now);
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
        assert!(shell.captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn filtered_movers_auth_and_invalid_filter_never_reach_ssm() {
        let shell = MockShell::default();
        assert_eq!(
            status_of(&route(&post_event(&json!({"action":"stock-movers"}), None), &shell).await),
            401
        );
        for filter in [
            json!({"offset":1}),
            json!({"search":"x".repeat(33)}),
            json!({"command":"evil"}),
            json!(null),
        ] {
            assert_eq!(
                status_of(&post(&shell, json!({"action":"stock-movers","filter":filter})).await),
                400
            );
        }
        assert!(shell.captured_sync.lock().unwrap().is_empty());
        let stopped = MockShell {
            instance_state: Ok("stopped".into()),
            ..Default::default()
        };
        assert_eq!(
            body_of(&post(&stopped, json!({"action":"stock-movers"})).await)["movers"]["code"],
            "instance_stopped"
        );
        assert!(stopped.captured_sync.lock().unwrap().is_empty());
    }
    // ------------------------------------------------ plan PR MV: S3 fast path
    fn published_universe(observed: i64, market_open: bool) -> Vec<u8> {
        use crate::operator_movers_universe::*;
        let listed = ListedStock {
            security_id: 2,
            segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
            name: "STOCK002".into(),
        };
        serde_json::to_vec(&MoversUniverse {
            format_version: UNIVERSE_FORMAT_VERSION,
            trading_date_ist: ist_date_of_epoch(observed).unwrap(),
            observed_at_epoch_secs: observed,
            read_at_ist_secs: observed + UNIVERSE_IST_OFFSET_SECS,
            market_open,
            window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
            prices: UniversePrices::Rows {
                rows: vec![PriceRow {
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    security_id: 2,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 110.0,
                    prev_close: Some(100.0),
                    volume: Some(10),
                    ts_ist_secs: observed + UNIVERSE_IST_OFFSET_SECS - 3,
                }],
            },
            fno: Some(vec![listed.clone()]),
            membership: Some(UniverseMembership {
                mtf: None,
                names: vec![listed],
                indices: vec!["Nifty 50".into()],
                by_stock: vec![StockIndices {
                    security_id: 2,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    indices: vec![0],
                }],
                partial: false,
            }),
        })
        .unwrap()
    }
    fn box_shell(published: Result<Vec<u8>, String>) -> MockShell {
        MockShell {
            sync_output: serde_json::to_string(&crate::operator_stock_movers_wire::Reply::error(
                crate::operator_movers_wire::BridgeError::AppUnavailable,
                MockShell::default().now,
            ))
            .unwrap(),
            published_universe: published,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn mtf_reads_a_valid_published_daily_list_without_an_extra_ssm_call() {
        use crate::operator_movers_universe::{MoversUniverse, MtfTerms};
        let now = MockShell::default().now;
        let mut universe: MoversUniverse =
            serde_json::from_slice(&published_universe(now - 3, false)).unwrap();
        universe.membership.as_mut().unwrap().mtf = Some(MtfTerms {
            observed_at_epoch_secs: now - 4,
            leverage_by_security_id: [(2, 1.0)].into(),
        });
        let shell = box_shell(Ok(serde_json::to_vec(&universe).unwrap()));
        let response = post(
            &shell,
            json!({"action":"stock-movers","filter":{"category":"mtf"}}),
        )
        .await;
        let movers = &body_of(&response)["movers"];
        assert_eq!(movers["snapshot"]["rows"][0]["mtf_leverage"], 1.0);
        assert_eq!(movers["snapshot"]["mtf_coverage"]["assessed"], 1);
        assert!(shell.captured_sync.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_stock_movers_answer_from_a_fresh_published_universe_without_ssm() {
        let now = MockShell::default().now;
        for filter in [
            json!({}),
            json!({"fno_only":false,"sort_by":"name","sort_order":"asc"}),
            json!({"fno_only":false,"index":"Nifty 50","direction":"gainers"}),
        ] {
            // 01:56 IST: the session is closed, as the universe says.
            let shell = box_shell(Ok(published_universe(now - 3, false)));
            let response = post(&shell, json!({"action":"stock-movers","filter":filter})).await;
            let movers = &body_of(&response)["movers"];
            assert_eq!(movers["result"], "snapshot", "{movers}");
            assert_eq!(movers["captured_at_epoch_secs"], now - 3);
            assert_eq!(movers["snapshot"]["rows"][0]["security_id"], 2);
            assert!(
                shell.captured_sync.lock().unwrap().is_empty(),
                "no SSM round trip"
            );
        }
    }

    fn healthy_box_reply(now: i64, filter: &crate::operator_stock_movers_wire::Filter) -> String {
        use crate::operator_movers_universe::{MoversUniverse, select, weekday_session_open_at};
        let universe: MoversUniverse =
            serde_json::from_slice(&published_universe(now, weekday_session_open_at(now))).unwrap();
        serde_json::to_string(&select(&universe, filter)).unwrap()
    }

    #[tokio::test]
    async fn stock_categories_refuse_an_older_box_reply_that_ignores_the_requested_category() {
        use crate::operator_movers_wire::BridgeError;
        use crate::operator_stock_movers::read;
        use crate::operator_stock_movers_wire::{Filter, MoversCategory, Outcome};
        for as_of in [None, Some("2026-11-03T15:29".to_owned())] {
            let daily = Filter {
                as_of,
                ..Filter::default()
            };
            let mut shell = box_shell(Err("no published artifact".into()));
            shell.sync_output = healthy_box_reply(shell.now, &daily);
            for category in [
                MoversCategory::Intraday,
                MoversCategory::ExtremeOpenings,
                MoversCategory::Mtf,
            ] {
                let request = Filter {
                    category: Some(category),
                    ..daily.clone()
                };
                assert_eq!(
                    read(&shell, &request).await.outcome,
                    Outcome::Error {
                        code: BridgeError::InvalidResponse
                    }
                );
            }
            assert!(matches!(
                read(&shell, &daily).await.outcome,
                Outcome::Snapshot { .. }
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stock_movers_live_capture_never_regresses_between_sources_until_clock_reset() {
        use crate::operator_movers_wire::BridgeError;
        use crate::operator_stock_movers::read;
        use crate::operator_stock_movers_wire::{Filter, Outcome};
        let mut shell = box_shell(Err("offline".into()));
        let t = shell.now;
        let f = Filter::default();
        shell.sync_output = healthy_box_reply(t, &f);
        assert_eq!(read(&shell, &f).await.captured_at_epoch_secs, t);
        shell.now = t + 5;
        shell.published_universe = Ok(published_universe(shell.now, false));
        assert_eq!(read(&shell, &f).await.captured_at_epoch_secs, t + 5);
        // Losing S3 cannot resurrect the older cached box reply, or a newly
        // requested box reply containing the same older payload.
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        shell.now = t + 8;
        shell.published_universe = Err("offline".into());
        assert_eq!(
            read(&shell, &f).await.outcome,
            Outcome::Error {
                code: BridgeError::InvalidResponse
            }
        );
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 2);
        shell.sync_output = healthy_box_reply(shell.now, &f);
        assert_eq!(read(&shell, &f).await.captured_at_epoch_secs, t + 8);
        shell.published_universe = Ok(published_universe(t + 6, false));
        assert_eq!(read(&shell, &f).await.captured_at_epoch_secs, t + 8);
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 3);

        // A chosen minute goes directly to the box and may have an older capture.
        let history = Filter {
            as_of: Some("2026-11-03T15:29".into()),
            ..f.clone()
        };
        shell.sync_output = healthy_box_reply(t, &history);
        assert_eq!(read(&shell, &history).await.captured_at_epoch_secs, t);
        // Fresh data on the corrected clock can establish a new ordering interval.
        shell.now = t - 120;
        shell.published_universe = Ok(published_universe(shell.now, false));
        let reset = read(&shell, &f).await;
        assert!(matches!(reset.outcome, Outcome::Snapshot { .. }));
        assert_eq!(reset.captured_at_epoch_secs, t - 120);
    }

    #[tokio::test(start_paused = true)]
    async fn stock_movers_older_inflight_box_capture_cannot_replace_a_newer_published_one() {
        use crate::operator_movers_universe::{MoversUniverse, UniversePrices};
        use crate::operator_movers_wire::BridgeError;
        use crate::operator_stock_movers::read;
        use crate::operator_stock_movers_wire::{Filter, Outcome};
        let t = MockShell::default().now;
        let mut u: MoversUniverse = serde_json::from_slice(&published_universe(t, false)).unwrap();
        // A duplicate outside Nifty forces F&O alone to consult the box.
        let fno = u.fno.as_mut().unwrap();
        let mut listing = fno[0].clone();
        listing.security_id = 3;
        fno.push(listing);
        let UniversePrices::Rows { rows } = &mut u.prices else {
            panic!("fixture prices")
        };
        let mut duplicate = rows[0].clone();
        duplicate.security_id = 3;
        rows.extend([duplicate.clone(), duplicate]);
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let filter = Filter::default();
        let shell = MockShell {
            movers_gate: Some(gate.clone()),
            sync_output: healthy_box_reply(t - 2, &filter),
            ..box_shell(Ok(serde_json::to_vec(&u).unwrap()))
        };
        let index = Filter {
            fno_only: false,
            index: Some("Nifty 50".into()),
            ..Filter::default()
        };
        let (older, newer) = tokio::join!(
            biased;
            read(&shell, &filter),
            async {
                assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
                let reply = read(&shell, &index).await;
                gate.add_permits(1);
                reply
            }
        );
        assert!(matches!(newer.outcome, Outcome::Snapshot { .. }));
        assert_eq!(newer.captured_at_epoch_secs, t);
        assert_eq!(
            older.outcome,
            Outcome::Error {
                code: BridgeError::InvalidResponse
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stock_movers_newer_success_invalidates_cached_box_error() {
        use crate::operator_stock_movers::read;
        use crate::operator_stock_movers_wire::{Filter, Outcome};
        let mut shell = box_shell(Err("offline".into()));
        let filter = Filter::default();
        assert!(matches!(
            read(&shell, &filter).await.outcome,
            Outcome::Error { .. }
        ));
        shell.now += 1;
        // The previous error's stamp is newer than this valid observation.
        // Error timestamps must never advance the live price watermark.
        shell.published_universe = Ok(published_universe(shell.now - 3, false));
        assert!(matches!(
            read(&shell, &filter).await.outcome,
            Outcome::Snapshot { .. }
        ));
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        shell.published_universe = Err("offline".into());
        shell.sync_output = healthy_box_reply(shell.now, &filter);
        let reply = read(&shell, &filter).await;
        assert!(matches!(reply.outcome, Outcome::Snapshot { .. }));
        assert_eq!(reply.captured_at_epoch_secs, shell.now);
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stock_movers_recheck_window_after_heartbeat_and_use_box_for_selection_errors() {
        use crate::operator_movers_universe::{UNIVERSE_IST_OFFSET_SECS, weekday_session_open_at};
        use crate::operator_stock_movers::read;
        use crate::operator_stock_movers_wire::{Filter, Outcome};
        let f = Filter::default();
        // 29 October 2026 (Thursday), in IST.
        let midnight = (1_793_252_730 + UNIVERSE_IST_OFFSET_SECS).div_euclid(86_400) * 86_400
            - UNIVERSE_IST_OFFSET_SECS;
        for boundary in [
            midnight,
            midnight + 9 * 3600,
            midnight + 15 * 3600 + 45 * 60,
        ] {
            let now = boundary + 1;
            let after = boundary - 1;
            let mut shell = box_shell(Ok(published_universe(now, weekday_session_open_at(now))));
            shell.now = now;
            shell.clock_after_heartbeat = Some(after);
            shell.sync_output = healthy_box_reply(after, &f);
            let reply = read(&shell, &f).await;
            assert!(matches!(reply.outcome, Outcome::Snapshot { .. }));
            assert_eq!(reply.captured_at_epoch_secs, after, "boundary {boundary}");
            assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
        }

        let t = MockShell::default().now;
        let mut universe: crate::operator_movers_universe::MoversUniverse =
            serde_json::from_slice(&published_universe(t, false)).unwrap();
        let crate::operator_movers_universe::UniversePrices::Rows { rows } = &mut universe.prices
        else {
            panic!("fixture prices");
        };
        rows.push(rows[0].clone());
        let mut shell = box_shell(Ok(serde_json::to_vec(&universe).unwrap()));
        shell.sync_output = healthy_box_reply(t - 1, &f);
        let reply = read(&shell, &f).await;
        assert!(matches!(reply.outcome, Outcome::Snapshot { .. }));
        assert_eq!(reply.captured_at_epoch_secs, t - 1);
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stock_movers_share_one_object_across_filters_and_refresh_on_expiry() {
        use crate::operator_stock_movers::from_published;
        use crate::operator_stock_movers_wire::Filter;
        use std::sync::atomic::Ordering::Relaxed;

        let now = MockShell::default().now;
        let mut shell = box_shell(Ok(published_universe(now, false)));
        shell.published_delay_ms = 100;
        let fno = Filter::default();
        let index = Filter {
            index: Some("Nifty 50".into()),
            fno_only: false,
            ..Filter::default()
        };
        let (a, b) = tokio::join!(from_published(&shell, &fno), from_published(&shell, &index));
        assert!(a.unwrap().valid_at(now, &fno));
        assert!(b.unwrap().valid_at(now, &index));
        assert_eq!(shell.published_reads.load(Relaxed), 1);

        shell.published_universe = Err("offline".into());
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        assert_eq!(from_published(&shell, &index).await, Err("unavailable"));
        shell.published_universe = Ok(published_universe(now - 20, false));
        assert_eq!(
            from_published(&shell, &fno)
                .await
                .unwrap()
                .captured_at_epoch_secs,
            now - 20
        );
        shell.now += 1;
        assert_eq!(from_published(&shell, &fno).await, Err("stale"));
        assert_eq!(shell.published_reads.load(Relaxed), 4);
        shell.published_universe = Ok(published_universe(shell.now, false));
        assert_eq!(
            from_published(&shell, &fno)
                .await
                .unwrap()
                .captured_at_epoch_secs,
            shell.now
        );
        let historical = Filter {
            as_of: Some("2026-11-03T15:29".into()),
            ..Filter::default()
        };
        assert_eq!(from_published(&shell, &historical).await, Err("as_of"));
        assert_eq!(shell.published_reads.load(Relaxed), 5);
    }

    #[tokio::test]
    async fn test_from_published_refuses_every_unusable_universe_and_the_box_answers() {
        let now = MockShell::default().now;
        let mut oversize = published_universe(now, true);
        oversize.resize(
            crate::operator_movers_universe::MAX_UNIVERSE_BYTES + 1,
            b' ',
        );
        let cases: Vec<(&str, Result<Vec<u8>, String>, Value)> = vec![
            ("unavailable", Err("NoSuchKey".into()), json!({})),
            ("corrupt", Ok(b"{not json".to_vec()), json!({})),
            ("too_large", Ok(oversize), json!({})),
            ("stale", Ok(published_universe(now - 21, false)), json!({})),
            (
                "session_changed",
                Ok(published_universe(now - 3, true)),
                json!({}),
            ),
            (
                "other_day",
                Ok(published_universe(now - 86_400, false)),
                json!({}),
            ),
            ("future", Ok(published_universe(now + 6, true)), json!({})),
            (
                "as_of",
                Ok(published_universe(now, true)),
                json!({"as_of":"2026-11-03T15:29"}),
            ),
        ];
        for (reason, published, filter) in cases {
            let shell = box_shell(published);
            let parsed: crate::operator_stock_movers_wire::Filter =
                serde_json::from_value(filter.clone()).unwrap();
            assert_eq!(
                crate::operator_stock_movers::from_published(&shell, &parsed).await,
                Err(reason)
            );
            let response = post(&shell, json!({"action":"stock-movers","filter":filter})).await;
            assert_eq!(
                body_of(&response)["movers"]["code"],
                "app_unavailable",
                "{reason}: the box answered"
            );
            assert_eq!(shell.captured_sync.lock().unwrap().len(), 1, "{reason}");
        }
        // A closed-session universe has the same 20 s bound as an open one
        // (the publisher refreshes it every 5 s while viewed).
        let shell = box_shell(Ok(published_universe(now - 120, false)));
        assert_eq!(
            crate::operator_stock_movers::from_published(
                &shell,
                &crate::operator_stock_movers_wire::Filter::default()
            )
            .await,
            Err("stale")
        );
    }

    #[tokio::test]
    async fn test_a_live_movers_call_writes_the_viewer_heartbeat_once_per_interval() {
        use crate::operator_movers_universe::{VIEWER_HEARTBEAT_TTL_SECS, ViewerHeartbeat};
        let now = MockShell::default().now;
        let shell = box_shell(Err("absent".into()));
        for _ in 0..3 {
            let _ = post(&shell, json!({"action":"stock-movers","filter":{}})).await;
        }
        let beats = shell.heartbeats.lock().unwrap().clone();
        assert_eq!(beats.len(), 1, "once per 30 s per container");
        assert_eq!(
            ViewerHeartbeat::parse(&beats[0]),
            Some(ViewerHeartbeat {
                until_epoch_secs: now + VIEWER_HEARTBEAT_TTL_SECS
            })
        );
        // A chosen minute is always answered by the box: no heartbeat.
        let shell = box_shell(Err("absent".into()));
        let _ = post(
            &shell,
            json!({"action":"stock-movers","filter":{"as_of":"2026-11-03T15:29"}}),
        )
        .await;
        assert!(shell.heartbeats.lock().unwrap().is_empty());
    }

    #[test]
    fn test_live_view_target_refuses_a_bad_bucket_or_owner() {
        assert_eq!(
            live_view_target("tv-prod-live-view", "123456789012"),
            Ok(("tv-prod-live-view", "123456789012"))
        );
        assert!(live_view_target("", "123456789012").is_err());
        assert!(live_view_target("Bad_Bucket", "123456789012").is_err());
        assert!(live_view_target("tv-prod-live-view", "").is_err());
        assert!(live_view_target("tv-prod-live-view", "12345").is_err());
    }

    #[tokio::test]
    async fn test_read_body_bounded_refuses_over_the_limit_and_keeps_one_chunk_whole() {
        let limit = 64;
        let one = aws_sdk_s3::primitives::ByteStream::from(vec![b'a'; limit]);
        assert_eq!(read_body_bounded(one, limit).await.unwrap().len(), limit);
        let over = aws_sdk_s3::primitives::ByteStream::from(vec![b'a'; limit + 1]);
        assert!(read_body_bounded(over, limit).await.is_err());
        let empty = aws_sdk_s3::primitives::ByteStream::from(Vec::new());
        assert!(read_body_bounded(empty, limit).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_from_published_times_out_and_the_box_answers() {
        let now = MockShell::default().now;
        let shell = MockShell {
            published_delay_ms: 2_500,
            ..box_shell(Ok(published_universe(now, true)))
        };
        assert_eq!(
            crate::operator_stock_movers::from_published(
                &shell,
                &crate::operator_stock_movers_wire::Filter::default()
            )
            .await,
            Err("timeout")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn filtered_movers_cache_is_keyed_and_shell_receives_hex_only() {
        use crate::operator_stock_movers_wire::{Filter, Reply};
        let shell = MockShell {
            sync_output: serde_json::to_string(&Reply::error(
                crate::operator_movers_wire::BridgeError::AppUnavailable,
                MockShell::default().now,
            ))
            .unwrap(),
            ..Default::default()
        };
        let a = Filter {
            search: "a'$(id);".into(),
            ..Filter::default()
        };
        let b = Filter {
            fno_only: false,
            ..a.clone()
        };
        for f in [&a, &a, &b] {
            let response = post(&shell, json!({"action":"stock-movers","filter":f})).await;
            assert_eq!(body_of(&response)["movers"]["code"], "app_unavailable");
        }
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 2);
        for (commands, f) in shell.captured_sync.lock().unwrap().iter().zip([&a, &b]) {
            assert_eq!(commands.len(), 1);
            let encoded = commands[0]
                .strip_prefix("/opt/tickvault/bin/tv-movers --filter ")
                .unwrap();
            assert_eq!(Filter::from_hex(encoded), Some(f.clone()));
            assert!(!commands[0].contains("$("));
        }
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        let _response = post(&shell, json!({"action":"stock-movers","filter":b})).await;
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 3);
    }
    #[tokio::test]
    async fn filtered_movers_concurrent_filters_share_one_inflight_gate() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let shell = MockShell {
            movers_gate: Some(gate.clone()),
            ..Default::default()
        };
        let (first, second) = tokio::join!(biased;post(&shell,json!({"action":"stock-movers"})),async{let r=post(&shell,json!({"action":"stock-movers","filter":{"fno_only":false}})).await;gate.add_permits(1);r});
        assert_eq!(body_of(&first)["movers"]["code"], "bridge_unavailable");
        assert_eq!(body_of(&second)["movers"]["code"], "busy");
        assert_eq!(shell.captured_sync.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_strict_read_payload_requires_ssm_success_and_never_returns_stderr() {
        for action in ["fno-stocks", "stock-movers"] {
            let now = MockShell::default().now;
            let payload = if action == "fno-stocks" {
                serde_json::to_string(&crate::operator_movers_wire::Reply::error(
                    crate::operator_movers_wire::BridgeError::AppUnauthorized,
                    now,
                ))
                .unwrap()
            } else {
                serde_json::to_string(&crate::operator_stock_movers_wire::Reply::error(
                    crate::operator_movers_wire::BridgeError::AppUnauthorized,
                    now,
                ))
                .unwrap()
            };
            for (status, stderr, accepted) in [
                ("Success", "", true),
                ("Failed", "", false),
                ("Unknown", "", false),
                ("Cancelled", "", false),
                ("TimedOut", "", false),
                ("DeliveryTimedOut", "", false),
                ("Success", "private server diagnostic", false),
            ] {
                let shell = MockShell {
                    invocation: Ok((status.into(), payload.clone(), stderr.into())),
                    ..Default::default()
                };
                let response = post(&shell, json!({"action":action})).await;
                let body = body_of(&response);
                assert_eq!(
                    body["movers"]["code"] == "app_unauthorized",
                    accepted,
                    "{action} {status}"
                );
                assert!(!response.to_string().contains("private server diagnostic"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_strict_read_payload_refuses_pending_stdout_at_the_deadline() {
        for action in ["fno-stocks", "stock-movers"] {
            let now = MockShell::default().now;
            let payload = if action == "fno-stocks" {
                serde_json::to_string(&crate::operator_movers_wire::Reply::error(
                    crate::operator_movers_wire::BridgeError::AppUnauthorized,
                    now,
                ))
                .unwrap()
            } else {
                serde_json::to_string(&crate::operator_stock_movers_wire::Reply::error(
                    crate::operator_movers_wire::BridgeError::AppUnauthorized,
                    now,
                ))
                .unwrap()
            };
            let shell = MockShell {
                invocation: Ok(("InProgress".into(), payload, String::new())),
                ..Default::default()
            };
            let start = tokio::time::Instant::now();
            let response = post(&shell, json!({"action":action})).await;
            assert_eq!(body_of(&response)["movers"]["code"], "timeout");
            assert_eq!(start.elapsed(), std::time::Duration::from_secs(18));
        }
    }

    fn status_of(resp: &Value) -> i64 {
        resp["statusCode"].as_i64().unwrap()
    }

    fn body_of(resp: &Value) -> Value {
        serde_json::from_str(resp["body"].as_str().unwrap()).unwrap()
    }

    // -------------------------------------------------- HTML section helpers
    fn after<'a>(hay: &'a str, start: &str) -> &'a str {
        hay.split_once(start).map(|(_, rest)| rest).unwrap_or("")
    }

    fn between<'a>(hay: &'a str, start: &str, end: &str) -> &'a str {
        let rest = after(hay, start);
        rest.split_once(end).map_or(rest, |(mid, _)| mid)
    }

    // ----------------------------------------- CONSOLE_HTML identity ratchet
    #[test]
    fn console_html_content_pin() {
        // ORIGINAL PURPOSE (unchanged in spirit): this pinned the RAW
        // pre-footer legacy `_console_html()` template byte-for-byte, so the
        // port could be proven not to have drifted during migration. That
        // golden was
        // `7edc78757c33cf3cd3f17971dd47648b50fbb151ae1a947da2cd06d3a6f430ce`.
        //
        // 2026-08-07: FIRST INTENTIONAL DIVERGENCE from the legacy template.
        // The danger-zone label read "Locked until 3:30 PM IST" — factually
        // WRONG after the NSE Closing Auction change of 2026-08-03 moved the
        // close to 15:40. The destructive-action lock now genuinely holds
        // until 15:40, so the old label told the operator the lock lifts ten
        // minutes before it does — an operator-facing false signal in exactly
        // the class this repo's guards exist to eliminate. Correcting it is
        // worth more than byte-identity with a retired template.
        //
        // 2026-08-08: SECOND intentional divergence (operator Quote 14). The
        // stopped-box banner read "auto-stops 16:30 IST" — factually wrong once
        // the 9-hour window moved the stop to 17:30. Same class as the 2026-08-07
        // correction above: an operator-facing time that lies by an hour. Note
        // the ratchet caught this edit, which is exactly its job — the banner is
        // the operator's only in-console statement of when the box goes down.
        //
        // 2026-08-14: THIRD divergence, and unlike the first two this one is
        // not a correction — it is a mechanical follow-on. The QuestDB table
        // `spot_1m_rest` was renamed `rest_spot_1m`, and the console embeds
        // that name in two places: the Data-tab default query the operator
        // actually runs, and a dedup-key comment. A stale name in the default
        // query is not cosmetic — it hands the operator a query that errors
        // out on a table that no longer exists, on the one screen he uses to
        // check the box. Byte-length is UNCHANGED (both names are 12 chars),
        // so only the digest moves; that is itself the evidence this edit is
        // a rename and nothing else.
        //
        // 2026-08-14: FOURTH divergence, and the first that ADDS a panel
        // rather than correcting a string. The LATENCY card showed only REST
        // pull rows — the operator noticed and asked where the WebSocket
        // numbers were. The honest answer was that NOTHING on the box measured
        // live-socket lag: `tv_dhan_exchange_lag_p99_seconds` was retired
        // 2026-07-17 and nothing replaced it, so "the live feed is fast" was
        // unfalsifiable and the p99 46 s that retired this feed on 2026-07-13
        // could be neither reproduced nor refuted.
        //
        // The card now renders a per-SOCKET live table ABOVE the REST table,
        // fed from the app's own histogram via /metrics (no table holds live
        // lag). The caption states the ±1 s floor at the point of display,
        // because Dhan sends its timestamp in whole seconds and a reader must
        // not take a sub-second figure as precision. The empty state says "no
        // live ticks measured — this is NOT a zero-latency reading", since a
        // blank latency table is exactly the shape that otherwise reads as
        // "instant".
        //
        // Byte length MOVES this time (45,612 -> 47,467): a panel was added,
        // not a name swapped. Both numbers are updated together so the pin
        // keeps proving what it claims.
        //
        // The pin REMAINS a content ratchet — any further unreviewed edit to
        // the console HTML still fails the build; it simply no longer claims
        // legacy-byte-identity.
        //
        // 2026-09-03 re-bless (47,467 -> 47,435 — SMALLER, which is the point):
        // the Data tab's third bar, "contracts", is REMOVED along with the two
        // VIEW_COMMANDS queries that fed it. `rest_option_contract_1m` has had
        // no DDL caller and no writer since the 2026-08-21 Groww removal —
        // MEASURED on the box the same day, the table does not exist — so that
        // bar could only ever render blank, which an operator cannot tell from
        // a real capture failure.
        //
        // The first two attempts at this re-bless landed at 47,634 and 47,490,
        // and BOTH were caught by `browser_surface_and_toolchain_guard::
        // javascript_volume_inside_script_tags_only_shrinks` (JS lines 339 ->
        // 342, then -> 340). It was right to fail them: that budget is
        // shrink-only, and a change whose whole point is DELETING a bar has no
        // business growing the frontend carve-out to hold a comment about the
        // deletion. The reasoning lives in `parse_view` above — a Rust file
        // under no such budget — and the HTML keeps a one-line pointer to it.
        //
        // RE-BLESSED 2026-09-08 — the false-alarm fix.
        //
        // Three in-line edits, no new JS lines (the shrink-only volume budget
        // is untouched, deliberately — see the two failed attempts recorded
        // above for why that matters):
        //
        //   1. the feed card's `else` now checks `rest_audit_error` first, so
        //      an unreadable read renders the reason verbatim instead of the
        //      sentence "no official-candle pulls recorded today";
        //   2. `rest_audit_error` joins the `errs` strip beside its two
        //      siblings, which have carried their errors since they were
        //      written;
        //   3. the hero's `ticksbig` default changes from the literal `0` to
        //      `—`, matching every pill on the same card. A render that never
        //      reached `countUp` was showing a fabricated zero that an
        //      operator could not tell from a measured one.
        //
        // The cost of not doing this, measured: on 2026-09-08 the console
        // reported no official-candle pulls all morning while the cadence lane
        // was persisting every minute — `tv_rest_1m_fire_heartbeat` read 1.0
        // from 09:15 IST, and that gauge is set only after a flush ACK.
        // RE-BLESSED 2026-09-17 — the SOCKETS-ONLY console re-point.
        //
        // 48,906 -> 46,394 bytes. The console SHRANK by 2,512, which is the
        // shape a removal PR should have: three surfaces whose source tables
        // lost their writers under the operator's narrowing
        // (`no-rest-except-live-feed-2026-06-27.md` §12.12 and its dated
        // correction) are gone, and nothing was added to explain them here —
        // the reasoning lives in the Rust files, which carry no shrink-only
        // budget. The two failed 2026-09-08 re-blesses recorded above are why
        // that distinction is kept.
        //
        // What left the file:
        //   1. the per-(broker, pull type) REST latency table and its caption
        //      (`rest_fetch_audit`);
        //   2. the feed card's "pulls today: N ok · N failed" line and its
        //      `rest_audit_error` strip entry (same source);
        //   3. nothing else — the Data tab was RE-POINTED in place, so its
        //      bars, hero and dedup shield keep their markup and only their
        //      keys, table names and the 4 -> 5 expectation moved.
        //
        // RE-BLESSED 2026-09-27 (audit PR20) — 46,394 -> 46,484 bytes, no new
        // lines. Three labels told the operator a window the server does not
        // enforce: the danger-zone lock said "until 3:40 PM" while the rule it
        // enforces is 09:00-15:45 every day, and two stop/restart captions
        // still said 3:30 PM, a close that moved to 3:40 on 2026-08-03. The
        // danger-zone line now also reads the server's own
        // `data_destructive_locked` flag, falling back to `market_hours` for a
        // Lambda that predates it, so the label and the 409 cannot disagree.
        //
        // RE-BLESSED 2026-09-27 (audit PR28) — 46,484 -> 46,985 bytes, three new
        // lines in `pollNuke`: a command SSM dropped because the box did not
        // pick it up in time (`DeliveryTimedOut`, from the new delivery
        // timeout) now says it was NOT run instead of polling for three
        // minutes and reporting "still running", and a run refused by the
        // on-box lock guard or stopped by the SEBI save now says so instead
        // of "nuke finished (Failed)".
        //
        // RE-BLESSED 2026-09-27 (audit PR36a) — 46,985 -> 46,999 bytes, comment
        // only, no new lines. The note above the `#key=` link reader no longer
        // says a Telegram alert sends that link: the alert now carries the
        // portal URL alone, because the key reached email and SMS history.
        //
        // RE-BLESSED 2026-10-04 (audit L4) — 46,999 -> 47,075 bytes, no new
        // lines. The key moves from localStorage to sessionStorage (it no
        // longer outlives the tab, and a key left by an older build is
        // removed on load), and the two overview pills `p_inst` / `p_app`
        // now pass the server's strings through `esc()` like every other
        // field. Pinned separately by `console_escapes_both_overview_pills`
        // and `console_never_writes_the_key_to_local_storage`.
        //
        // RE-BLESSED 2026-10-22 (plan item 63) — 47,075 -> 47,076 bytes,
        // comment only, no new lines: the note above `loadAws` names the AWS
        // Budgets call that replaced the Cost Explorer one.
        //
        // RE-BLESSED 2026-10-22 (plan item 64, operator Quote 37) — 47,076
        // bytes, unchanged size: the stopped-box banner reads "auto-stops
        // 16:30 IST" (was 17:30), the daily stop's new time.
        // 2026-11-02 corrective proposal: SQL cells are parsed in Rust and
        // rendered from structured columns/rows; failed reads remain errors.
        //
        // RE-BLESSED 2026-10-31 (owner-requested Top Movers) — 47,076 ->
        // 53,229 bytes: the reviewed fourth tab adds bounded gainers/losers
        // tables with conservative source age and explicit unavailable states.
        // Its 23 Chromium fixtures are separate from this exact-content pin.
        // 2026-11-02: reconstructed index/F&O filters and paging; frontend and
        // SSM ceilings retained. Browser functions have separate local fixtures.
        // 2026-11-02: full switch hit area and timer-stable invalid-search
        // feedback; reviewed HTML6226059a passed28+1 page,54 switch and8 CSV
        // browser controls. The existing JavaScript ceiling stays unchanged.
        // 2026-11-03: the closed-market message now says the table shows the
        // last stored prices of the latest session (owner: never a blank table
        // after the close). Text only, no JavaScript change.
        // 2026-11-03: date and IST time inputs on Stocks → Price Movers; the
        // chosen minute goes out as the filter's `as_of` (rust-only lock §0.18).
        // 2026-11-06 (plan PR MV): a movers refresh keeps the previous rows on
        // screen under the loading status instead of blanking the table; a
        // reply that fails the checks still clears it. Fewer script bytes.
        // Review: while a refresh is in flight the table is inert and dimmed
        // (rows, select-all, row checkboxes and sort buttons) and Previous,
        // Next and Refresh are disabled, so a double Next cannot skip a page
        // and a new sort mark never shows over old-order rows unmarked.
        // `$$` is document.querySelectorAll, to stay inside the script budget.
        // Combined review, same day: each accepted reply carries the filter
        // generation it answered, and a snapshot from an older generation is
        // reloaded instead of rendered, so an older filter's rows never show
        // under newer controls (tab hidden mid-load was the path).
        // RE-BLESSED 2026-11-17 (owner card "Remember 30 days", rust-only lock
        // §0.20) — 85,542 -> 86,069 bytes: the key is remembered in this browser
        // for 30 days (`tv_key` with an expiry) instead of per tab; Lock and a
        // 401 forget it; the lock screen text says so. Pinned separately by
        // `console_remembers_the_key_for_thirty_days_only`.
        // 2026-11-25: timestamped Dhan index quotes and accurate disk-panel wording.
        // 2026-11-26: private Telegram Mini App launch and in-memory viewer session.
        // 2026-11-27: distinguish the requested historical cutoff from the current market.
        // 2026-12-08: SEBI CAS 2.0 session close 15:45 IST and destructive lock 15:52 IST.
        // 2026-12-24: an unread box shows "unknown", not down; stop captions 9:00 AM–3:52 PM.
        // 2026-12-24 (audit): the AWS strip and the feeds card re-read once a minute
        // and print their own read time; the latency headline counts only pools in
        // use; a refused danger-zone click keeps the server's reason, and the zone
        // says the actions are switched off. Script 661 -> 659 lines, no more bytes.
        // 2026-12-24: a past day with no prices says its ticks were archived (text only, no script).
        // 2026-12-24: the owner's practice-trading buttons (stop, close, pause, resume) and
        // the time on each of their answers; paid for by shorter script, so no more bytes.
        // 2026-12-24: the feeds on/off button is gone (the app refuses every one), a key
        // inside a link is no longer read, and the stop captions start at 8:55 AM.
        // 2026-12-24 (night audit): Restart, Stop app and Restart QuestDB show the
        // result the box reported, not a tick for sending; an old tab uses the stored
        // key before it locks. Paid for by one message list in pollNuke.
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, CONSOLE_HTML.as_bytes());
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "8619f4f35f235eed0956a23c20bf83a34798fd5bb59a47aa39dea92503783d7f"
        );
        assert_eq!(CONSOLE_HTML.len(), 107_813);
    }

    #[test]
    fn stocks_freshness_counts_elapsed_time_across_browser_sleep() {
        // The monotonic clock may stop during sleep. A wall-clock rollback must
        // never make a snapshot younger, including while a refresh is pending.
        let elapsed = CONSOLE_HTML
            .split_once("function moversElapsed(){")
            .and_then(|(_, body)| body.split_once('}'))
            .expect("Stocks elapsed-time helper")
            .0;
        for clock in [
            "moversElapsedHigh=Math.max(moversElapsedHigh,",
            "(performance.now()-moversStart)/1000",
            "(Date.now()-moversWall)/1000",
        ] {
            assert!(
                elapsed.contains(clock),
                "missing elapsed-time guard {clock}"
            );
        }
        assert!(
            CONSOLE_HTML.contains(
                "moversStart=moversLastAttempt;moversWall=wallStart;moversElapsedHigh=0;"
            )
        );
        assert!(
            CONSOLE_HTML
                .contains("moversObserved+2+moversElapsed()>=moversReply.valid_until_epoch_secs")
        );
        assert!(
            CONSOLE_HTML.contains("moversObserved-reply.captured_at_epoch_secs)+2+moversElapsed()")
        );
    }

    #[test]
    fn stocks_historical_views_keep_cutoff_age_separate_from_live_freshness() {
        let render = CONSOLE_HTML
            .split_once("function renderMovers(){")
            .and_then(|(_, rest)| rest.split_once("function validMtfPage("))
            .expect("Stocks renderer")
            .0;
        // v2 uses Closed for both historical prices and a genuinely closed market.
        // The verified response filter identifies which clock the read used.
        assert!(render.contains("asOf=s.filter.as_of"));
        assert!(render.contains("age=asOf||s.data_age_secs===null?s.data_age_secs:Math.ceil("));
        assert!(render.contains(":'unknown'):s.status,asOf)"));
        assert!(render.contains("asOf?'tick age at read cutoff ':'conservative tick age '"));
        assert!(CONSOLE_HTML.contains("asOf&&key==='closed'?'historical':key"));
        // An archived day answers with zero rows; the page must say why.
        assert!(CONSOLE_HTML.contains(
            r#"data-historical="Historical lookup of stored prices. A past day's ticks leave this server about a day later"#
        ));
        assert!(CONSOLE_HTML.contains("moversMessage(snapshot.status,snapshot.filter.as_of)"));
        // Never admit an inconsistent historical Live/Stale reply to the current watchlist.
        assert!(
            CONSOLE_HTML.contains("!(filter.as_of&&['live','stale'].includes(r.snapshot.status))")
        );
    }

    #[test]
    fn stocks_index_quote_query_respects_operator_read_policy_and_row_cap() {
        let query = CONSOLE_HTML
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix(r#"const query=""#)?
                    .strip_suffix(r#"";"#)
                    .filter(|sql| sql.contains("AS age_s") || sql.contains(" age_s"))
            })
            .expect("index quote SQL in the operator Stocks view");
        assert!(is_safe_sql(query));
        assert_eq!(cap_sql_rows(query), query);
        assert!(query.contains("feed='dhan' AND segment='IDX_I'"));
        assert!(query.contains("ts BETWEEN dateadd('m',329,now()) AND dateadd('m',330,now())"));
        assert!(query.ends_with("LATEST ON ts PARTITION BY security_id LIMIT 5"));
    }

    // ------------------------------------------------ audit L4 source scans
    /// The script line that writes pill `id`'s innerHTML.
    fn pill_render_line(id: &str) -> &'static str {
        let needle = format!("$('{id}').innerHTML=");
        CONSOLE_HTML
            .lines()
            .find(|l| l.contains(&needle))
            .unwrap_or_else(|| panic!("no render line for pill {id}"))
    }

    #[test]
    fn console_escapes_both_overview_pills() {
        // The server's strings reach innerHTML only through `esc()`.
        assert!(pill_render_line("p_inst").contains("esc(j.instance_state"));
        assert!(pill_render_line("p_app").contains("esc(j.app"));
        // and the raw forms are gone
        assert!(!CONSOLE_HTML.contains("+(j.instance_state"));
        assert!(!CONSOLE_HTML.contains(":(j.app"));
    }

    #[test]
    fn console_escape_helper_escapes_markup() {
        // The helper both pills rely on still escapes the three markup
        // characters (text position: quotes need no escaping there).
        let helper = CONSOLE_HTML
            .lines()
            .find(|l| l.starts_with("function esc(s)"))
            .expect("esc helper present");
        for pair in ["'<':'&lt;'", "'>':'&gt;'", "'&':'&amp;'"] {
            assert!(helper.contains(pair), "esc() lost {pair}");
        }
    }

    #[test]
    fn console_remembers_the_key_for_thirty_days_only() {
        // Owner card 2026-11-17 "Remember 30 days (Recommended)": the key is
        // remembered in THIS browser under `tv_key` with an expiry 30 days
        // (2,592,000,000 ms) after it was pasted; an expired or unreadable
        // record is removed and the lock screen shows. Lock removes it, and a
        // 401 (wrong or rotated key) locks. Keys older builds left under
        // `tv_token` (local or per-tab) are removed on load and never read.
        assert_eq!(30_u64 * 24 * 3_600 * 1_000, 2_592_000_000);
        assert!(CONSOLE_HTML.contains("e:Date.now()+2592e6"));
        assert!(CONSOLE_HTML.contains("if(o.e>Date.now()&&typeof o.k==='string') return o.k; localStorage.removeItem('tv_key');"));
        assert!(CONSOLE_HTML.contains("let TOKEN=keyLoad();"));
        assert!(!CONSOLE_HTML.contains("getItem('tv_token')"));
        assert!(!CONSOLE_HTML.contains("setItem('tv_token'"));
        assert!(CONSOLE_HTML.contains(
            "localStorage.removeItem('tv_token'); sessionStorage.removeItem('tv_token');"
        ));
        let lock_fn = CONSOLE_HTML
            .split_once("function lock(message){")
            .expect("lock function")
            .1
            .split_once("function viewerExpired()")
            .expect("end of lock")
            .0;
        assert!(
            lock_fn.contains("if(!viewer)")
                && lock_fn.contains("localStorage.removeItem('tv_key')")
        );
        assert!(CONSOLE_HTML.contains("if(r.status===401){ lock(viewerExpires?"));
        // 2026-12-24: a tab left open with the old key used to delete the new
        // key another tab had just saved. On a 401 it takes the stored key and
        // asks once more; only a refusal of the STORED key locks.
        let call = between(CONSOLE_HTML, "async function call(", "function countUp(");
        assert!(call.contains("key=TOKEN;") && call.contains("'Bearer '+key"));
        let retry = call
            .find("if(k&&k!==key){TOKEN=k; return call(action,extra,signal);}")
            .expect("one retry with the stored key");
        assert!(call.contains("const k=r.status===401&&!viewerExpires&&keyLoad();"));
        assert!(retry < call.find("if(r.status===401){ lock(").expect("lock"));
        assert_eq!(CONSOLE_HTML.matches("localStorage.setItem").count(), 1);
        let launch = CONSOLE_HTML
            .split_once("function takeLaunch(){")
            .expect("launch parser")
            .1
            .split_once("async function startPortal()")
            .expect("end of launch parser")
            .0;
        assert!(launch.contains("new URLSearchParams(location.hash.slice(1))"));
        assert!(
            launch
                .find("history.replaceState(null,'',location.pathname)")
                .expect("scrub URL")
                < launch.find("return initData;").expect("return the launch")
        );
    }

    // ------------------------------------------------ audit M4 auth guard
    fn post_from(source: &str, token: &str) -> Value {
        let mut ev = post_event(&json!({"action": "status"}), Some(token));
        ev["requestContext"]["http"]["sourceIp"] = json!(source);
        ev
    }

    #[test]
    fn source_ip_reads_request_context_and_defaults_to_unknown() {
        assert_eq!(
            source_ip(&json!({"requestContext": {"http": {"sourceIp": "203.0.113.7"}}})),
            "203.0.113.7"
        );
        assert_eq!(source_ip(&json!({})), "unknown");
        assert_eq!(
            source_ip(&json!({"requestContext": {"http": {"sourceIp": "  "}}})),
            "unknown"
        );
        let long = "x".repeat(500);
        assert_eq!(
            source_ip(&json!({"requestContext": {"http": {"sourceIp": long}}})).len(),
            64
        );
    }

    #[test]
    fn test_record_failure_locks_out_at_the_limit_and_releases_after_the_window() {
        let g = AuthFailureGuard::new();
        let t0 = 1_000;
        for n in 1..AUTH_FAILURE_LIMIT {
            assert_eq!(g.check("a", t0), AuthGate::Allowed);
            assert_eq!(g.record_failure("a", t0), AuthFailureRecord::Counted(n));
        }
        assert_eq!(g.record_failure("a", t0), AuthFailureRecord::LockedOut);
        assert_eq!(
            g.check("a", t0 + 10),
            AuthGate::Refused {
                retry_after_secs: AUTH_FAILURE_WINDOW_SECS - 10
            }
        );
        // Another source is unaffected.
        assert_eq!(g.check("b", t0), AuthGate::Allowed);
        // At the window's end the source is forgotten.
        assert_eq!(
            g.check("a", t0 + AUTH_FAILURE_WINDOW_SECS),
            AuthGate::Allowed
        );
        assert_eq!(g.tracked_sources(), 0);
    }

    #[test]
    fn test_record_success_forgets_a_source_and_a_stale_window_restarts() {
        let g = AuthFailureGuard::new();
        for _ in 0..3 {
            g.record_failure("a", 0);
        }
        // A failure after the window opens a fresh one.
        assert_eq!(
            g.record_failure("a", AUTH_FAILURE_WINDOW_SECS + 1),
            AuthFailureRecord::Counted(1)
        );
        // A clock that steps back behind the window start also restarts it.
        assert_eq!(g.record_failure("a", 0), AuthFailureRecord::Counted(1));
        g.record_success("a");
        assert_eq!(g.tracked_sources(), 0);
    }

    #[test]
    fn test_tracked_sources_is_bounded_and_prunes_expired_windows() {
        let g = AuthFailureGuard::new();
        for i in 0..AUTH_FAILURE_MAX_SOURCES {
            g.record_failure(&format!("s{i}"), 0);
        }
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);
        // Full of live windows: a new source is not counted, and says so.
        assert_eq!(
            g.record_failure("new", 1),
            AuthFailureRecord::Untracked { untracked_total: 1 }
        );
        assert_eq!(
            g.record_failure("new2", 1),
            AuthFailureRecord::Untracked { untracked_total: 2 }
        );
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);
        // Once those windows expire, the prune makes room.
        assert_eq!(
            g.record_failure("new", AUTH_FAILURE_WINDOW_SECS),
            AuthFailureRecord::Counted(1)
        );
        assert_eq!(g.tracked_sources(), 1);
    }

    #[tokio::test]
    async fn route_refuses_a_source_after_repeated_wrong_keys() {
        let shell = MockShell::default();
        for _ in 0..AUTH_FAILURE_LIMIT {
            let r = route(&post_from("198.51.100.9", "wrong"), &shell).await;
            assert_eq!(status_of(&r), 401);
        }
        // Even the RIGHT key is refused from that source until the window ends.
        let r = route(&post_from("198.51.100.9", AUTH_SECRET), &shell).await;
        assert_eq!(status_of(&r), 429);
        assert!(body_of(&r)["retry_after_secs"].as_i64().unwrap() > 0);
        // A different source still gets in.
        let r = route(&post_from("198.51.100.10", AUTH_SECRET), &shell).await;
        assert_ne!(status_of(&r), 401);
        assert_ne!(status_of(&r), 429);
    }

    #[tokio::test]
    async fn route_does_not_count_wrong_keys_while_the_secret_is_unreadable() {
        let shell = MockShell {
            secret: String::new(),
            ..MockShell::default()
        };
        for _ in 0..(AUTH_FAILURE_LIMIT * 2) {
            let r = route(&post_from("198.51.100.9", "anything"), &shell).await;
            // 503, never 401: the page forgets a remembered key on a 401, so
            // our own read failure must not look like a wrong key.
            assert_eq!(status_of(&r), 503);
        }
        assert_eq!(shell.auth_failures.tracked_sources(), 0);
    }

    /// 2026-12-24: a container still holding the old key answered 401 to the
    /// correct new one for up to a minute, counted it as a wrong key, and the
    /// page then forgot it.
    #[tokio::test]
    async fn test_regression_the_new_key_works_at_once_after_a_rotation() {
        let shell = MockShell {
            secret: "the-key-before-rotation".to_string(),
            newer_secret: Some(AUTH_SECRET.to_string()),
            ..MockShell::default()
        };
        let r = route(&post_from("198.51.100.9", AUTH_SECRET), &shell).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(shell.auth_failures.tracked_sources(), 0);
        // A key that matches neither is still refused and still counted.
        let r = route(&post_from("198.51.100.9", "a-guess"), &shell).await;
        assert_eq!(status_of(&r), 401);
        assert_eq!(shell.auth_failures.tracked_sources(), 1);
    }

    #[tokio::test]
    async fn route_clears_a_source_after_a_correct_key() {
        let shell = MockShell::default();
        for _ in 0..(AUTH_FAILURE_LIMIT - 1) {
            route(&post_from("198.51.100.9", "wrong"), &shell).await;
        }
        let r = route(&post_from("198.51.100.9", AUTH_SECRET), &shell).await;
        assert_ne!(status_of(&r), 401);
        assert_eq!(shell.auth_failures.tracked_sources(), 0);
    }

    // --------------------------------------------------------- class ParseView
    #[test]
    fn test_parses_labeled_snapshot() {
        // LIVE-LANE snapshot (re-pointed 2026-09-17): today's rows in the two
        // SOCKET tables, the total, the per-feed split, and the FIVE-column
        // dedup-key count for `ticks`.
        //
        // The stdout deliberately still CARRIES the retired REST-era labels
        // (`SPOT_TODAY` / `CHAIN_TODAY` / `CONTRACT_*` / `*_BY_FEED`). A box
        // running an older Lambda build, or a stale in-flight SSM invocation,
        // emits exactly that shape, and the parser must IGNORE an unknown
        // label rather than surface it. That is why the fixture keeps them
        // rather than being tidied to the new names only: the re-point is a
        // rolling deploy, and the first minutes of it look like this.
        let stdout = concat!(
            "APP=active\n",
            "TICKS_TODAY=1125\n",
            "DEPTH_TODAY=42000\n",
            "SPOT_TODAY=7\n",
            "CHAIN_TODAY=9\n",
            "CONTRACT_TODAY=9000\n",
            "TICKS_BY_FEED=\"dhan\",750;\"groww\",375;\n",
            "SPOT_BY_FEED=\"dhan\",4;\n",
            "CHAIN_BY_FEED=\"dhan\",21000;\"groww\",21000;\n",
            "CONTRACT_BY_FEED=\"groww\",9000;\n",
            "DEDUP_KEYS=5\n",
            "ERRORS_BEGIN\n",
            "Jun 01 11:00 tickvault: WARN something\n",
            "ERRORS_END\n",
        );
        let out = parse_view(stdout);
        assert_eq!(out["app"], "active");
        assert_eq!(
            out["rows_today"],
            json!({"ticks": "1125", "depth": "42000"})
        );
        // 43125, NOT 52141: every retired label above is present in the stdout
        // and must contribute nothing — the sum is the two LIVE counts alone.
        assert_eq!(out["rows_today_total"], "43125");
        assert_eq!(
            out["rows_by_feed"]["ticks"],
            json!({"dhan": "750", "groww": "375"})
        );
        // The retired legs render as ABSENT, never as an empty map: a `{}`
        // would read as "the leg ran and captured nothing".
        for gone in ["spot", "chain", "contracts"] {
            assert!(
                out["rows_by_feed"].get(gone).is_none(),
                "rows_by_feed must not carry the retired `{gone}` leg"
            );
            assert!(
                out["rows_today"].get(gone).is_none(),
                "rows_today must not carry the retired `{gone}` leg"
            );
        }
        // FIVE, not four — `DEDUP_KEY_TICKS` is
        // (ts, security_id, segment, capture_seq, feed). The 4 the REST-era
        // console expected would have shown a red schema-drift shield on a
        // perfectly healthy box, every day.
        assert_eq!(out["dedup_key_columns"], "5");
        assert_eq!(out["recent_errors"].as_array().unwrap().len(), 1);
        assert!(
            out["recent_errors"][0]
                .as_str()
                .unwrap()
                .contains("WARN something")
        );
    }

    #[test]
    fn test_empty_stdout_yields_blank_fields() {
        // Box stopped: NO fabricated zeros — the hero shows nothing.
        let out = parse_view("");
        assert_eq!(out["app"], "");
        assert_eq!(out["dedup_key_columns"], "");
        assert_eq!(out["rows_today"], json!({"ticks": "", "depth": ""}));
        assert_eq!(out["rows_today_total"], "");
        assert_eq!(out["rows_by_feed"], json!({"ticks": {}}));
        assert_eq!(out["recent_errors"], json!([]));
    }

    #[test]
    fn test_parse_view_rejects_non_numeric_dedup_keys_xss() {
        // Non-digit payloads (e.g. HTML/JS injection after a leading digit) must
        // be rejected server-side before reaching the console DOM.
        let xss_payload = concat!("DEDUP_KEYS=3<img src=x ", "on", "error=alert(1)>\n");
        for bad in [
            xss_payload,
            "DEDUP_KEYS=5px\n",
            "DEDUP_KEYS=-1\n",
            "DEDUP_KEYS=not-a-number\n",
        ] {
            let out = parse_view(bad);
            assert_eq!(
                out["dedup_key_columns"], "",
                "non-numeric DEDUP_KEYS must be stripped: {bad:?}"
            );
        }
        assert_eq!(parse_view("DEDUP_KEYS=0\n")["dedup_key_columns"], "0");
        assert_eq!(parse_view("DEDUP_KEYS=5\n")["dedup_key_columns"], "5");
    }

    #[test]
    fn test_partial_counts_sum_only_parseable() {
        // One table unreachable (empty value) — the total sums the rest,
        // never treating an unreachable count as 0-and-green. The retired
        // REST-era labels are fed in deliberately and must not be summed.
        let out = parse_view("TICKS_TODAY=100\nDEPTH_TODAY=\nSPOT_TODAY=23\nCONTRACT_TODAY=23\n");
        assert_eq!(out["rows_today_total"], "100");
    }

    #[test]
    fn test_no_error_lines_between_markers() {
        let out = parse_view("APP=inactive\nERRORS_BEGIN\nERRORS_END\n");
        assert_eq!(out["app"], "inactive");
        assert_eq!(out["recent_errors"], json!([]));
    }

    // --------------------------------------------------- class HonestHeroHtml
    // Review fix M4 (2026-07-16): _sum_counts promises the hero "shows
    // nothing rather than a fabricated 0", but the JS did
    // countUp(..., j.rows_today_total||'0') — a stopped/unreachable box
    // rendered an animated 0. The hero + Data-tab bars must degrade to '—'.
    #[test]
    fn test_hero_never_renders_fabricated_zero() {
        assert!(!CONSOLE_HTML.contains("j.rows_today_total||'0'"));
        assert!(CONSOLE_HTML.contains("$('ticksbig').textContent='—'"));
        // countUp still runs on a REAL total (the count-up animation stays).
        assert!(CONSOLE_HTML.contains("countUp($('ticksbig'), j.rows_today_total)"));
    }

    #[test]
    fn test_bars_render_dash_for_unreadable_counts() {
        // An empty per-table count maps to null (never parseInt→0)…
        assert!(CONSOLE_HTML.contains(".trim()===''?null:"));
        // …and bar() renders '—' for a null count instead of a 0 bar.
        assert!(CONSOLE_HTML.contains("(miss?'—':n.toLocaleString())"));
    }

    // ---------------------------------------------- class GetServesPublicHtml
    #[tokio::test]
    async fn test_get_returns_html_without_token() {
        let resp = route(&get_event(), &MockShell::default()).await;
        assert_eq!(status_of(&resp), 200);
        assert!(
            resp["headers"]["content-type"]
                .as_str()
                .unwrap()
                .contains("text/html")
        );
        assert!(resp["body"].as_str().unwrap().contains("operator portal"));
    }

    #[test]
    fn test_html_contains_no_secret() {
        // The page is a static shell — it must NOT embed any token/secret.
        assert!(!CONSOLE_HTML.contains("Bearer s3cret"));
        // The key is kept client-side only: remembered in this browser for 30
        // days (owner 2026-11-17), never in a link or in the page.
        assert!(CONSOLE_HTML.contains("localStorage.setItem('tv_key'"));
    }

    #[test]
    fn test_html_has_exactly_four_ordered_tabs() {
        // 2026-10-31 continuation: the owner explicitly requested Top Movers
        // on this portal. Keep the complete ordered tab list pinned.
        let re = regex::Regex::new(r#"data-t="(\w+)""#).unwrap();
        let tabs: Vec<&str> = re
            .captures_iter(CONSOLE_HTML)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        assert_eq!(tabs, ["overview", "movers", "data", "admin"]);
    }

    #[test]
    fn test_html_ignores_a_key_inside_a_link() {
        // The key never travels in a link. A page opened with `#key=` or
        // `?key=` reads neither and only wipes it from the address bar.
        for read in ["get('key')", "legacyKey", "TOKEN=launch"] {
            assert!(!CONSOLE_HTML.contains(read), "{read}");
        }
        let launch = between(
            CONSOLE_HTML,
            "function takeLaunch(){",
            "async function startPortal()",
        );
        assert!(launch.contains("k==='key'||k.startsWith('tgWebApp')"));
        assert!(launch.contains("history.replaceState(null,'',location.pathname)"));
        // The saved key and the paste form are the only two ways in.
        assert_eq!(CONSOLE_HTML.matches("keySave(").count(), 2);
        assert!(CONSOLE_HTML.contains("TOKEN=v; keySave(v);"));
    }

    /// The page may talk to its own origin only, and nobody may frame it.
    #[tokio::test]
    async fn test_console_page_sends_a_content_security_policy() {
        let page = route(
            &json!({"requestContext": {"http": {"method": "GET"}}}),
            &MockShell::default(),
        )
        .await;
        let csp = page["headers"]["content-security-policy"]
            .as_str()
            .expect("the page sends a policy");
        assert_eq!(csp, CONSOLE_CSP);
        for rule in [
            "default-src 'self'",
            "connect-src 'self'",
            "img-src 'self'",
            "frame-ancestors 'self'",
            "base-uri 'none'",
            "form-action 'none'",
        ] {
            assert!(csp.split("; ").any(|part| part == rule), "{rule}: {csp}");
        }
        // What the policy forbids, the page does not need.
        for blocked in [
            "script src=",
            "<link ",
            "<img",
            "<iframe",
            "@import",
            "url(",
        ] {
            assert!(!CONSOLE_HTML.contains(blocked), "{blocked}");
        }
    }

    /// Accepted, refused, forced and failed presses each leave exactly one
    /// record; nothing else leaves any.
    #[tokio::test]
    async fn test_every_box_control_press_leaves_exactly_one_record() {
        for action in press_log::RECORDED_PRESSES {
            for (in_window, force, aws_ok) in [
                (false, false, true),
                (true, false, true),
                (true, true, true),
                (true, true, false),
            ] {
                let shell = MockShell {
                    destructive_locked: Some(in_window),
                    ec2_ok: aws_ok,
                    ssm_result: if aws_ok {
                        Ok("cid-9".to_string())
                    } else {
                        Err("down".to_string())
                    },
                    ..MockShell::default()
                };
                let reply = post(&shell, json!({"action": action, "force": force})).await;
                let presses = shell.presses.lock().unwrap().clone();
                assert_eq!(presses.len(), 1, "{action} {in_window} {force} {aws_ok}");
                let refused = in_window && !force && action != "start";
                let (status, outcome) = match (refused, aws_ok) {
                    (true, _) => (409, "refused"),
                    (false, true) => (200, "accepted"),
                    (false, false) => (500, "failed"),
                };
                assert_eq!(status_of(&reply), status, "{action}");
                assert_eq!(presses[0].action, action);
                assert_eq!(presses[0].outcome, outcome, "{action}");
                assert_eq!(presses[0].force, force);
                let on_box = !matches!(action, "start" | "stop" | "reboot");
                let sent = if on_box && outcome == "accepted" {
                    "cid-9"
                } else {
                    ""
                };
                assert_eq!(presses[0].command_id, sent, "{action}");
            }
        }
        // Not presses: a read, an unknown action, a wrong key.
        let shell = MockShell::default();
        for body in [json!({"action": "view"}), json!({"action": "nope"})] {
            let _ = post(&shell, body).await;
        }
        let wrong = route(&post_event(&json!({"action": "stop"}), Some("bad")), &shell).await;
        assert_eq!(status_of(&wrong), 401);
        assert!(shell.presses.lock().unwrap().is_empty());
    }

    #[test]
    fn test_nuke_message_is_honest_not_optimistic() {
        // The nuke runs async for minutes; the UI must NOT claim "fresh
        // containers + empty data" the instant it is dispatched (false-OK).
        assert!(!CONSOLE_HTML.contains("fresh containers + empty data"));
        assert!(CONSOLE_HTML.contains("wiping in background"));
        // It must poll the REAL outcome and surface both success + the hard-gate
        // failure (volume still in-use → data NOT wiped).
        assert!(CONSOLE_HTML.contains("pollNuke"));
        assert!(CONSOLE_HTML.contains("command-status"));
        assert!(CONSOLE_HTML.contains("DOCKER-RESET-FAILED"));
        assert!(CONSOLE_HTML.contains("NUKE FAILED"));
    }

    // ------------------------------------------------------ class ViewCommands
    #[test]
    fn test_dedup_key_query_url_encodes_the_equals() {
        // The dedup-key count query is the only view query with an `=` in its
        // value; it MUST be encoded as %3D or QuestDB /exp returns empty and the
        // "Dedup key columns" panel shows "?". Guard against regression.
        let dedup_cmd = VIEW_COMMANDS
            .iter()
            .find(|c| c.contains("DEDUP_KEYS="))
            .unwrap();
        assert!(dedup_cmd.contains("upsertKey%3Dtrue"));
        assert!(!dedup_cmd.contains("upsertKey=true"));
    }

    #[test]
    fn test_dedup_key_query_targets_ticks() {
        // RE-POINTED 2026-09-17 (renamed with its subject). It read
        // `rest_spot_1m`'s 4-column key from 2026-07-16 until the operator's
        // SOCKETS-ONLY narrowing removed that table's writer
        // (`no-rest-except-live-feed-2026-06-27.md` \u00a712.12). The shield now
        // reads `ticks`, whose key is FIVE columns
        // (ts, security_id, segment, capture_seq, feed) per
        // `DEDUP_KEY_TICKS`, pinned by `questdb_init_script_guard.rs`.
        //
        // The column COUNT matters as much as the table: a re-point that kept
        // the 4-column expectation would have shown a red "schema drift"
        // shield on a perfectly healthy box, every day.
        let dedup_cmd = VIEW_COMMANDS
            .iter()
            .find(|c| c.contains("DEDUP_KEYS="))
            .unwrap();
        assert!(dedup_cmd.contains("table_columns(%27ticks%27)"));
        assert!(!dedup_cmd.contains("rest_spot_1m"));
        assert!(dedup_cmd.contains("upsertKey"));
    }

    #[test]
    fn test_view_commands_target_live_socket_tables() {
        // RE-POINTED 2026-09-17 (renamed with its subject). It required
        // `rest_spot_1m` and `rest_option_chain_1m` — the two per-minute REST
        // tables — until the operator's SOCKETS-ONLY narrowing removed both
        // writers (`no-rest-except-live-feed-2026-06-27.md` §12.12).
        let joined = VIEW_COMMANDS.join("\n");
        for live in ["FROM%20ticks", "FROM%20market_depth"] {
            assert!(joined.contains(live), "{live}");
        }
        // The rule this test has always enforced, now pointed the other way:
        // the view must query NOTHING that has no writer. It is the
        // operator's read of "what did we capture today", and a query against
        // a writerless table renders a permanent zero the operator cannot
        // tell from a real capture failure.
        //
        // All three REST tables are RETAINED and hold real history, so these
        // queries did not ERROR — they returned 0 for `today()`, forever,
        // which is the WORSE shape. Re-adding any of them needs its writer
        // back first.
        for dead in [
            "rest_spot_1m",
            "rest_option_chain_1m",
            "rest_option_contract_1m",
            "rest_fetch_audit",
        ] {
            assert!(
                !joined.contains(dead),
                "the view queried `{dead}`, which has no writer"
            );
        }
        // Today windows use IST-aligned day start (date_trunc('day',dateadd('m',330,now()))).
        assert!(joined.contains("date_trunc(%27day%27%2Cdateadd(%27m%27%2C330%2Cnow()))"));
    }

    #[test]
    fn test_db_console_default_query_targets_live_table() {
        // ⚠ INVERTED 2026-09-17, same sign-flip as
        // `test_view_sql_targets_no_dead_tables`: this test required
        // `rest_spot_1m` and BANNED `ticks` — correct when the live feed was
        // retired, and exactly backwards now that the SOCKETS-ONLY narrowing
        // has removed the REST writers (§12.12).
        //
        // The RULE is unchanged and is why the default query matters at all:
        // it is the first thing an operator sees when the Data tab opens, so
        // it must hit a table that is guaranteed to have a writer. A default
        // that returns a permanent empty result teaches them the button is
        // broken; on a FRESH volume `rest_spot_1m` would not exist at all and
        // the query would error outright.
        assert!(CONSOLE_HTML.contains("SELECT * FROM ticks ORDER BY ts DESC LIMIT 50"));
        assert!(!CONSOLE_HTML.contains("FROM rest_spot_1m"));
    }

    // ------------------------------------------------------- class RestLatency
    // REST-era latency snapshot (2026-07-16 cleanup): per-(feed, leg)
    // prompt-pull percentiles from rest_fetch_audit + the KEPT box-wide
    // probes (QuestDB RTT, clock skew, dormant order-placement histogram).
    #[test]
    fn test_avg_ns() {
        assert_eq!(avg_ns("1000", "10"), Some(100.0));
        assert_eq!(avg_ns("1000", "0"), None);
        assert_eq!(avg_ns("", ""), None);
    }

    // ---- `test_rest_latency_sql_filters_ok_and_sentinel` is RETIRED
    // ---- 2026-09-17 ----
    //
    // It pinned the shape of `REST_LATENCY_SQL`: `outcome = 'ok'` rows only,
    // `close_to_data_ms >= 0` (which BOTH drops the -1 not-measured sentinel
    // AND satisfies `approx_percentile`'s non-negative-input requirement), the
    // `today()` window, and the `(feed, leg)` grouping.
    //
    // The const is gone with the rest of the `rest_fetch_audit` reads
    // (`no-rest-except-live-teed-2026-06-27.md` §12.12, dated correction).
    //
    // WHAT THIS LEAVES UNWATCHED, stated rather than implied: nothing checks
    // that a FUTURE percentile query filters its not-measured sentinel before
    // aggregating. That rule is not obvious — a `-1` sentinel silently drags
    // a p50 negative and `approx_percentile` rejects the input outright — so
    // if any percentile-over-a-sentinel-bearing-column query is ever written,
    // this test is the shape to restore.

    #[test]
    fn test_latency_commands_rest_era_bounded() {
        let joined = LATENCY_COMMANDS.join("\n");
        // NARROWED 2026-09-17: the two `RESTLAT_ROW=` / `rest_fetch_audit`
        // assertions are gone with the curl they pinned. Everything below is
        // UNCHANGED and is why this test was narrowed rather than deleted —
        // none of it ever depended on the REST leg.
        //
        // Every curl stays `--max-time` bounded, and the box-wide probes are
        // kept: an operator asking "is the box slow?" still gets the QuestDB
        // round-trip, the clock skew and the order-placement histogram.
        assert!(joined.contains("--max-time"));
        assert!(joined.contains("QDB="));
        assert!(joined.contains("SKEW="));
        assert!(joined.contains("tv_order_placement_duration_ns"));
        // The per-socket live delivery lag is the tab's primary table now
        // that the REST percentiles are gone — pinned so a future edit
        // cannot leave the tab with no latency measurement at all.
        assert!(joined.contains("WSLAT_RAW="));
        // A retired table must never be read from this array again. The
        // `rest_fetch_audit` needle is the one this test could not have
        // caught before: it was an ASSERTED-PRESENT string until today.
        assert!(!joined.contains("rest_fetch_audit"));
        assert!(!joined.contains("rest_spot_1m"));
        assert!(!joined.contains("rest_option_chain_1m"));
        // The retired live-feed probes must never be dialed again.
        assert!(!joined.contains("api-feed.dhan.co"));
        assert!(!joined.contains("socket-api.groww.in"));
        assert!(!joined.contains("FROM ticks"));
        assert!(!joined.contains("received_at"));
    }

    #[test]
    fn test_latency_timeout_reduced_with_margin() {
        // RE-DERIVED 2026-09-17 with the rest_fetch_audit aggregate removed:
        // three `--max-time 3` curls (order metrics, QuestDB probe, WS lag)
        // = 9s + SSM registration. See the const's own docstring for why the
        // superseded 15.0 was stale in the dangerous direction.
        //
        // The budget is asserted against the ARRAY, not against a copied
        // number: a future curl added without raising the timeout fails here
        // rather than silently eating the margin, which is exactly how the
        // WSLAT curl slipped in under the old figure.
        let curl_budget: f64 = LATENCY_COMMANDS
            .iter()
            .flat_map(|c| c.split("--max-time ").skip(1))
            .filter_map(|rest| {
                rest.split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<f64>().ok())
            })
            .sum();
        assert_eq!(curl_budget, 9.0, "LATENCY_COMMANDS curl budget");
        assert_eq!(LATENCY_TIMEOUT_SECS, 12.0);
        assert!(
            LATENCY_TIMEOUT_SECS > curl_budget,
            "the poll budget must outlast the commands it polls \
             ({LATENCY_TIMEOUT_SECS} vs {curl_budget})"
        );
    }

    // ---- the three `parse_rest_lat_row` tests are RETIRED 2026-09-17 ----
    //
    // `..._happy`, `..._null_percentiles_degrade_to_none` and
    // `..._rejects_malformed_and_bad_tokens` covered the `RESTLAT_ROW=` CSV
    // parser, which went with its `rest_fetch_audit` producer
    // (`no-rest-except-live-feed-2026-06-27.md` §12.12, dated correction).
    //
    // The two rules they enforced are PRESERVED by the socket-lag tests that
    // follow, which is why this is a tombstone and not a lost guarantee:
    //   * a `null`/`NaN` percentile the database could not compute renders as
    //     ABSENT, never as 0 (`..._degrade_to_none` → the `+Inf` and
    //     missing-count arms below);
    //   * a malformed on-box line yields NOTHING rather than a partially
    //     parsed row (`..._rejects_malformed` →
    //     `test_parse_ws_lag_rows_drops_malformed_lines`).
    //
    // The charset gate those tests also exercised (`is_token`) is retired with
    // them, and the feed on/off action that needed one went on 2026-12-24.

    /// Two sockets, one healthy and one badly late — the exact shape the panel
    /// exists to make visible, and the one a `{host}`-folded or per-endpoint
    /// metric would average away.
    #[test]
    fn test_parse_ws_lag_rows_reports_each_socket_separately() {
        let raw: Vec<String> = [
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="100"} 90"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="250"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="+Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_count{connection="0"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="3",le="100"} 0"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="3",le="60000"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="3",le="+Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_count{connection="3"} 100"#,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(rows.len(), 2, "one row per socket, never merged");

        assert_eq!(rows[0]["connection"], "0");
        assert_eq!(rows[0]["p50_ms"], 100.0);
        assert_eq!(rows[0]["p99_ms"], 250.0);

        // The sick socket must NOT be smoothed by its healthy sibling.
        assert_eq!(rows[1]["connection"], "3");
        assert_eq!(rows[1]["p50_ms"], 60_000.0);
    }

    #[test]
    fn test_parse_ws_lag_rows_reports_an_overflow_p99_as_inf_not_a_number() {
        // A p99 in the overflow bucket means the true value is unbounded above.
        // Printing the largest finite bound would understate it — a lie in the
        // comfortable direction, which is the one that matters here.
        let raw: Vec<String> = [
            r#"tv_dhan_ws_lag_ms_bucket{connection="1",le="60000"} 50"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="1",le="+Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_count{connection="1"} 100"#,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(rows[0]["p99_ms"], "+Inf");
    }

    #[test]
    fn test_parse_ws_lag_rows_is_empty_when_the_lane_produced_nothing() {
        // Feed off, box stopped, or /metrics unreachable. An empty table is the
        // honest answer; a zero would read as "instant delivery".
        assert!(parse_ws_lag_rows(&[]).is_empty());
        // A series present but with zero samples must also not render a row.
        let zero: Vec<String> = vec![r#"tv_dhan_ws_lag_ms_count{connection="0"} 0"#.to_string()];
        assert!(parse_ws_lag_rows(&zero).is_empty());
    }

    /// 2026-09-08: the operator's console showed two sockets of sixteen and a
    /// "NaN ms" p99. Every socket the app tracks now gets a row — what it
    /// holds, what it delivered, when — whether or not its lag histogram has
    /// samples, and the numbers ride the same raw lines.
    #[test]
    fn test_parse_ws_lag_rows_carries_every_socket_with_its_held_and_delivered_counts() {
        let raw: Vec<String> = [
            // Socket 0: healthy main-feed socket with measured lag.
            r#"tv_dhan_ws_conn_instruments{connection="0",endpoint="main_feed"} 4600"#,
            r#"tv_dhan_ws_conn_frames{connection="0",endpoint="main_feed"} 120500"#,
            r#"tv_dhan_ws_conn_tick_age_secs{connection="0",endpoint="main_feed"} 1"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="100"} 90"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="+Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_count{connection="0"} 100"#,
            // Socket 12: a depth-200 socket holding ONE contract that has
            // never delivered — no lag samples at all. It must still appear,
            // with NO age and NO percentile (never a zero).
            r#"tv_dhan_ws_conn_instruments{connection="12",endpoint="depth_200"} 1"#,
            r#"tv_dhan_ws_conn_frames{connection="12",endpoint="depth_200"} 0"#,
            r#"tv_dhan_ws_conn_tick_age_secs{connection="12",endpoint="depth_200"} -1"#,
            r#"tv_dhan_ws_lag_ms_count{connection="12"} 0"#,
            // The drain's degrade bucket is not a socket and gets no row.
            r#"tv_dhan_ws_lag_ms_count{connection="unknown"} 3"#,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(rows.len(), 2, "one row per socket seen, none for `unknown`");

        assert_eq!(rows[0]["connection"], "0");
        assert_eq!(rows[0]["endpoint"], "main_feed");
        assert_eq!(rows[0]["instruments"], 4600.0);
        assert_eq!(rows[0]["frames"], 120_500.0);
        assert_eq!(rows[0]["tick_age_secs"], 1.0);
        assert_eq!(rows[0]["p50_ms"], 100.0);
        assert_eq!(rows[0]["p99_ms"], "+Inf");

        assert_eq!(rows[1]["connection"], "12");
        assert_eq!(rows[1]["endpoint"], "depth_200");
        assert_eq!(rows[1]["instruments"], 1.0);
        assert_eq!(rows[1]["frames"], 0.0);
        assert!(
            rows[1]["tick_age_secs"].is_null(),
            "-1 is 'never', not an age"
        );
        assert!(
            rows[1]["p50_ms"].is_null(),
            "no samples, no percentile — never a zero"
        );
        assert!(rows[1]["p99_ms"].is_null());
    }

    /// Sockets sort NUMERICALLY: "10" after "9", not after "1".
    #[test]
    fn test_parse_ws_lag_rows_orders_sockets_numerically() {
        let raw: Vec<String> = [
            r#"tv_dhan_ws_conn_frames{connection="10",endpoint="depth_200"} 5"#,
            r#"tv_dhan_ws_conn_frames{connection="9",endpoint="depth_20"} 5"#,
            r#"tv_dhan_ws_conn_frames{connection="1",endpoint="main_feed"} 5"#,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let order: Vec<String> = parse_ws_lag_rows(&raw)
            .iter()
            .map(|r| r["connection"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(order, ["1", "9", "10"]);
    }

    #[test]
    fn test_parse_ws_lag_rows_drops_a_line_with_no_connection_label() {
        // Never default a malformed line into connection 0 — that would merge
        // unattributable samples into a real socket's numbers.
        let raw: Vec<String> = vec![
            "tv_dhan_ws_lag_ms_count 500".to_string(),
            r#"tv_dhan_ws_lag_ms_count{connection="2"} 4"#.to_string(),
            r#"tv_dhan_ws_lag_ms_bucket{connection="2",le="50"} 4"#.to_string(),
        ];
        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["connection"], "2");
        assert_eq!(rows[0]["samples"], 4.0);
    }

    #[test]
    fn test_parse_latency_full() {
        // NARROWED 2026-09-17: the two `RESTLAT_ROW=` lines and every
        // assertion over `rest_latency` are gone with the `rest_fetch_audit`
        // curl that produced them (`no-rest-except-live-feed-2026-06-27.md`
        // §12.12, dated correction). The box-wide probes below are unchanged
        // and are what this test now pins.
        //
        // One `RESTLAT_ROW=` line is KEPT in the fixture DELIBERATELY: a box
        // running an older Lambda build still emits the prefix, and it must
        // fall through the generic `k=v` arm into `fields` where nothing reads
        // it — ignored, never rendered. The assertion below is that no
        // `rest_latency` key reappears, which is what would happen if someone
        // restored the arm without restoring its source.
        let stdout = concat!(
            "METRICS_BEGIN\n",
            "tv_order_placement_duration_ns_sum 5000\n",
            "tv_order_placement_duration_ns_count 10\n",
            "METRICS_END\n",
            "QDB_PROBE={\"dataset\":[[1]]}\n",
            "QDB=0.0021\n",
            "SKEW=0.000123\n",
            "RESTLAT_ROW=\"dhan\",\"chain_1m\",374,1300.0,2100.0\n",
        );
        let out = parse_latency(stdout);
        assert_eq!(out["questdb_ms"], "2.1");
        assert_eq!(out["clock_skew_ms"], "0.1");
        assert_eq!(out["order_place_avg_ns"], json!(500.0));
        assert!(
            out.get("rest_latency").is_none(),
            "a stale RESTLAT_ROW= line must not resurrect the retired field"
        );
    }

    #[test]
    fn latency_requires_a_completed_query_with_the_expected_result() {
        for probe in [
            "",
            "invalid",
            "{}",
            r#"{"dataset":[]}"#,
            r#"{"dataset":[[0]]}"#,
            r#"{"dataset":[[1]],"error":"unavailable"}"#,
        ] {
            let output = parse_latency(&format!("QDB_PROBE={probe}\nQDB=0.001\n"));
            assert_eq!(output["questdb_ms"], "", "{probe}");
        }
        for invalid in ["-0.1", "NaN", "inf", "1e308"] {
            let output = parse_latency(&format!(
                "QDB_PROBE={{\"dataset\":[[1]]}}\nQDB={invalid}\nSKEW=NaN"
            ));
            assert_eq!(output["questdb_ms"], "", "{invalid}");
            assert_eq!(output["clock_skew_ms"], "");
        }
    }

    #[test]
    fn receive_buffer_bytes_require_a_current_positive_kernel_reading() {
        let lines = [
            r#"tv_dhan_ws_receive_buffer_bytes{connection="0"} 1048576"#,
            r#"tv_dhan_ws_conn_frames{connection="1"} 0"#,
            r#"tv_dhan_ws_conn_tick_age_secs{connection="1"} -1"#,
            r#"tv_dhan_ws_receive_buffer_bytes{connection="1"} -1"#,
            r#"tv_dhan_ws_conn_frames{connection="2"} 1"#,
            r#"tv_dhan_ws_receive_buffer_bytes{connection="3"} NaN"#,
            r#"tv_dhan_ws_receive_buffer_bytes{connection="4"} 0"#,
            r#"tv_dhan_ws_receive_buffer_bytes{connection="5"} 12.5"#,
            r#"tv_dhan_ws_receive_buffer_bytes{connection="6"} 2147483648"#,
        ];
        let raw = lines.map(str::to_owned);
        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["receive_buffer_bytes"], 1048576);
        assert_eq!(rows[0]["never_received"], false);
        assert!(rows[0]["frames"].is_null());
        assert!(rows[1]["receive_buffer_bytes"].is_null());
        assert_eq!(rows[1]["never_received"], true);
        assert!(rows[2]["receive_buffer_bytes"].is_null());
    }

    #[test]
    fn test_parse_latency_empty() {
        // Box stopped -> blank shields, never fabricated numbers.
        //
        // 2026-09-17: `rest_latency` is asserted ABSENT rather than `[]`. An
        // always-empty list would have read as "the pulls ran and were never
        // late" — the zero-an-operator-cannot-distinguish class. `ws_latency`
        // keeps the empty-list shape because its producer is live: `[]` there
        // genuinely means the lane reported no sockets, and the console says
        // so in words rather than showing a comforting zero.
        let out = parse_latency("");
        assert!(out.get("rest_latency").is_none());
        assert_eq!(out["ws_latency"], json!([]));
        assert_eq!(out["questdb_ms"], "");
        assert_eq!(out["clock_skew_ms"], "");
        assert_eq!(out["order_place_avg_ns"], Value::Null);
    }

    // ---- `test_parse_latency_malformed_rest_rows_skipped` is RETIRED
    // ---- 2026-09-17 ----
    //
    // It fed `RESTLAT_ROW=garbage` beside one good row and asserted the
    // garbage was DROPPED rather than half-parsed. The rule is intact and is
    // enforced one panel over by
    // `test_parse_ws_lag_rows_drops_malformed_lines`, on the parser that
    // still has a producer.

    // ------------------------------------------------------ class ParseStorage
    #[test]
    fn test_parses_df_du() {
        let out = parse_storage("DISK_USED=6G\nDISK_FREE=24G\nDISK_PCT=20%\nDB_SIZE=3G\n");
        assert_eq!(out["disk_used_gb"], "6");
        assert_eq!(out["disk_free_gb"], "24");
        assert_eq!(out["disk_pct"], "20%");
        assert_eq!(out["db_size_gb"], "3");
    }

    #[test]
    fn test_empty() {
        let out = parse_storage("");
        assert_eq!(out["disk_free_gb"], "");
        assert_eq!(out["db_size_gb"], "");
    }

    // ------------------------------------------------------ class DbConsoleTab
    #[test]
    fn test_db_console_folded_into_data_tab() {
        // 2026-07-02 redesign: the DB console (PR #1326) is no longer its own
        // tab — it lives INSIDE the Data tab. There is no data-t="db" tab, and
        // the console markup sits inside the data <section>.
        assert!(!CONSOLE_HTML.contains(r#"data-t="db""#));
        let data_section = between(CONSOLE_HTML, r#"<section data-tab="data""#, "</section>");
        for needle in [
            r#"id="dbtables""#,
            r#"id="dbsql""#,
            r#"id="dbout""#,
            r#"id="dbcols""#,
            r#"id="bars""#,
        ] {
            assert!(data_section.contains(needle), "{needle}");
        }
    }

    #[test]
    fn test_db_tab_shows_read_only_badge() {
        assert!(CONSOLE_HTML.contains("READ-ONLY — writes are blocked server-side"));
    }

    #[test]
    fn test_db_tab_has_all_controls() {
        for needle in [
            "loadDbTables()",
            "runDbSql()",
            "dbDownloadCsv()",
            "dbPick(",
            r#"id="dbtables""#,
            r#"id="dbsql""#,
            r#"id="dbout""#,
            r#"id="dbcount""#,
            r#"id="dbcols""#,
        ] {
            assert!(CONSOLE_HTML.contains(needle), "{needle}");
        }
    }

    #[test]
    fn test_data_tab_autoloads_tables_on_open() {
        // tab('data') must trigger loadDbTables() without an extra click.
        assert!(
            CONSOLE_HTML.contains("name==='data' && !$('dbtables').dataset.loaded) loadDbTables()")
        );
    }

    #[test]
    fn test_table_pick_is_index_based_no_injection() {
        // The clicked table name comes from dbTables[i] — QuestDB's own
        // tables() output — never from user-typed input.
        assert!(CONSOLE_HTML.contains("dbTables[i]"));
        assert!(CONSOLE_HTML.contains("table_columns("));
        assert!(CONSOLE_HTML.contains("LIMIT 100"));
    }

    #[test]
    fn test_grid_rows_render_through_esc() {
        // Every cell of the shared grid renderer must pass through esc().
        assert!(CONSOLE_HTML.contains("'<th>'+esc(c)+'</th>'"));
        assert!(CONSOLE_HTML.contains("'<td>'+esc(tcell(c))+'</td>'"));
    }

    // -------------------------------------------------- class PostRequiresAuth
    #[tokio::test]
    async fn test_post_without_token_is_401() {
        let shell = MockShell::default();
        let ev = post_event(&json!({"action": "view"}), None);
        let resp = route(&ev, &shell).await;
        assert_eq!(status_of(&resp), 401);
    }

    // ---------------------------------------------------------- class WipeGate
    // legacy setUp pinned the clock OFF-hours (MockShell default) — since the
    // audit-fix-#2 hard lock, a forced data-destructive action is 409'd
    // in-window regardless of force, so these dispatch tests must be
    // deterministic at any wall-clock time.
    async fn wipe(shell: &MockShell, force: bool, confirm: &str) -> Value {
        post(
            shell,
            json!({"action": "wipe-questdb", "force": force, "confirm": confirm}),
        )
        .await
    }

    async fn docker_reset(shell: &MockShell, force: bool, confirm: &str, token: &str) -> Value {
        route(
            &post_event(
                &json!({"action": "docker-reset", "force": force, "confirm": confirm}),
                Some(token),
            ),
            shell,
        )
        .await
    }

    async fn docker_nuke_bare(shell: &MockShell, force: bool, confirm: &str) -> Value {
        post(
            shell,
            json!({"action": "docker-nuke-bare", "force": force, "confirm": confirm}),
        )
        .await
    }

    #[tokio::test]
    async fn test_wipe_without_force_is_blocked() {
        // Either the destructive market-hours guard (409) or the explicit
        // force-required guard (409) — never reaches boto3.
        let shell = MockShell::default();
        let resp = wipe(&shell, false, "WIPE").await;
        assert_eq!(status_of(&resp), 409);
    }

    /// Plan item 45g D10: while the zero-loss lock holds, every
    /// data-deleting action is refused with 409 at ANY hour, with force and
    /// the typed confirm word, and never reaches the box.
    #[tokio::test]
    async fn test_regression_console_data_wipes_are_refused_at_any_hour() {
        const { assert!(!CONSOLE_DATA_WIPES_AUTHORIZED) };
        // The production shell answers with the constant, not a copy of it.
        let src = include_str!("operator_control.rs");
        assert!(src.contains(concat!(
            "fn data_wipes_authorized(&self) -> bool {\n",
            "        CONSOLE_DATA_WIPES_AUTHORIZED\n"
        )));
        for locked in [false, true] {
            let shell = MockShell {
                wipes_authorized: CONSOLE_DATA_WIPES_AUTHORIZED,
                market_hours: locked,
                forbid_ssm: Some("a refused data-deleting action must never reach SSM"),
                ..MockShell::default()
            };
            for resp in [
                wipe(&shell, true, "WIPE").await,
                docker_reset(&shell, true, "NUKE-DOCKER", AUTH_SECRET).await,
                docker_nuke_bare(&shell, true, "ERASE").await,
            ] {
                assert_eq!(status_of(&resp), 409, "{resp}");
                let body = body_of(&resp);
                if !locked {
                    assert_eq!(body["data_wipes_disabled"], json!(true), "{body}");
                    assert_eq!(body["error"], json!(CONSOLE_DATA_WIPES_REFUSED_MSG));
                }
            }
            assert!(shell.captured_joined().is_empty());
        }
    }

    #[test]
    fn test_wipe_is_in_destructive_set() {
        assert!(DESTRUCTIVE.contains(&"wipe-questdb"));
    }

    #[tokio::test]
    async fn test_legacy_destructive_actions_require_server_side_tokens() {
        // PR-5 H-1 (2026-07-02 security MEDIUM): a scripted call with a stolen
        // bearer + force=true must be 409'd unless it carries the SAME typed
        // word the portal makes the operator type — verified SERVER-side for
        // all three destructive actions (wipe-questdb / docker-reset /
        // docker-nuke-bare; the wipe-groww action that pioneered this gate
        // was removed 2026-07-16 with the Groww live feed).
        let shell = MockShell::default();
        for resp in [
            wipe(&shell, true, "").await,
            wipe(&shell, true, "wipe").await,
            docker_reset(&shell, true, "", AUTH_SECRET).await,
            docker_reset(&shell, true, "YES", AUTH_SECRET).await,
            docker_nuke_bare(&shell, true, "").await,
            docker_nuke_bare(&shell, true, "erase").await,
        ] {
            assert_eq!(status_of(&resp), 409);
            assert!(
                body_of(&resp)["error"]
                    .as_str()
                    .unwrap()
                    .contains("confirm")
            );
        }
        // And the client JS forwards each token (no dead server gate).
        assert!(CONSOLE_HTML.contains("call('wipe-questdb',{force:true,confirm:'WIPE'})"));
        assert!(
            CONSOLE_HTML
                .contains("call('docker-reset',{force:$('force').checked,confirm:'NUKE-DOCKER'})")
        );
        assert!(CONSOLE_HTML.contains("call('docker-nuke-bare',{force:true,confirm:'ERASE'})"));
    }

    #[test]
    fn test_wipe_questdb_removes_replay_sources_before_truncate_and_disables_unit() {
        // PR-5 H-2 (hostile F5): the resurrection race — an external
        // `systemctl start` between TRUNCATE and the replay-source rm let the
        // booting bridge re-tail the capture file. Two pinned layers:
        //  (a) replay sources are removed BEFORE the TRUNCATE legacy block;
        //  (b) the unit is DISABLED for the wipe window and re-enabled before
        //      the final start;
        //  (c) prev_day_ohlcv is in the dynamic truncate targets.
        // (the legacy runtime scanned handler source; the Rust command list is the
        // oracle-captured WIPE_QUESTDB_COMMANDS golden — same ordering.)
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");
        let rm_pos = joined.find("feed capture/replay sources removed").unwrap();
        let truncate_pos = joined.find("WIPE-TARGETS").unwrap();
        assert!(
            rm_pos < truncate_pos,
            "replay-source rm must precede TRUNCATE"
        );
        let disable_pos = joined.find("systemctl disable tickvault || true").unwrap();
        assert!(
            disable_pos < rm_pos,
            "unit must be disabled before the wipe body"
        );
        // 2026-09-27 (audit PR28): prev_day_ohlcv is on the never-delete
        // list and is no longer a wipe target.
        assert!(!joined.contains("$0==\"prev_day_ohlcv\""));
        assert!(joined.contains("systemctl enable tickvault || true"));
    }

    #[test]
    fn test_wipe_is_resurrect_proof_and_dynamic() {
        // Operator incident 2026-07-02: the wipe TRUNCATEd 6 hardcoded tables
        // (of 27) and never touched the feed capture/replay files, so Groww
        // rows RESURRECTED via the bridge's byte-0 re-tail and most candle
        // tables survived for BOTH feeds. Pin the rewrite against the golden:
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");
        // (a) dynamic table discovery — no hardcoded 6-table list.
        assert!(joined.contains("SELECT table_name FROM tables()"));
        assert!(joined.contains("$0==\"ticks\""));
        assert!(joined.contains("index($0,\"candles_\")==1"));
        // (b) every feed's capture/replay source removed (feed-agnostic), while
        // SEBI-retained CAS DLQ, held CAS spills, and audit spills are spared.
        for needle in [
            "/ws_wal",
            "/groww",
            "/spill",
            "/dlq",
            "live-ticks.ndjson",
            "! -name audit",
            "! -name cas",
            "! -name 'held-cas_snapshots-*.ilp'",
            "! -name quarantine",
            "! -name 'held-cas_snapshots-*'",
        ] {
            assert!(
                joined.contains(needle),
                "wipe must include {needle} in replay-source cleanup"
            );
        }
        assert!(
            !joined.contains("rm -rf /opt/tickvault/data/spill")
                && !joined.contains("rm -rf /opt/tickvault/data/dlq"),
            "wipe must never blanket-delete SEBI audit/CAS spill or DLQ directories"
        );
        // (c) the app is stopped before + started after the wipe.
        assert!(joined.contains("systemctl stop tickvault"));
        assert!(joined.contains("systemctl start tickvault"));
        // (d) honest completion marker — never a fake OK on unreachable QuestDB.
        assert!(joined.contains("WIPE-COMPLETE"));
        assert!(joined.contains("WIPE-PARTIAL"));
        assert!(joined.contains(r#"if [ "$UP" = 1 ] && [ "${T:-0}" = 0 ]"#));
    }

    /// Every equality-arm table in the wipe TARGET predicate must also be
    /// counted by the verification tail, and vice versa.
    ///
    /// # The defect this closes (2026-09-05)
    ///
    /// `market_depth` was in NEITHER half. The action truncated everything
    /// else and printed `WIPE-COMPLETE` with the largest table in the process
    /// untouched — a measured 1,530,651,649 rows/session, 299 GB — which is
    /// why that day's wipe had to drop the table by hand over EC2 Instance
    /// Connect *after* this tool reported success. Quote 21 of the same day
    /// names `market_depth` in the authorized wipe set, so the tool was
    /// failing against the operator's own written scope.
    ///
    /// A symmetry test alone would NOT have caught it — absent from both
    /// halves is symmetric. So this asserts symmetry AND names the two
    /// market-data tables whose omission is the expensive one. Symmetry is
    /// what stops the next addition from landing in one half only; the named
    /// pair is what stops this specific regression.
    #[test]
    fn test_wipe_targets_and_verification_name_the_same_tables() {
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");

        // The two market-data tables that carry essentially all the bytes.
        // `ticks` was always present; `market_depth` was the omission.
        for t in ["ticks", "market_depth"] {
            assert!(
                joined.contains(&format!("$0==\"{t}\"")),
                "wipe TARGET predicate does not name `{t}` — the action would \
                 report WIPE-COMPLETE while leaving it fully populated"
            );
            assert!(
                joined.contains(&format!("$(qc {t})")),
                "wipe VERIFICATION tail does not count `{t}` — WIPE-COMPLETE \
                 would be printed without ever checking it reached zero"
            );
        }

        // Symmetry, discovered rather than listed: every `$0=="X"` equality
        // arm in the predicate must have a `$(qc X)` in the tail, and every
        // `$(qc X)` must have an arm. `candles_` is matched by `index(...)==1`
        // (a prefix, not an equality arm) and is verified via `candles_1m`
        // alone, so it is excluded from both directions deliberately.
        let mut targets: Vec<String> = Vec::new();
        for part in joined.split("$0==\"").skip(1) {
            if let Some(end) = part.find('"') {
                targets.push(part[..end].to_string());
            }
        }
        let mut verified: Vec<String> = Vec::new();
        for part in joined.split("$(qc ").skip(1) {
            if let Some(end) = part.find(')') {
                verified.push(part[..end].to_string());
            }
        }
        // 2026-09-27 (audit PR28): the equality arms are now `ticks` and
        // `market_depth` only; the candle tables are the prefix arm.
        assert!(
            targets.len() >= 2 && verified.len() >= 3,
            "wipe predicate/verification parse looks vacuous (targets={}, \
             verified={}) — the scanner, not the commands, is broken",
            targets.len(),
            verified.len()
        );
        for t in &targets {
            assert!(
                verified.contains(t),
                "wipe TARGETS `{t}` but never verifies it reached zero — \
                 WIPE-COMPLETE would be printed on an untested table"
            );
        }
        for v in &verified {
            if v == "candles_1m" {
                continue; // matched by the `index($0,"candles_")==1` prefix arm
            }
            assert!(
                targets.contains(v),
                "wipe VERIFIES `{v}` but never truncates it — the action would \
                 report WIPE-PARTIAL forever on a table it does not touch"
            );
        }
    }

    /// The wipe names `ticks`, `market_depth` and the candle tables only, so
    /// `market_depth_book`, `tick_quotes` and `feed_aux_packets` would keep
    /// every row while it prints WIPE-COMPLETE (audit 2026-12-24). It is
    /// switched off, and widening what it deletes is the owner's call, so this
    /// holds the switch until the list covers every live market-data table.
    #[test]
    fn test_regression_wipe_cannot_be_switched_on_while_it_skips_market_tables() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../storage/src/partition_manager.rs"),
        )
        .expect("partition_manager.rs must be readable");
        let live: Vec<&str> = src
            .split("pub(crate) const HOUR_PARTITIONED_TABLES")
            .nth(1)
            .and_then(|rest| rest.split("\n];").next())
            .expect("HOUR_PARTITIONED_TABLES must exist")
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.split('"').next())
            // Nothing has written `top_volume*` since 2026-10-22.
            .filter(|t| !t.starts_with("top_volume"))
            .collect();
        assert!(
            live.contains(&"ticks") && live.contains(&"market_depth_book"),
            "the table scan is broken: {live:?}"
        );
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");
        let skipped: Vec<&&str> = live
            .iter()
            .filter(|t| !joined.contains(&format!("$0==\"{t}\"")))
            .collect();
        let switched_on = CONSOLE_DATA_WIPES_AUTHORIZED;
        assert!(
            skipped.is_empty() || !switched_on,
            "the wipe is switched on but never empties {skipped:?}: add each table to its \
             targets and to its row counts first"
        );
    }

    /// `candles_named` is a VIEW that starts with the
    /// `candles_` prefix the wipe uses to find candle TABLES. A `TRUNCATE
    /// TABLE` on a view fails, prints TRUNCATE-FAILED on every wipe, and trains
    /// the operator to ignore the line that would report a real failure. It is
    /// excluded by name; the prefix arm still covers every real frame.
    /// `candles_10m` was a view until 2026-09-22 and is now a real TABLE, so
    /// it is deliberately NOT excluded — it must be truncated with the rest.
    ///
    /// 2026-09-22 — tightened in two directions, both of which the previous
    /// form could not see:
    ///
    /// 1. **Semantics, not presence.** It asserted each `$0!="view"` string
    ///    appeared ANYWHERE in the command. `index(..)==1 || $0!="candles_10m"`
    ///    contains the same bytes and makes EVERY table (SEBI audit tables
    ///    included) a truncate target. Now the prefix arm must be ONE
    ///    parenthesised top-level `||` arm whose other conjuncts are exactly the
    ///    view exclusions, ANDed — and no other arm may mention `candles_`.
    /// 2. **Derived, not hard-coded.** The view list is read from the storage
    ///    crate's `console_views.rs` (`pub const VIEW_*: &str = "candles_…"`),
    ///    the file that CREATES the views. This crate does not depend on
    ///    `tickvault-storage` (a Lambda should not link the storage stack), so
    ///    the source is scanned rather than imported. A new `candles_*` view
    ///    added there without an exclusion here now fails this test instead of
    ///    printing TRUNCATE-FAILED on the next wipe.
    #[test]
    fn test_wipe_questdb_never_truncates_a_candle_view() {
        // --- the source of truth: every console view named `candles_*` ---
        let views_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../storage/src/console_views.rs");
        let views_src = std::fs::read_to_string(&views_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", views_path.display()));
        // 2026-09-22 (no views anywhere): console_views.rs no longer CREATES
        // any view. It carries the list of RETIRED view names it drops at
        // boot, and the subset of those names that are now real TABLES
        // (`candles_10m`). A retired `candles_*` name that is still a view
        // must be excluded; a name that became a table must NOT be — excluding
        // it would leave a real candle table out of the wipe.
        let quoted_list = |const_name: &str| -> Vec<String> {
            let start = views_src
                .find(&format!("pub const {const_name}"))
                .unwrap_or_else(|| panic!("console_views.rs lost `{const_name}`"));
            let body = &views_src[start..];
            let eq = body.find("= [").expect("array literal") + 3;
            let close = eq + body[eq..].find("];").expect("array end");
            body[eq..close]
                .lines()
                .map(str::trim)
                .filter(|l| !l.starts_with("//"))
                .flat_map(|l| l.split(','))
                .filter_map(|s| {
                    s.trim()
                        .strip_prefix('"')
                        .and_then(|r| r.strip_suffix('"'))
                        .map(str::to_string)
                })
                .collect()
        };
        let retired = quoted_list("RETIRED_CONSOLE_VIEWS");
        let now_tables = quoted_list("VIEW_NAMES_NOW_TABLES");
        let mut candle_views: std::collections::BTreeSet<String> = retired
            .iter()
            .filter(|n| n.starts_with("candles_") && !now_tables.contains(n))
            .cloned()
            .collect();
        // Anti-vacuity: a parser that matched nothing would make every
        // assertion below trivially true.
        assert!(
            candle_views.contains("candles_named"),
            "the view scan must find the candles_named view, found {candle_views:?}"
        );
        assert!(
            now_tables.iter().any(|t| t == "candles_10m")
                && retired.iter().any(|t| t == "candles_10m"),
            "the scan must see candles_10m as a retired view that is now a table: \
             retired={retired:?} now_tables={now_tables:?}"
        );

        // --- the awk program that selects truncate targets ---
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");
        let program = joined
            .split("awk '")
            .skip(1)
            .map(|rest| rest.split('\'').next().unwrap_or(""))
            .find(|p| p.contains("index($0,\"candles_\")==1"))
            .expect("the wipe must select targets with an awk program using the candles_ prefix");
        let arms: Vec<&str> = program.split(" || ").map(str::trim).collect();

        let prefix_arms: Vec<&&str> = arms.iter().filter(|a| a.contains("candles_")).collect();
        assert_eq!(
            prefix_arms.len(),
            1,
            "exactly one top-level `||` arm may mention candles_ — a second arm \
             (e.g. a bare `$0!=\"candles_10m\"`) would admit every table: {arms:?}"
        );
        let arm = prefix_arms[0];
        let inner = arm
            .strip_prefix('(')
            .and_then(|a| a.strip_suffix(')'))
            .unwrap_or_else(|| panic!("the candles_ arm must be parenthesised: {arm}"));
        let mut conjuncts = inner.split(" && ").map(str::trim);
        assert_eq!(
            conjuncts.next(),
            Some("index($0,\"candles_\")==1"),
            "the arm must LEAD with the prefix test: {arm}"
        );
        for c in conjuncts {
            let name = c
                .strip_prefix("$0!=\"")
                .and_then(|r| r.strip_suffix('"'))
                .unwrap_or_else(|| {
                    panic!("every other conjunct must be a view exclusion, got `{c}`")
                });
            assert!(
                candle_views.remove(name),
                "the wipe excludes `{name}`, which is not a candle view in console_views.rs \
                 — a real candle TABLE excluded here is never truncated"
            );
        }
        assert!(
            candle_views.is_empty(),
            "console_views.rs declares candle view(s) {candle_views:?} that the wipe does not \
             exclude — TRUNCATE TABLE on a view fails on every wipe"
        );
    }
    /// The wipe truncates market data only, never a table on the
    /// never-delete list.
    ///
    /// Until 2026-09-27 it also truncated `prev_day_ohlcv` and the four
    /// `rest_*` tables (a 2026-07-16 extension), and a test pinned that. All
    /// five are on `DAY_PARTITIONED_TABLES`, the list the reset saves before
    /// it deletes anything, and daily-universe Quote 21 names
    /// `rest_fetch_audit` and the REST minute tables as KEPT by a fresh-start
    /// wipe. The list is read from the storage source, so a table added to
    /// the never-delete list later is covered without editing this test.
    #[test]
    fn test_wipe_never_targets_a_never_delete_table() {
        let kept = never_delete_tables();
        let joined = WIPE_QUESTDB_COMMANDS.join("\n");
        let mut targets: Vec<String> = Vec::new();
        for part in joined.split("$0==\"").skip(1) {
            if let Some(end) = part.find('"') {
                targets.push(part[..end].to_string());
            }
        }
        assert!(
            targets.iter().any(|t| t == "ticks"),
            "the target scan found nothing — it is broken, not the commands: {targets:?}"
        );
        for t in &targets {
            assert!(
                !kept.contains(t),
                "the wipe truncates `{t}`, which is on the never-delete list"
            );
        }
        // The prefix arm must not reach a kept table either.
        for k in &kept {
            assert!(
                !k.starts_with("candles_"),
                "never-delete table `{k}` starts with `candles_`, so the wipe's prefix arm \
                 would truncate it"
            );
            assert!(
                !joined.contains(&format!("$(qc {k})")),
                "the wipe verifies `{k}` reached zero, so it expects to empty a kept table"
            );
        }
        // A missing count reads 0 (absent table = nothing left), never 1.
        for default in ["${T:-0}", "${D:-0}", "${C:-0}"] {
            assert!(joined.contains(default), "{default}");
            assert!(
                !joined.contains(&default.replace(":-0", ":-1")),
                "{default}"
            );
        }
        assert!(joined.contains("TRUNCATE-FAILED"));
    }

    /// Every console command carries a short SSM delivery timeout, so a
    /// command the box picks up late is dropped rather than run long after
    /// the console's lock check passed.
    #[test]
    fn test_ssm_shell_sets_a_short_delivery_timeout() {
        assert!(
            (30..=600).contains(&SSM_DELIVERY_TIMEOUT_SECS),
            "SSM accepts 30 s minimum; more than 10 minutes defeats the point"
        );
        let src = include_str!("operator_control.rs");
        let send = src
            .find(".document_name(\"AWS-RunShellScript\")")
            .expect("ssm_shell sends AWS-RunShellScript");
        let tail = &src[send..send + 400];
        assert!(
            tail.contains(".timeout_seconds(SSM_DELIVERY_TIMEOUT_SECS)"),
            "ssm_shell lost its delivery timeout"
        );
    }

    /// Every data-destructive action re-checks the 09:00–15:45 IST lock on
    /// the box BEFORE it stops the app, with the same window as the console.
    ///
    /// The console refuses these actions inside the lock only at send time; a
    /// command SSM delivers late would otherwise run inside it. Before
    /// 2026-09-27 the reset and nuke checked the box clock only at the end of
    /// their save, after the app was already stopped, and the wipe never
    /// checked it at all.
    #[test]
    fn test_on_box_lock_guard_runs_before_the_first_stop() {
        use crate::operator_control_action_commands::ON_BOX_LOCK_GUARD;
        assert!(
            ON_BOX_LOCK_GUARD.contains(&format!("-ge {DATA_DESTRUCTIVE_LOCK_OPEN_SECS}")),
            "the on-box guard must open at DATA_DESTRUCTIVE_LOCK_OPEN_SECS"
        );
        assert!(
            ON_BOX_LOCK_GUARD.contains(&format!("-lt {DATA_DESTRUCTIVE_LOCK_CLOSE_SECS}")),
            "the on-box guard must close at DATA_DESTRUCTIVE_LOCK_CLOSE_SECS"
        );
        assert!(
            ON_BOX_LOCK_GUARD.contains("+ 19800"),
            "IST is UTC + 19,800 s"
        );
        assert!(
            !ON_BOX_LOCK_GUARD.contains("exit 1"),
            "exit 1 is reserved for sebi_abort in the reset's save step"
        );
        for (name, cmds) in [
            ("wipe-questdb", WIPE_QUESTDB_COMMANDS.as_slice()),
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            let guard_at = cmds
                .iter()
                .position(|c| *c == ON_BOX_LOCK_GUARD)
                .unwrap_or_else(|| panic!("{name} has no on-box lock guard"));
            let stop_at = cmds
                .iter()
                .position(|c| c.contains("systemctl stop tickvault"))
                .unwrap_or_else(|| panic!("{name} never stops the app"));
            assert!(
                guard_at < stop_at,
                "{name}: the lock guard (element {guard_at}) must run before the first \
                 stop (element {stop_at})"
            );
        }
    }

    /// SSM runs a command list as ONE script, so an `exit` in any element
    /// ends the whole action. An exit after the app was disabled must
    /// re-enable it in the same element, or the unit stays off and the
    /// 15-minute autopilot reads that as intentional.
    ///
    /// Before 2026-09-27 the reset had `cd … || exit 0` and a
    /// `docker-reset-FAILED; exit 1` branch that both left it disabled.
    /// Allowed exits: the on-box lock guard (runs before anything is stopped),
    /// the save step (its only `exit 1` is inside `sebi_abort`, which
    /// re-enables; its `exit 2` leaves the box to the run holding the lock).
    #[test]
    fn test_every_exit_after_the_disable_re_enables_the_app() {
        use crate::operator_control_action_commands::ON_BOX_LOCK_GUARD;
        for (name, cmds) in [
            ("wipe-questdb", WIPE_QUESTDB_COMMANDS.as_slice()),
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            for (i, c) in cmds.iter().enumerate() {
                if *c == ON_BOX_LOCK_GUARD {
                    continue;
                }
                if c.contains("sebi_abort()") {
                    // The save step's exits: `exit 1` only inside sebi_abort
                    // (which re-enables), and `exit 2` only when another reset
                    // holds the lock and will re-enable the app itself.
                    let busy = c
                        .lines()
                        .filter(|l| l.contains("exit 2") && !l.trim_start().starts_with('#'))
                        .collect::<Vec<_>>();
                    assert!(
                        busy.len() == 1 && busy[0].contains("flock -n 9"),
                        "{name}: `exit 2` must appear only on the flock-busy line: {busy:?}"
                    );
                    continue;
                }
                // Every `exit` word, bare or with a code: `exit`, `exit;`,
                // `exit 0`. A word boundary on both sides keeps `exited` out.
                let bytes = c.as_bytes();
                let mut from = 0;
                while let Some(off) = c[from..].find("exit") {
                    let at = from + off;
                    from = at + 4;
                    let left_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
                    let right_ok = bytes
                        .get(at + 4)
                        .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
                    if !(left_ok && right_ok) {
                        continue;
                    }
                    assert!(
                        c[..at].contains("systemctl enable tickvault"),
                        "{name} element {i}: an `exit` without re-enabling the app first: {c}"
                    );
                }
            }
        }
    }

    /// The reset and nuke refuse to delete the volume while a kept table is
    /// on it unsaved, and copy the save off the box before deleting anything.
    ///
    /// Two holes closed on 2026-09-27: the export trusted ONE table-list
    /// query, so a list cut short made a kept table read as absent and the
    /// volume holding it was then deleted; and the save lived only on the
    /// box's own disk.
    #[test]
    fn destructive_actions_refuse_an_unsaved_table_and_copy_the_save_off_the_box() {
        for (name, cmds) in [
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            let preserve = cmds
                .iter()
                .find(|c| c.contains("SEBI-PRESERVED"))
                .unwrap_or_else(|| panic!("{name} has no save step"));
            for needle in [
                "MODE=export; EXPORTED=''",
                "EXPORTED=\"$EXPORTED $t\"",
                "case \" $EXPORTED \" in *\" $t \"*) continue ;; esac",
                "SEBI-PRESERVE-UNLISTED:",
                "its folders could not be read",
            ] {
                assert!(
                    preserve.contains(needle),
                    "{name}: save step lost `{needle}`"
                );
            }
            // The folders QuestDB did not list are copied raw, after the
            // export loop and before the upload.
            let unlisted = preserve
                .find("SEBI-PRESERVE-UNLISTED:")
                .unwrap_or_else(|| panic!("{name}: no raw copy of unlisted folders"));
            let copy_call = preserve[unlisted..]
                .find("raw_copy")
                .map(|o| unlisted + o)
                .unwrap_or_else(|| panic!("{name}: unlisted folders are never copied"));
            let upload = preserve
                .find("| timeout \"$(left)\" aws s3 cp")
                .unwrap_or_else(|| panic!("{name}: the save is never copied off the box"));
            assert!(
                preserve.contains("set -o pipefail; tar --totals"),
                "{name}: the upload must fail when tar fails, not only when the upload does"
            );
            let compare = preserve
                .find("[ \"$TBYTES\" = \"$RBYTES\" ] || sebi_abort")
                .unwrap_or_else(|| panic!("{name}: the cloud copy is never checked"));
            assert!(
                copy_call < upload,
                "{name}: unlisted folders must be copied before the upload"
            );
            let last_export = preserve
                .rfind("SEBI-PRESERVED ")
                .unwrap_or_else(|| panic!("{name}: no export line"));
            assert!(
                last_export < upload && upload < compare,
                "{name}: save, then upload, then compare"
            );
            assert!(
                preserve.trim_end().ends_with("lock_check"),
                "{name}: the lock re-check must stay the save step's last act"
            );
            assert!(
                !preserve.contains("rm -rf \"$OUT") && !preserve.contains("rm -rf $OUT"),
                "{name}: the save step must never delete the box copy (daily-universe Quote 25)"
            );
        }
    }

    /// AUTO-START GUARANTEE ratchet (2026-08-20 incident).
    ///
    /// A destructive maintenance action that `systemctl disable tickvault`
    /// WITHOUT re-enabling it silently costs the next trading day: a disabled
    /// unit does not auto-start at the 08:30 IST boot, and
    /// `scripts/aws-autopilot.sh` treats a disabled unit as an INTENTIONAL
    /// kill-switch and refuses to self-heal it.
    ///
    /// This is the same class `deploy_no_disable_on_failure_guard.rs` pinned
    /// for `deploy-aws.yml` on 2026-06-09 — that guard never covered these
    /// Lambda action lists, and `DOCKER_NUKE_BARE_COMMANDS` fell through the
    /// hole on 2026-08-20 (box up 08:30:42, app dead all morning).
    ///
    /// The INTENTIONAL kill-switch is the separate `stop-app` action and is
    /// deliberately NOT covered here — it is supposed to leave the unit down.
    #[test]
    fn test_destructive_actions_never_leave_tickvault_disabled() {
        for (name, cmds) in [
            ("wipe-questdb", WIPE_QUESTDB_COMMANDS.as_slice()),
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            let disable_at = cmds
                .iter()
                .position(|c| c.contains("systemctl disable tickvault"));
            let Some(disable_at) = disable_at else {
                continue; // never disables — nothing to restore
            };
            let enable_at = cmds
                .iter()
                .position(|c| c.contains("systemctl enable tickvault"))
                .unwrap_or_else(|| {
                    panic!(
                        "{name} runs `systemctl disable tickvault` but NEVER re-enables it. \
                         A disabled unit does not auto-start at the next 08:30 IST boot and \
                         aws-autopilot.sh refuses to self-heal it (it reads disabled as an \
                         intentional kill-switch), so this silently costs a trading day. \
                         Append `systemctl enable tickvault || true`. The intentional \
                         kill-switch is the separate `stop-app` action."
                    )
                });
            assert!(
                enable_at > disable_at,
                "{name}: the re-enable must come AFTER the disable (disable at {disable_at}, \
                 enable at {enable_at}) — otherwise the disable wins and the unit stays off"
            );
        }
    }

    /// "Stop app" disables the service on purpose; "Restart app" is how it
    /// comes back, so it must enable the service before it restarts it.
    #[tokio::test]
    async fn test_restart_app_never_leaves_tickvault_disabled() {
        let shell = MockShell::default();
        assert_eq!(
            status_of(&post(&shell, json!({"action": "stop-app"})).await),
            200
        );
        let sent = shell.captured_joined();
        assert!(sent.contains("systemctl disable tickvault"));
        assert!(sent.ends_with("systemctl stop tickvault"), "{sent}");
        let shell = MockShell::default();
        assert_eq!(
            status_of(&post(&shell, json!({"action": "restart-app"})).await),
            200
        );
        let sent = shell.captured_joined();
        assert_eq!(sent, RESTART_APP_COMMANDS.join("\n"));
        let enable = sent.find("systemctl enable tickvault").expect("enable");
        let restart = sent.find("systemctl restart tickvault").expect("restart");
        assert!(enable < restart, "{sent}");
        assert!(!sent.contains("disable"));
    }

    /// 2026-12-24: after a crash loop (five starts in an hour) systemd refuses
    /// a bare restart, and the page showed a green tick for it.
    #[test]
    fn test_regression_restart_app_clears_a_crash_loop_and_reports_the_result() {
        let sent = RESTART_APP_COMMANDS.join("\n");
        let reset = sent
            .find("systemctl reset-failed tickvault")
            .expect("reset");
        let restart = sent.find("systemctl restart tickvault").expect("restart");
        assert!(reset < restart, "{sent}");
        // SSM reports the last command's exit status: nothing may swallow it,
        // and an app still booting ("activating") is not a failure.
        assert!(
            sent.ends_with("! systemctl is-failed -q tickvault"),
            "{sent}"
        );
        assert!(!sent.contains("|| true"), "{sent}");
        // The page asks for that result and only then shows a tick.
        let act = between(
            CONSOLE_HTML,
            "async function act(",
            "function dangerExecute(",
        );
        assert!(act.contains("id?pollNuke(id,0,action)"), "{act}");
        assert!(act.contains("(id?'⏳ ':'✅ ')+action+' sent'"), "{act}");
        let poll = between(
            CONSOLE_HTML,
            "async function pollNuke(",
            "function startAuto(",
        );
        assert!(poll.contains("name?(st==='Success'?"), "{poll}");
        assert!(poll.contains("+name+' FAILED on the box"), "{poll}");
    }

    /// The set of tables this action MUST export, DERIVED from the
    /// repository's own authoritative never-delete lists rather than restated
    /// here.
    ///
    /// # Why derived, and not a list
    ///
    /// Until 2026-09-05 this guard carried a hardcoded four-name array — the
    /// SAME four the shell block used. It therefore asserted a list against
    /// itself and could not, even in principle, notice that 32 other tables
    /// the repository declares as never-delete were being destroyed with the
    /// volume while the action printed `SEBI-PRESERVED` four times and exited
    /// 0. A guard that restates its subject is a copy, not a check.
    ///
    /// The authority is `partition_manager.rs`: `DAY_PARTITIONED_TABLES` (the
    /// audit and daily-data tables the retention sweep detaches but never
    /// drops) plus `RETENTION_EXEMPT_TABLES` (the pinned-timestamp masters it
    /// never touches at all). `HOUR_PARTITIONED_TABLES` — `ticks` and
    /// `market_depth` — is deliberately EXCLUDED: that is the market data this
    /// action exists to destroy, and exporting it would turn a recovery tool
    /// into an out-of-disk incident.
    ///
    /// Adding a table to either list now makes this test fail until the shell
    /// block exports it too. That is the point.
    fn never_delete_tables() -> Vec<String> {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../storage/src/partition_manager.rs"),
        )
        .expect("partition_manager.rs must be readable — it is the authority for this test");

        let mut out = Vec::new();
        for konst in ["DAY_PARTITIONED_TABLES", "RETENTION_EXEMPT_TABLES"] {
            let decl = format!("pub(crate) const {konst}");
            let start = src
                .find(&decl)
                .unwrap_or_else(|| panic!("{decl} must exist — if it was renamed, update this"));
            let body = &src[start..];
            let end = body
                .find("\n];")
                .unwrap_or_else(|| panic!("{konst} must be a terminated slice literal"));
            let mut found = 0usize;
            for line in body[..end].lines() {
                let line = line.trim();
                // A quoted entry at the start of a line is a table name; a
                // quote inside a `//` comment is prose and must not count.
                if line.starts_with("//") {
                    continue;
                }
                if let Some(rest) = line.strip_prefix('"')
                    && let Some((name, _)) = rest.split_once('"')
                {
                    out.push(name.to_owned());
                    found += 1;
                }
            }
            assert!(
                found >= 5,
                "parsed only {found} entries from {konst} — the parser is broken and this \
                 guard would pass while exporting almost nothing"
            );
        }
        out.sort();
        out.dedup();
        out
    }

    /// The 2026-08-25 finding: `wipe-questdb` allowlists only market-data
    /// tables, so the 5-year regulatory tables survive it — while
    /// `docker-reset` and `docker-nuke-bare` delete the whole QuestDB volume
    /// and take them with it, with nothing exported first.
    ///
    /// Two things are asserted, and the second is the one that matters:
    /// the export happens, and it happens BEFORE anything destructive. An
    /// export placed after `docker volume rm` would pass a naive "contains"
    /// check while preserving nothing.
    #[test]
    fn destructive_actions_export_the_sebi_tables_before_destroying_the_volume() {
        let sebi = never_delete_tables();
        assert!(
            sebi.len() >= 30,
            "derived only {} never-delete tables — the derivation is broken",
            sebi.len()
        );
        for (name, cmds) in [
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            let preserve_at = cmds
                .iter()
                .position(|c| c.contains("SEBI-PRESERVED"))
                .unwrap_or_else(|| {
                    panic!(
                        "{name} destroys the QuestDB volume without exporting the 5-year \
                         regulatory tables first. `wipe-questdb` spares them by allowlist; \
                         this action must export them, because it deletes the volume they \
                         live in."
                    )
                });

            // Every destructive step must come after the export.
            for (i, c) in cmds.iter().enumerate() {
                // `docker volume ls` alone is a READ (the preserve step lists
                // volumes to find the database one, audit PR20); the bare
                // nuke's destroying line pipes it into `docker volume rm`,
                // which the first term catches.
                let destroys = c.contains("docker volume rm")
                    || c.contains("compose down -v")
                    || c.contains("system prune");
                assert!(
                    !destroys || i > preserve_at,
                    "{name}: step {i} destroys data but runs BEFORE the SEBI export at \
                     step {preserve_at} — an export that runs afterwards preserves nothing"
                );
            }

            let block = cmds.join("\n");
            for t in &sebi {
                assert!(
                    block.contains(t.as_str()),
                    "{name} must export the regulatory table `{t}` before destroying the volume"
                );
            }
            // It must REFUSE when a table exists and cannot be exported —
            // otherwise the export is decoration and the data is still lost.
            assert!(
                block.contains("SEBI-PRESERVE-FAILED") && block.contains("exit 1"),
                "{name}: a failed export of an EXISTING regulatory table must abort the \
                 action, not be logged and stepped over"
            );
            // An unreachable QuestDB is NOT "nothing to export" (audit
            // PR20, 2026-09-27): the tables are still on the volume this
            // action deletes. It must copy them off the volume, verified,
            // and stop on any step it cannot prove — while staying the
            // remedy for a wedged QuestDB.
            assert!(
                block.contains("SEBI-PRESERVE-UNAVAILABLE")
                    && block.contains("SEBI-PRESERVED-RAW")
                    && block.contains("docker stop tv-questdb"),
                "{name}: an unreachable QuestDB must lead to a raw copy of the tables off \
                 the stopped volume, never to deleting them unsaved"
            );
            assert!(
                !block.contains("Proceeding, because"),
                "{name}: the old 'QuestDB did not answer, proceeding' step-over is back — \
                 that deletes every 5-year table unsaved (daily-universe Quote 25 REJECT)"
            );
            // Every exit path out of the preserve step that did not prove the
            // tables saved must go through sebi_abort, which restores the box
            // and pages. A bare `exit 1` would leave the app disabled.
            let preserve = &cmds[preserve_at];
            assert_eq!(
                preserve.matches("exit 1").count(),
                1,
                "{name}: the only `exit 1` in the preserve step must be the one inside \
                 sebi_abort, so every refusal restores the box and pages"
            );
            for needle in [
                "code=LAMBDA-PORTAL-01",
                "systemctl enable tickvault",
                "systemctl start tickvault",
                "aws sns publish",
                "SELECT count() FROM",
                // a copy is proven by file count and file bytes, not `du -sb`
                // (which also counts directory entries and differs on a
                // fresh copy)
                "fbytes",
                // an export only sees APPLIED rows; a table behind on its WAL
                // is copied raw instead
                "wal_tables()",
                "SEBI-PRESERVE-WAL-BEHIND",
                // a database restarted mid-copy is detected, not trusted
                "qdb_quiet",
                // one reset at a time, and inside the SSM timeout
                "flock -n 9",
                "BUDGET=2700",
                // Wave-21/22/23: un-replayed & quarantined CAS DLQ/held-spill + SEBI audit spills backed up too
                "cas-unreplayed/dlq",
                "cas-unreplayed/spill",
                "cas-unreplayed/spill-quarantine",
                "sebi-audit-spill",
            ] {
                assert!(
                    preserve.contains(needle),
                    "{name}: the preserve step lost `{needle}` — a refusal must restore the \
                     app, page, and every save must be verified, not assumed"
                );
            }
            // The lock is re-checked ON THE BOX as the preserve step's last
            // act, right before the first deletion: the console checks it
            // only when the action is sent, and a long save can run past
            // 09:00 IST.
            assert!(
                preserve.trim_end().ends_with("lock_check"),
                "{name}: the preserve step must end by re-checking the 09:00-15:45 IST \
                 lock on the box, right before the first step that deletes anything"
            );
            assert!(
                preserve.contains(&format!("\"$SOD\" -ge {DATA_DESTRUCTIVE_LOCK_OPEN_SECS} ]"))
                    && preserve.contains(&format!(
                        "\"$SOD\" -lt {DATA_DESTRUCTIVE_LOCK_CLOSE_SECS} ]"
                    )),
                "{name}: the on-box lock window drifted from \
                 DATA_DESTRUCTIVE_LOCK_OPEN_SECS / _CLOSE_SECS"
            );
            // The app must be disabled before the save, or the 15-minute
            // autopilot restarts it and it brings QuestDB back up mid-copy.
            let disable_at = cmds
                .iter()
                .position(|c| c.contains("systemctl disable tickvault"))
                .unwrap_or(usize::MAX);
            assert!(
                disable_at < preserve_at,
                "{name}: tickvault must be DISABLED before the SEBI save (step {preserve_at}); \
                 a stopped-but-enabled app is restarted by the autopilot"
            );
            // The export target must be outside every path this action wipes.
            assert!(
                block.contains("/opt/tickvault/data/sebi-preserve/"),
                "{name}: the export must land outside the volume and outside every rm -rf \
                 path in this action"
            );
            for c in cmds.iter() {
                if c.contains("rm -rf") {
                    assert!(
                        !c.contains("sebi-preserve"),
                        "{name}: an rm -rf step must never sweep the preservation directory"
                    );
                }
            }
        }
    }

    #[test]
    fn test_docker_reset_and_bare_nuke_remove_feed_capture_sources() {
        // The full nuke + bare nuke must ALSO sweep the feed capture/replay
        // dirs — the Groww capture file survived both before 2026-07-02.
        let reset_block = DOCKER_RESET_COMMANDS.join("\n");
        let bare_block = DOCKER_NUKE_BARE_COMMANDS.join("\n");
        for (name, block) in [
            ("docker-reset", &reset_block),
            ("docker-nuke-bare", &bare_block),
        ] {
            assert!(block.contains("/ws_wal"), "{name} must remove the Dhan WAL");
            assert!(
                block.contains("/groww"),
                "{name} must remove the Groww capture dir"
            );
            assert!(
                block.contains("live-ticks.ndjson"),
                "{name} must sweep future feeds' capture files"
            );
        }
    }

    #[tokio::test]
    async fn test_docker_reset_unauthorized_is_401() {
        // Bearer-auth gate fires BEFORE anything else — a wrong token never
        // reaches the confirm/market-hours guards or boto3.
        let shell = MockShell::default();
        let resp = docker_reset(&shell, true, "NUKE-DOCKER", "wrong-token").await;
        assert_eq!(status_of(&resp), 401);
    }

    #[tokio::test]
    async fn test_docker_reset_without_confirm_is_blocked() {
        // Full-docker-nuke typed-confirm guard (operator demand 2026-07-03):
        // even a forced, authenticated call without {"confirm": "NUKE-DOCKER"}
        // is 409 and never reaches SSM.
        let shell = MockShell {
            forbid_ssm: Some("SSM must not be called without the typed confirm"),
            ..MockShell::default()
        };
        for bad in ["", "NUKE", "nuke-docker", "DOCKER-NUKE", "WIPE"] {
            let resp = docker_reset(&shell, true, bad, AUTH_SECRET).await;
            assert_eq!(status_of(&resp), 409, "{bad:?}");
            assert!(
                body_of(&resp)["error"]
                    .as_str()
                    .unwrap()
                    .contains("NUKE-DOCKER")
            );
        }
    }

    #[tokio::test]
    async fn test_docker_reset_blocked_during_market_hours_without_force() {
        // 09:15-15:40 IST guard: with the correct confirm phrase but no force,
        // the nuke is 409-blocked while the market is open.
        let shell = MockShell {
            market_hours: true,
            forbid_ssm: Some("SSM must not be called during market hours without force"),
            ..MockShell::default()
        };
        let resp = docker_reset(&shell, false, "NUKE-DOCKER", AUTH_SECRET).await;
        assert_eq!(status_of(&resp), 409);
        assert!(
            body_of(&resp)["error"]
                .as_str()
                .unwrap()
                .contains("market hours")
        );
    }

    #[test]
    fn test_docker_reset_is_in_destructive_set() {
        // Membership = market-hours-blocked during 09:15-15:30 IST.
        assert!(DESTRUCTIVE.contains(&"docker-reset"));
    }

    #[tokio::test]
    async fn test_docker_reset_forced_is_hardened_full_nuke() {
        // Regression 2026-06-05: "the nuke didn't wipe the data". The forced
        // docker-reset must (a) remove containers by VOLUME, (b) fail LOUD
        // without recreating if the volume survives, and (c) wipe the HOST
        // feed folders the Docker nuke can't see (spill/dlq). Since 2026-10-28
        // (Quote 44 review) it keeps `instrument-cache`: its dated snapshot
        // files may not have a verified cold-bucket copy yet.
        let shell = MockShell {
            ssm_result: Ok("cmd-123".to_string()),
            ..MockShell::default()
        };
        let resp = docker_reset(&shell, true, "NUKE-DOCKER", AUTH_SECRET).await;
        assert_eq!(status_of(&resp), 200);
        let joined = shell.captured_joined();
        // (a) robust container removal by VOLUME, not just by name
        assert!(joined.contains("--filter volume=tv-questdb-data"));
        // (b) hard fail-loud gate — must NOT recreate if the volume survives
        assert!(joined.contains("DOCKER-RESET-FAILED"));
        // (c) host feed folders wiped too (the dirs the Docker nuke cannot
        // see); the instrument snapshot folder is kept.
        assert!(!joined.contains("instrument-cache"));
        assert!(joined.contains("/opt/tickvault/data/spill"));
        assert!(joined.contains("/opt/tickvault/data/dlq"));
        // (d) the FULL-NUKE sequence: stop app → compose down -v → prune →
        //     fresh rebuild + app restart — operator demand 2026-07-03.
        assert!(joined.contains("systemctl stop tickvault"));
        assert!(joined.contains("docker compose down -v"));
        assert!(joined.contains("docker system prune -af --volumes"));
        assert!(joined.contains("tickvault-host ensure-questdb"));
        assert!(joined.contains("systemctl restart tickvault"));
    }

    #[test]
    fn test_destructive_command_lists_keep_the_instrument_snapshot_folder() {
        // Regression 2026-10-28 (Quote 44 review): wipe-questdb, docker-reset
        // and docker-nuke-bare ran `rm -rf /opt/tickvault/data/instrument-cache`,
        // which deleted dated instrument snapshot files (and their verified-copy
        // markers) that might not have a cold-bucket copy yet. Quote 44 REJECTs
        // sweeping a local artifact before its verified copy, so no destructive
        // list may touch that folder; the feed folders are still wiped.
        for (name, cmds) in [
            ("wipe-questdb", WIPE_QUESTDB_COMMANDS.as_slice()),
            ("docker-reset", DOCKER_RESET_COMMANDS.as_slice()),
            ("docker-nuke-bare", DOCKER_NUKE_BARE_COMMANDS.as_slice()),
        ] {
            let joined = cmds.join("\n");
            assert!(
                !joined.contains("instrument-cache"),
                "{name} must not remove the instrument snapshot folder"
            );
            for kept_wipe in ["/opt/tickvault/data/spill", "/opt/tickvault/data/dlq"] {
                assert!(
                    joined.contains(kept_wipe),
                    "{name} must still wipe {kept_wipe}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_docker_nuke_bare_without_force_is_blocked() {
        let shell = MockShell::default();
        assert_eq!(
            status_of(&docker_nuke_bare(&shell, false, "ERASE").await),
            409
        );
    }

    #[test]
    fn test_docker_nuke_bare_is_in_destructive_set() {
        assert!(DESTRUCTIVE.contains(&"docker-nuke-bare"));
    }

    #[tokio::test]
    async fn test_docker_nuke_bare_forced_deletes_all_and_does_not_rebuild() {
        // Operator request 2026-06-12: behave like Docker Desktop "delete all"
        // — remove EVERY container + image + volume and DO NOT rebuild (the
        // box is left bare). This is what distinguishes it from docker-reset.
        let shell = MockShell {
            ssm_result: Ok("cmd-bare".to_string()),
            ..MockShell::default()
        };
        let resp = docker_nuke_bare(&shell, true, "ERASE").await;
        assert_eq!(status_of(&resp), 200);
        let joined = shell.captured_joined();
        // deletes ALL of the three object types
        assert!(joined.contains("docker ps -aq"));
        assert!(joined.contains("docker images -aq"));
        assert!(joined.contains("docker volume ls -q"));
        // truthful verify line
        assert!(joined.contains("BARE-NUKE-RESULT"));
        assert!(joined.contains("bare-nuke-complete"));
        // the WHOLE POINT: it must NOT rebuild / restart the app
        assert!(!joined.contains("ensure-questdb"));
        assert!(!joined.contains("systemctl restart tickvault"));
        assert!(!joined.contains("docker compose up"));
    }

    #[tokio::test]
    async fn test_restart_questdb_calls_the_binary_only_behind_the_version_check() {
        // Audit D6d (2026-10-01): the self-heal moved from a shell script into
        // the binary. A binary that predates the port would ignore the
        // unknown subcommand and boot the whole app, so the call must sit
        // behind the check for the new binary's log prefix.
        let shell = MockShell {
            ssm_result: Ok("cmd-rq".to_string()),
            ..MockShell::default()
        };
        let resp = post(&shell, json!({"action": "restart-questdb"})).await;
        assert_eq!(status_of(&resp), 200);
        let joined = shell.captured_joined();
        let guard = "grep -qaF 'ensure-questdb: ' /opt/tickvault/bin/tickvault-host";
        let call = "then /opt/tickvault/bin/tickvault-host ensure-questdb;";
        let guard_at = joined.find(guard).expect("version check present");
        let call_at = joined.find(call).expect("binary call present");
        assert!(guard_at < call_at, "the check must run before the call");
        assert_eq!(joined.matches("tickvault-host ensure-questdb").count(), 1);
        assert!(joined.contains("ENSURE-QUESTDB-SKIPPED"));
        // The self-heal does nothing for a running container, so a stuck
        // database needs the restart first; one that can be neither restarted
        // nor removed must end in a failure.
        let restart_at = joined.find("$d restart tv-questdb").expect("restarts it");
        assert!(restart_at < guard_at, "restart before the self-heal");
        assert!(
            joined.contains(
                "|| $d rm -f tv-questdb || ! $d inspect tv-questdb >/dev/null || exit 1;"
            )
        );
        // The reset's two self-heal lines use the same guarded command.
        use crate::operator_control_action_commands::{
            DOCKER_RESET_COMMANDS, ENSURE_QUESTDB_COMMAND,
        };
        let reset = DOCKER_RESET_COMMANDS.join("\n");
        assert_eq!(reset.matches(ENSURE_QUESTDB_COMMAND).count(), 2);
        assert!(!reset.contains("bash /opt/tickvault/repo/scripts/ensure-questdb.sh ||"));
    }

    // ---------------------------------------------------- class HtmlWipeButton
    #[test]
    fn test_html_has_wipe_button() {
        assert!(CONSOLE_HTML.contains("wipeData()"));
        assert!(CONSOLE_HTML.contains("Wipe ALL data"));
    }

    #[test]
    fn test_html_has_docker_reset_button() {
        // Operator demand 2026-07-03 ("entire docker nuke") — the Full Docker
        // Nuke must be a clearly-labeled red action inside the danger zone.
        assert!(CONSOLE_HTML.contains("dockerReset()"));
        assert!(CONSOLE_HTML.contains("Full Docker nuke"));
        assert!(CONSOLE_HTML.contains("fresh start"));
        // The nuke must spell out the SEBI-audit-data loss + require typing
        // the server-verified confirm phrase NUKE-DOCKER.
        assert!(CONSOLE_HTML.contains("NUKE-DOCKER"));
        assert!(CONSOLE_HTML.contains("audit"));
        // The UI must SEND the typed confirm phrase server-side and respect
        // the force checkbox (market-hours guard).
        assert!(
            CONSOLE_HTML
                .contains("call('docker-reset',{force:$('force').checked,confirm:'NUKE-DOCKER'})")
        );
    }

    #[test]
    fn test_html_has_bare_nuke_button() {
        assert!(CONSOLE_HTML.contains("bareNuke()"));
        assert!(CONSOLE_HTML.contains("Bare Nuke"));
        // must require typing ERASE + spell out that the box is left EMPTY/dead.
        assert!(CONSOLE_HTML.contains("ERASE"));
        assert!(CONSOLE_HTML.contains("redeploy"));
    }

    // ------------------------------------------- class RemovedActionsReturn400
    // 2026-07-16 cleanup: the cross-verify card (its producer was deleted in
    // PR-C3 2026-07-14) and the groww-only wipe are REMOVED. Their POST
    // actions fall through to the unknown-action 400 — never a silent success.
    #[tokio::test]
    async fn test_cross_verify_action_removed() {
        let shell = MockShell::default();
        let resp = post(&shell, json!({"action": "cross_verify"})).await;
        assert_eq!(status_of(&resp), 400);
        assert!(
            body_of(&resp)["error"]
                .as_str()
                .unwrap()
                .contains("unknown action")
        );
    }

    #[tokio::test]
    async fn test_wipe_groww_action_removed() {
        // Even the historically-correct payload (force + typed confirm) must
        // 400 — the action no longer exists and never reaches SSM.
        let shell = MockShell {
            forbid_ssm: Some("SSM must not be called for a removed action"),
            ..MockShell::default()
        };
        let resp = post(
            &shell,
            json!({"action": "wipe-groww", "force": true, "confirm": "GROWW"}),
        )
        .await;
        assert_eq!(status_of(&resp), 400);
        assert!(
            body_of(&resp)["error"]
                .as_str()
                .unwrap()
                .contains("unknown action")
        );
    }

    #[test]
    fn test_removed_actions_left_the_destructive_sets() {
        assert!(!DESTRUCTIVE.contains(&"wipe-groww"));
        assert!(!DATA_DESTRUCTIVE.contains(&"wipe-groww"));
        assert!(!DESTRUCTIVE.contains(&"cross_verify"));
    }

    // -------------------------------------------------------- class FeedCounts
    #[test]
    fn test_parse_feed_counts_two_feeds() {
        let got = parse_feed_counts("\"dhan\",152000;\"groww\",340;");
        assert_eq!(got, json!({"dhan": "152000", "groww": "340"}));
    }

    #[test]
    fn test_parse_feed_counts_empty_or_garbage_yields_empty() {
        // No fabricated zeros — an unreachable QuestDB renders NOTHING.
        assert_eq!(parse_feed_counts(""), json!({}));
        assert_eq!(parse_feed_counts(";;"), json!({}));
        assert_eq!(parse_feed_counts("garbage-without-comma"), json!({}));
    }

    #[test]
    fn test_view_commands_query_live_tables_grouped_by_feed() {
        // RE-POINTED 2026-09-17. Two by-feed splits became ONE: `CHAIN_BY_FEED`
        // is not re-pointed at `market_depth` because one live by-feed split is
        // the question the card asks (§12.12's mapping table), and the NAME
        // moved with the query — an operator reading "spot" would have believed
        // they were looking at the retired REST leg.
        let cmd = VIEW_COMMANDS
            .iter()
            .find(|c| c.contains("TICKS_BY_FEED="))
            .unwrap();
        assert!(cmd.contains("GROUP%20BY%20feed"));
        assert!(cmd.contains("FROM%20ticks"));
        let joined = VIEW_COMMANDS.join("\n");
        // Production writes `market_depth_book`; `market_depth` reads 0.
        assert!(
            joined.contains("DEPTH_TODAY=$(q \"SELECT%20count()%20FROM%20market_depth_book%20")
        );
        assert!(!joined.contains("FROM%20market_depth%20"));
        for gone in ["SPOT_BY_FEED=", "CHAIN_BY_FEED=", "CONTRACT_BY_FEED="] {
            assert!(!joined.contains(gone), "retired label `{gone}` is back");
        }
    }

    // --------------------------------------------------------- class FeedsView
    #[test]
    fn test_parse_feeds_view_full() {
        let stdout = concat!(
            "FEEDS_BEGIN\n",
            "{\"dhan_enabled\": true, \"truedata_enabled\": false, ",
            "\"dhan_lane_running\": true, \"truedata_lane_running\": false}\n",
            "FEEDS_END\n",
            "FEEDS_HEALTH_BEGIN\n",
            "{\"market_open\": true, \"feeds\": [{\"feed\": \"dhan\", \"verdict\": \"ok\", ",
            "\"reason\": \"streaming\", \"enabled\": true, \"lane_running\": true, ",
            "\"ticks_total\": 152000}]}\n",
            "FEEDS_HEALTH_END\n",
        );
        let out = parse_feeds_view(stdout);
        assert_eq!(out["feeds_error"], "");
        assert_eq!(out["health_error"], "");
        assert_eq!(out["feeds"]["dhan_enabled"], true);
        assert_eq!(out["feeds"]["truedata_enabled"], false);
        assert_eq!(out["feeds"]["dhan_lane_running"], true);
        assert_eq!(out["health"]["feeds"][0]["feed"], "dhan");
        assert_eq!(out["health"]["feeds"][0]["verdict"], "ok");
    }

    #[test]
    fn test_parse_feeds_view_curl_failed_is_structured_error_not_zeros() {
        let stdout = concat!(
            "FEEDS_BEGIN\nTV_CURL_FAILED\nFEEDS_END\n",
            "FEEDS_HEALTH_BEGIN\nTV_CURL_FAILED\nFEEDS_HEALTH_END\n",
        );
        let out = parse_feeds_view(stdout);
        assert_eq!(out["feeds"], Value::Null);
        assert_eq!(out["health"], Value::Null);
        assert!(out["feeds_error"].as_str().unwrap().contains("unreachable"));
        assert!(
            out["health_error"]
                .as_str()
                .unwrap()
                .contains("unreachable")
        );
    }

    #[test]
    fn test_parse_feeds_view_empty_stdout_is_box_unreachable() {
        let out = parse_feeds_view("");
        assert_eq!(out["feeds"], Value::Null);
        assert!(
            out["feeds_error"]
                .as_str()
                .unwrap()
                .contains("SSM offline or instance stopped")
        );
        assert!(
            out["health_error"]
                .as_str()
                .unwrap()
                .contains("SSM offline or instance stopped")
        );
    }

    #[test]
    fn test_parse_feeds_view_invalid_json_is_error() {
        let stdout = concat!(
            "FEEDS_BEGIN\n{not json\nFEEDS_END\n",
            "FEEDS_HEALTH_BEGIN\n{}\nFEEDS_HEALTH_END\n",
        );
        let out = parse_feeds_view(stdout);
        assert_eq!(out["feeds"], Value::Null);
        assert!(
            out["feeds_error"]
                .as_str()
                .unwrap()
                .contains("invalid JSON")
        );
        assert_eq!(out["health"], json!({}));
        assert_eq!(out["health_error"], "");
    }

    // ---- the REST-lane feeds-card tests are RETIRED 2026-09-17 ----
    //
    // Three tests went together, because they pinned one chain that no longer
    // exists: `test_parse_feeds_view_rest_lane_fields`,
    // `test_parse_feeds_view_distinguishes_absent_unreadable_and_genuinely_zero`,
    // and `test_rest_audit_line_inside_json_body_is_not_parsed`. Their
    // subject was the `REST_AUDIT=` / `REST_LAT_HOUR=` pulse on the feeds
    // card, read from `rest_fetch_audit` — removed with the per-minute REST
    // legs (`no-rest-except-live-feed-2026-06-27.md` §12.12).
    //
    // ONE of them is worth more than the code it tested, so its rule is
    // restated here rather than lost with it. The three-outcome test was
    // REWRITTEN on 2026-09-08 after the console told the operator that no
    // official-candle pulls had been recorded, all morning, while the lane
    // was healthy and flushing every minute. The old version asserted that
    // "absent / unreadable / garbage all yield `{}`" and cited Rule 11 while
    // pinning the exact conflation Rule 11 forbids: `{}` rendered as the
    // SENTENCE "no pulls recorded today", so a blind read and an idle lane
    // produced identical words.
    //
    // THE DURABLE RULE, which binds every future parser on this surface:
    // ABSENT, UNPARSEABLE and GENUINELY-EMPTY are three different facts and
    // must render as three different things. Avoiding a fabricated zero
    // NUMBER while emitting a fabricated zero CLAIM is not honesty.
    //
    // `parse_feeds_view`'s surviving arms still hold that line — an
    // unreachable box yields `Value::Null` + `BOX_UNREACHABLE`, invalid JSON
    // yields `Null` + a structured error, and an empty body yields `{}` — and
    // those three cases keep their own tests above.

    // -------------------------------------- class FeedsViewCommandsPinned
    // Review fixes M1 + M5 (2026-07-16): the feeds-card snapshot commands
    // were unpinned and the SSM budget sat BELOW the worst-case curl total,
    // so a slow-but-RUNNING box read as the FALSE "box unreachable".
    #[test]
    fn test_feeds_timeout_budget_exceeds_curl_max_time_sum() {
        // M1: parse every --max-time out of the command strings (drift-proof
        // — adding a curl without raising the budget fails this test).
        let re = regex::Regex::new(r"--max-time\s+(\d+)").unwrap();
        let total: i64 = FEEDS_VIEW_COMMANDS
            .iter()
            .flat_map(|c| re.captures_iter(c))
            .map(|m| m[1].parse::<i64>().unwrap())
            .sum();
        // 2026-09-17: 24 → 16. The two 4s `rest_fetch_audit` curls went with
        // the per-minute REST legs; the two 8s app curls are what remain.
        assert_eq!(total, 16); // 2×8s app curls
        assert!(FEEDS_TIMEOUT_SECS > total as f64);
        assert_eq!(FEEDS_TIMEOUT_SECS, 20.0);
    }

    // ---- the two REST-curl shape tests are RETIRED 2026-09-17 ----
    //
    // `test_rest_audit_curl_targets_todays_fetch_log` and
    // `test_rest_lat_hour_curl_ist_timebase_ok_filter_and_sentinel` pinned the
    // two `rest_fetch_audit` curls in `FEEDS_VIEW_COMMANDS`, both removed with
    // the per-minute REST legs (`no-rest-except-live-feed-2026-06-27.md`
    // §12.12).
    //
    // TWO rules they enforced are NOT obvious and are recorded here so a
    // future query does not rediscover them the expensive way:
    //
    //   1. IST TIMEBASE. `ts` on these tables is IST-shifted while QuestDB's
    //      `now()` is UTC, so an hour window must compare against
    //      `dateadd('m', 330, now())`, never bare `now()` (the 2026-07-07
    //      lesson). A query that forgets this is off by 5h30m and returns a
    //      confident empty result.
    //   2. THE -1 SENTINEL. `close_to_data_ms` stores -1 for "not measured",
    //      so any aggregate over it needs `close_to_data_ms >= 0` — which
    //      both drops the sentinel AND satisfies `approx_percentile`'s
    //      non-negative-input requirement.
    //
    // Rule 1 still binds every remaining `today()`/window query on an
    // IST-shifted table; rule 2 has no live consumer, which is why it is
    // written out rather than pinned.

    /// The on/off action is gone (2026-12-24): the app refuses every feed
    /// switch, so the console neither offers one nor sends one.
    #[tokio::test]
    async fn test_the_console_offers_no_feed_switch() {
        for gone in ["feedToggle", "feed-toggle", "turn ON", "turn OFF"] {
            assert!(!CONSOLE_HTML.contains(gone), "{gone}");
        }
        let shell = MockShell::default();
        let body = json!({"action": "feed-toggle", "feed": "dhan", "enabled": false});
        assert_eq!(status_of(&post(&shell, body).await), 400);
        assert!(shell.captured_sync.lock().unwrap().is_empty());
        assert!(!DESTRUCTIVE.contains(&"feeds-view"));
    }

    #[test]
    fn test_app_post_commands_keep_the_token_off_the_command_line() {
        let joined = app_post_commands("trading/stop", r#"{"request_id":"a"}"#).join("\n");
        assert!(joined.contains("http://127.0.0.1:3001/api/trading/stop"));
        assert!(joined.contains(r#"{"request_id":"a"}"#));
        assert!(joined.contains("-X POST"));
        assert!(joined.contains("/api/bearer-token"));
        assert!(joined.contains("chmod 600"));
        assert!(joined.contains("-K \"$HDR\""));
        assert!(joined.contains("rm -f \"$HDR\""));
    }

    // ------------------------------------------- class FeedTogglePassthrough
    const DHAN_GUARD: &str = "refusing to disable the Dhan feed while live trading is active \
(orders/positions open) — Dhan can only be turned off in the no-orders \
data-pull phase, so the system is never blinded mid-trade";

    #[test]
    fn test_parse_feed_toggle_200_success() {
        let stdout = concat!(
            "FEED_TOGGLE_STATUS=200\n",
            "FEED_TOGGLE_BODY_BEGIN\n",
            "{\"dhan_enabled\": true, \"truedata_enabled\": true, ",
            "\"dhan_lane_running\": true, \"truedata_lane_running\": false}\n",
            "FEED_TOGGLE_BODY_END\n",
        );
        let out = parse_feed_toggle(stdout);
        assert_eq!(out["app_status"], 200);
        assert_eq!(out["error"], "");
        assert_eq!(out["app_response"]["truedata_enabled"], true);
    }

    #[test]
    fn test_parse_feed_toggle_409_dhan_guard_message_verbatim() {
        let stdout = format!(
            "FEED_TOGGLE_STATUS=409\nFEED_TOGGLE_BODY_BEGIN\n{}\nFEED_TOGGLE_BODY_END\n",
            json!({"error": DHAN_GUARD, "allowed": ["groww"]})
        );
        let out = parse_feed_toggle(&stdout);
        assert_eq!(out["app_status"], 409);
        // The app's 409 guard message must survive VERBATIM.
        assert_eq!(out["app_response"]["error"], DHAN_GUARD);
    }

    #[test]
    fn test_parse_feed_toggle_curl_000_is_unreachable_not_success() {
        let out = parse_feed_toggle(
            "FEED_TOGGLE_STATUS=000\nFEED_TOGGLE_BODY_BEGIN\nFEED_TOGGLE_BODY_END\n",
        );
        assert_eq!(out["app_status"], Value::Null);
        assert!(out["error"].as_str().unwrap().contains("unreachable"));
    }

    #[test]
    fn test_parse_feed_toggle_empty_stdout_is_box_unreachable() {
        let out = parse_feed_toggle("");
        assert_eq!(out["app_status"], Value::Null);
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .contains("SSM offline or instance stopped")
        );
    }

    /// A press the Lambda turns away says why and reaches no box; a stop goes
    /// out in market hours and is ok only on the app's own yes.
    #[tokio::test]
    async fn test_trading_control_says_why_it_was_not_sent_and_passes_the_apps_answer() {
        let shell = MockShell::default();
        let bad = json!({"action": "trading-control", "op": "pause", "request_id": "a",
                         "recipe": "my toy"});
        let resp = post(&shell, bad).await;
        assert_eq!(status_of(&resp), 200);
        let body = body_of(&resp);
        assert_eq!(body["ok"], false);
        let said = body["app_response"]["message"].as_str().unwrap();
        assert!(
            said.starts_with("Not sent: recipe must be 1 to 64"),
            "{said}"
        );
        assert!(shell.captured_sync.lock().unwrap().is_empty());

        for (status, ok) in [("200", true), ("503", false)] {
            let shell = MockShell {
                sync_output: format!(
                    "FEED_TOGGLE_STATUS={status}\nFEED_TOGGLE_BODY_BEGIN\n{}\nFEED_TOGGLE_BODY_END\n",
                    json!({"ok": ok, "message": "said by the app"})
                ),
                ..MockShell::default()
            };
            let stop = json!({"action": "trading-control", "op": "stop", "request_id": "a"});
            let body = body_of(&post(&shell, stop).await);
            assert_eq!(body["ok"], ok);
            assert_eq!(body["app_response"]["message"], "said by the app");
            let sent = shell.captured_sync.lock().unwrap().concat().join("\n");
            assert!(sent.contains("/api/trading/stop "), "{sent}");
        }
    }

    // ---------------------------------------------------- class DedupKeyShield
    // The dedup shield reads `ticks`'s REAL 5-column upsert key
    // (ts, security_id, segment, capture_seq, feed per DEDUP_KEY_TICKS in
    // crates/storage/src/tick_persistence.rs) — RE-POINTED 2026-09-17 from
    // rest_spot_1m's 4-column key, which it had carried since 2026-07-16.
    //
    // This is the SECOND time this shield has moved, and the direction
    // reversed: 2026-07-16 took it OFF `ticks` when the live feed was
    // retired; today's SOCKETS-ONLY narrowing takes it back.
    #[test]
    fn test_view_comment_names_the_five_real_key_columns() {
        // the legacy runtime scanned handler.py; the Rust twin lives in the commands
        // module's doc comment (the %3D rationale block).
        let src = include_str!("operator_control_commands.rs");
        assert!(src.contains("(ts, security_id, segment, capture_seq, feed)"));
        assert!(src.contains("DEDUP_KEY_TICKS"));
    }

    #[test]
    fn test_html_distinguishes_ok_disabled_drift_unreachable() {
        // 5 = OK (green): RE-POINTED 2026-09-17 with the shield itself. The
        // comment here read "not the stale 5" — `ticks` is the live table
        // again, so 5 is the correct expectation and 4 is now the stale one.
        assert!(CONSOLE_HTML.contains("dkN===5"));
        assert!(!CONSOLE_HTML.contains("dkN===4"));
        // 0 = DEDUP disabled entirely (RED).
        assert!(CONSOLE_HTML.contains("DEDUP disabled!"));
        assert!(CONSOLE_HTML.contains("'bad'"));
        // other = schema drift (amber).
        assert!(CONSOLE_HTML.contains("schema drift (expected 5)"));
        // fetch failure = "unreachable" (amber), never a fake 0/OLD.
        assert!(CONSOLE_HTML.contains("'unreachable'"));
    }

    // ----------------------------------------------------- class FeedsCardHtml
    #[test]
    fn test_html_has_feeds_card_and_actions() {
        assert!(CONSOLE_HTML.contains("loadFeeds()"));
        assert!(CONSOLE_HTML.contains("feeds-view"));
        assert!(CONSOLE_HTML.contains(r#"id="feeds""#));
        assert!(CONSOLE_HTML.contains(r#"id="feedsplit""#));
    }

    #[test]
    fn test_feeds_card_iterates_feed_list_no_hardcoded_names() {
        // Future-feeds property: the card renders whatever the app reports —
        // it iterates health.feeds / derives names from *_enabled keys, and
        // must NOT hardcode row('dhan')/row('groww') calls.
        assert!(CONSOLE_HTML.contains("j.health.feeds.map"));
        assert!(CONSOLE_HTML.contains("_enabled'"));
        assert!(!CONSOLE_HTML.contains("row('dhan'"));
        assert!(!CONSOLE_HTML.contains("row('groww'"));
    }

    // ---- `test_failed_bucket_excludes_never_attempted_minutes` is RETIRED
    // ---- 2026-09-17 ----
    //
    // It pinned the REST-pull line's "failed" fold: `skipped` and
    // `boundary_skipped` audit rows are minutes the leg never ATTEMPTED
    // (trading-day gate, missed boundaries), so folding them into "failed"
    // inflated the count — while `no_token` IS a real failure and stayed
    // counted. Its subject is gone with `rest_fetch_audit`.
    //
    // THE DURABLE RULE, recorded because it is not obvious and cost a review
    // round to find: a NOT-ATTEMPTED outcome and a FAILED outcome are
    // different facts, and an error bucket that silently absorbs the former
    // reports a healthy gated leg as broken. Any future per-outcome rollup on
    // this console owes the same distinction.
    #[test]
    fn test_errors_render_verbatim_through_esc() {
        assert!(CONSOLE_HTML.contains("esc(j.feeds_error"));
    }

    #[test]
    fn test_feeds_card_carries_no_writerless_pull_line() {
        // ↺ REPLACES `test_feeds_card_shows_rest_pull_line_not_tick_counters`
        // (2026-09-17). It REQUIRED the per-feed REST-pull line
        // (ok/failed/rate-limited + last-hour p50/p99), sourced from
        // `rest_fetch_audit` — removed with the per-minute legs
        // (`no-rest-except-live-feed-2026-06-27.md` §12.12).
        //
        // Nothing replaces the line: there is no per-minute fetch left to
        // count, and an always-empty "pulls today: 0 ok" would read as a
        // failure rather than as an absence.
        for gone in [
            "j.rest_audit",
            "j.rest_lat_hour",
            "pulls today:",
            "after minute close",
            "no official-candle pulls recorded today",
        ] {
            assert!(!CONSOLE_HTML.contains(gone), "retired pull-line: {gone}");
        }
        // The ORIGINAL half of this test is UNCHANGED and still binds: the
        // frozen live-feed registry counters must never come back either.
        assert!(!CONSOLE_HTML.contains("ticks_total"));
        assert!(!CONSOLE_HTML.contains("subscribed_total"));
        assert!(!CONSOLE_HTML.contains("' · ticks '"));
        assert!(!CONSOLE_HTML.contains("' · subscribed '"));
    }

    // ---------------------------------------------------- class LatencyCardHtml
    // REST-era latency card (2026-07-16): per-(broker, pull type) prompt-pull
    // percentiles from today's fetch log + the kept box-wide shields.
    fn load_latency_js() -> &'static str {
        between(
            CONSOLE_HTML,
            "async function loadLatency()",
            "async function act(",
        )
    }

    #[test]
    fn test_html_latency_card_is_socket_only() {
        // ↺ REPLACES `test_html_has_rest_latency_table` (2026-09-17). That
        // test pinned the per-(broker, pull type) REST table, whose
        // `rest_fetch_audit` source went with the per-minute legs
        // (`no-rest-except-live-feed-2026-06-27.md` §12.12, dated correction).
        //
        // It is REPLACED rather than deleted because the card must not end up
        // with NO latency table at all: the per-socket live delivery lag is
        // now the tab's only measurement, and this is what pins it there.
        assert!(CONSOLE_HTML.contains(r#"id="latws""#));
        assert!(CONSOLE_HTML.contains("p50 exchange→here"));
        assert!(CONSOLE_HTML.contains("p99 exchange→here"));
        assert!(CONSOLE_HTML.contains("instruments on wire"));
        // The retired REST table must not come back without its source.
        assert!(!CONSOLE_HTML.contains(r#"id="latrest""#));
        assert!(!CONSOLE_HTML.contains("ok pulls today"));
        assert!(!CONSOLE_HTML.contains("p50 after close"));
    }

    #[test]
    fn test_latency_card_iterates_rows_no_hardcoded_names() {
        // RE-POINTED 2026-09-17 from `j.rest_latency` to `j.ws_latency`. The
        // RATCHET is unchanged and is the reason this was re-pointed rather
        // than retired: the table renders whatever the server sends (socket
        // index + endpoint discovered at measure time), so a new socket, pool
        // or broker gets its row with ZERO portal changes. No feed, leg or
        // endpoint name may be hardcoded in the portal JS.
        let js = load_latency_js();
        assert!(js.contains("j.ws_latency"));
        assert!(!js.contains("j.rest_latency"));
        let lower = js.to_lowercase();
        assert!(!lower.contains("dhan"));
        assert!(!lower.contains("groww"));
        assert!(!js.contains("spot_1m"));
        assert!(!js.contains("chain_1m"));
    }

    #[test]
    fn test_empty_table_is_honest_not_fake_zero() {
        // NARROWED 2026-09-17: the REST "no successful pulls recorded today"
        // string went with its table. The RULE is unchanged and is now pinned
        // on the surface that still has a producer — an empty socket table
        // must say so in words, never render as a comforting zero.
        // Both surviving empty-state strings, on the two tables that still
        // have producers: the socket table says an empty result is NOT a
        // zero-latency reading, and the card caption says an empty table must
        // never be read as "fast".
        assert!(CONSOLE_HTML.contains("This is NOT a zero-latency reading."));
        assert!(CONSOLE_HTML.contains(r#"never read that as "fast""#));
        assert!(!CONSOLE_HTML.contains("no successful pulls recorded today"));
    }

    #[test]
    fn test_box_wide_cards_labeled_honestly() {
        // QuestDB RTT / clock skew carry NO feed label — the card must say
        // "box-wide"; the dormant order-placement shield is KEPT and reads
        // "—" until live trading returns.
        assert!(CONSOLE_HTML.contains("box-wide (shared by all pulls)"));
        assert!(CONSOLE_HTML.contains("QuestDB round-trip (box-wide)"));
        assert!(CONSOLE_HTML.contains("Clock skew (box-wide)"));
        assert!(CONSOLE_HTML.contains("'Order placement'"));
        assert!(CONSOLE_HTML.contains("dormant"));
    }

    // ------------------------------------ class DataDestructiveMarketHoursLock
    // Audit fix #2 (operator incident 2026-07-02 15:05 IST): the
    // data-destructive actions have NO force escape during market hours. A
    // mid-market forced wipe-ALL + docker-reset deleted ~4.5M rows and 77s of
    // live feed — upstream data in that window is unrecoverable.
    fn market_open_locked_shell() -> MockShell {
        MockShell {
            market_hours: true,
            forbid_ssm: Some("SSM must not be called for a market-hours-locked action"),
            ..MockShell::default()
        }
    }

    #[tokio::test]
    async fn test_all_data_destructive_actions_locked_in_window_even_with_force() {
        // force=true + the CORRECT confirm word — the exact call that wiped
        // the box on 2026-07-02 — must be 409'd for every destructive action.
        let confirms = [
            ("wipe-questdb", "WIPE"),
            ("docker-reset", "NUKE-DOCKER"),
            ("docker-nuke-bare", "ERASE"),
        ];
        let confirm_actions: std::collections::HashSet<&str> =
            confirms.iter().map(|(a, _)| *a).collect();
        let data_destructive: std::collections::HashSet<&str> =
            DATA_DESTRUCTIVE.iter().copied().collect();
        assert_eq!(confirm_actions, data_destructive);
        let shell = market_open_locked_shell();
        for (action, word) in confirms {
            let resp = post(
                &shell,
                json!({"action": action, "force": true, "confirm": word}),
            )
            .await;
            assert_eq!(status_of(&resp), 409, "{action}");
            let body = body_of(&resp);
            assert_eq!(body["market_hours_locked"], true, "{action}");
            let err = body["error"].as_str().unwrap();
            assert!(err.contains("locked 09:00-15:52 IST"));
            assert!(err.contains("never be re-fetched"));
            assert!(err.contains("Run after 15:52"));
        }
    }

    /// Quote 69 row 10: Stop leaves the note the helpers obey, Start clears
    /// it, and nothing else touches it.
    #[tokio::test]
    async fn test_owner_buttons_store_and_clear_the_stop_note() {
        // Monday 2026-12-28, 10:30 IST, and the refused cases.
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 5, 0, 0).unwrap();
        for (action, ec2_ok, note_ok, status, stays_off, notes) in [
            ("stop", true, true, 200, json!(true), vec!["2026-12-28"]),
            // The stop still happens, and the page says it may not last: it
            // shows a green tick for every 200 (2026-12-25).
            ("stop", true, false, 500, json!(false), vec![]),
            // AWS refused the stop: the box is up, so no note.
            ("stop", false, true, 500, Value::Null, vec![]),
            ("start", true, true, 200, Value::Null, vec!["started"]),
            ("start", true, false, 200, Value::Null, vec![]),
            // A refused start stays wanted.
            ("start", false, true, 500, Value::Null, vec!["started"]),
            ("reboot", true, true, 200, Value::Null, vec![]),
            ("stop-app", true, true, 200, Value::Null, vec![]),
        ] {
            let shell = MockShell {
                now: now.timestamp(),
                ec2_ok,
                owner_note_ok: note_ok,
                ..MockShell::default()
            };
            let reply = post(&shell, json!({"action": action})).await;
            let row = (action, ec2_ok, note_ok);
            assert_eq!(status_of(&reply), status, "{row:?}");
            let body = body_of(&reply);
            assert_eq!(body["stays_off"], stays_off, "{row:?}");
            let warned = body["error"]
                .as_str()
                .is_some_and(|error| error.contains("If it starts again by itself, press Stop"));
            assert_eq!(warned, stays_off == json!(false), "{row:?}");
            assert_eq!(*shell.owner_notes.lock().unwrap(), notes, "{row:?}");
        }
        // Refused by the capture window: nothing was stopped, so no note.
        let shell = market_open_locked_shell();
        let reply = post(&shell, json!({"action": "stop"})).await;
        assert_eq!(status_of(&reply), 409);
        assert!(shell.owner_notes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_lifecycle_actions_keep_force_override_in_window() {
        // Emergencies stay possible: stop/reboot/restart-app/stop-app with
        // force=true must pass BOTH market-hours gates (they then reach the
        // EC2/SSM shell layer, which the mock accepts — reaching it proves
        // not-blocked).
        let shell = MockShell {
            market_hours: true,
            ssm_result: Ok("cmd-lifecycle".to_string()),
            ..MockShell::default()
        };
        for action in ["stop", "reboot", "restart-app", "stop-app"] {
            let resp = post(&shell, json!({"action": action, "force": true})).await;
            assert_eq!(status_of(&resp), 200, "{action}");
        }
    }

    #[tokio::test]
    async fn test_lifecycle_actions_without_force_still_soft_blocked_in_window() {
        // The pre-existing soft gate is unchanged: no force → 409 with the
        // force hint (NOT the hard-lock body).
        let shell = market_open_locked_shell();
        let resp = post(&shell, json!({"action": "stop", "force": false})).await;
        assert_eq!(status_of(&resp), 409);
        let body = body_of(&resp);
        assert!(body.get("market_hours_locked").is_none());
        assert!(body["error"].as_str().unwrap().contains(r#""force": true"#));
    }

    #[test]
    fn test_data_destructive_is_strict_subset_of_destructive() {
        let data: std::collections::HashSet<&str> = DATA_DESTRUCTIVE.iter().copied().collect();
        let all: std::collections::HashSet<&str> = DESTRUCTIVE.iter().copied().collect();
        assert!(data.is_subset(&all) && data.len() < all.len());
        for lifecycle in ["stop", "reboot", "restart-app", "stop-app"] {
            assert!(!DATA_DESTRUCTIVE.contains(&lifecycle));
        }
    }

    #[tokio::test]
    async fn test_out_of_window_forced_wipe_still_dispatches() {
        // After 15:30 IST the operator's forced+confirmed wipe works as before.
        let shell = MockShell {
            market_hours: false,
            ssm_result: Ok("cmd-off-hours".to_string()),
            ..MockShell::default()
        };
        let resp = post(
            &shell,
            json!({"action": "wipe-questdb", "force": true, "confirm": "WIPE"}),
        )
        .await;
        assert_eq!(status_of(&resp), 200);
        assert_eq!(body_of(&resp)["command_id"], "cmd-off-hours");
        assert!(shell.captured_joined().contains("WIPE-COMPLETE"));
    }

    /// Audit PR20 (2026-09-27) + Wave-19A (2026-12-08): the data-destructive
    /// lock is its own window, 09:00 ≤ t < 15:52 IST, on every day — wider
    /// than market hours at both ends and not skipped at the weekend.
    #[test]
    fn test_is_data_destructive_locked_boundaries() {
        // 2026-06-01 is a Monday, 2026-06-06 a Saturday; IST = UTC + 05:30.
        let cases = [
            ((1, 3, 29, 59), false), // Mon 08:59:59 IST
            ((1, 3, 30, 0), true),   // Mon 09:00:00 IST — locked (market opens 09:15)
            ((1, 3, 44, 59), true),  // Mon 09:14:59 IST — locked, market_hours is not
            ((1, 10, 15, 0), true),  // Mon 15:45:00 IST — locked, market_hours is not
            ((1, 10, 21, 59), true), // Mon 15:51:59 IST
            ((1, 10, 22, 0), false), // Mon 15:52:00 IST — open
            ((6, 5, 30, 0), true),   // Sat 11:00 IST — weekends are locked too
            ((6, 12, 0, 0), false),  // Sat 17:30 IST
        ];
        for ((d, h, m, sec), locked) in cases {
            let utc = Utc.with_ymd_and_hms(2026, 6, d, h, m, sec).unwrap();
            assert_eq!(is_data_destructive_locked(utc), locked, "{utc}");
        }
        assert_eq!(DATA_DESTRUCTIVE_LOCK_OPEN_SECS, 32_400);
        assert_eq!(DATA_DESTRUCTIVE_LOCK_CLOSE_SECS, 57_120);
    }

    /// The two constants are the rule's window, read from the rule file
    /// itself so a later edit to either side fails here.
    #[test]
    fn test_data_destructive_lock_window_matches_the_rule_file() {
        let rule = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
        ))
        .expect("the daily-universe rule file is the authority for this window");
        assert!(
            rule.contains("Runs the nuke inside 09:00–15:52 IST."),
            "the rule's nuke window moved; move DATA_DESTRUCTIVE_LOCK_*_SECS with it"
        );
        let hhmm = |secs: u32| format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60);
        assert_eq!(hhmm(DATA_DESTRUCTIVE_LOCK_OPEN_SECS), "09:00");
        assert_eq!(hhmm(DATA_DESTRUCTIVE_LOCK_CLOSE_SECS), "15:52");
        assert!(DATA_DESTRUCTIVE_LOCK_MSG.contains("09:00-15:52"));
    }

    /// 09:05 and 15:47: market_hours is false, the lock is on. Every
    /// data-destructive action is refused even with force; a lifecycle action
    /// is refused too, but force still lets it through.
    #[tokio::test]
    async fn test_data_destructive_lock_holds_outside_market_hours_edges() {
        let shell = MockShell {
            market_hours: false,
            destructive_locked: Some(true),
            forbid_ssm: Some("SSM must not be called inside the data-destructive lock"),
            ..MockShell::default()
        };
        for (action, word) in [
            ("wipe-questdb", "WIPE"),
            ("docker-reset", "NUKE-DOCKER"),
            ("docker-nuke-bare", "ERASE"),
        ] {
            let resp = post(
                &shell,
                json!({"action": action, "force": true, "confirm": word}),
            )
            .await;
            assert_eq!(status_of(&resp), 409, "{action}");
            assert_eq!(body_of(&resp)["market_hours_locked"], true, "{action}");
        }
        let lifecycle = MockShell {
            market_hours: false,
            destructive_locked: Some(true),
            ..MockShell::default()
        };
        for action in [
            "stop",
            "reboot",
            "restart-app",
            "stop-app",
            "restart-questdb",
        ] {
            let resp = post(&lifecycle, json!({"action": action})).await;
            assert_eq!(status_of(&resp), 409, "{action}");
            let err = body_of(&resp)["error"].as_str().unwrap().to_string();
            assert!(err.contains("08:55-15:52 IST Mon-Fri"), "{action}: {err}");
            let resp = post(&lifecycle, json!({"action": action, "force": true})).await;
            assert_eq!(status_of(&resp), 200, "{action} with force");
        }
    }

    /// The soft gate's window: 08:55 ≤ t < 15:52 IST, Mon-Fri, as in
    /// `aws-control.yml`. It opens early enough that a command sent just
    /// before it is dropped or picked up well before 09:00.
    #[test]
    fn test_is_capture_window_boundaries() {
        // 2026-06-01 is a Monday, 2026-06-05 a Friday, 2026-06-06 a Saturday.
        let cases = [
            ((1, 3, 24, 59), false), // Mon 08:54:59 IST
            ((1, 3, 25, 0), true),   // Mon 08:55:00 IST
            ((1, 3, 29, 59), true),  // Mon 08:59:59 IST
            ((1, 3, 30, 0), true),   // Mon 09:00:00 IST
            ((5, 10, 15, 0), true),  // Fri 15:45:00 IST
            ((5, 10, 21, 59), true), // Fri 15:51:59 IST
            ((5, 10, 22, 0), false), // Fri 15:52:00 IST
            ((6, 5, 30, 0), false),  // Sat 11:00 IST
        ];
        for ((d, h, m, sec), blocked) in cases {
            let utc = Utc.with_ymd_and_hms(2026, 6, d, h, m, sec).unwrap();
            assert_eq!(is_capture_window(utc), blocked, "{utc}");
        }
        // Two minutes to deliver a command, and time left to start the app.
        let lead = DATA_DESTRUCTIVE_LOCK_OPEN_SECS - CAPTURE_WINDOW_OPEN_SECS;
        assert!(i64::from(lead) >= 2 * i64::from(SSM_DELIVERY_TIMEOUT_SECS));
    }

    /// A box read that failed or timed out is "unknown", never "down"; a box
    /// that answered keeps its own state, and a stopped box is not "unknown".
    #[tokio::test]
    async fn test_view_reports_an_unread_box_as_unknown() {
        for (state, output, app) in [
            ("running", "", "unknown"),
            ("running", "APP=\n", "unknown"),
            ("running", "APP=active\n", "active"),
            ("running", "APP=inactive\n", "inactive"),
            ("stopped", "", ""),
        ] {
            let shell = MockShell {
                instance_state: Ok(state.to_string()),
                sync_output: output.to_string(),
                ..MockShell::default()
            };
            let resp = post(&shell, json!({"action": "view"})).await;
            assert_eq!(status_of(&resp), 200);
            assert_eq!(body_of(&resp)["app"], app, "{state} {output:?}");
        }
        // The page paints "unknown" amber and calls the box neither Offline nor
        // Connected: the live label reads "unknown" with its dot off.
        assert!(CONSOLE_HTML.contains("cls={active:'ok',unknown:'warn'}[j.app]||'bad'"));
        assert!(CONSOLE_HTML.contains("setLive(cls==='ok',cls==='warn'&&j.app)"));
        assert!(CONSOLE_HTML.contains("textContent=t||(on?'Connected':'Offline')"));
    }

    /// The stop and restart captions name the window the server enforces.
    #[test]
    fn test_stop_captions_name_the_enforced_window() {
        assert_eq!(
            CONSOLE_HTML.matches("blocked 8:55 AM–3:52 PM IST").count(),
            2
        );
        assert!(!CONSOLE_HTML.contains("blocked 9:00 AM"));
        assert!(!CONSOLE_HTML.contains("9:15 AM–3:45 PM"));
    }

    #[tokio::test]
    async fn test_view_reports_the_data_destructive_lock() {
        let shell = MockShell {
            market_hours: false,
            destructive_locked: Some(true),
            ..MockShell::default()
        };
        let resp = post(&shell, json!({"action": "view"})).await;
        assert_eq!(status_of(&resp), 200);
        assert_eq!(body_of(&resp)["data_destructive_locked"], true);
        assert_eq!(body_of(&resp)["market_hours"], false);
    }

    #[test]
    fn test_boundary_minutes_pin_exact_semantics() {
        // Pinned lock window semantics: 09:15:00 ≤ t < 15:45:00 IST Mon-Fri.
        // 2026-08-07: upper bound moved 15:30 -> 15:40 with the NSE Closing
        // Auction change of 2026-08-03.
        // 2026-12-08: upper bound moved 15:40 -> 15:45 with SEBI CAS 2.0
        // (effective 2026-12-07).
        // 2026-06-01 is a Monday; IST = UTC + 05:30.
        let cases = [
            ((3, 44, 59), false), // 09:14:59 IST — open
            ((3, 45, 0), true),   // 09:15:00 IST — locked
            ((9, 59, 59), true),  // 15:29:59 IST — locked
            ((10, 0, 0), true),   // 15:30:00 IST — STILL locked
            ((10, 10, 0), true),  // 15:40:00 IST — STILL locked (was open)
            ((10, 14, 59), true), // 15:44:59 IST — locked
            ((10, 15, 0), false), // 15:45:00 IST — open
        ];
        for ((h, m, s), locked) in cases {
            let utc = Utc.with_ymd_and_hms(2026, 6, 1, h, m, s).unwrap();
            assert_eq!(is_market_hours(utc), locked, "{utc}");
        }
    }

    #[test]
    fn test_danger_zone_shows_lock_label_when_market_open() {
        // The label exists, starts hidden, and names the lock honestly.
        assert!(CONSOLE_HTML.contains(r#"id="dangerlock""#));
        assert!(CONSOLE_HTML.contains("Locked 9:00 AM–3:52 PM IST, every day"));
        assert!(CONSOLE_HTML.contains("even with force"));
        // loadOverview un-hides it from the server's own lock flag (the
        // same predicate the 409 gate reads), falling back to market_hours.
        assert!(CONSOLE_HTML.contains(
            "dl.hidden=!(j.data_destructive_locked===undefined?j.market_hours:j.data_destructive_locked)"
        ));
        // No caption may name a close the server does not enforce.
        assert!(!CONSOLE_HTML.contains("3:30 PM"));
        assert!(!CONSOLE_HTML.contains("Locked until 3:40 PM"));
    }

    /// The danger zone offered three wipes the server refuses at any hour. The
    /// notice stands exactly while the switch in this file is off.
    #[test]
    fn test_danger_zone_says_the_wipes_are_switched_off() {
        let danger = between(
            CONSOLE_HTML,
            r#"<details class="fold" id="danger">"#,
            "</details>",
        );
        assert_eq!(
            danger.contains(r#"id="dangeroff""#),
            !CONSOLE_DATA_WIPES_AUTHORIZED
        );
        assert!(!danger.contains(r#"id="dangeroff" hidden"#));
    }

    /// `call()` shows the server's reason and returns null; the page has one
    /// toast element, so a second toast for null replaced that reason with
    /// "is the box running?".
    #[test]
    fn test_regression_refused_danger_zone_click_keeps_the_server_reason() {
        for name in ["wipe", "docker-reset", "bare-nuke"] {
            assert!(
                CONSOLE_HTML.contains(&format!(
                    "if(j) toast(j.error||'{name} failed — is the box running?')"
                )),
                "{name}"
            );
        }
        assert_eq!(
            CONSOLE_HTML.matches("failed — is the box running?").count(),
            3
        );
        assert!(!CONSOLE_HTML.contains("toast((j&&j.error)||"));
    }

    /// The alarm count and the feeds card were read once per page load while
    /// "updated" kept moving, so "all clear" could be hours old.
    #[test]
    fn test_regression_overview_alarms_and_feeds_are_read_again_every_minute() {
        let overview = between(
            CONSOLE_HTML,
            "async function loadOverview()",
            "let instState='', dbGb",
        );
        assert!(overview.contains("if(due('feeds')) loadFeeds(1);"));
        assert!(overview.contains("if(due('alarms')) loadAws($('alarms').dataset.loaded);"));
        assert!(CONSOLE_HTML.contains("due=id=>!(performance.now()-$(id).dataset.loaded<6e4)"));
        // Each card stamps the start of every read and prints when it was read.
        for (start, end, card) in [
            ("async function loadFeeds(quiet)", "let tradeSeq=0", "feeds"),
            ("async function loadAws(quick)", "function fmtNs(", "alarms"),
        ] {
            let js = between(CONSOLE_HTML, start, end);
            assert!(
                js.contains(&format!("$('{card}').dataset.loaded=performance.now()")),
                "{card}"
            );
            assert!(js.contains("read at '+clock()"), "{card}");
        }
    }

    /// The once-a-minute re-read must not walk every database file on a box
    /// that is capturing; a full read still measures the size.
    #[tokio::test]
    async fn test_regression_quick_aws_status_skips_the_database_size_walk() {
        for (body, walks) in [
            (json!({"action": "aws_status"}), true),
            (json!({"action": "aws_status", "quick": false}), true),
            (json!({"action": "aws_status", "quick": "yes"}), true),
            (json!({"action": "aws_status", "quick": true}), false),
        ] {
            let shell = MockShell::default();
            let reply = post(&shell, body.clone()).await;
            assert_eq!(status_of(&reply), 200, "{body}");
            let sent = shell.captured_sync.lock().unwrap().concat().join("\n");
            assert!(sent.contains("DISK_PCT="), "{body}: {sent}");
            assert_eq!(sent.contains("DB_SIZE="), walks, "{body}: {sent}");
        }
        // The size tile keeps the last full reading instead of going blank.
        assert!(CONSOLE_HTML.contains("db=dbGb=quick?dbGb:size(j.db_size_gb);"));
    }

    /// "5 of 16 sockets" on a healthy day counted pools that are switched off.
    /// A pool with any socket in use keeps ALL its slots in the total, so a
    /// main-feed socket that never came up still shows as missing.
    #[test]
    fn test_regression_latency_headline_counts_only_pools_in_use() {
        let js = load_latency_js();
        assert!(js.contains("pools=ws.filter(r=>got(r)||r.instruments>0).map(r=>r.endpoint)"));
        assert!(js.contains("used=ws.filter(r=>pools.includes(r.endpoint)).length||ws.length"));
        assert!(js.contains("live+' of '+used+' sockets in use"));
        assert!(!js.contains("live+' of '+ws.length"));
    }

    // ----------------------------------- class LegacyLiveFeedPanelsRemoved
    // 2026-07-16 REST-only cleanup ratchet: the live-feed-era helpers and
    // panels must not resurrect — their producers were deleted with the live
    // feeds (Dhan WS 2026-07-13 PR-C2/C3, Groww WS 2026-07-15).
    const SELF_SRC: &str = include_str!("operator_control.rs");
    const COMMANDS_SRC: &str = include_str!("operator_control_commands.rs");
    const ACTIONS_SRC: &str = include_str!("operator_control_action_commands.rs");

    /// Everything above the test module — the scan surface for banned
    /// identifiers, mirroring the legacy runtime's `hasattr(handler, …)` + source scan
    /// (this test module itself legitimately carries the needles).
    fn production_region(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    /// Strip `//` line comments (doc comments included), string-aware for
    /// `://` URL scheme separators — the house source-scan convention.
    fn strip_line_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        for line in src.lines() {
            let bytes = line.as_bytes();
            let mut cut = line.len();
            let mut i = 0;
            while i + 1 < bytes.len() {
                if bytes[i] == b'/' && bytes[i + 1] == b'/' && (i == 0 || bytes[i - 1] != b':') {
                    cut = i;
                    break;
                }
                i += 1;
            }
            out.push_str(&line[..cut]);
            out.push('\n');
        }
        out
    }

    #[test]
    fn test_backend_helpers_gone() {
        // the legacy runtime asserted the module lacks the retired attributes; the Rust
        // twin scans the production regions of all three port modules.
        let prod = format!(
            "{}\n{}\n{}",
            production_region(SELF_SRC),
            production_region(COMMANDS_SRC),
            production_region(ACTIONS_SRC)
        );
        for name in [
            "classify_tick_conservation",
            "parse_conserve_rows",
            "CONSERVATION_ENVELOPE",
            "parse_cross_verify",
            "CROSS_VERIFY_COMMANDS",
            "GROWW_WIPE_PY",
            "wipe_groww_commands",
            "FEED_LIVE_HOSTS",
            "_pctl_",
            "percentile_winners",
            "tv_tick_processing_duration_ns",
            "tv_wire_to_done_duration_ns",
        ] {
            assert!(!prod.contains(name), "{name}");
        }
    }

    #[test]
    fn test_retired_ws_probe_hosts_absent_from_code() {
        // Review fix L1 (2026-07-16): the retired WS probe hosts legitimately
        // appear in dated retirement COMMENTS, so scan the source with
        // comments stripped (string-aware — `://` inside literals survives)
        // and assert the hosts appear NOWHERE in code (strings, URLs,
        // commands).
        let raw = format!(
            "{}\n{}\n{}",
            production_region(SELF_SRC),
            production_region(COMMANDS_SRC),
            production_region(ACTIONS_SRC)
        );
        let code_only = strip_line_comments(&raw);
        for host in ["api-feed.dhan.co", "socket-api.groww.in"] {
            assert!(!code_only.contains(host), "{host}");
            // Sanity: the scan is non-vacuous — the host IS still present in
            // the raw source (inside the dated retirement comments).
            assert!(raw.contains(host), "{host}");
        }
    }

    #[test]
    fn test_html_panels_gone() {
        for dead in [
            "drawSpark",
            r#"id="spark""#,
            r#"id="p_tps""#,
            "peak ticks/sec",
            "loadCrossVerify",
            r#"id="cvshields""#,
            "wipeGroww",
            r#"value="groww""#,
            r#"id="latfeeds""#,
            r#"id="latpctl""#,
            "Tick conservation",
            "Sub-second fix",
            "Peak ticks / second",
            "ticks captured today",
            "GROWW-WIPE-COMPLETE",
        ] {
            assert!(!CONSOLE_HTML.contains(dead), "{dead}");
        }
    }

    #[test]
    fn test_view_sql_targets_no_dead_tables() {
        // ⚠ INVERTED 2026-09-17 for `ticks`, and that is the whole point of
        // this note. This test was written when the live feed was retired and
        // `ticks` was the DEAD table — it banned `FROM%20ticks` and
        // `TICKS_TODAY` by name. The 2026-08-11 revival made `ticks` the live
        // lane's primary table, and the SOCKETS-ONLY narrowing made the REST
        // tables the dead ones, so a guard left as written would now be
        // asserting the exact reverse of the truth: it would fail the build
        // for querying the one table that is guaranteed to have a writer.
        //
        // The RULE is unchanged and is what survives: the view must query
        // nothing that has no writer. Only the membership of "dead" moved.
        let joined = VIEW_COMMANDS.join("\n");
        for dead in [
            "candles_1m",
            "tick_conservation_audit",
            "ws_event_audit",
            "CONSERVE",
            "WS_DISC",
            // Retired with the per-minute REST legs (§12.12). RETAINED tables,
            // so these return a permanent zero rather than erroring — the
            // shape this guard exists to keep off the operator's console.
            "rest_spot_1m",
            "rest_option_chain_1m",
            "rest_option_contract_1m",
            "rest_fetch_audit",
        ] {
            assert!(!joined.contains(dead), "{dead}");
        }
    }

    // --------------------------------------------- class RedesignThreeTabs
    // 2026-07-02 portal redesign — Overview / Data / Admin, collapsed danger
    // zone, Logs + GitHub tabs removed. UI reorganization ONLY: every action
    // semantic, guard, and confirm token is unchanged; these tests pin the
    // new structure.
    #[test]
    fn test_logs_and_github_tabs_absent() {
        assert!(!CONSOLE_HTML.contains(r#"data-t="logs""#));
        assert!(!CONSOLE_HTML.contains(r#"data-t="github""#));
        // ...and their now-unused JS is gone too.
        for dead in [
            "loadLogs",
            "loadGithub",
            "ghMerge",
            "ghDeploy",
            "ciBadge",
            "runSql",
        ] {
            assert!(!CONSOLE_HTML.contains(dead), "{dead}");
        }
    }

    #[tokio::test]
    async fn test_logs_route_kept_for_mcp_server() {
        // The tickvault-logs MCP server POSTs {"action":"logs"} to this portal
        // (the retired reference implementation, formerly under scripts/mcp-servers/) — the API route must
        // survive the tab removal.
        let shell = MockShell {
            sync_output: "ERR_BEGIN\nERR_END\nAPP_BEGIN\nAPP_END\n".to_string(),
            ..MockShell::default()
        };
        let resp = post(&shell, json!({"action": "logs"})).await;
        assert_eq!(status_of(&resp), 200);
        assert!(body_of(&resp).get("raw").is_some());
    }

    #[tokio::test]
    async fn test_gh_actions_are_removed_from_backend() {
        // No caller existed outside the deleted GitHub tab → the routes are
        // fully dead and now 400 as unknown actions.
        let shell = MockShell::default();
        for action in ["gh_prs", "gh_merge", "gh_deploy"] {
            let resp = post(&shell, json!({"action": action})).await;
            assert_eq!(status_of(&resp), 400, "{action}");
            assert!(
                body_of(&resp)["error"]
                    .as_str()
                    .unwrap()
                    .contains("unknown action")
            );
        }
    }

    #[test]
    fn test_danger_zone_collapsed_by_default() {
        // The three destructive wipes live inside a <details> WITHOUT the open
        // attribute — collapsed until the operator deliberately taps it.
        // (The groww-only wipe left with the Groww live feed, 2026-07-16.)
        assert!(CONSOLE_HTML.contains(r#"<details class="fold" id="danger">"#));
        let danger = between(
            CONSOLE_HTML,
            r#"<details class="fold" id="danger">"#,
            "</details>",
        );
        for needle in [
            r#"value="wipe""#,
            r#"value="nuke""#,
            r#"value="erase""#,
            "dangerExecute()",
        ] {
            assert!(danger.contains(needle), "{needle}");
        }
        assert!(!danger.contains(r#"value="groww""#));
        // No <details ... open> anywhere (both folds start collapsed).
        assert!(!CONSOLE_HTML.contains("<details open"));
        assert!(!CONSOLE_HTML.contains(r#"id="danger" open"#));
    }

    #[test]
    fn test_fold_has_visible_disclosure_affordance() {
        // The operator TWICE read the folded danger zone as "the wipes were
        // DELETED" because the fold had no visual cue. Pin: every .fold
        // summary shows a ▸ chevron that flips to ▾ when open (CSS ::after).
        assert!(CONSOLE_HTML.contains("details.fold>summary::after{ content:' ▸'"));
        assert!(CONSOLE_HTML.contains("details.fold[open]>summary::after{ content:' ▾'"));
    }

    #[test]
    fn test_danger_summary_names_its_contents() {
        let summary = between(
            CONSOLE_HTML,
            r#"<details class="fold" id="danger">"#,
            "</summary>",
        );
        assert!(summary.contains("(contains: Wipe ALL · Docker reset · Bare nuke)"));
    }

    #[test]
    fn test_severity_picker_maps_each_choice_to_action_and_token() {
        // One dispatch map, radio value → the UNCHANGED per-action function.
        assert!(CONSOLE_HTML.contains("{wipe:wipeData, nuke:dockerReset, erase:bareNuke}"));
        // Each function still demands its OWN typed confirm token — the picker
        // introduces no token-bypass path.
        assert!(CONSOLE_HTML.contains("Type WIPE to confirm:')!=='WIPE'"));
        assert!(CONSOLE_HTML.contains("Type NUKE-DOCKER to confirm:')!=='NUKE-DOCKER'"));
        assert!(CONSOLE_HTML.contains("Type ERASE to confirm:')!=='ERASE'"));
        // No selection → no dispatch.
        assert!(CONSOLE_HTML.contains("Pick a danger-zone action first"));
    }

    #[test]
    fn test_context_aware_instance_button() {
        // ONE instance button: ▶ Start when stopped, ■ Stop when running —
        // label + action derived from the live instance_state.
        assert!(CONSOLE_HTML.contains(r#"id="instbtn""#));
        assert!(CONSOLE_HTML.contains("■ Stop instance"));
        assert!(CONSOLE_HTML.contains("▶ Start instance"));
        assert!(CONSOLE_HTML.contains("instState==='running'?'stop':'start'"));
        // Its force checkbox sits next to it and feeds through act().
        assert!(CONSOLE_HTML.contains(r#"id="force_inst""#));
        assert!(CONSOLE_HTML.contains("'force_inst'"));
    }

    #[test]
    fn test_stopped_box_banner_and_grey_shields() {
        // One calm banner replaces the per-shield "unreachable" scatter…
        assert!(CONSOLE_HTML.contains(r#"id="stoppedbanner""#));
        assert!(CONSOLE_HTML.contains(
        "Box stopped (auto-stops 16:30 IST, auto-starts 08:30 Mon–Fri) — guarantees resume on start"
    ));
        assert!(CONSOLE_HTML.contains("$('stoppedbanner').hidden=running"));
        // …and the shield greys out as "—" ONLY when the box is not running.
        assert!(CONSOLE_HTML.contains("shieldIdle"));
        assert!(CONSOLE_HTML.contains("if(!running){"));
        // The REAL warning paths for a RUNNING box must still exist (a stopped
        // banner must never hide genuine failures while running).
        assert!(CONSOLE_HTML.contains("'unreachable'"));
        assert!(CONSOLE_HTML.contains("DEDUP disabled!"));
        // 4 -> 5 with the shield's re-point (2026-09-17, §12.12).
        assert!(CONSOLE_HTML.contains("schema drift (expected 5)"));
    }

    #[test]
    fn test_overview_has_aws_strip_and_latency_card() {
        let overview = between(
            CONSOLE_HTML,
            r#"<section data-tab="overview""#,
            "</section>",
        );
        // Thin AWS strip (spend / alarms / disk) with click-to-expand details.
        assert!(overview.contains(r#"id="awsstrip""#));
        assert!(overview.contains(r#"id="awsdetails""#));
        assert!(overview.contains(r#"id="alarms""#));
        assert!(overview.contains(r#"id="storage""#));
        // Compact latency card reusing the existing endpoint + renderers.
        assert!(overview.contains("loadLatency()"));
        assert!(overview.contains("Measure now"));
        assert!(overview.contains(r#"id="latnet""#));
        // 2026-09-17: `latrest` is gone with the REST latency table; `latws`
        // (the per-socket live lag) is the card's measurement now, and is
        // pinned so the overview can never lose its latency table entirely.
        assert!(overview.contains(r#"id="latws""#));
        assert!(!overview.contains(r#"id="latrest""#));
        // Strip is fed by the same aws_status action the old AWS tab used.
        assert!(CONSOLE_HTML.contains("call('aws_status',{quick:!!quick})"));
    }

    #[test]
    fn test_admin_tab_holds_ops_and_lock() {
        let admin = between(CONSOLE_HTML, r#"<section data-tab="admin""#, "</section>");
        for needle in [
            "act('restart-app')",
            "act('restart-questdb')",
            "act('stop-app')",
            r#"id="force""#,
            r#"id="danger""#,
            "lock()",
        ] {
            assert!(admin.contains(needle), "{needle}");
        }
        // The bare start/stop instance buttons left the Admin tab — the ONE
        // context-aware button on Overview owns instance lifecycle now.
        assert!(!admin.contains("act('start')"));
        assert!(!admin.contains("act('stop')"));
    }

    // ---------------------------------------------- class QdbConsoleUrlAction
    // B4: the `qdb_console_url` action mints a 90s one-click HMAC link to the
    // QuestDB console front Lambda (env QDB_CONSOLE_URL, TF-injected).
    #[tokio::test]
    async fn test_qdb_console_url_disabled_returns_error() {
        // Console not deployed (env empty) → honest error, no fake URL.
        let shell = MockShell::default();
        let resp = post(&shell, json!({"action": "qdb_console_url"})).await;
        assert_eq!(status_of(&resp), 400);
        assert!(
            body_of(&resp)["error"]
                .as_str()
                .unwrap()
                .contains("console not enabled")
        );
    }

    #[tokio::test]
    async fn test_qdb_console_url_enabled_returns_signed_link() {
        let shell = MockShell {
            env: std::collections::HashMap::from([(
                "QDB_CONSOLE_URL".to_string(),
                "https://console.example.test/".to_string(),
            )]),
            ..MockShell::default()
        };
        let resp = post(&shell, json!({"action": "qdb_console_url"})).await;
        assert_eq!(status_of(&resp), 200);
        let url = body_of(&resp)["url"].as_str().unwrap().to_string();
        // trailing slash on the env base must not produce '//open'
        assert!(
            url.starts_with("https://console.example.test/open?tok="),
            "{url}"
        );
        let tok = url.split_once("tok=").unwrap().1.to_string();
        let (exp_s, sig) = tok.split_once('.').unwrap();
        // The mock pins now = 1_780_000_000 → exp is exactly now + the 90s
        // TTL, and the signature equals the legacy-oracle HMAC vector
        // (`hmac.new(b"s3cret-token", b"qdblink|1780000090", sha256)`).
        assert_eq!(
            exp_s.parse::<i64>().unwrap(),
            1_780_000_000 + QDB_LINK_TTL_SECS
        );
        assert_eq!(
            sig,
            "643a1010a7594e457633d6a2ba7f0e31dd84efbb8b0bf4191a1b5bed07caa163"
        );
        assert_eq!(
            tok,
            mint_qdb_link_token_default_ttl(AUTH_SECRET, 1_780_000_000)
        );
    }

    #[test]
    fn test_html_has_qdb_console_button() {
        assert!(CONSOLE_HTML.contains("Open QuestDB Console"));
        assert!(CONSOLE_HTML.contains("qdb_console_url"));
        assert!(CONSOLE_HTML.contains("openQdbConsole"));
    }

    #[test]
    fn test_qdb_console_open_is_popup_safe() {
        // FIX 4: the window must be opened SYNCHRONOUSLY in the click, before
        // the await, then navigated — so the browser popup blocker allows it.
        assert!(CONSOLE_HTML.contains("window.open('','_blank')"));
        assert!(CONSOLE_HTML.contains("w.location=j.url"));
        assert!(CONSOLE_HTML.contains("w.close()"));
    }

    // ------------------------------------------------- class DeployProvenance
    // B9 deploy provenance — pure formatter + fail-soft GET contract.
    #[test]
    fn test_provenance_line_short_shas() {
        let line = provenance_line(
            "abc1234def567890abc1234def567890abc12345",
            "def5678900000000000000000000000000000000",
            "fed4321", // already short hex — must not blow up
        );
        assert_eq!(line, "binary abc1234 · portal def5678 · main fed4321");
    }

    #[test]
    fn test_provenance_line_unknown_values() {
        // "unknown" is not hex — the validator maps it (and any other
        // non-hex value) to the literal "unknown"; never raises.
        let line = provenance_line("unknown", "unknown", "unknown");
        assert_eq!(line, "binary unknown · portal unknown · main unknown");
    }

    #[test]
    fn test_provenance_line_rejects_markup_as_unknown() {
        // 2026-07-03 hardening: a poisoned SSM param / GitHub response
        // carrying markup must render as "unknown", never as markup.
        let line = provenance_line(
            "<script>alert(1)</script>",
            r#""><img src=x onerror=alert(1)>"#,
            "abc1234def567890abc1234def567890abc12345",
        );
        assert_eq!(line, "binary unknown · portal unknown · main abc1234");
    }

    #[test]
    fn test_safe_provenance_sha_validation() {
        let ok = "abc1234def567890abc1234def567890abc12345";
        assert_eq!(safe_provenance_sha(&json!(ok)), ok);
        assert_eq!(safe_provenance_sha(&json!("abc1234")), "abc1234");
        for bad in [
            json!("<script"),
            json!("ABC1234"),      // uppercase — validator is lowercase-only
            json!("abc123"),       // 6 chars — below the 7-char floor
            json!("a".repeat(41)), // above the 40-char ceiling
            json!(""),
            Value::Null,
            json!(1_234_567),
        ] {
            assert_eq!(safe_provenance_sha(&bad), "unknown", "{bad:?}");
        }
    }

    #[test]
    fn test_provenance_footer_html_escapes_line() {
        // Defense in depth: even if the formatter ever regressed, the footer
        // html-escapes the assembled line. Every sha in this fixture is
        // "unknown" (the legacy test env had no AWS/GitHub) — no angle
        // brackets may appear inside the rendered line.
        let footer = provenance_footer_html("unknown", "unknown", "unknown");
        assert!(footer.contains("<footer"));
        assert!(footer.contains("· portal"));
        let inner = between(after(&footer, ">"), "", "</footer>");
        assert!(!inner.contains('<'));
        assert!(!inner.contains('>'));
    }

    #[test]
    fn test_portal_sha_defaults_to_unknown() {
        // the legacy runtime manipulated process env around handler._portal_sha(); the
        // Rust shell seam reads env through OpsShell, so the mock env map
        // drives the SAME trim/empty→unknown resolution hermetically
        // (edition-2024 `std::env::set_var` is unsafe + racy in parallel
        // tests — deliberate ledger deviation).
        let shell = MockShell::default();
        assert_eq!(shell.portal_sha(), "unknown");
        let shell = MockShell {
            env: std::collections::HashMap::from([(
                "PORTAL_GIT_SHA".to_string(),
                "1234567890abcdef1234567890abcdef12345678".to_string(),
            )]),
            ..MockShell::default()
        };
        assert_eq!(
            shell.portal_sha(),
            "1234567890abcdef1234567890abcdef12345678"
        );
    }

    #[test]
    fn test_main_sha_hard_max_age_degrades_to_unknown() {
        // 2026-07-03 hardening: on sustained GitHub failure the cached main
        // sha is served only up to the 600s hard max-age; beyond that a
        // failed refresh returns "unknown" instead of the stale value.
        // (the legacy runtime patched urlopen + the cache dict; the Rust cache policy is
        // the pure pair main_sha_cache_fresh/resolve_main_sha_after_failed_fetch
        // that AwsShell::main_sha drives.)
        let sha = "abc1234def567890abc1234def567890abc12345";
        // Past the 60s fresh TTL but inside the 600s max-age: the
        // stale-but-bounded cached value is still served after a failed fetch.
        assert!(!main_sha_cache_fresh(sha, 120.0));
        assert_eq!(resolve_main_sha_after_failed_fetch(sha, 120.0), sha);
        // Older than 600s: degrade to "unknown".
        assert_eq!(resolve_main_sha_after_failed_fetch(sha, 601.0), "unknown");
    }

    #[tokio::test]
    async fn test_get_html_carries_provenance_footer() {
        // No AWS creds / no GitHub in the test env — every lookup must
        // fail-soft to "unknown" and the page must still render (the
        // provenance footer can NEVER break the GET).
        let resp = route(&get_event(), &MockShell::default()).await;
        assert_eq!(status_of(&resp), 200);
        let body = resp["body"].as_str().unwrap();
        assert!(body.contains("· portal"));
        assert!(body.contains("· main"));
        assert!(body.contains("<footer"));
    }

    #[tokio::test]
    async fn test_sql_send_failure_is_not_an_empty_success() {
        let shell = MockShell {
            ssm_result: Err("SSM unavailable".to_string()),
            ..MockShell::default()
        };
        let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
        assert_eq!(status_of(&response), 502);
        let body = body_of(&response);
        assert_eq!(body["ok"], false);
        assert!(body.get("csv").is_none());
    }

    #[tokio::test]
    async fn test_sql_terminal_failure_never_uses_partial_stdout() {
        for status in [
            "Failed",
            "Cancelled",
            "TimedOut",
            "DeliveryTimedOut",
            "Unexpected",
        ] {
            let shell = MockShell {
                invocation: Ok((
                    status.to_string(),
                    format!("value\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
                    String::new(),
                )),
                ..MockShell::default()
            };
            let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
            assert_eq!(status_of(&response), 502, "{status}");
            assert_eq!(body_of(&response)["ok"], false, "{status}");
            assert!(body_of(&response).get("csv").is_none(), "{status}");
        }
    }

    #[tokio::test]
    async fn test_sql_poll_timeout_is_explicit() {
        for invocation in [
            Err("not registered".to_string()),
            Ok(("InProgress".to_string(), String::new(), String::new())),
        ] {
            let shell = MockShell {
                invocation,
                ..MockShell::default()
            };
            let result = read_sql_csv(
                &shell,
                &["read-only fixture".to_string()],
                std::time::Duration::from_millis(1),
            )
            .await;
            assert_eq!(result, Err(SqlQueryError::TimedOut));
        }
    }

    #[tokio::test]
    async fn test_sql_header_only_is_a_real_empty_result() {
        let csv = "value\r\n";
        let shell = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let response = post(
            &shell,
            json!({"action": "sql", "query": "SELECT 1 LIMIT 0"}),
        )
        .await;
        assert_eq!(status_of(&response), 200);
        assert_eq!(body_of(&response)["ok"], true);
        assert_eq!(body_of(&response)["csv"], csv);
    }

    #[tokio::test]
    async fn test_sql_keeps_authorization_and_read_only_gates() {
        let shell = MockShell {
            forbid_ssm: Some("gates must run before SSM"),
            ..MockShell::default()
        };
        let unauthorized = route(
            &post_event(&json!({"action": "sql", "query": "SELECT 1"}), None),
            &shell,
        )
        .await;
        assert_eq!(status_of(&unauthorized), 401);
        let write = post(
            &shell,
            json!({"action": "sql", "query": "DROP TABLE ticks"}),
        )
        .await;
        assert_eq!(status_of(&write), 400);
    }

    #[test]
    fn test_completed_sql_csv_rejects_missing_trailer_empty_and_oversized_results() {
        assert_eq!(
            completed_sql_csv("value\n1\n".to_string(), ""),
            Err(SqlQueryError::Incomplete)
        );
        assert_eq!(
            completed_sql_csv(format!("{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
            Err(SqlQueryError::Incomplete)
        );
        assert_eq!(
            completed_sql_csv(
                format!("value\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
                "curl failed"
            ),
            Err(SqlQueryError::Failed)
        );
        assert_eq!(
            completed_sql_csv(
                format!(
                    "{}{SQL_HTTP_OK}{SQL_COMPLETE}",
                    "x".repeat(SQL_MAX_BYTES + 1)
                ),
                ""
            ),
            Err(SqlQueryError::TooLarge)
        );
        assert_eq!(
            completed_sql_csv(
                format!("{}{SQL_HTTP_OK}{SQL_COMPLETE}", "x".repeat(SQL_MAX_BYTES)),
                ""
            )
            .unwrap()
            .len(),
            SQL_MAX_BYTES
        );
    }

    #[tokio::test]
    async fn test_sql_status_gates_valid_multiline_csv() {
        // Both statuses carry the same complete, valid result. Failure must
        // come from transport status rather than malformed fixture content.
        let csv = "event,detail\r\nfilled,\"comma, quote \"\"ok\"\" and\nnewline\"\r\n";
        for status in ["Failed", "Success"] {
            let shell = MockShell {
                invocation: Ok((
                    status.to_string(),
                    format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"),
                    String::new(),
                )),
                ..MockShell::default()
            };
            let response = post(
                &shell,
                json!({"action": "sql", "query": "SELECT * FROM order_audit LIMIT 1"}),
            )
            .await;
            let body = body_of(&response);
            if status == "Failed" {
                assert_eq!(status_of(&response), 502);
                assert_eq!(body["ok"], false);
                assert!(body.get("csv").is_none());
                assert!(body.get("rows").is_none());
                assert!(body.get("columns").is_none());
                continue;
            }
            assert_eq!(status_of(&response), 200);
            assert_eq!(body["ok"], true);
            assert_eq!(body["columns"], json!(["event", "detail"]));
            assert_eq!(
                body["rows"],
                json!([["filled", "comma, quote \"ok\" and\nnewline"]])
            );
            assert_eq!(body["csv"], csv);
        }
    }

    #[test]
    fn test_parse_sql_csv_keeps_quoted_commas_quotes_and_newlines() {
        for (text, expected) in [
            ("event,detail\nfilled,\"ACME, LTD\"\n", "ACME, LTD"),
            ("event,detail\nfilled,\"said \"\"ok\"\"\"\n", "said \"ok\""),
            (
                "event,detail\r\nfilled,\"line 1\nline 2\"\r\n",
                "line 1\nline 2",
            ),
            (
                "event,detail\r\nfilled,\"line 1\r\nline 2\"\r\n",
                "line 1\r\nline 2",
            ),
            ("\u{feff}event,detail\nfilled,\"₹ café\"\n", "₹ café"),
            ("event,detail\nfilled,", ""),
            ("event,detail\nfilled,\"\"", ""),
        ] {
            let data = parse_sql_csv(text).unwrap();
            assert_eq!(data.columns, ["event", "detail"]);
            assert_eq!(data.rows.len(), 1);
            assert_eq!(data.rows[0], ["filled", expected]);
        }
    }

    #[test]
    fn test_sql_csv_syntax_valid_refuses_ambiguous_quotes() {
        for text in [
            "event,detail\nfilled,\"cut",
            "event,detail\nfilled,bad\"quote",
            "event,detail\nfilled,\"ok\"extra",
        ] {
            assert!(!sql_csv_syntax_valid(text));
            assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
        }
        assert!(sql_csv_syntax_valid(
            "event,detail\nfilled,\"said \"\"ok\"\"\"\n"
        ));
    }

    #[test]
    fn test_parse_sql_csv_distinguishes_header_only_missing_and_wrong_width() {
        assert_eq!(
            parse_sql_csv("event,detail\r\n").unwrap(),
            SqlQueryData {
                columns: vec!["event".to_string(), "detail".to_string()],
                rows: Vec::new(),
            }
        );
        for text in [
            "",
            "\r\n",
            "event,detail\nfilled\n",
            "event,detail\nfilled,ok,extra\n",
        ] {
            assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
        }
    }

    #[test]
    fn test_parse_sql_csv_keeps_row_and_byte_bounds() {
        let at_limit = format!("value\n{}", "x\n".repeat(1000));
        assert_eq!(parse_sql_csv(&at_limit).unwrap().rows.len(), 1000);
        assert_eq!(
            parse_sql_csv(&format!("{at_limit}x\n")),
            Err(SqlQueryError::TooLarge)
        );
        assert_eq!(
            parse_sql_csv(&"x".repeat(SQL_MAX_BYTES + 1)),
            Err(SqlQueryError::TooLarge)
        );
    }

    #[tokio::test]
    async fn test_sql_route_returns_structured_cells_and_original_download() {
        let csv = "event,detail\r\nfilled,\"comma, quote \"\"ok\"\" and\nnewline\"\r\n";
        let shell = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let response = post(
            &shell,
            json!({"action": "sql", "query": "SELECT * FROM order_audit LIMIT 1"}),
        )
        .await;
        assert_eq!(status_of(&response), 200);
        let body = body_of(&response);
        assert_eq!(body["columns"], json!(["event", "detail"]));
        assert_eq!(
            body["rows"],
            json!([["filled", "comma, quote \"ok\" and\nnewline"]])
        );
        assert_eq!(body["csv"], csv);
    }

    #[tokio::test]
    async fn test_sql_route_refuses_malformed_completed_csv() {
        let shell = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("a,b\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
        assert_eq!(status_of(&response), 502);
        assert_eq!(body_of(&response)["ok"], false);
        assert!(body_of(&response).get("rows").is_none());
    }

    #[test]
    fn test_parse_sql_csv_never_drops_ambiguous_blank_records() {
        for text in ["value\n\n", "value\r\n\r\n", "value\r\r", "\nvalue\n"] {
            assert_eq!(parse_sql_csv(text), Err(SqlQueryError::InvalidCsv));
        }
        let empty = parse_sql_csv("value\r\n\"\"\r\n").unwrap();
        assert_eq!(empty.rows, vec![vec![String::new()]]);
        assert!(parse_sql_csv("value\r\n").unwrap().rows.is_empty());
        assert_eq!(
            parse_sql_csv("value\r\n\"line 1\r\n\r\nline 2\"\r\n")
                .unwrap()
                .rows[0][0],
            "line 1\r\n\r\nline 2"
        );
    }

    #[test]
    fn test_completed_sql_csv_requires_exact_http_200_without_leaking_body() {
        for status in [
            "201", "204", "206", "301", "302", "307", "308", "400", "500",
        ] {
            let response = format!("private upstream body\nTV_SQL_HTTP_{status}\n{SQL_COMPLETE}");
            assert_eq!(
                completed_sql_csv(response, ""),
                Err(SqlQueryError::Failed),
                "{status}"
            );
        }
        let csv = "value\n1\n";
        assert_eq!(
            completed_sql_csv(format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
            Ok(csv.to_string())
        );
    }

    #[test]
    fn test_completed_sql_csv_preserves_embedded_markers_and_refuses_forged_boundary() {
        let csv = format!("value\n\"{SQL_HTTP_OK}{SQL_COMPLETE}\"\n");
        assert_eq!(
            completed_sql_csv(format!("{csv}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
            Ok(csv)
        );
        // The capped stream can coincidentally end with an in-body HTTP200
        // marker, but its body portion is then MAX+1 and cannot be accepted.
        let captured = format!("{}{SQL_HTTP_OK}", "x".repeat(SQL_MAX_BYTES + 1));
        assert_eq!(captured.len(), SQL_MAX_BYTES + SQL_HTTP_OK.len() + 1);
        assert_eq!(
            completed_sql_csv(format!("{captured}{SQL_COMPLETE}"), ""),
            Err(SqlQueryError::TooLarge)
        );
    }

    #[tokio::test]
    async fn test_sql_route_refuses_redirect_with_csv_shaped_body() {
        let shell = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("private_header\nprivate_row\nTV_SQL_HTTP_302\n{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let response = post(&shell, json!({"action": "sql", "query": "SELECT 1"})).await;
        assert_eq!(status_of(&response), 502);
        let body = body_of(&response);
        assert_eq!(body["ok"], false);
        assert!(body.get("csv").is_none());
        assert!(body.get("rows").is_none());
        assert!(!body.to_string().contains("private_"));
    }

    #[test]
    fn test_auth_failure_guard_fifo_expiry_staggered_restart_and_bounded_queue() {
        let g = AuthFailureGuard::new();
        // Stagger 100 entries at t=0 and the rest at t=100 to fill the table.
        for i in 0..100 {
            assert_eq!(
                g.record_failure(&format!("early-{i}"), 0),
                AuthFailureRecord::Counted(1)
            );
        }
        for i in 100..AUTH_FAILURE_MAX_SOURCES {
            assert_eq!(
                g.record_failure(&format!("late-{i}"), 100),
                AuthFailureRecord::Counted(1)
            );
        }
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

        // All windows are live at t=150: new sources return Untracked in O(1).
        assert_eq!(
            g.record_failure("overflow-a", 150),
            AuthFailureRecord::Untracked { untracked_total: 1 }
        );
        assert_eq!(
            g.record_failure("overflow-b", 150),
            AuthFailureRecord::Untracked { untracked_total: 2 }
        );
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

        // Restart early-0 at t=AUTH_FAILURE_WINDOW_SECS so its old queue slot
        // is now stale while its table entry is live until 2*window.
        assert_eq!(
            g.record_failure("early-0", AUTH_FAILURE_WINDOW_SECS),
            AuthFailureRecord::Counted(1)
        );

        // New source at t=AUTH_FAILURE_WINDOW_SECS prunes early-1..early-99
        // (99 expired), preserves restarted early-0, stops at live late-100,
        // and inserts itself.
        assert_eq!(
            g.record_failure("fresh", AUTH_FAILURE_WINDOW_SECS),
            AuthFailureRecord::Counted(1)
        );
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES - 98);
        // early-0 must still be live with count incrementing to 2.
        assert_eq!(
            g.record_failure("early-0", AUTH_FAILURE_WINDOW_SECS + 1),
            AuthFailureRecord::Counted(2)
        );

        // Clock step-back when full evicts stepped-back front entries.
        let g_back = AuthFailureGuard::new();
        for i in 0..AUTH_FAILURE_MAX_SOURCES {
            g_back.record_failure(&format!("t-{i}"), 1_000);
        }
        assert_eq!(
            g_back.record_failure("after-stepback", 500),
            AuthFailureRecord::Counted(1)
        );
        assert_eq!(g_back.tracked_sources(), 1);

        // Repeated failure+success churn behind a live anchor stays bounded.
        let g_churn = AuthFailureGuard::new();
        assert_eq!(
            g_churn.record_failure("anchor", 0),
            AuthFailureRecord::Counted(1)
        );
        for _ in 0..(AUTH_FAILURE_MAX_SOURCES * 3) {
            assert_eq!(
                g_churn.record_failure("flaky", 0),
                AuthFailureRecord::Counted(1)
            );
            g_churn.record_success("flaky");
        }
        assert_eq!(g_churn.tracked_sources(), 1);
        assert!(
            g_churn.state().expiry_queue.len() <= AUTH_FAILURE_MAX_SOURCES * 2,
            "expiry_queue must remain memory-bounded under success/failure churn"
        );
    }

    /// Wave-30 hostile review fix: a backward clock jump must never leave
    /// earlier-expiring sources head-of-line blocked behind a later-expiring
    /// source at the front of `expiry_queue`.
    #[test]
    fn test_auth_failure_guard_min_heap_avoids_head_of_line_blocking_after_backward_clock_step() {
        let g = AuthFailureGuard::new();
        // src_A fails at t=1000 (window_end = 1300).
        assert_eq!(
            g.record_failure("src_A", 1_000),
            AuthFailureRecord::Counted(1)
        );

        // Clock steps back to t=800; 4,095 B_i sources fail (window_end = 1100).
        for i in 0..(AUTH_FAILURE_MAX_SOURCES - 1) {
            assert_eq!(
                g.record_failure(&format!("B_{i}"), 800),
                AuthFailureRecord::Counted(1)
            );
        }
        assert_eq!(g.tracked_sources(), AUTH_FAILURE_MAX_SOURCES);

        // Clock advances to t=1100: all 4,095 B_i are expired while src_A is
        // still live (1000 <= 1100 < 1300). A new source must evict all expired
        // B_i via the min-heap and be tracked instead of returning Untracked.
        assert_eq!(
            g.record_failure("src_new", 1_100),
            AuthFailureRecord::Counted(1)
        );
        assert_eq!(
            g.tracked_sources(),
            2,
            "all 4,095 expired B_i must be evicted, leaving only live src_A and src_new"
        );
        assert_eq!(
            g.record_failure("src_A", 1_100),
            AuthFailureRecord::Counted(2),
            "live src_A must remain tracked"
        );
    }

    #[test]
    fn test_sql_query_command_and_too_large_boundaries() {
        let cmd = sql_query_command("SELECT 1");
        assert!(
            cmd.contains("mktemp"),
            "command must stage body in temp file: {cmd}"
        );
        assert!(
            cmd.contains("trap 'rm -f \"$f\"' EXIT INT TERM"),
            "command must clean up temp file on EXIT, INT, and TERM: {cmd}"
        );
        assert!(cmd.contains(&format!(
            "curl -sS --max-time 5 -o \"$f\" --max-filesize {SQL_MAX_DOWNLOAD_BYTES}"
        )));
        assert!(cmd.contains("wc -c < \"$f\""));
        assert!(cmd.contains(&SQL_MAX_BYTES.to_string()));
        assert!(cmd.contains("TV_SQL_TOO_LARGE"));
        assert!(cmd.contains("TV_SQL_HTTP_200"));
        assert!(cmd.contains("TV_SQL_OK"));
        assert!(cmd.contains("query=SELECT%201&limit=1000"));
        assert!(
            !cmd.contains("head -c") && !cmd.contains("pipefail"),
            "must not pipe into head -c under pipefail (causes SIGPIPE > 64 KiB): {cmd}"
        );

        // Exact cap succeeds.
        assert_eq!(
            completed_sql_csv(
                format!("{}{SQL_HTTP_OK}{SQL_COMPLETE}", "x".repeat(SQL_MAX_BYTES)),
                ""
            )
            .unwrap()
            .len(),
            SQL_MAX_BYTES
        );
        // SQL_MAX_BYTES + 1, SQL_MAX_BYTES + 2, and > 64 KiB all return TooLarge.
        for size in [SQL_MAX_BYTES + 1, SQL_MAX_BYTES + 2, 70_000] {
            assert_eq!(
                completed_sql_csv(
                    format!("{}{SQL_HTTP_OK}{SQL_COMPLETE}", "x".repeat(size)),
                    ""
                ),
                Err(SqlQueryError::TooLarge),
                "size={size}"
            );
        }
        // On-box TV_SQL_TOO_LARGE sentinel returns TooLarge cleanly.
        assert_eq!(
            completed_sql_csv(format!("{SQL_TOO_LARGE}{SQL_COMPLETE}"), ""),
            Err(SqlQueryError::TooLarge)
        );
        // Embedded TV_SQL_TOO_LARGE inside a valid CSV is preserved, not confused with sentinel.
        let embedded = format!("col\n\"{SQL_TOO_LARGE}\"\n");
        assert_eq!(
            completed_sql_csv(format!("{embedded}{SQL_HTTP_OK}{SQL_COMPLETE}"), ""),
            Ok(embedded)
        );
        // Non-200 status marker emitted without body still maps to Failed.
        assert_eq!(
            completed_sql_csv(format!("\nTV_SQL_HTTP_500\n{SQL_COMPLETE}"), ""),
            Err(SqlQueryError::Failed)
        );
    }

    #[tokio::test]
    async fn test_sql_route_too_large_sentinel_oversized_query_and_body_cap() {
        // 1) On-box TV_SQL_TOO_LARGE sentinel surfaces the dedicated TooLarge message.
        let shell_big = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("{SQL_TOO_LARGE}{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let resp_big = post(&shell_big, json!({"action": "sql", "query": "SELECT 1"})).await;
        assert_eq!(status_of(&resp_big), 502);
        let body_big = body_of(&resp_big);
        assert_eq!(body_big["ok"], false);
        assert!(
            body_big["error"]
                .as_str()
                .is_some_and(|e| e.contains("too large")),
            "expected too-large message, got {body_big}"
        );

        // 2) SQL query exceeding MAX_SQL_LEN is rejected with 400 before SSM/url_quote.
        let shell_forbid = MockShell {
            forbid_ssm: Some("oversized query or body must not reach SSM"),
            ..MockShell::default()
        };
        let too_long_sql = format!("SELECT '{}'", "a".repeat(MAX_SQL_LEN));
        assert!(too_long_sql.chars().count() > MAX_SQL_LEN);
        let resp_long = post(
            &shell_forbid,
            json!({"action": "sql", "query": too_long_sql}),
        )
        .await;
        assert_eq!(status_of(&resp_long), 400);
        assert!(
            body_of(&resp_long)["error"]
                .as_str()
                .is_some_and(|e| e.contains("query too long"))
        );

        // 3) Query at exact MAX_SQL_LEN is accepted and reaches SSM.
        let prefix = "SELECT '";
        let suffix = "'";
        let exact_sql = format!(
            "{prefix}{}{suffix}",
            "a".repeat(MAX_SQL_LEN - prefix.len() - suffix.len())
        );
        assert_eq!(exact_sql.chars().count(), MAX_SQL_LEN);
        let shell_ok = MockShell {
            invocation: Ok((
                "Success".to_string(),
                format!("v\n1\n{SQL_HTTP_OK}{SQL_COMPLETE}"),
                String::new(),
            )),
            ..MockShell::default()
        };
        let resp_exact = post(&shell_ok, json!({"action": "sql", "query": exact_sql})).await;
        assert_eq!(status_of(&resp_exact), 200);

        // 4) Oversized plain string event["body"] rejected with 413 pre-JSON-decode.
        let huge_plain = json!({
            "requestContext": {"http": {"method": "POST"}},
            "headers": {"authorization": format!("Bearer {AUTH_SECRET}")},
            "body": "x".repeat(MAX_REQUEST_BODY_BYTES + 1),
        });
        let resp_plain = route(&huge_plain, &shell_forbid).await;
        assert_eq!(status_of(&resp_plain), 413);
        assert_eq!(body_of(&resp_plain)["error"], "request body too large");

        // 5) Oversized base64 event["body"] rejected with 413 pre-base64-decode.
        use base64::Engine as _;
        let encoded_over =
            base64::engine::general_purpose::STANDARD
                .encode(vec![b' '; MAX_REQUEST_BODY_BYTES + 1]);
        let huge_b64 = json!({
            "requestContext": {"http": {"method": "POST"}},
            "headers": {"authorization": format!("Bearer {AUTH_SECRET}")},
            "isBase64Encoded": true,
            "body": encoded_over,
        });
        let resp_b64 = route(&huge_b64, &shell_forbid).await;
        assert_eq!(status_of(&resp_b64), 413);
        assert_eq!(body_of(&resp_b64)["error"], "request body too large");
    }

    #[test]
    fn test_non_finite_prometheus_values_rejected_in_avg_ns_and_ws_lag_rows() {
        // avg_ns must reject NaN, +/-Inf operands, and overflowing ratios.
        for (sum_v, count_v) in [
            ("NaN", "1.0"),
            ("1.0", "NaN"),
            ("inf", "inf"),
            ("inf", "1.0"),
            ("-inf", "1.0"),
            ("+Inf", "1.0"),
            ("1.0", "inf"),
            ("1e308", "1e-308"),
            ("100", "-5"),
        ] {
            assert_eq!(
                avg_ns(sum_v, count_v),
                None,
                "avg_ns({sum_v:?}, {count_v:?}) must return None"
            );
        }
        assert_eq!(avg_ns("250.0", "2.0"), Some(125.0));

        // prom_value rejects NaN and +/-Inf samples.
        assert_eq!(prom_value("metric{a=\"1\"} 42.5"), Some(42.5));
        assert_eq!(prom_value("metric{a=\"1\"} NaN"), None);
        assert_eq!(prom_value("metric{a=\"1\"} +Inf"), None);
        assert_eq!(prom_value("metric{a=\"1\"} -Inf"), None);
        assert_eq!(prom_value("metric{a=\"1\"} inf"), None);

        // parse_ws_lag_rows drops le="NaN", le="-Inf", le="garbage", and non-finite
        // sample values without panicking during sort or corrupting quantiles.
        let raw: Vec<String> = [
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="NaN"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="-Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="garbage"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="250"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="100"} 60"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="+Inf"} 100"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="0",le="50"} NaN"#,
            r#"tv_dhan_ws_lag_ms_count{connection="0"} 100"#,
            r#"tv_dhan_ws_conn_instruments{connection="0"} +Inf"#,
            // A connection with only non-finite / NaN entries must not emit a row.
            r#"tv_dhan_ws_lag_ms_count{connection="9"} NaN"#,
            r#"tv_dhan_ws_lag_ms_bucket{connection="9",le="NaN"} 10"#,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

        let rows = parse_ws_lag_rows(&raw);
        assert_eq!(
            rows.len(),
            1,
            "only valid connection 0 should appear: {rows:?}"
        );
        assert_eq!(rows[0]["connection"], "0");
        assert_eq!(rows[0]["p50_ms"], 100.0);
        assert_eq!(rows[0]["p99_ms"], 250.0);
        assert!(rows[0]["instruments"].is_null());
    }

    #[test]
    fn test_cap_sql_rows_with_comprehensive() {
        // LIMIT injection for SELECT and WITH with custom caps.
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM ticks", 25),
            "SELECT * FROM ticks LIMIT 25"
        );
        assert_eq!(
            cap_sql_rows_with("WITH c AS (SELECT 1) SELECT * FROM c", 15),
            "WITH c AS (SELECT 1) SELECT * FROM c LIMIT 15"
        );
        // Non-positive caps clamp to 1.
        assert_eq!(cap_sql_rows_with("SELECT 1", 0), "SELECT 1 LIMIT 1");
        assert_eq!(
            cap_sql_rows_with("SELECT 1 LIMIT 5", -10),
            "SELECT 1 LIMIT 1"
        );

        // Trailing semicolon and whitespace stripping.
        assert_eq!(
            cap_sql_rows_with("  SELECT * FROM ticks ;  ", 10),
            "SELECT * FROM ticks LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM ticks LIMIT 50;", 10),
            "SELECT * FROM ticks LIMIT 10"
        );

        // Existing positive LIMIT: below, equal, above, and overflowing i64.
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 5", 10),
            "SELECT * FROM t LIMIT 5"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 10", 10),
            "SELECT * FROM t LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 11", 10),
            "SELECT * FROM t LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 99999999999999999999999", 10),
            "SELECT * FROM t LIMIT 10"
        );

        // Negative tail LIMIT: within cap, at cap, exceeding cap, overflow.
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -5", 10),
            "SELECT * FROM t LIMIT -5"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -10", 10),
            "SELECT * FROM t LIMIT -10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -25", 10),
            "SELECT * FROM t LIMIT -10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -99999999999999999999999", 10),
            "SELECT * FROM t LIMIT -10"
        );

        // Range LIMIT lo, hi: same-sign within/over cap, mixed-sign, overflow.
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 10, 15", 10),
            "SELECT * FROM t LIMIT 10, 15"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 10, 50", 10),
            "SELECT * FROM t LIMIT 10, 20"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -20, -15", 10),
            "SELECT * FROM t LIMIT -20, -15"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -50, -5", 10),
            "SELECT * FROM t LIMIT -50, -40"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT 5, -1", 10),
            "SELECT * FROM t LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM t LIMIT -5, 10", 10),
            "SELECT * FROM t LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with(
                "SELECT * FROM t LIMIT 99999999999999999999, 999999999999999999999",
                10
            ),
            "SELECT * FROM t LIMIT 10"
        );

        // Non-SELECT/WITH statements left untouched (save trailing semicolon).
        assert_eq!(cap_sql_rows_with("SHOW TABLES;", 10), "SHOW TABLES");
        assert_eq!(
            cap_sql_rows_with("EXPLAIN SELECT * FROM ticks", 10),
            "EXPLAIN SELECT * FROM ticks"
        );

        // Subquery inner LIMIT or trailing comment does not suppress outer LIMIT injection.
        assert_eq!(
            cap_sql_rows_with("SELECT * FROM (SELECT 1 LIMIT 5)", 10),
            "SELECT * FROM (SELECT 1 LIMIT 5) LIMIT 10"
        );
        assert_eq!(
            cap_sql_rows_with("SELECT 1 LIMIT 5 -- trailing comment", 10),
            "SELECT 1 LIMIT 5 -- trailing comment LIMIT 10"
        );
    }

    #[tokio::test]
    async fn test_wave31_paginate_firing_alarms_paginates_caps_and_fails_soft() {
        // 1) Multi-page pagination gathers all pages and sets truncated = false.
        let mut seen_tokens: Vec<Option<String>> = Vec::new();
        let mut page = 0usize;
        let (names, truncated) = paginate_firing_alarms(|tok| {
            seen_tokens.push(tok);
            page += 1;
            let p = page;
            async move {
                match p {
                    1 => Ok((
                        vec!["a1".to_string(), "a2".to_string()],
                        Some("t2".to_string()),
                    )),
                    2 => Ok((vec!["a3".to_string()], None)),
                    _ => unreachable!("stops when next_token is None"),
                }
            }
        })
        .await
        .expect("pagination succeeds");
        assert_eq!(seen_tokens, vec![None, Some("t2".to_string())]);
        assert_eq!(names, vec!["a1", "a2", "a3"]);
        assert!(!truncated);

        // 2) Hits MAX_ALARM_PAGES = 10 cap and surfaces truncated = true.
        let mut calls = 0usize;
        let (capped, is_truncated) = paginate_firing_alarms(|_| {
            calls += 1;
            let c = calls;
            async move { Ok((vec![format!("alarm-{c}")], Some(format!("next-{c}")))) }
        })
        .await
        .expect("capped pagination succeeds");
        assert_eq!(calls, MAX_ALARM_PAGES);
        assert_eq!(capped.len(), MAX_ALARM_PAGES);
        assert!(is_truncated);

        // 3) Error on page 2 fails soft to None.
        let failed = paginate_firing_alarms(|tok| async move {
            if tok.is_none() {
                Ok((vec!["a1".to_string()], Some("t2".to_string())))
            } else {
                Err("throttled".to_string())
            }
        })
        .await;
        assert!(failed.is_none());
    }

    #[test]
    fn test_http_method_extracts_v2_and_v1_uppercase() {
        assert_eq!(
            http_method(&json!({"requestContext": {"http": {"method": "post"}}})),
            "POST"
        );
        assert_eq!(http_method(&json!({"httpMethod": "get"})), "GET");
        // Fail closed: missing/malformed method defaults to POST (auth required).
        assert_eq!(http_method(&json!({})), "POST");
    }

    #[test]
    fn test_is_safe_sql_allows_select_and_blocks_mutations() {
        assert!(is_safe_sql("SELECT count() FROM ticks"));
        assert!(!is_safe_sql("DELETE FROM ticks"));
        assert!(!is_safe_sql("SELECT 1; DROP TABLE ticks"));
    }

    #[test]
    fn test_mint_qdb_link_token_default_ttl_verifies_within_ttl() {
        let now = 1_700_000_000i64;
        let tok = mint_qdb_link_token_default_ttl("secret-key", now);
        let (exp_s, sig) = tok.split_once('.').expect("dotted token");
        let exp: i64 = exp_s.parse().expect("numeric exp");
        assert_eq!(exp, now + QDB_LINK_TTL_SECS);
        assert_eq!(sig.len(), 64);
    }

    #[test]
    fn test_sum_counts_sums_numeric_values_and_handles_empty() {
        assert_eq!(sum_counts(&["10", " 25 ", "bad", "5"]), "40");
        assert_eq!(sum_counts(&["bad", ""]), "");
    }

    #[test]
    fn test_parse_storage_extracts_key_values() {
        let out = parse_storage("DISK_PCT=42%\nDISK_USED=10G\nDISK_FREE=40G\nDB_SIZE=2G\n");
        assert_eq!(out["disk_pct"], json!("42%"));
        assert_eq!(out["disk_used_gb"], json!("10"));
        assert_eq!(out["disk_free_gb"], json!("40"));
        assert_eq!(out["db_size_gb"], json!("2"));
    }

    #[test]
    fn test_extract_marked_json_parses_between_markers() {
        let (val, err) = extract_marked_json(
            "prefix\nBEGIN_M\n{\"ok\":true}\nEND_M\nsuffix",
            "BEGIN_M",
            "END_M",
        );
        assert_eq!(val["ok"], json!(true));
        assert!(err.is_empty(), "valid JSON must return empty error: {err}");
        let (empty, missing_err) = extract_marked_json("no markers", "BEGIN_M", "END_M");
        assert!(empty.is_null());
        assert_eq!(missing_err, FEED_API_UNREACHABLE);
        let (bad_val, bad_err) =
            extract_marked_json("BEGIN_M\n{not json}\nEND_M", "BEGIN_M", "END_M");
        assert!(bad_val.is_null());
        assert_eq!(bad_err, "app API returned invalid JSON");
    }

    #[test]
    fn test_main_sha_cache_fresh_and_resolve_main_sha_after_failed_fetch() {
        assert!(main_sha_cache_fresh("abc1234", 10.0));
        assert!(!main_sha_cache_fresh("", 10.0));
        assert!(!main_sha_cache_fresh("abc1234", MAIN_SHA_TTL_SECS + 1.0));
        assert_eq!(
            resolve_main_sha_after_failed_fetch("abc1234", 100.0),
            "abc1234"
        );
        assert_eq!(
            resolve_main_sha_after_failed_fetch("abc1234", MAIN_SHA_MAX_AGE_SECS + 1.0),
            "unknown"
        );
        assert_eq!(resolve_main_sha_after_failed_fetch("", 10.0), "unknown");
    }

    #[test]
    fn test_html_resp_embeds_footer_and_sets_html_content_type() {
        let r = html_resp("<footer>v-test</footer>");
        assert_eq!(r["statusCode"], json!(200));
        assert_eq!(
            r["headers"]["content-type"],
            json!("text/html; charset=utf-8")
        );
        assert!(
            r["body"]
                .as_str()
                .unwrap_or("")
                .contains("<footer>v-test</footer>")
        );
    }

    pub(super) async fn docker_reset_off_hours_no_force() -> (i64, Value) {
        let shell = MockShell {
            market_hours: false,
            forbid_ssm: Some("SSM must not be called for docker-reset without force"),
            ..MockShell::default()
        };
        let resp = docker_reset(&shell, false, "NUKE-DOCKER", AUTH_SECRET).await;
        (status_of(&resp), body_of(&resp))
    }
}

#[cfg(test)]
#[path = "operator_control_wave42_tests.rs"]
mod wave42_tests;

#[cfg(test)]
#[path = "operator_control_wave43_tests.rs"]
mod wave43_tests;
