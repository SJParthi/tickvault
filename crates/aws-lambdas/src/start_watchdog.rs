//! Instance start watchdog — Rust port of
//! `deploy/aws/lambda/start-watchdog/handler.py` (phase 2b-2 wave 2).
//!
//! Answers "who monitors the 08:30 start?" and hosts the out-of-hours
//! CURFEW guard. EventBridge schedules invoke with a `mode` input:
//!
//! * mode="ping"         @ 08:30 IST — positive "start triggered" Telegram.
//! * mode="check"        @ 08:45 IST — verify the box started; self-heal
//!   (ec2:StartInstances) + page if not; flag late starts; respect the
//!   NSE-holiday intentional-stop marker (fail-open). The same rule fires
//!   again every 5 minutes until 09:15 IST ([`is_start_retry`]): a box still
//!   down is started again, without a second page.
//! * mode="daily_stop"   @ 00:35 IST Tue-Sat (19:05 UTC Mon-Fri) — the
//!   scheduled stop (operator Quote 31, 2026-10-21; moved 16:30 -> 00:35 IST
//!   on 2026-12-27 per Quote 71, MCX Choice B): stop the box unless a fresh
//!   drain hold says the day's data is still going into the database.
//! * mode="stop_check"   @ 00:50 IST Tue-Sat (19:20 UTC Mon-Fri) — verify the
//!   00:35 stop worked; self-stop a box left running since before 00:35; never
//!   touch a manual post-stop session.
//! * mode="curfew_check" hourly — stop a forgotten out-of-hours box unless
//!   a keep-alive override / launch grace applies (operator directive
//!   2026-07-03: "manual human error is not acceptable").
//! * mode="address_check" every 5 minutes, weekdays 08:31–00:26 IST — the
//!   kept fixed address goes back on the server when Dhan does not take the
//!   random one (`address_check`, owner Quote 68 step 3). Handled in
//!   [`handle`], outside [`run_watchdog`]; it also runs after `muhurat_check`.
//!
//! The three stop modes read the drain hold (`drain_hold`): a fresh hold
//! skips the stop silently, and a hold that ended tonight turns the stop
//! into a silent one. The hold is never honoured from 07:30 IST to 00:30 IST
//! the next morning (wrapping across midnight IST).
//!
//! Parity is the contract: same mode dispatch, same SNS Subject/Message
//! strings (byte-identical), same result-dict shapes, same IST math
//! (fixed UTC+5:30), same never-crash catch semantics on every AWS read.
//!
//! The AWS calls are abstracted behind tiny async traits so the unit tests
//! drive the FULL flow with fakes exactly like the legacy monkeypatched
//! `boto3.client` fakes did (including "EC2/SSM/SNS were never touched"
//! assertions). The real SDK impls are thin, uncovered-by-design shells
//! (UNPROVEN until deploy — a live Lambda invoke is the only real probe).

use chrono::{
    DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc,
};
use lambda_runtime::Error;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::waste_check::sdk_err;

/// The daily_start EventBridge rule fires at 03:00 UTC (= 08:30 IST, Mon-Fri).
pub const START_TRIGGER_UTC_HOUR: u32 = 3;
pub const START_TRIGGER_UTC_MINUTE: u32 = 0;
/// The daily_stop EventBridge rule fires at 19:05 UTC (= 00:35 IST Tue-Sat,
/// Mon-Fri UTC trading days).
/// 2026-08-08 (operator Quote 14): moved from 11:00 UTC / 16:30 IST with the
/// 9-hour window. 2026-10-22 (operator Quote 37, plan item 64): moved back to
/// 11:00 UTC / 16:30 IST. 2026-12-27 (operator Quote 71, MCX Choice B): moved
/// to 19:05 UTC / 00:35 IST Tue-Sat. KEEP IN LOCKSTEP with main.tf `daily_stop`
/// schedule_expression and the app's
/// `shutdown_class::SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST`.
pub const STOP_TRIGGER_UTC_HOUR: u32 = 19;
pub const STOP_TRIGGER_UTC_MINUTE: u32 = 5;
/// EC2 start -> running takes <1 min; anything launched more than this many
/// minutes after the trigger means the scheduled start did NOT do it.
pub const LATE_START_GRACE_MINUTES: i64 = 5;

/// The first `check` of the morning: 03:15 UTC (= 08:45 IST), the one that
/// pages. KEEP IN LOCKSTEP, with the two constants below, with the
/// `start_watchdog_check` cron in start-watchdog-lambda.tf (pinned by
/// `stop_window_lockstep_guard.rs`).
pub const START_CHECK_UTC_MINUTE: u32 = 15;
/// The same rule fires again this often after the first check.
pub const START_RETRY_INTERVAL_MINUTES: u32 = 5;
/// The last retry: 03:45 UTC (= 09:15 IST), the market open.
pub const START_RETRY_LAST_UTC_MINUTE: u32 = 45;

/// Operating hours: 08:00 IST to **00:35 D+1 IST** (02:30–19:05 UTC inclusive,
/// Mon-Fri UTC trading days; curfew guard inactive inside).
///
/// 2026-08-08 (operator Quote 14): close moved 17:00 -> 17:30. LOAD-BEARING:
/// the curfew guard STOPS a box running outside these hours, so a 17:00 close
/// against a 17:30 EventBridge stop would have curfew-killed the box 30 min
/// early every day. The 08:00 open is deliberately UNCHANGED — the start stays
/// 08:30, so the open already has 30 min of slack and no morning schedule moves.
///
/// 2026-10-22 (operator Quote 37, plan item 64): close moved back 17:30 ->
/// 16:30 with the daily stop.
///
/// 2026-12-27 (operator Quote 71, MCX Choice B): close moved 16:30 -> 00:35 D+1
/// IST (`24 * 60 + 35 = 1_475` session minutes from trading-day 00:00 IST,
/// `19:05 UTC` inclusive so hourly `curfew_check` at `cron(5 * * * ? *)` never
/// races `daily_stop` + Quote 31 `drain_hold`). The drain hold still keeps a
/// held box up past it.
pub const OPERATING_OPEN_IST_MINUTES: u32 = 8 * 60;
pub const OPERATING_CLOSE_IST_MINUTES: u32 = 24 * 60 + 35;

/// The daily stop as IST seconds of day (00:35 IST = 2,100), derived from
/// [`STOP_TRIGGER_UTC_HOUR`] / [`STOP_TRIGGER_UTC_MINUTE`] plus +05:30 modulo
/// 86,400. The drain hold's ignored window ends [`DAILY_STOP_JITTER_LEAD_SECS`]
/// before it (00:30 IST = 1,800).
pub const STOP_TRIGGER_IST_SECS_OF_DAY: i64 = ((STOP_TRIGGER_UTC_HOUR as i64) * 3600
    + (STOP_TRIGGER_UTC_MINUTE as i64) * 60
    + crate::time::IST_OFFSET_SECS as i64)
    % 86_400;

/// How long before the daily stop its EventBridge jitter window opens (the
/// app's `shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS`, 300 s).
pub const DAILY_STOP_JITTER_LEAD_SECS: i64 = 300;
/// Grace: never curfew-stop a box within this many minutes of its launch.
pub const CURFEW_START_GRACE_MINUTES: i64 = 45;

/// Legacy parity defaults for the SSM parameter names.
pub const DEFAULT_KEEP_ALIVE_PARAM: &str = "/tickvault/prod/keep-alive-until";
pub const DEFAULT_HOLIDAY_STOP_PARAM: &str = "/tickvault/prod/holiday-stop-date";

/// The fixed IST offset (+05:30). 19800s is statically in range, so the
/// fallback arm is unreachable (kept to avoid `unwrap` per the crate lints).
fn ist() -> FixedOffset {
    FixedOffset::east_opt(crate::time::IST_OFFSET_SECS).unwrap_or_else(|| Utc.fix())
}

/// Environment wiring — legacy parity: module-level `os.environ.get` reads
/// with an optional canonical portal URL for the start notification.
#[derive(Debug, Clone)]
pub struct WatchdogEnv {
    pub instance_id: String,
    pub alerts_topic_arn: String,
    pub operator_portal_url: Option<reqwest::Url>,
    pub keep_alive_param: String,
    pub holiday_stop_param: String,
    /// The budget-stop latch (`budget_stop_latch`): the month a budget stop
    /// happened in. While it names this UTC month the 08:45 self-start is
    /// skipped, so the watchdog never undoes a budget stop.
    pub budget_stop_param: String,
    /// The owner's own stop (`owner_stop`, Quote 69 row 10): while it holds,
    /// no mode starts the box.
    pub owner_stop_param: String,
    /// The drain hold (`drain_hold`, operator Quote 31, 2026-10-21): while
    /// the app reports the day's data is not yet in the database, the 00:35
    /// daily stop, the 00:50 stop check and the hourly curfew leave the box
    /// running.
    pub drain_hold_param: String,
    /// The rendered Muhurat sessions (`muhurat_window`, plan item J8): the
    /// `muhurat_check` mode starts and stops the box around each session,
    /// and the curfew leaves the box alone inside a session window.
    pub muhurat_sessions: String,
}

impl WatchdogEnv {
    pub fn from_process_env() -> Self {
        Self {
            instance_id: std::env::var("EC2_INSTANCE_ID").unwrap_or_default(),
            alerts_topic_arn: std::env::var("ALERTS_TOPIC_ARN").unwrap_or_default(),
            operator_portal_url: crate::telegram_webhook::portal_web_app_url(
                std::env::var("OPERATOR_PORTAL_URL").ok().as_deref(),
            ),
            keep_alive_param: std::env::var("KEEP_ALIVE_PARAM")
                .unwrap_or_else(|_| DEFAULT_KEEP_ALIVE_PARAM.to_string()),
            holiday_stop_param: std::env::var("HOLIDAY_STOP_PARAM")
                .unwrap_or_else(|_| DEFAULT_HOLIDAY_STOP_PARAM.to_string()),
            budget_stop_param: std::env::var("BUDGET_STOP_PARAM").unwrap_or_else(|_| {
                crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM.to_string()
            }),
            owner_stop_param: std::env::var(crate::owner_stop::OWNER_STOP_PARAM_ENV)
                .unwrap_or_else(|_| crate::owner_stop::DEFAULT_OWNER_STOP_PARAM.to_string()),
            drain_hold_param: std::env::var("DRAIN_HOLD_PARAM")
                .unwrap_or_else(|_| crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM.to_string()),
            muhurat_sessions: std::env::var(crate::muhurat_window::MUHURAT_SESSIONS_ENV)
                .unwrap_or_default(),
        }
    }
}

/// One described instance — the fields the watchdog reads.
#[derive(Debug, Clone, Default)]
pub struct InstanceDesc {
    pub state: String,
    pub launch_time: Option<DateTime<Utc>>,
    pub public_ip: Option<String>,
}

/// EC2 surface. `Err` mirrors a raised boto3 exception; `Ok(None)` mirrors
/// an empty Reservations/Instances response ("not-found").
#[allow(async_fn_in_trait)] // APPROVED: handler is generic over the trait (no dyn); futures awaited inline.
pub trait Ec2Api {
    async fn describe(&self, instance_id: &str) -> Result<Option<InstanceDesc>, String>;
    async fn start_instances(&self, instance_id: &str) -> Result<(), String>;
    async fn stop_instances(&self, instance_id: &str) -> Result<(), String>;
    /// `true` only when the 08:30 start is known to be switched off.
    async fn daily_start_is_off(&self) -> bool {
        false
    }
}

/// SSM surface. `Err` mirrors a raised boto3 exception (ParameterNotFound,
/// AccessDenied, ...); `Ok` returns the raw parameter Value (may be empty —
/// the legacy runtime's `.get("Value") or ""`).
#[allow(async_fn_in_trait)] // APPROVED: handler is generic over the trait (no dyn); futures awaited inline.
pub trait SsmApi {
    async fn get_parameter(&self, name: &str) -> Result<String, String>;
}

/// SNS surface. The legacy runtime does NOT catch publish exceptions — an `Err` here
/// propagates out of the handler exactly like the raised boto3 error would.
#[allow(async_fn_in_trait)] // APPROVED: handler is generic over the trait (no dyn); futures awaited inline.
pub trait SnsApi {
    async fn publish(
        &self,
        topic_arn: &str,
        subject: &str,
        message: &str,
        with_portal_entry: bool,
    ) -> Result<(), String>;
}

/// Operating hours: 08:00 IST to 00:35 D+1 IST = 02:30–19:05 UTC (inclusive
/// through 19:05 UTC, i.e., `< 19:06 UTC`) on NSE trading days (UTC date `D`).
///
/// Evaluated on the UTC trading day (`now_utc.date_naive()`) with zero midnight
/// wrap:
/// - `Sat 00:20 IST` = `Fri 18:50 UTC` -> Friday trading day, IN operating hours;
/// - `Sat 00:35 IST` = `Fri 19:05 UTC` -> IN operating hours (inclusive, so
///   hourly `curfew_check` at `cron(5 * * * ? *)` never races `daily_stop` +
///   Quote 31 `drain_hold`);
/// - `Sat 00:36 IST` = `Fri 19:06 UTC` -> OUT;
/// - `Mon 00:20 IST` = `Sun 18:50 UTC` -> Sunday (non-trading), OUT.
pub fn is_within_operating_hours(now_utc: DateTime<Utc>) -> bool {
    if !crate::nse_calendar::is_nse_trading_day(now_utc.date_naive()) {
        return false;
    }
    let ist_offset_mins = (crate::time::IST_OFFSET_SECS / 60) as u32;
    let open_utc_minutes = OPERATING_OPEN_IST_MINUTES - ist_offset_mins;
    let close_utc_minutes = STOP_TRIGGER_UTC_HOUR * 60 + STOP_TRIGGER_UTC_MINUTE;
    let utc_minutes = now_utc.hour() * 60 + now_utc.minute();
    (open_utc_minutes..=close_utc_minutes).contains(&utc_minutes)
}

/// True when chrono parsed a leap-second time (`:60`), which it represents
/// as `nanosecond() >= 1_000_000_000`. Legacy `fromisoformat` REJECTS
/// second=60 ("ValueError: second must be in 0..59" — oracle-verified), so
/// any leap-second parse must map to None for oracle parity.
fn is_chrono_leap_second(nanos: u32) -> bool {
    nanos >= 1_000_000_000
}

/// A shape-validated, canonicalized keep-alive timestamp, produced by
/// [`normalize_keep_alive_shape`] and consumed by
/// [`parse_keep_alive_timestamp`].
enum KeepAliveShape {
    /// Bare `YYYY-MM-DD` — midnight IST (the operator's date-only paste).
    DateOnly,
    /// `YYYY-MM-DDTHH:MM:SS[.ffffff]` — naive, interpreted as IST.
    Naive(String),
    /// `YYYY-MM-DDTHH:MM:SS[.ffffff]+HH:MM` — offset-aware.
    Aware(String),
}

/// Strict shape gate + canonicalizer for the keep-alive timestamp.
///
/// This runs BEFORE any chrono call so that chrono's lenient parsing can
/// never accept a shape legacy `fromisoformat` rejects: chrono numeric
/// fields match 1..=2 digits (the legacy runtime requires exactly 2 — "…T6:00" must
/// reject), `parse_from_rfc3339` tolerates lowercase `z` (the legacy runtime rejects
/// it — review finding G1-1), and `%z` has its own leniencies. The gate
/// enforces exact digit counts and an UPPERCASE-`Z`-only designator, then
/// emits a fully-canonical string (`T` separator, minute/second expanded
/// to `:00`, fraction truncated to 6 digits, offset as `+HH:MM`) that the
/// caller parses with a single strict chrono format per shape.
///
/// Accepted grammar (legacy-accept subset, oracle-verified 2026-07-18):
/// - date: extended `YYYY-MM-DD` only
/// - separator: ANY single character (legacy 3.11+ accepts any single
///   unicode char — `t`, `x`, even a digit; all oracle-verified)
/// - time: `HH`, `HH:MM`, `HH:MM:SS`, `HH:MM:SS.f{1,}` (dot only; the
///   fraction keeps its first 6 digits — the legacy runtime truncates to microseconds)
/// - offset: none, `Z` (uppercase only), `[+-]HH`, `[+-]HH:MM`, `[+-]HHMM`
///   (offset minutes must be <= 59; hour range is value-checked by chrono)
fn normalize_keep_alive_shape(raw: &str) -> Option<KeepAliveShape> {
    fn two_digits(b: &[u8], at: usize) -> bool {
        b.len() >= at + 2 && b[at].is_ascii_digit() && b[at + 1].is_ascii_digit()
    }
    let b = raw.as_bytes();
    // Extended-format date: YYYY-MM-DD. (Basic "20260703" is a documented
    // fail-closed divergence — see `parse_keep_alive_timestamp`.)
    if b.len() < 10
        || !b[..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'-'
        || !two_digits(b, 5)
        || b[7] != b'-'
        || !two_digits(b, 8)
    {
        return None;
    }
    // the legacy runtime's MINYEAR is 1 — fromisoformat rejects year 0000
    // (oracle-verified); chrono would happily parse it. Fail closed.
    if b[..4] == *b"0000" {
        return None;
    }
    if b.len() == 10 {
        return Some(KeepAliveShape::DateOnly);
    }
    // Consume ONE separator character (any single char — legacy parity;
    // multi-byte safe) and normalize it to 'T' in the canonical output.
    let time = {
        let mut chars = raw[10..].chars();
        let _sep = chars.next()?;
        chars.as_str()
    };
    let tb = time.as_bytes();
    if !two_digits(tb, 0) {
        return None;
    }
    let hour = &time[..2];
    let mut i = 2usize;
    let (mut minute, mut second) = ("00", "00");
    let mut fraction = "";
    if tb.get(i) == Some(&b':') {
        if !two_digits(tb, i + 1) {
            return None;
        }
        minute = &time[i + 1..i + 3];
        i += 3;
        if tb.get(i) == Some(&b':') {
            if !two_digits(tb, i + 1) {
                return None;
            }
            second = &time[i + 1..i + 3];
            i += 3;
            if tb.get(i) == Some(&b'.') {
                let start = i + 1;
                let mut j = start;
                while j < tb.len() && tb[j].is_ascii_digit() {
                    j += 1;
                }
                if j == start {
                    // Bare trailing dot ("06:00:00.") — the legacy runtime rejects too.
                    return None;
                }
                // The legacy runtime truncates fractional seconds to microseconds;
                // keep exactly the first 6 digits for value parity (G1-3).
                fraction = &time[start..(start + 6).min(j)];
                i = j;
            }
        }
    }
    // Offset: '' (naive), 'Z' (UPPERCASE only — the legacy runtime rejects a lowercase
    // 'z' designator in every shape, oracle-verified; G1-1), or a sign
    // followed by HH / HH:MM / HHMM. Anything else rejects the whole input.
    let offset = &time[i..];
    let canonical_offset = match offset.as_bytes() {
        [] => None,
        [b'Z'] => Some("+00:00".to_string()),
        [sign @ (b'+' | b'-'), ..] => {
            let sign = *sign as char;
            let digits = &offset[1..];
            let db = digits.as_bytes();
            let (oh, om) = if db.len() == 2 && two_digits(db, 0) {
                (&digits[..2], "00")
            } else if db.len() == 4 && db.iter().all(u8::is_ascii_digit) {
                (&digits[..2], &digits[2..4])
            } else if db.len() == 5 && db[2] == b':' && two_digits(db, 0) && two_digits(db, 3) {
                (&digits[..2], &digits[3..5])
            } else {
                return None;
            };
            // Fail-closed divergence: the legacy runtime OVERFLOWS offset minutes >= 60
            // into hours ("+05:99" -> +06:39, oracle-verified); we refuse.
            if om.parse::<u32>().ok()? >= 60 {
                return None;
            }
            Some(format!("{sign}{oh}:{om}"))
        }
        _ => return None,
    };
    let date = &raw[..10];
    let mut canon = format!("{date}T{hour}:{minute}:{second}");
    if !fraction.is_empty() {
        canon.push('.');
        canon.push_str(fraction);
    }
    Some(match canonical_offset {
        None => KeepAliveShape::Naive(canon),
        Some(off) => {
            canon.push_str(&off);
            KeepAliveShape::Aware(canon)
        }
    })
}

/// Legacy `datetime.fromisoformat(raw)` + naive-as-IST interpretation.
/// Accepts an offset-aware ISO timestamp (fraction, second, minute, or
/// hour precision), a naive `YYYY-MM-DD[<sep>]HH[:MM[:SS[.f]]]`
/// (interpreted as IST — the operator's plain local paste), or a bare
/// date. Garbage -> None (the guard stays armed — budget protection wins).
///
/// The strict shape gate ([`normalize_keep_alive_shape`]) canonicalizes
/// the input BEFORE any chrono call, so chrono leniencies (1-digit numeric
/// fields, lowercase `z` in RFC3339, `%z` quirks) can never accept a shape
/// the legacy runtime rejects. Chrono then does VALUE validation only (month 13,
/// Feb 30, hour 24, second 61, offset magnitude >= 24h all reject —
/// oracle-parity), plus the explicit leap-second (`:60`) rejection.
///
/// # Deliberate divergences from legacy fromisoformat (fail-closed)
///
/// Legacy 3.12 (the lambda runtime) ACCEPTS all of the following shapes;
/// this parser REJECTS them (None -> the curfew guard stays armed, i.e.
/// every divergence is in the budget-safe direction). Each was
/// oracle-verified against legacy 3.12 on 2026-07-18 via an exhaustive
/// differential sweep (separators x precisions x suffixes grid):
/// - comma fractional-second separator ("…06:00:00,5")
/// - ISO basic-format dates/times ("20260703", "20260703T060708",
///   "2026-07-03T060708", "20260703T06:07:08" and other mixed forms)
/// - ISO week dates ("2026-W27-5", "2026-W27-5T06:07:08")
/// - fractional hours and minutes ("…06.5", "…06:07.5" — the legacy runtime reads
///   06:30:00 / 06:07:30)
/// - offsets with a seconds component ("+05:30:00", "+053015",
///   "+05:30:00.123456")
/// - offset minutes >= 60 ("+05:99" — the legacy runtime overflows to +06:39)
/// - a space between the time and the offset ("…06:00:00 +05:30") — and in
///   fact ANY single character there ("…06:07:08xZ"): the legacy runtime reuses its
///   any-separator rule between the time and the tzinfo part
/// - an empty fraction directly before an offset ("…06:07:08.Z")
/// - fractional-second precision beyond what chrono's grammar shares with
///   the legacy runtime is NOT a divergence: both truncate — the legacy runtime to 6 digits
///   natively, this parser by keeping the first 6 fraction digits (G1-3:
///   the previous nanosecond-preserving behavior is replaced with exact
///   microsecond parity).
pub fn parse_keep_alive_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    match normalize_keep_alive_shape(raw)? {
        KeepAliveShape::DateOnly => {
            let naive = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))?;
            ist()
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.with_timezone(&Utc))
        }
        KeepAliveShape::Naive(canon) => {
            // Operator wrote a naive local (IST) timestamp.
            let naive = NaiveDateTime::parse_from_str(&canon, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .filter(|dt| !is_chrono_leap_second(dt.nanosecond()))?;
            ist()
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.with_timezone(&Utc))
        }
        KeepAliveShape::Aware(canon) => {
            let dt = DateTime::parse_from_str(&canon, "%Y-%m-%dT%H:%M:%S%.f%z").ok()?;
            if is_chrono_leap_second(dt.nanosecond()) {
                return None;
            }
            Some(dt.with_timezone(&Utc))
        }
    }
}

/// Legacy `(dt + IST_OFFSET).strftime("%I:%M %p").lstrip("0")` — 12-hour IST
/// clock with the leading zero stripped ("8:43 AM", "11:51 PM").
pub fn format_ist_12h(t: DateTime<Utc>) -> String {
    let s = t.with_timezone(&ist()).format("%I:%M %p").to_string();
    match s.strip_prefix('0') {
        Some(stripped) => stripped.to_string(),
        None => s,
    }
}

/// Legacy `now.replace(hour=h, minute=m, second=0, microsecond=0)`.
fn at_utc_time(now: DateTime<Utc>, hour: u32, minute: u32) -> DateTime<Utc> {
    now.with_hour(hour)
        .and_then(|d| d.with_minute(minute))
        .and_then(|d| d.with_second(0))
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(now) // unreachable: 0<=hour<24, 0<=minute<60
}

/// `true` for a `check` that is one of the retries after the 08:45 IST check
/// (08:50 to 09:15 IST, each slot covering the minutes up to the next one, so
/// EventBridge jitter stays inside it). A retry only starts a box that is
/// still down: the 08:45 check has already sent the morning's page.
#[must_use]
pub fn is_start_retry(now_utc: DateTime<Utc>) -> bool {
    now_utc.hour() == START_TRIGGER_UTC_HOUR
        && (START_CHECK_UTC_MINUTE + START_RETRY_INTERVAL_MINUTES
            ..START_RETRY_LAST_UTC_MINUTE + START_RETRY_INTERVAL_MINUTES)
            .contains(&now_utc.minute())
}

/// Legacy `_instance_info` — ('unknown', None) on any error; never raises.
pub async fn instance_info<E: Ec2Api>(
    ec2: &E,
    instance_id: &str,
) -> (String, Option<DateTime<Utc>>) {
    match ec2.describe(instance_id).await {
        Err(exc) => {
            error!(code = "LAMBDA-AWS-01", error = %exc, "describe_instances failed");
            ("unknown".to_string(), None)
        }
        Ok(None) => ("not-found".to_string(), None),
        Ok(Some(desc)) => (desc.state, desc.launch_time),
    }
}

/// Why a `StartInstances` call was refused.
///
/// This distinction is load-bearing, not cosmetic. Until 2026-08-10 EVERY start
/// failure produced the same page telling the operator to press "Start instance"
/// — advice that is CORRECT for a transient/permissions failure and USELESS for
/// a capacity refusal, because a stopped instance can only restart in its OWN
/// availability zone, so the manual press fails for exactly the same reason.
///
/// This is not hypothetical: on 2026-08-06 → 08 the box sat at 0h CPU for three
/// days on `InsufficientInstanceCapacity` in ap-south-1a, and on 2026-07-20 nine
/// consecutive attempts (auto + watchdog + manual) all failed the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartFailureKind {
    /// AWS has no capacity for this instance type in the instance's zone.
    /// A retry fails the same way until AWS frees capacity in that zone, so
    /// the page names the zone move, not "press Start instance".
    CapacityRefusal,
    /// Anything else (permissions, throttling, state conflict, network).
    /// A retry is legitimate here.
    Other,
}

/// Outcome of a self-heal start attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAttempt {
    Started,
    Failed(StartFailureKind),
}

impl StartAttempt {
    /// True iff the start call was accepted by AWS.
    #[must_use]
    pub fn started(self) -> bool {
        matches!(self, StartAttempt::Started)
    }
}

/// Classify a `StartInstances` error string. Pure — no I/O, no allocation
/// beyond the lowercase copy, and total: every input maps to a variant.
///
/// Matching is case-insensitive substring, because the AWS SDK wraps the API
/// error code in varying envelope text across SDK versions and error shapes.
/// The code string itself (`InsufficientInstanceCapacity`) is stable API
/// surface, so the substring is the durable thing to match on.
///
/// The text must carry that code: `SdkError`'s own `Display` is only
/// "service error", so [`SdkEc2`] renders it with the error context
/// (`waste_check::sdk_err`). Until 2026-12-24 it used `to_string()`, and
/// this function never saw a real capacity refusal.
#[must_use]
pub fn classify_start_failure(error_text: &str) -> StartFailureKind {
    if error_text
        .to_ascii_lowercase()
        .contains("insufficientinstancecapacity")
    {
        StartFailureKind::CapacityRefusal
    } else {
        StartFailureKind::Other
    }
}

/// Legacy `_try_self_start` — never raises; classifies the refusal so the
/// caller can page with advice that will actually work.
pub async fn try_self_start<E: Ec2Api>(ec2: &E, instance_id: &str) -> StartAttempt {
    match ec2.start_instances(instance_id).await {
        Ok(()) => {
            info!(instance = instance_id, "self-heal start_instances issued");
            StartAttempt::Started
        }
        Err(exc) => {
            let kind = classify_start_failure(&exc);
            match kind {
                StartFailureKind::CapacityRefusal => error!(
                    code = "LAMBDA-START-02",
                    error = %exc,
                    "self-heal start_instances REFUSED — AWS has no capacity for this \
                     instance type in the instance's availability zone. A retry fails \
                     the same way until AWS frees capacity there: a stopped instance can \
                     only restart in its own zone. The remedy is a zone move \
                     (terraform var availability_zone; subnets already exist in \
                     a/b/c), which REPLACES the instance — the root volume is \
                     zone-locked and does not follow, so snapshot first."
                ),
                StartFailureKind::Other => {
                    error!(code = "LAMBDA-START-02", error = %exc, "self-heal start_instances FAILED");
                }
            }
            StartAttempt::Failed(kind)
        }
    }
}

/// Legacy `_try_self_stop` — true iff the call was accepted; never raises.
pub async fn try_self_stop<E: Ec2Api>(ec2: &E, instance_id: &str) -> bool {
    match ec2.stop_instances(instance_id).await {
        Ok(()) => {
            info!(instance = instance_id, "self-heal stop_instances issued");
            true
        }
        Err(exc) => {
            error!(code = "LAMBDA-START-02", error = %exc, "self-heal stop_instances FAILED");
            false
        }
    }
}

/// Per-call timeout (seconds) for best-effort optional SSM reads so a slow or
/// degraded SSM endpoint cannot consume the Lambda execution budget and SIGKILL
/// the EC2 stop or SNS alert path.
pub const AWS_OPTIONAL_SSM_TIMEOUT_SECS: u64 = 5;

async fn get_optional_ssm_parameter<S: SsmApi>(ssm: &S, param: &str) -> Result<String, String> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(AWS_OPTIONAL_SSM_TIMEOUT_SECS),
        ssm.get_parameter(param),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(format!(
            "SSM get_parameter({param}) timed out after {AWS_OPTIONAL_SSM_TIMEOUT_SECS}s"
        )),
    }
}

/// Legacy `_read_keep_alive_until` — None = no (usable) override. Never
/// raises; fail-open here would silently disable budget protection, so any
/// failure is treated as "no override" (the guard stays armed).
pub async fn read_keep_alive_until<S: SsmApi>(ssm: &S, param: &str) -> Option<DateTime<Utc>> {
    match get_optional_ssm_parameter(ssm, param).await {
        Ok(raw) => {
            let parsed = parse_keep_alive_timestamp(&raw);
            if parsed.is_none() && !raw.trim().is_empty() {
                info!("keep-alive param unavailable/unparseable — no override");
            }
            parsed
        }
        Err(exc) => {
            info!(error = %exc, "keep-alive param unavailable/unparseable — no override");
            None
        }
    }
}

/// Legacy `_holiday_stop_is_today` — true iff the holiday gate stamped
/// TODAY's IST date into the marker. FAIL-OPEN False on any error so a real
/// trading day can never lose the 08:45 rescue.
pub async fn holiday_stop_is_today<S: SsmApi>(
    ssm: &S,
    param: &str,
    now_utc: DateTime<Utc>,
) -> bool {
    match get_optional_ssm_parameter(ssm, param).await {
        Ok(raw) => raw.trim() == crate::time::today_ist_string(now_utc),
        Err(exc) => {
            info!(error = %exc, "holiday-stop marker unavailable — treating as trading day");
            false
        }
    }
}

/// `true` when the budget-stop latch names the current UTC billing month.
/// FAIL-OPEN: an unreadable or missing latch keeps the self-start; the
/// hourly hard-stop guard still stops a breached box from the month-to-date
/// spend (AWS Budgets since 2026-10-22, plan item 63).
pub async fn budget_stop_is_this_month<S: SsmApi>(
    ssm: &S,
    param: &str,
    now_utc: DateTime<Utc>,
) -> bool {
    let raw = match get_optional_ssm_parameter(ssm, param).await {
        Ok(raw) => Some(raw),
        Err(exc) => {
            info!(error = %exc, "budget-stop latch unavailable — treating as not latched");
            None
        }
    };
    crate::budget_stop_latch::budget_stop_is_latched(raw.as_deref(), now_utc)
}

/// `true` while the owner's own stop holds (`owner_stop`, Quote 69 row 10):
/// pressed since the latest 08:30, or earlier with the 08:30 start switched
/// off and the box not launched since. FAIL-OPEN like the two reads above; the
/// box and the rule are read only for a note from an earlier day.
pub async fn owner_stop_holds<E: Ec2Api, S: SsmApi>(
    ec2: &E,
    ssm: &S,
    env: &WatchdogEnv,
    now_utc: DateTime<Utc>,
) -> bool {
    let raw = match get_optional_ssm_parameter(ssm, &env.owner_stop_param).await {
        Ok(raw) => Some(raw),
        Err(exc) => {
            info!(error = %exc, "stopped-by-owner note unavailable — treating as not stopped");
            None
        }
    };
    match crate::owner_stop::owner_stop(raw.as_deref(), now_utc) {
        crate::owner_stop::OwnerStop::None => false,
        crate::owner_stop::OwnerStop::Today => true,
        crate::owner_stop::OwnerStop::Earlier { next_start } => {
            let (_, launched) = instance_info(ec2, &env.instance_id).await;
            launched.is_some_and(|at| at < next_start) && ec2.daily_start_is_off().await
        }
    }
}

/// Read the drain hold (operator Quote 31). A failed read is no hold: the
/// stop paths then behave exactly as before (the cost-safe direction).
pub async fn read_drain_hold<S: SsmApi>(
    ssm: &S,
    param: &str,
    now_utc: DateTime<Utc>,
) -> crate::drain_hold::DrainHold {
    let raw = match get_optional_ssm_parameter(ssm, param).await {
        Ok(raw) => Some(raw),
        Err(exc) => {
            info!(error = %exc, "drain hold unavailable — treating as no hold");
            None
        }
    };
    crate::drain_hold::drain_hold_verdict(raw.as_deref(), now_utc.timestamp())
}

/// Read the drain hold using an explicit earliest honoured IST second
/// (`MUHURAT_HOLD_EARLIEST_IST_SECS` on Muhurat dates; Wave 47 RT4-#3).
async fn read_drain_hold_with_earliest<S: SsmApi>(
    ssm: &S,
    param: &str,
    now_utc: DateTime<Utc>,
    earliest_ist_secs: u32,
) -> crate::drain_hold::DrainHold {
    let raw = match get_optional_ssm_parameter(ssm, param).await {
        Ok(raw) => Some(raw),
        Err(exc) => {
            info!(error = %exc, "drain hold unavailable — treating as no hold");
            None
        }
    };
    crate::drain_hold::drain_hold_verdict_with_earliest(
        raw.as_deref(),
        now_utc.timestamp(),
        earliest_ist_secs,
    )
}

/// Legacy `_publish` — skips (with a warning) when the topic ARN is unset.
async fn publish<N: SnsApi>(
    sns: &N,
    env: &WatchdogEnv,
    subject: &str,
    message: &str,
) -> Result<(), String> {
    if env.alerts_topic_arn.is_empty() {
        warn!(subject, "ALERTS_TOPIC_ARN unset — cannot publish");
        return Ok(());
    }
    let with_portal_entry = subject == crate::telegram_webhook::START_NOTICE_SUBJECT
        && env.operator_portal_url.is_some();
    sns.publish(&env.alerts_topic_arn, subject, message, with_portal_entry)
        .await
}

/// A box launched this long before the Muhurat box window opened is not one
/// `muhurat_check` started, so `muhurat_check` never stops it (the curfew's
/// own rules then apply).
pub const MUHURAT_OWN_START_SLACK_MINUTES: i64 = 15;

/// First-attempt start-failure page window for `muhurat_check` (Wave 45:
/// tightened from 17m to 14m — strictly below the 15-minute EventBridge cron
/// cadence so at most ONE slot in `[0, 14m)` can fire an SOS page, eliminating
/// duplicate SOS pages across consecutive 15-minute invocations).
pub const MUHURAT_FIRST_FAILURE_PAGE_WINDOW_MINUTES: i64 = 14;

/// What `muhurat_check` does with a box after the Muhurat window, given what
/// it read. Pure, so every branch is tested without fakes.
#[must_use]
pub fn muhurat_after_window_should_stop(
    state: &str,
    launch_time: Option<DateTime<Utc>>,
    box_start: DateTime<Utc>,
    keep_alive_active: bool,
    drain_hold_active: bool,
) -> bool {
    if state != "running" || keep_alive_active || drain_hold_active {
        return false;
    }
    // Only a box launched inside (or just before) this window, i.e. the one
    // this mode started. Unknown launch time: leave it to the curfew.
    launch_time
        .is_some_and(|lt| lt >= box_start - Duration::minutes(MUHURAT_OWN_START_SLACK_MINUTES))
}

/// `mode = "muhurat_check"` (plan item J8): fired every 15 minutes on each
/// configured Muhurat date by a dated EventBridge rule. Starts the box inside
/// the session window, stops the box it started once the window has passed,
/// and fails closed (coded error, no start) when the session times are not
/// set. Honours the budget-stop latch, the holiday-stop marker, the
/// keep-alive override and the drain hold.
///
/// **⚠ CHANGED 2026-10-26 (audit PR L4):** a Muhurat date whose times are unset
/// or malformed now returns `Err` after its coded `LAMBDA-CONFIG-01` line, so
/// the invocation fails and the Lambda's existing Errors alarm fires. Before,
/// it returned `Ok`, the box was not started, and nothing paged: a missed
/// Muhurat session was silent. The box is still never started on that path.
async fn run_muhurat_check<E: Ec2Api, S: SsmApi, N: SnsApi>(
    env: &WatchdogEnv,
    ec2: &E,
    ssm: &S,
    sns: &N,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    use crate::muhurat_window::{MuhuratPhase, muhurat_phase, parse_muhurat_sessions};
    let schedule = parse_muhurat_sessions(&env.muhurat_sessions);
    match muhurat_phase(now, &schedule) {
        MuhuratPhase::NotToday => {
            info!("muhurat_check — no Muhurat session today; nothing to do");
            Ok(json!({"mode": "muhurat_check", "phase": "not_today", "started": false}))
        }
        MuhuratPhase::TimingUnset { date } => {
            error!(
                code = "LAMBDA-CONFIG-01",
                %date,
                "muhurat_check — today is a Muhurat date but its NSE session times are \
                 not set (terraform var muhurat_sessions); the box is NOT started. Fill \
                 the times from NSE's Muhurat circular and apply terraform."
            );
            Err(format!(
                "muhurat_check phase=timing_unset date={date}: Muhurat session times not set; box NOT started"
            ))
        }
        MuhuratPhase::Malformed { entries } => {
            error!(
                code = "LAMBDA-CONFIG-01",
                ?entries,
                "muhurat_check — MUHURAT_SESSIONS has unreadable entries and none names \
                 today with valid times; the box is NOT started."
            );
            Err(format!(
                "muhurat_check phase=malformed entries={entries:?}: no valid Muhurat session for today; box NOT started"
            ))
        }
        MuhuratPhase::BeforeWindow { box_start } => {
            info!(%box_start, "muhurat_check — before today's Muhurat box window");
            Ok(json!({"mode": "muhurat_check", "phase": "before", "started": false}))
        }
        MuhuratPhase::InWindow { box_start, .. } => {
            let (state, _) = instance_info(ec2, &env.instance_id).await;
            if matches!(state.as_str(), "running" | "pending" | "stopping") {
                info!(state = %state, "muhurat_check — box already up (or stopping); nothing to do");
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "in_window", "state": state,
                    "started": false
                }));
            }
            if budget_stop_is_this_month(ssm, &env.budget_stop_param, now).await {
                info!("muhurat_check — budget-stop latch names this month; not starting");
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "in_window", "state": state,
                    "started": false, "skipped": "budget_stop"
                }));
            }
            if holiday_stop_is_today(ssm, &env.holiday_stop_param, now).await {
                info!("muhurat_check — holiday-stop marker is today; not starting");
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "in_window", "state": state,
                    "started": false, "skipped": "holiday_stop"
                }));
            }
            if owner_stop_holds(ec2, ssm, env, now).await {
                info!("muhurat_check — the owner stopped the box; not starting");
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "in_window", "state": state,
                    "started": false, "skipped": "owner_stop"
                }));
            }
            let attempt = try_self_start(ec2, &env.instance_id).await;
            let started = attempt.started();
            let capacity_refused =
                attempt == StartAttempt::Failed(StartFailureKind::CapacityRefusal);
            if started {
                info!(%box_start, "muhurat_check — box start issued for today's Muhurat session");
            } else if now - box_start < Duration::minutes(MUHURAT_FIRST_FAILURE_PAGE_WINDOW_MINUTES)
            {
                // One page at the first attempt only (17-minute window absorbs
                // up to 2 minutes of EventBridge cron jitter past a 15-minute
                // slot): later retries log (LAMBDA-START-02) without re-paging.
                if capacity_refused {
                    publish(
                        sns,
                        env,
                        "Muhurat auto-start REFUSED — AWS has no machines free in our zone",
                        &format!(
                            "🆘 Today is an NSE Muhurat trading day and the box did NOT start, \
and this one is NOT fixable by pressing 'Start instance' or waiting for retries — \
those will fail the same way. Amazon currently has no machine of our size free \
in the zone our box lives in, and a stopped box can only restart in its own zone.\n\n\
What actually fixes it: move the box to another zone (we already have space \
reserved in all three). Be aware this REPLACES the machine and the disk does NOT \
move with it — take a snapshot first.\n\n\
Box: {}. Retrying is not the answer.",
                            env.instance_id
                        ),
                    )
                    .await?;
                } else {
                    publish(
                        sns,
                        env,
                        "Muhurat auto-start FAILED — box did not start",
                        "🆘 Today is an NSE Muhurat trading day and the box did NOT start \
for the special session. I will retry every 15 minutes until the session \
ends. If it keeps failing, press 'Start instance' on the portal.",
                    )
                    .await?;
                }
            }
            if capacity_refused {
                return Ok(json!({
                    "mode": "muhurat_check",
                    "phase": "in_window",
                    "state": state,
                    "started": false,
                    "action": "start_refused_no_capacity",
                    "instance": env.instance_id,
                    "remedy": "move_availability_zone",
                }));
            }
            Ok(json!({
                "mode": "muhurat_check", "phase": "in_window", "state": state,
                "started": started
            }))
        }
        MuhuratPhase::AfterWindow { box_start, .. } => {
            let (state, launch_time) = instance_info(ec2, &env.instance_id).await;
            if state != "running" {
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "after", "state": state,
                    "stopped": false
                }));
            }
            let keep_alive_active = read_keep_alive_until(ssm, &env.keep_alive_param)
                .await
                .is_some_and(|until| now < until);
            let drain_hold_active = matches!(
                read_drain_hold_with_earliest(
                    ssm,
                    &env.drain_hold_param,
                    now,
                    crate::drain_hold::MUHURAT_HOLD_EARLIEST_IST_SECS,
                )
                .await,
                crate::drain_hold::DrainHold::Active { .. }
            );
            if !muhurat_after_window_should_stop(
                &state,
                launch_time,
                box_start,
                keep_alive_active,
                drain_hold_active,
            ) {
                info!(
                    keep_alive_active,
                    drain_hold_active,
                    "muhurat_check — after the window; box left running (held, kept alive, \
                     or not started by this mode)"
                );
                return Ok(json!({
                    "mode": "muhurat_check", "phase": "after", "state": state,
                    "stopped": false
                }));
            }
            let stopped = try_self_stop(ec2, &env.instance_id).await;
            info!(
                stopped,
                "muhurat_check — Muhurat window over; box stop issued"
            );
            Ok(json!({
                "mode": "muhurat_check", "phase": "after", "state": state,
                "stopped": stopped
            }))
        }
    }
}

/// Legacy `lambda_handler` — the full mode dispatch, driven through the
/// injectable AWS surfaces so tests exercise the exact flow.
pub async fn run_watchdog<E: Ec2Api, S: SsmApi, N: SnsApi>(
    event: &Value,
    env: &WatchdogEnv,
    ec2: &E,
    ssm: &S,
    sns: &N,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    // legacy: `(event or {}).get("mode", "check")` — a missing/non-string
    // mode falls through to the default "check" branch.
    let mode = event.get("mode").and_then(Value::as_str).unwrap_or("check");
    info!(mode, instance = %env.instance_id, "start-watchdog invoked");

    if mode == "muhurat_check" {
        return run_muhurat_check(env, ec2, ssm, sns, now).await;
    }

    if mode == "ping" {
        // 2026-11-07: the 08:30 ping said "the app should report live" on a
        // weekday NSE holiday (the holiday gate stops the box minutes later)
        // and while a budget stop holds the box down this month. Neither day
        // starts the app, so the ping stays silent.
        if !crate::nse_calendar::is_nse_trading_day_at(now) {
            info!("ping — not an NSE trading day; start message not sent");
            return Ok(json!({"mode": "ping", "published": false, "skipped": "non_trading_day"}));
        }
        if budget_stop_is_this_month(ssm, &env.budget_stop_param, now).await {
            info!("ping — budget stop holds this month; start message not sent");
            return Ok(json!({"mode": "ping", "published": false, "skipped": "budget_stop"}));
        }
        // At 08:30 the note holds only while the schedule is switched off, and
        // then nothing has started the box.
        if owner_stop_holds(ec2, ssm, env, now).await {
            info!("ping — the owner keeps the box off; start message not sent");
            return Ok(json!({"mode": "ping", "published": false, "skipped": "owner_stop"}));
        }
        let mut message = "🟢 8:30 AM IST instance start triggered (Mon-Fri). \
The app should report live in ~3 minutes. \
If you do NOT get a 'tickvault started' message by 8:40 AM, the \
8:45 AM watchdog will check and start the box itself if needed."
            .to_string();
        if env.alerts_topic_arn.is_empty() {
            warn!("ALERTS_TOPIC_ARN unset — start notification skipped");
            return Ok(json!({"mode": "ping", "published": false, "skipped": "no_alerts_topic"}));
        }
        if let Some(portal) = &env.operator_portal_url {
            message.push_str(&format!("\nFor Stocks, tap Open Tickvault in this private Telegram message. For a browser, open {portal} and use your Tickvault operator device key."));
        }
        publish(
            sns,
            env,
            crate::telegram_webhook::START_NOTICE_SUBJECT,
            &message,
        )
        .await?;
        return Ok(json!({"mode": "ping", "published": true}));
    }

    if mode == "daily_stop" {
        // @ 00:35 IST Tue-Sat (19:05 UTC Mon-Fri; operator Quote 71, 2026-12-27;
        // moved from 16:30 IST): the scheduled stop (operator Quote 31, 2026-10-21).
        // A fresh drain hold keeps the box running until the app reports the
        // day's data is in the database; otherwise stop it, with no page (the
        // old automation sent none). A failed stop is left to the 00:50
        // stop_check, which pages. An unknown state (describe failed) still
        // attempts the stop: a stop is idempotent, and the old SSM automation
        // retried the same way.
        // 2026-10-26 (audit PR L4): a configured Muhurat window that covers
        // the scheduled stop keeps the box up, as the curfew and the hard-stop
        // guard already do; before, the scheduled stop ended a weekday session.
        if crate::muhurat_window::in_muhurat_up_window_raw(now, &env.muhurat_sessions) {
            info!("daily_stop — inside a Muhurat session window; box kept running");
            return Ok(json!({"mode": "daily_stop", "stopped": false, "skipped": "muhurat"}));
        }
        let (state, _) = instance_info(ec2, &env.instance_id).await;
        if state != "running" && state != "unknown" {
            info!(state = %state, "daily_stop — instance not running; nothing to do");
            return Ok(json!({"mode": "daily_stop", "state": state, "stopped": false}));
        }
        let earliest = crate::drain_hold::earliest_ist_secs_for(now, &env.muhurat_sessions);
        if let crate::drain_hold::DrainHold::Active { until_unix } =
            read_drain_hold_with_earliest(ssm, &env.drain_hold_param, now, earliest).await
        {
            info!(
                until_unix,
                "daily_stop — drain hold active, box kept running"
            );
            return Ok(json!({
                "mode": "daily_stop", "state": state, "stopped": false,
                "skipped": "drain_hold"
            }));
        }
        if let Some(until) = read_keep_alive_until(ssm, &env.keep_alive_param).await
            && now < until
        {
            info!(
                keep_alive_until = %until,
                "daily_stop — keep-alive override active, box kept running"
            );
            return Ok(json!({
                "mode": "daily_stop", "state": state, "stopped": false,
                "skipped": "keep_alive"
            }));
        }
        let stopped = try_self_stop(ec2, &env.instance_id).await;
        if !stopped {
            error!(
                code = "LAMBDA-START-02",
                "daily_stop — stop attempt FAILED; the 00:50 stop_check will retry and page"
            );
        }
        return Ok(json!({"mode": "daily_stop", "state": state, "stopped": stopped}));
    }

    if mode == "stop_check" {
        // @ 00:50 IST Tue-Sat (19:20 UTC Mon-Fri): verify the 00:35 daily_stop
        // actually stopped the box. Self-heal rule: stop ONLY a box launched
        // BEFORE today's 00:35 trigger (19:05 UTC); a box launched AFTER it is
        // a deliberate manual post-stop session and is NEVER touched.
        // 2026-10-26 (audit PR L4): inside a Muhurat window the box is up on
        // purpose (daily_stop skipped it); never stop or page.
        if crate::muhurat_window::in_muhurat_up_window_raw(now, &env.muhurat_sessions) {
            info!("stop_check — inside a Muhurat session window; box deliberately running");
            return Ok(json!({"mode": "stop_check", "alerted": false, "skipped": "muhurat"}));
        }
        let (state, launch_time) = instance_info(ec2, &env.instance_id).await;
        if state != "running" {
            info!(state = %state, "stop_check OK — instance not running; staying silent");
            return Ok(json!({"mode": "stop_check", "state": state, "alerted": false}));
        }
        let stop_trigger = at_utc_time(now, STOP_TRIGGER_UTC_HOUR, STOP_TRIGGER_UTC_MINUTE);
        if let Some(lt) = launch_time
            && lt >= stop_trigger
        {
            info!(
                launch_time = %lt,
                "stop_check — running but launched after 00:35 IST: manual post-stop session, leaving it alone"
            );
            return Ok(json!({"mode": "stop_check", "state": state, "alerted": false}));
        }
        // Operator Quote 31 (2026-10-21): read the drain hold before any
        // stop or page. A fresh hold means the 00:35 stop was deliberately
        // skipped while the day's data drains — silent. Use the Muhurat-aware
        // earliest floor so a weekday Muhurat drain hold is honoured too.
        let earliest = crate::drain_hold::earliest_ist_secs_for(now, &env.muhurat_sessions);
        let drain_hold =
            read_drain_hold_with_earliest(ssm, &env.drain_hold_param, now, earliest).await;
        if let crate::drain_hold::DrainHold::Active { until_unix } = drain_hold {
            info!(
                until_unix,
                "stop_check — drain hold active; box deliberately still running"
            );
            return Ok(json!({
                "mode": "stop_check", "state": state, "alerted": false,
                "skipped": "drain_hold"
            }));
        }
        if let Some(until) = read_keep_alive_until(ssm, &env.keep_alive_param).await
            && now < until
        {
            info!(
                keep_alive_until = %until,
                "stop_check — keep-alive override active; box deliberately still running"
            );
            return Ok(json!({
                "mode": "stop_check", "state": state, "alerted": false,
                "skipped": "keep_alive"
            }));
        }
        let Some(_) = launch_time else {
            // Can't prove it isn't a manual session — page, don't stop.
            publish(
                sns,
                env,
                "00:35 auto-stop FAILED — box still running",
                "🆘 The 12:35 AM IST auto-stop did NOT stop the box and I could \
not read its launch time, so I won't risk killing a manual \
session. If you are NOT using it right now, press \
'Stop instance' on the portal — it bills every hour it runs.",
            )
            .await?;
            error!(
                code = "LAMBDA-START-01",
                "stop_check FAILED — running, launch_time unknown — paged"
            );
            return Ok(json!({
                "mode": "stop_check", "state": state, "alerted": true, "self_stopped": false
            }));
        };
        let self_stopped = try_self_stop(ec2, &env.instance_id).await;
        // The box was held tonight, was already running when the hold was
        // written, and the hold has ended: a SUCCESSFUL stop here is the
        // expected end of the drain, so no page. A failed stop still pages.
        if self_stopped && drain_hold.silences_stop_of(launch_time.map(|t| t.timestamp())) {
            info!("stop_check — drain hold ended; stopped without a page");
            return Ok(json!({
                "mode": "stop_check", "state": state, "alerted": false,
                "self_stopped": true, "drain_hold": "ended"
            }));
        }
        if self_stopped {
            publish(
                sns,
                env,
                "00:35 auto-stop FAILED — watchdog stopped the box itself",
                // 2026-12-24: this said a box started after the stop is never
                // auto-stopped; `curfew_check` below stops it after the grace.
                &format!(
                    "🆘 The 12:35 AM IST auto-stop did NOT stop the box (it had been \
running since before 12:35 AM). I have sent the stop command \
myself. If you WANTED it running overnight, press \
'Start instance' on the portal — it is stopped again after about \
{CURFEW_START_GRACE_MINUTES} minutes unless keep-alive is set. Also \
investigate why the 12:35 AM stop failed: AWS console → CloudWatch → \
Log groups → /aws/lambda/tv-prod-start-watchdog (the daily_stop run \
at 12:35 AM)."
                ),
            )
            .await?;
        } else {
            publish(
                sns,
                env,
                "00:35 auto-stop FAILED — manual stop NEEDED",
                &format!(
                    "🆘 The 12:35 AM IST auto-stop did NOT stop the box — and the \
watchdog's own stop attempt ALSO failed. Press 'Stop instance' \
on the portal, or run \
`aws ec2 stop-instances --instance-ids {} \
--region ap-south-1`. It bills every hour it runs.",
                    env.instance_id
                ),
            )
            .await?;
        }
        error!(
            code = "LAMBDA-START-01",
            self_stopped, "stop_check FAILED — instance running past stop — paged"
        );
        return Ok(json!({
            "mode": "stop_check", "state": state, "alerted": true, "self_stopped": self_stopped
        }));
    }

    if mode == "curfew_check" {
        // Hourly, active OUTSIDE 08:00-00:35 IST (02:30-19:05 UTC inclusive,
        // Mon-Fri UTC trading days; all weekend).
        // Plan item J8: a configured Muhurat session window counts as
        // operating hours, so the curfew never stops the box mid-session.
        if is_within_operating_hours(now)
            || crate::muhurat_window::in_muhurat_up_window_raw(now, &env.muhurat_sessions)
        {
            info!("curfew_check — inside operating hours; guard inactive");
            return Ok(json!({
                "mode": "curfew_check", "skipped": "operating_hours", "stopped": false
            }));
        }
        let (state, launch_time) = instance_info(ec2, &env.instance_id).await;
        if state != "running" {
            info!(state = %state, "curfew_check OK — instance not running; staying silent");
            return Ok(json!({"mode": "curfew_check", "state": state, "stopped": false}));
        }
        let keep_alive_until = read_keep_alive_until(ssm, &env.keep_alive_param).await;
        if let Some(until) = keep_alive_until
            && now < until
        {
            info!(
                keep_alive_until = %until,
                "curfew_check — keep-alive override active; leaving the box alone"
            );
            return Ok(json!({
                "mode": "curfew_check", "state": state, "stopped": false,
                "skipped": "keep_alive"
            }));
        }
        // Operator Quote 31 (2026-10-21): a fresh drain hold keeps the box
        // running while the day's data drains (never from 07:30 IST, see
        // `drain_hold`), exactly like the keep-alive above. On configured
        // Muhurat dates the honoured window opens at 16:25 IST (Wave 47 RT4-#3).
        let earliest = crate::drain_hold::earliest_ist_secs_for(now, &env.muhurat_sessions);
        let drain_hold = if earliest == crate::drain_hold::MUHURAT_HOLD_EARLIEST_IST_SECS {
            read_drain_hold_with_earliest(ssm, &env.drain_hold_param, now, earliest).await
        } else {
            read_drain_hold(ssm, &env.drain_hold_param, now).await
        };
        if let crate::drain_hold::DrainHold::Active { until_unix } = drain_hold {
            info!(
                until_unix,
                "curfew_check — drain hold active; leaving the box alone"
            );
            return Ok(json!({
                "mode": "curfew_check", "state": state, "stopped": false,
                "skipped": "drain_hold"
            }));
        }
        if let Some(lt) = launch_time
            && now.signed_duration_since(lt) < Duration::minutes(CURFEW_START_GRACE_MINUTES)
        {
            info!(
                launch_time = %lt,
                grace_minutes = CURFEW_START_GRACE_MINUTES,
                "curfew_check — fresh manual start, grace window"
            );
            return Ok(json!({
                "mode": "curfew_check", "state": state, "stopped": false, "skipped": "grace"
            }));
        }
        let now_ist = format_ist_12h(now);
        let Some(_) = launch_time else {
            // Can't prove the box wasn't started seconds ago — page, don't
            // stop. The next hourly check retries.
            publish(
                sns,
                env,
                "Curfew: box running out of hours — could not verify start time",
                &format!(
                    "⚠️ At {now_ist} IST the box is running outside operating hours \
with no keep-alive, but I could not read when it was started, \
so I won't stop it this hour. The next hourly check will retry. \
If you are NOT using it, press 'Stop instance' on the portal — \
it bills every hour it runs."
                ),
            )
            .await?;
            error!(
                code = "LAMBDA-START-01",
                "curfew_check — running, launch_time unknown — paged, not stopped"
            );
            return Ok(json!({
                "mode": "curfew_check", "state": state, "stopped": false, "alerted": true
            }));
        };
        let self_stopped = try_self_stop(ec2, &env.instance_id).await;
        // The box was held tonight, was already running when the hold was
        // written, and the hold has ended (or 07:30 IST passed): a SUCCESSFUL
        // stop here is the expected end of the drain, so no page. A failed
        // stop still takes the manual-stop page below.
        if self_stopped && drain_hold.silences_stop_of(launch_time.map(|t| t.timestamp())) {
            info!(
                now_ist = %now_ist,
                "curfew_check — drain hold ended; stopped without a page"
            );
            return Ok(json!({
                "mode": "curfew_check", "state": state, "stopped": true,
                "alerted": false, "drain_hold": "ended"
            }));
        }
        if self_stopped {
            publish(
                sns,
                env,
                "Curfew auto-stop — box stopped to protect budget",
                &format!(
                    "💤 Curfew auto-stop: box was left running at {now_ist} IST \
with no keep-alive — stopped to protect budget. \
To run overnight set keep-alive. If you were using it right \
now, press 'Start instance' on the portal and set the \
keep-alive so I don't stop it again."
                ),
            )
            .await?;
            info!(now_ist = %now_ist, "curfew_check — out-of-hours box stopped");
        } else {
            publish(
                sns,
                env,
                "Curfew auto-stop FAILED — manual stop NEEDED",
                &format!(
                    "🆘 The box is running at {now_ist} IST outside operating hours \
with no keep-alive, and my stop attempt FAILED. Press \
'Stop instance' on the portal, or run \
`aws ec2 stop-instances --instance-ids {} \
--region ap-south-1`. It bills every hour it runs.",
                    env.instance_id
                ),
            )
            .await?;
            error!(
                code = "LAMBDA-START-02",
                "curfew_check — stop attempt FAILED — manual stop paged"
            );
        }
        return Ok(json!({
            "mode": "curfew_check", "state": state, "stopped": self_stopped, "alerted": true
        }));
    }

    // mode == "check" (default): verify the box actually started — and fix it.
    let (state, launch_time) = instance_info(ec2, &env.instance_id).await;
    let is_retry = is_start_retry(now);

    // A retry (08:50 to 09:15 IST) leaves a box that is up, booting or
    // stopping alone, and never pages: a box the 08:45 check started always
    // has a late launch time, and that check has already said so.
    if is_retry && matches!(state.as_str(), "running" | "pending" | "stopping") {
        info!(state = %state, "check retry — no start needed now; staying silent");
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false, "self_started": false,
            "retry": true
        }));
    }

    // 2026-11-07 (review of the holiday fixes) + Wave-42: check the compiled
    // NSE calendar BEFORE the running/late-start branch so (a) a manual start
    // on a weekday NSE holiday never triggers a false `LAMBDA-START-01` alert,
    // and (b) a stopped box on a holiday never self-starts even if the holiday
    // marker write failed.
    if !crate::nse_calendar::is_nse_trading_day_at(now) {
        info!(state = %state, "check — not an NSE trading day; no self-start, no late-start page");
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false, "self_started": false,
            "skipped": "non_trading_day"
        }));
    }

    if state == "running" {
        // Late-start detection: only meaningful inside the scheduled check
        // window (03:00-04:00 UTC). A manual `mode=check` at another hour
        // must not misread an afternoon manual start as "late".
        let in_window = now.hour() == START_TRIGGER_UTC_HOUR;
        let deadline = at_utc_time(now, START_TRIGGER_UTC_HOUR, START_TRIGGER_UTC_MINUTE)
            + Duration::minutes(LATE_START_GRACE_MINUTES);
        if let Some(lt) = launch_time
            && in_window
            && lt > deadline
        {
            let launched_ist = format_ist_12h(lt);
            publish(
                sns,
                env,
                "08:30 auto-start FAILED — box was started late",
                &format!(
                    "⚠️ The box is running now, but it only came up at {launched_ist} IST — \
the scheduled 8:30 AM start did NOT work and something (or someone) \
started it later. Trading is OK for today. Investigate why the 8:30 \
start failed: AWS console → Systems Manager → Automation executions \
for AWS-StartEC2Instance, and the EventBridge rule's FailedInvocations."
                ),
            )
            .await?;
            error!(code = "LAMBDA-START-01", launch_time = %lt, "check — running but launched LATE — paged");
            return Ok(json!({
                "mode": "check", "state": state, "alerted": true, "self_started": false
            }));
        }
        info!("check OK — instance is running; staying silent");
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false, "self_started": false
        }));
    }

    // Box is NOT running at 08:45 IST. NSE-holiday intentional stop: marker
    // == today -> the stop is intentional: stay silent, do NOT self-start.
    // FAIL-OPEN: a missing/stale/unreadable marker keeps the self-heal.
    if holiday_stop_is_today(ssm, &env.holiday_stop_param, now).await {
        info!(
            state = %state,
            "check — box is stopped but the holiday-stop marker is TODAY (NSE-holiday self-stop by the holiday gate); staying silent"
        );
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false, "self_started": false,
            "skipped": "holiday_stop"
        }));
    }

    // Budget stop (audit PR30): the hourly guard or the AWS-Budgets
    // kill-switch stopped the box this billing month and latched it.
    // Starting it would only run until the guard stops it again, paging
    // both ways every morning. So no self-start, and one short note each
    // trading morning instead of the Critical "box down" page, so a stopped
    // box on a trading day is never silent.
    if budget_stop_is_this_month(ssm, &env.budget_stop_param, now).await {
        info!(
            state = %state,
            "check — box is stopped and the budget-stop latch names this month; not self-starting"
        );
        if is_retry {
            // The 08:45 check already sent this morning's note.
            return Ok(json!({
                "mode": "check", "state": state, "alerted": false, "self_started": false,
                "skipped": "budget_stop", "retry": true
            }));
        }
        let month = crate::budget_stop_latch::billing_month_utc(now);
        let message = format!(
            "⏸ *Box is off today: the monthly budget stop for {month} holds*\n\
The box stays off until the next billing month. Nothing to do unless you want it \
back sooner: delete the parameter {param} and enable the daily-start rule.\n",
            param = env.budget_stop_param,
        );
        let noted = match publish(
            sns,
            env,
            "[BUDGET] box off today — budget stop holds",
            &message,
        )
        .await
        {
            Ok(()) => true,
            Err(e) => {
                warn!(error = %e, "could not send the budget-stop morning note");
                false
            }
        };
        return Ok(json!({
            "mode": "check", "state": state, "alerted": noted, "self_started": false,
            "skipped": "budget_stop"
        }));
    }

    // The owner switched the box off himself (Quote 69 row 10): it stays off
    // until he starts it, and he needs no message about it.
    if owner_stop_holds(ec2, ssm, env, now).await {
        info!(state = %state, "check — the owner stopped the box; no self-start, no page");
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false, "self_started": false,
            "skipped": "owner_stop"
        }));
    }

    // Fix first, page second.
    let attempt = try_self_start(ec2, &env.instance_id).await;

    if is_retry {
        // One page a morning, sent by the 08:45 check. A refused retry is
        // logged (LAMBDA-START-02, by `try_self_start`); a start that works
        // is followed by the app's own "tickvault started" message.
        let self_started = attempt.started();
        info!(state = %state, self_started, "check retry — box was still down");
        return Ok(json!({
            "mode": "check", "state": state, "alerted": false,
            "self_started": self_started, "retry": true
        }));
    }

    // A capacity refusal gets its OWN page. The generic "press Start instance"
    // advice below is actively WRONG here: a stopped instance can only restart
    // in its own availability zone, so the manual press fails identically. The
    // operator needs the zone-move remedy, and needs to know the disk does not
    // follow. Evidence: 2026-08-06 -> 08, three days at 0h CPU; 2026-07-20,
    // nine consecutive refusals across auto, watchdog and manual attempts.
    if attempt == StartAttempt::Failed(StartFailureKind::CapacityRefusal) {
        publish(
            sns,
            env,
            "08:30 auto-start REFUSED — AWS has no machines free in our zone",
            &format!(
                "🆘 The box did NOT start. Amazon currently has no machine of our \
size free in the zone our box lives in, and a stopped box can only restart \
in its own zone, so pressing 'Start instance' now will fail the same way. \
I will try again every 5 minutes until the market opens at 9:15 AM.\n\n\
If no 'tickvault started' message comes, the real fix is to move the box to \
another zone (we already have space reserved in all three). Be aware this \
REPLACES the machine and the disk does NOT move with it — take a snapshot \
first.\n\n\
Box: {}. This has happened before: three full days lost in August, and \
nine failed attempts in a row in July.",
                env.instance_id
            ),
        )
        .await?;
        return Ok(json!({
            "action": "start_refused_no_capacity",
            "instance": env.instance_id,
            "remedy": "move_availability_zone",
        }));
    }

    if attempt.started() {
        publish(
            sns,
            env,
            "08:30 auto-start FAILED — watchdog started the box itself",
            &format!(
                "🆘 The 8:30 AM IST auto-start did NOT bring the box up — it was \
'{state}' at 8:45 AM. I have sent the start command myself; expect the \
'tickvault started' message by about 8:52 AM. Market opens 9:15 AM. \
If no started-message arrives by 8:55 AM, press 'Start instance' on the \
portal. Also investigate why the 8:30 start failed: AWS console → \
Systems Manager → Automation executions for AWS-StartEC2Instance."
            ),
        )
        .await?;
    } else {
        publish(
            sns,
            env,
            "08:30 auto-start FAILED — manual start NEEDED NOW",
            &format!(
                "🆘 The 8:30 AM IST auto-start did NOT bring the box up — it is \
'{state}' at 8:45 AM — and the watchdog's own start attempt ALSO \
failed. I will try again every 5 minutes until the market opens at \
9:15 AM, but do not wait for me. Start it NOW: portal 'Start instance' or \
`aws ec2 start-instances --instance-ids {} \
--region ap-south-1`.",
                env.instance_id
            ),
        )
        .await?;
    }
    let self_started = attempt.started();
    error!(code = "LAMBDA-START-01", state = %state, self_started, "check FAILED — operator paged");
    Ok(json!({
        "mode": "check", "state": state, "alerted": true, "self_started": self_started
    }))
}

// ---------------------------------------------------------------------------
// Real SDK impls — thin, uncovered-by-design (UNPROVEN until deploy).
// ---------------------------------------------------------------------------

pub struct SdkEc2 {
    client: aws_sdk_ec2::Client,
    sdk_config: aws_config::SdkConfig,
}

impl Ec2Api for SdkEc2 {
    async fn describe(&self, instance_id: &str) -> Result<Option<InstanceDesc>, String> {
        let resp = self
            .client
            .describe_instances()
            .instance_ids(instance_id)
            .send()
            .await
            .map_err(sdk_err)?;
        let Some(reservation) = resp.reservations().first() else {
            return Ok(None);
        };
        let Some(inst) = reservation.instances().first() else {
            return Ok(None);
        };
        let state = inst
            .state()
            .and_then(|s| s.name())
            .map(|n| n.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let launch_time = inst
            .launch_time()
            .and_then(|t| DateTime::from_timestamp(t.secs(), t.subsec_nanos()));
        let public_ip = inst.public_ip_address().map(str::to_string);
        Ok(Some(InstanceDesc {
            state,
            launch_time,
            public_ip,
        }))
    }

    async fn start_instances(&self, instance_id: &str) -> Result<(), String> {
        self.client
            .start_instances()
            .instance_ids(instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_err)
    }

    async fn stop_instances(&self, instance_id: &str) -> Result<(), String> {
        self.client
            .stop_instances()
            .instance_ids(instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_err)
    }

    async fn daily_start_is_off(&self) -> bool {
        crate::owner_stop::daily_start_is_off_with_config(&self.sdk_config).await
    }
}

pub struct SdkSsm {
    /// `pub(crate)` since 2026-10-20 so the deploy-watchdog reads the same
    /// holiday-stop marker through [`holiday_stop_is_today`] instead of a copy.
    pub(crate) client: aws_sdk_ssm::Client,
}

impl SsmApi for SdkSsm {
    async fn get_parameter(&self, name: &str) -> Result<String, String> {
        let resp = self
            .client
            .get_parameter()
            .name(name)
            .send()
            .await
            .map_err(sdk_err)?;
        // legacy: `resp.get("Parameter", {}).get("Value") or ""`.
        Ok(resp
            .parameter()
            .and_then(|p| p.value())
            .unwrap_or_default()
            .to_string())
    }
}

pub struct SdkSns {
    client: aws_sdk_sns::Client,
}

impl SnsApi for SdkSns {
    async fn publish(
        &self,
        topic_arn: &str,
        subject: &str,
        message: &str,
        with_portal_entry: bool,
    ) -> Result<(), String> {
        let mut request = self
            .client
            .publish()
            .topic_arn(topic_arn)
            .subject(subject)
            .message(message);
        if with_portal_entry {
            let marker = aws_sdk_sns::types::MessageAttributeValue::builder()
                .data_type("String")
                .string_value(crate::telegram_webhook::PORTAL_MARKER_VALUE)
                .build()
                .map_err(|e| e.to_string())?;
            request = request.message_attributes(crate::telegram_webhook::PORTAL_MARKER, marker);
        }
        let output = request.send().await.map_err(sdk_err)?;
        if subject == crate::telegram_webhook::START_NOTICE_SUBJECT {
            if let Some(id) = crate::logging::sns_message_id(output.message_id()) {
                info!(
                    sns_message_id = id,
                    operator_entry_tagged = with_portal_entry,
                    "SNS accepted morning start notice"
                );
            } else {
                // SNS accepted the request. Retrying just for a receipt could send a duplicate.
                warn!(
                    operator_entry_tagged = with_portal_entry,
                    "SNS accepted morning start notice without a usable MessageId"
                );
            }
        }
        Ok(())
    }
}

/// Entry point for the thin bin. UNPROVEN until deploy: the live AWS legs
/// run only in a real Lambda invoke.
pub async fn handle(event: Value) -> Result<Value, Error> {
    let env = WatchdogEnv::from_process_env();
    let config = crate::clients::sdk_config().await;
    let ec2 = SdkEc2 {
        client: crate::clients::ec2(&config),
        sdk_config: config.clone(),
    };
    let ssm = SdkSsm {
        client: crate::clients::ssm(&config),
    };
    let sns = SdkSns {
        client: crate::clients::sns(&config),
    };
    // Every other mode goes to `run_watchdog` unchanged.
    let mode = event.get("mode").and_then(Value::as_str).unwrap_or("check");
    if mode != "address_check" && mode != "muhurat_check" {
        return run_watchdog(&event, &env, &ec2, &ssm, &sns, Utc::now())
            .await
            .map_err(Error::from);
    }
    let watched = if mode == "muhurat_check" {
        Some(run_watchdog(&event, &env, &ec2, &ssm, &sns, Utc::now()).await)
    } else {
        None
    };
    let address_env = crate::address_check::AddressEnv::from_lookup(|k| std::env::var(k).ok());
    let addresses = crate::address_check::SdkAddresses::new(crate::clients::ec2(&config));
    let checked =
        crate::address_check::run_address_check(&address_env, &ec2, &ssm, &addresses, Utc::now())
            .await;
    match watched {
        // Both ran. The Muhurat result is the reply and its error wins; each
        // error is already logged with its code.
        Some(watched) => {
            let out = watched.map_err(Error::from)?;
            checked.map_err(Error::from)?;
            Ok(out)
        }
        None => checked.map_err(Error::from),
    }
}

// ---------------------------------------------------------------------------
// Tests — 1:1 port of deploy/aws/lambda/start-watchdog/test_handler.py
// (31 tests; same names, same fixtures, same assertions).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::cell::RefCell;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid test timestamp")
    }

    // Inside the scheduled check window (03:00-04:00 UTC = 08:30-09:30 IST).
    fn in_window_now() -> DateTime<Utc> {
        utc(2026, 6, 10, 3, 15)
    }
    fn on_time_launch() -> DateTime<Utc> {
        utc(2026, 6, 10, 3, 1)
    }
    fn late_launch() -> DateTime<Utc> {
        utc(2026, 6, 10, 3, 13) // 08:43 IST
    }

    struct Published {
        with_portal_entry: bool,
        topic: String,
        subject: String,
        message: String,
    }

    #[derive(Default)]
    struct FakeSns {
        published: RefCell<Vec<Published>>,
    }

    impl SnsApi for FakeSns {
        async fn publish(
            &self,
            topic_arn: &str,
            subject: &str,
            message: &str,
            with_portal_entry: bool,
        ) -> Result<(), String> {
            self.published.borrow_mut().push(Published {
                with_portal_entry,
                topic: topic_arn.to_string(),
                subject: subject.to_string(),
                message: message.to_string(),
            });
            Ok(())
        }
    }

    struct FakeEc2 {
        state: Option<String>,
        launch_time: Option<DateTime<Utc>>,
        start_raises: bool,
        start_error_text: String,
        stop_raises: bool,
        public_ip: Option<String>,
        /// The 08:30 start rule is switched off.
        schedule_off: bool,
        start_calls: RefCell<Vec<String>>,
        stop_calls: RefCell<Vec<String>>,
    }

    impl FakeEc2 {
        fn new(state: Option<&str>) -> Self {
            Self {
                state: state.map(str::to_string),
                launch_time: None,
                start_raises: false,
                start_error_text: "AccessDenied".to_string(),
                stop_raises: false,
                public_ip: None,
                schedule_off: false,
                start_calls: RefCell::new(Vec::new()),
                stop_calls: RefCell::new(Vec::new()),
            }
        }
        fn launch(mut self, t: DateTime<Utc>) -> Self {
            self.launch_time = Some(t);
            self
        }
        fn ip(mut self, ip: &str) -> Self {
            self.public_ip = Some(ip.to_string());
            self
        }
        fn start_raises(mut self) -> Self {
            self.start_raises = true;
            self
        }
        /// Refuse the start with a specific AWS error text, so tests can drive
        /// the capacity-refusal branch with the real API error code.
        fn start_raises_with(mut self, error_text: &str) -> Self {
            self.start_raises = true;
            self.start_error_text = error_text.to_string();
            self
        }
        fn stop_raises(mut self) -> Self {
            self.stop_raises = true;
            self
        }
    }

    impl Ec2Api for FakeEc2 {
        async fn describe(&self, _instance_id: &str) -> Result<Option<InstanceDesc>, String> {
            let Some(state) = &self.state else {
                return Err("boom".to_string());
            };
            Ok(Some(InstanceDesc {
                state: state.clone(),
                launch_time: self.launch_time,
                public_ip: self.public_ip.clone(),
            }))
        }

        async fn start_instances(&self, instance_id: &str) -> Result<(), String> {
            if self.start_raises {
                return Err(self.start_error_text.clone());
            }
            self.start_calls.borrow_mut().push(instance_id.to_string());
            Ok(())
        }

        async fn stop_instances(&self, instance_id: &str) -> Result<(), String> {
            if self.stop_raises {
                return Err("AccessDenied".to_string());
            }
            self.stop_calls.borrow_mut().push(instance_id.to_string());
            Ok(())
        }

        async fn daily_start_is_off(&self) -> bool {
            self.schedule_off
        }
    }

    /// SSM fake keyed on the parameter NAME (2026-10-21), so the keep-alive,
    /// holiday, budget-stop and drain-hold parameters are distinct: a value
    /// set for one is never what another read receives.
    struct FakeSsm {
        values: std::collections::HashMap<String, String>,
        raises: bool,
    }

    impl FakeSsm {
        /// No parameter exists (every read is ParameterNotFound).
        fn empty() -> Self {
            Self {
                values: std::collections::HashMap::new(),
                raises: false,
            }
        }
        fn raising() -> Self {
            Self {
                raises: true,
                ..Self::empty()
            }
        }
        fn set(mut self, name: &str, value: &str) -> Self {
            self.values.insert(name.to_string(), value.to_string());
            self
        }
        fn keep_alive(self, value: &str) -> Self {
            self.set(DEFAULT_KEEP_ALIVE_PARAM, value)
        }
        fn holiday(self, value: &str) -> Self {
            self.set(DEFAULT_HOLIDAY_STOP_PARAM, value)
        }
        fn budget(self, value: &str) -> Self {
            self.set(crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM, value)
        }
        fn drain_hold(self, value: &str) -> Self {
            self.set(crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM, value)
        }
    }

    impl SsmApi for FakeSsm {
        async fn get_parameter(&self, name: &str) -> Result<String, String> {
            if self.raises {
                return Err("AccessDenied".to_string());
            }
            self.values
                .get(name)
                .cloned()
                .ok_or_else(|| "ParameterNotFound".to_string())
        }
    }

    fn test_env() -> WatchdogEnv {
        WatchdogEnv {
            instance_id: "i-0test".to_string(),
            alerts_topic_arn: "arn:aws:sns:ap-south-1:1:tv-prod-alerts".to_string(),
            operator_portal_url: crate::telegram_webhook::portal_web_app_url(Some(
                "https://portal.example.org/",
            )),
            keep_alive_param: DEFAULT_KEEP_ALIVE_PARAM.to_string(),
            holiday_stop_param: DEFAULT_HOLIDAY_STOP_PARAM.to_string(),
            budget_stop_param: crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM.to_string(),
            owner_stop_param: crate::owner_stop::DEFAULT_OWNER_STOP_PARAM.to_string(),
            drain_hold_param: crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM.to_string(),
            muhurat_sessions: String::new(),
        }
    }

    /// Quote 69 row 10: the owner's stop is obeyed by every start this Lambda
    /// makes, silently, and never past the next 08:30 start unless that start
    /// is switched off.
    #[tokio::test]
    async fn test_owner_stop_holds_every_start_until_the_next_0830() {
        // Wednesday 2026-06-10: the 08:45 check and its 09:00 retry. The box
        // was last launched at 08:31 IST on `launched`.
        for (note, launched, schedule_off, held) in [
            // Pressed since today's 08:30, the schedule on or off.
            (Some("2026-06-10"), 10, false, true),
            (Some("2026-06-10"), 10, true, true),
            // Pressed yesterday: today's 08:30 start ended it, and a start
            // that failed is still repaired.
            (Some("2026-06-09"), 9, false, false),
            // Yesterday, and the 08:30 start is switched off.
            (Some("2026-06-09"), 9, true, true),
            // An old note: the box was started since, so switching the
            // schedule off now (a budget stop does too) does not revive it.
            (Some("2026-06-08"), 9, true, false),
            // The owner pressed Start, or never pressed Stop.
            (Some(crate::owner_stop::OWNER_STARTED), 9, true, false),
            (None, 9, true, false),
        ] {
            let ssm = match note {
                Some(day) => FakeSsm::empty().set(crate::owner_stop::DEFAULT_OWNER_STOP_PARAM, day),
                None => FakeSsm::empty(),
            };
            for now in [in_window_now(), utc(2026, 6, 10, 3, 30)] {
                let mut ec2 = FakeEc2::new(Some("stopped")).launch(utc(2026, 6, launched, 3, 1));
                ec2.schedule_off = schedule_off;
                let sns = FakeSns::default();
                let row = (note, launched, schedule_off, now);
                assert_eq!(
                    owner_stop_holds(&ec2, &ssm, &test_env(), now).await,
                    held,
                    "{row:?}"
                );
                let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, now).await;
                assert_eq!(ec2.start_calls.borrow().is_empty(), held, "{row:?}");
                assert_eq!(out["skipped"] == "owner_stop", held, "{row:?}");
                if held {
                    assert!(sns.published.borrow().is_empty(), "{row:?}");
                }
            }
        }
        // An unreadable launch time is no proof of an owner's stop.
        let old = FakeSsm::empty().set(crate::owner_stop::DEFAULT_OWNER_STOP_PARAM, "2026-06-09");
        let mut ec2 = FakeEc2::new(Some("stopped"));
        ec2.schedule_off = true;
        assert!(!owner_stop_holds(&ec2, &old, &test_env(), in_window_now()).await);
        // The 08:30 message says a start was triggered: not while it is off.
        for (schedule_off, published) in [(false, true), (true, false)] {
            let mut ec2 = FakeEc2::new(Some("stopped")).launch(utc(2026, 6, 9, 3, 1));
            ec2.schedule_off = schedule_off;
            let sns = FakeSns::default();
            let out = run(json!({"mode": "ping"}), &ec2, &old, &sns, in_window_now()).await;
            assert_eq!(out["published"], json!(published));
        }
        // The Muhurat start: Sunday 2026-11-08, inside the box window.
        for (day, started) in [("2026-11-08", false), ("2026-11-06", true)] {
            let ssm = FakeSsm::empty().set(crate::owner_stop::DEFAULT_OWNER_STOP_PARAM, day);
            let ec2 = FakeEc2::new(Some("stopped"));
            let sns = FakeSns::default();
            let out = run_muhurat(MUHURAT, &ec2, &ssm, &sns, utc(2026, 11, 8, 8, 0)).await;
            assert_eq!(out["started"], json!(started), "{day}");
        }
    }

    /// The legacy `_wire` fake wired boto3.client("ssm") to the SNS fake, so
    /// SSM reads in those tests raised AttributeError -> the fail-open catch
    /// arm. A raising FakeSsm reproduces that exactly.
    async fn run(
        event: Value,
        ec2: &FakeEc2,
        ssm: &FakeSsm,
        sns: &FakeSns,
        now: DateTime<Utc>,
    ) -> Value {
        run_watchdog(&event, &test_env(), ec2, ssm, sns, now)
            .await
            .expect("run_watchdog")
    }

    #[tokio::test]
    async fn test_ping_publishes_positive_signal() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).ip("13.200.1.2");
        let out = run(
            json!({"mode": "ping"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["published"], json!(true));
        let published = sns.published.borrow();
        assert_eq!(published.len(), 1);
        assert!(
            published[0]
                .subject
                .to_lowercase()
                .contains("start triggered")
        );
        assert_eq!(
            published[0].topic,
            "arn:aws:sns:ap-south-1:1:tv-prod-alerts"
        );
        // Stale-wording regression lock: the schedule is 08:30 IST, not 08:00.
        assert!(published[0].message.contains("8:30"));
        assert!(!published[0].message.contains("08:00"));
    }

    /// Regression (2026-11-07): no "start triggered, app should report live"
    /// on a weekday NSE holiday (Tue 2026-11-10 08:30 IST) or while a budget
    /// stop holds this month; a normal weekday still sends it.
    #[tokio::test]
    async fn test_regression_ping_silent_on_holiday_and_budget_stop() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).ip("13.200.1.2");
        let out = run(
            json!({"mode": "ping"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            utc(2026, 11, 10, 3, 0),
        )
        .await;
        assert_eq!(out["published"], json!(false));
        assert_eq!(out["skipped"], json!("non_trading_day"));

        let out = run(
            json!({"mode": "ping"}),
            &ec2,
            &FakeSsm::empty().budget("2026-06"),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["published"], json!(false));
        assert_eq!(out["skipped"], json!("budget_stop"));
        assert!(sns.published.borrow().is_empty());

        let out = run(
            json!({"mode": "ping"}),
            &ec2,
            &FakeSsm::empty().budget("2026-05"),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(
            out["published"],
            json!(true),
            "a stale latch never silences it"
        );
    }

    #[tokio::test]
    async fn start_notice_uses_the_canonical_portal_without_needing_a_public_ip() {
        let sns = FakeSns::default();
        let out = run(
            json!({"mode": "ping"}),
            &FakeEc2::new(None),
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["published"], true);
        let published = sns.published.borrow();
        assert_eq!(published.len(), 1);
        let start = &published[0];
        assert_eq!(start.subject, crate::telegram_webhook::START_NOTICE_SUBJECT);
        assert!(start.with_portal_entry);
        assert!(start.message.contains("https://portal.example.org/"));
        assert!(start.message.contains("tap Open Tickvault"));
        assert!(!start.message.contains("http://"));
    }

    #[tokio::test]
    async fn start_notice_without_a_portal_still_sends_without_any_link_or_button() {
        let mut env = test_env();
        env.operator_portal_url = None;
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).ip("203.0.113.1");
        let out = run_watchdog(
            &json!({"mode":"ping"}),
            &env,
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await
        .unwrap();
        assert_eq!(out["published"], true);
        let published = sns.published.borrow();
        let start = &published[0];
        assert!(start.message.contains("8:30 AM IST"));
        assert!(!start.message.contains("http"));
        assert!(!start.with_portal_entry);
    }

    #[tokio::test]
    async fn start_notice_with_no_topic_reports_that_it_was_not_published() {
        let mut env = test_env();
        env.alerts_topic_arn.clear();
        let sns = FakeSns::default();
        let out = run_watchdog(
            &json!({"mode":"ping"}),
            &env,
            &FakeEc2::new(None),
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await
        .unwrap();
        assert_eq!(out["published"], false);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_check_running_on_time_stays_silent() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(on_time_launch());
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(false));
        assert!(sns.published.borrow().is_empty()); // no spam on a healthy box
    }

    #[tokio::test]
    async fn test_check_running_late_launch_pages_warning() {
        // 2026-06-10 masking case: manual 08:43 start beat the 08:45 check —
        // the box is running, but the 08:30 auto-start FAILED.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(late_launch());
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_started"], json!(false));
        assert!(ec2.start_calls.borrow().is_empty()); // running box never re-started
        assert!(sns.published.borrow()[0].subject.contains("started late"));
    }

    #[tokio::test]
    async fn test_check_running_late_launch_outside_window_stays_silent() {
        // A manual `mode=check` in the afternoon must not misread an
        // afternoon manual start as 'late' — the window is 03:xx UTC only.
        let sns = FakeSns::default();
        let afternoon = utc(2026, 6, 10, 12, 0);
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 6, 10, 11, 30));
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            afternoon,
        )
        .await;
        assert_eq!(out["alerted"], json!(false));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_check_stopped_self_starts_and_pages() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["state"], json!("stopped"));
        assert_eq!(out["self_started"], json!(true));
        assert_eq!(*ec2.start_calls.borrow(), vec!["i-0test".to_string()]);
        let published = sns.published.borrow();
        assert!(published[0].subject.contains("FAILED"));
        assert!(published[0].subject.contains("started the box itself"));
    }

    #[test]
    fn test_classify_start_failure_detects_capacity_refusal() {
        // The bare API error code.
        assert_eq!(
            classify_start_failure("InsufficientInstanceCapacity"),
            StartFailureKind::CapacityRefusal
        );
        // Wrapped in SDK envelope text, which is how it actually arrives.
        assert_eq!(
            classify_start_failure(
                "service error: unhandled error: InsufficientInstanceCapacity: We currently \
                 do not have sufficient t4g.medium capacity in the Availability Zone you \
                 requested (ap-south-1a)."
            ),
            StartFailureKind::CapacityRefusal
        );
        // Case-insensitive: SDK versions differ in how they echo the code.
        assert_eq!(
            classify_start_failure("insufficientinstancecapacity"),
            StartFailureKind::CapacityRefusal
        );
    }

    #[test]
    fn test_classify_start_failure_other_errors_are_not_capacity() {
        // These are RETRYABLE — misclassifying them as capacity would send the
        // operator chasing a zone move for a permissions problem.
        for other in [
            "AccessDenied",
            "UnauthorizedOperation",
            "RequestLimitExceeded",
            "IncorrectInstanceState",
            "connection timed out",
            "",
        ] {
            assert_eq!(
                classify_start_failure(other),
                StartFailureKind::Other,
                "{other:?} must NOT be classified as a capacity refusal"
            );
        }
    }

    #[test]
    fn test_start_attempt_started_predicate() {
        assert!(StartAttempt::Started.started());
        assert!(!StartAttempt::Failed(StartFailureKind::CapacityRefusal).started());
        assert!(!StartAttempt::Failed(StartFailureKind::Other).started());
    }

    #[tokio::test]
    async fn test_check_stopped_capacity_refusal_pages_zone_move_not_press_start() {
        // Regression: 2026-08-10 — a capacity refusal used to page "press
        // 'Start instance'", which fails identically because a stopped
        // instance can only restart in its own zone. Three days of downtime
        // (2026-08-06 -> 08) were spent following that advice.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped")).start_raises_with(
            "InsufficientInstanceCapacity: We currently do not have sufficient capacity \
             in the Availability Zone you requested.",
        );
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;

        assert_eq!(out["action"], json!("start_refused_no_capacity"));
        assert_eq!(out["remedy"], json!("move_availability_zone"));

        let published = sns.published.borrow();
        assert_eq!(
            published.len(),
            1,
            "exactly one page for a capacity refusal"
        );
        let page = &published[0];
        assert!(
            page.subject.contains("no machines free"),
            "subject must name the real cause, got: {}",
            page.subject
        );
        // The whole point: it must NOT repeat the useless advice.
        assert!(
            !page.message.contains("start-instances"),
            "must NOT tell the operator to retry the start — it cannot succeed"
        );
        assert!(
            page.message.contains("zone"),
            "must name the zone move as the remedy"
        );
        assert!(
            page.message.contains("snapshot"),
            "must warn that the disk does not follow the move"
        );
    }

    #[test]
    fn test_is_start_retry_covers_0850_to_0915_ist_only() {
        for (h, m, retry) in [
            (3, 0, false),
            (3, 15, false), // the paging 08:45 IST check
            (3, 19, false), // still that check (jitter, Lambda's own retry)
            (3, 20, true),
            (3, 45, true), // 09:15 IST
            (3, 49, true),
            (3, 50, false),
            (2, 30, false),
            (4, 30, false),
        ] {
            assert_eq!(is_start_retry(utc(2026, 6, 10, h, m)), retry, "{h}:{m:02}");
        }
    }

    #[tokio::test]
    async fn test_regression_every_check_until_0915_ist_starts_a_box_still_down() {
        for minute in [15, 20, 25, 30, 35, 40, 45] {
            let sns = FakeSns::default();
            let ec2 = FakeEc2::new(Some("stopped"));
            let out = run(
                json!({"mode": "check"}),
                &ec2,
                &FakeSsm::empty(),
                &sns,
                utc(2026, 6, 10, 3, minute),
            )
            .await;
            assert_eq!(out["self_started"], json!(true), "03:{minute}");
            assert_eq!(ec2.start_calls.borrow().len(), 1, "03:{minute}");
            // Only the 08:45 check pages.
            let pages = usize::from(minute == 15);
            assert_eq!(sns.published.borrow().len(), pages, "03:{minute}");
        }
    }

    #[tokio::test]
    async fn test_regression_refused_retry_does_not_page_again() {
        for error_text in ["InsufficientInstanceCapacity", "AccessDenied"] {
            let sns = FakeSns::default();
            let ec2 = FakeEc2::new(Some("stopped")).start_raises_with(error_text);
            let out = run(
                json!({"mode": "check"}),
                &ec2,
                &FakeSsm::empty(),
                &sns,
                utc(2026, 6, 10, 3, 25),
            )
            .await;
            assert_eq!(out["self_started"], json!(false), "{error_text}");
            assert_eq!(out["retry"], json!(true), "{error_text}");
            assert!(sns.published.borrow().is_empty(), "{error_text}");
        }
    }

    #[tokio::test]
    async fn test_regression_retry_leaves_a_box_the_first_check_started_alone() {
        // The 08:45 check started it, so its launch time is "late": a retry
        // must not send the "started late" page on top.
        for state in ["running", "pending", "stopping"] {
            let sns = FakeSns::default();
            let ec2 = FakeEc2::new(Some(state)).launch(utc(2026, 6, 10, 3, 16));
            let out = run(
                json!({"mode": "check"}),
                &ec2,
                &FakeSsm::empty(),
                &sns,
                utc(2026, 6, 10, 3, 20),
            )
            .await;
            assert_eq!(out["alerted"], json!(false), "{state}");
            assert!(ec2.start_calls.borrow().is_empty(), "{state}");
            assert!(sns.published.borrow().is_empty(), "{state}");
        }
    }

    #[tokio::test]
    async fn test_retry_respects_the_budget_stop_and_holiday_marker_silently() {
        for (ssm, skipped) in [
            (FakeSsm::empty().budget("2026-06"), "budget_stop"),
            (FakeSsm::empty().holiday("2026-06-10"), "holiday_stop"),
        ] {
            let sns = FakeSns::default();
            let ec2 = FakeEc2::new(Some("stopped"));
            let now = utc(2026, 6, 10, 3, 30);
            let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, now).await;
            assert_eq!(out["skipped"], json!(skipped));
            assert!(ec2.start_calls.borrow().is_empty(), "{skipped}");
            assert!(sns.published.borrow().is_empty(), "{skipped}");
        }
    }

    #[tokio::test]
    async fn test_check_stopped_self_start_failure_still_pages_manual() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped")).start_raises();
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_started"], json!(false));
        let published = sns.published.borrow();
        assert!(published[0].subject.contains("manual start NEEDED NOW"));
        assert!(published[0].message.contains("start-instances"));
    }

    #[tokio::test]
    async fn test_check_describe_error_treated_as_not_running() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(None); // describe raises
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            in_window_now(),
        )
        .await;
        // An error means we can't confirm 'running' -> must alert, not stay
        // silent.
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["state"], json!("unknown"));
    }

    // -----------------------------------------------------------------------
    // NSE-holiday intentional-stop marker (2026-07-07 round-3 review fix).
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_check_stopped_holiday_marker_today_stays_silent_no_start() {
        // Marker == today's IST date -> intentional holiday stop: no
        // self-start, no Critical page. in_window_now is 08:45 IST 2026-06-10.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::empty().holiday("2026-06-10");
        let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, in_window_now()).await;
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["self_started"], json!(false));
        assert_eq!(out["skipped"], json!("holiday_stop"));
        assert!(ec2.start_calls.borrow().is_empty()); // the restart war never begins
        assert!(sns.published.borrow().is_empty()); // no false Critical page
    }

    #[tokio::test]
    async fn test_check_stopped_on_nse_holiday_without_marker_stays_silent_no_start() {
        // Tue 2026-11-10 is an NSE holiday; 03:15 UTC = 08:45 IST. The holiday
        // marker is missing (its write failed, or the 08:30 start never ran):
        // the calendar alone must keep the box stopped and the pager quiet.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::empty();
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &ssm,
            &sns,
            utc(2026, 11, 10, 3, 15),
        )
        .await;
        assert_eq!(out["self_started"], json!(false));
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["skipped"], json!("non_trading_day"));
        assert!(ec2.start_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
        // The trading day after it still self-heals with no marker.
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &ssm,
            &sns,
            utc(2026, 11, 11, 3, 15),
        )
        .await;
        assert_eq!(out["self_started"], json!(true));
    }

    #[tokio::test]
    async fn test_check_stopped_stale_holiday_marker_still_self_starts() {
        // A previous holiday's marker never matches today -> normal self-heal.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::empty().holiday("2026-06-09"); // yesterday's holiday
        let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, in_window_now()).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_started"], json!(true));
        assert_eq!(*ec2.start_calls.borrow(), vec!["i-0test".to_string()]);
    }

    /// 2026-10-20: `holiday_stop_is_today` directly, the read the
    /// deploy-watchdog now shares (moved here from `deploy_watchdog.rs`, next
    /// to the checks above that drive it through `run`). The marker blocks
    /// only on today's IST date; an older, empty, missing or unreadable
    /// marker fails open.
    #[tokio::test]
    async fn holiday_marker_blocks_only_on_todays_ist_date() {
        // 2026-10-20 03:10 UTC = 08:40 IST on the NSE holiday.
        let now = utc(2026, 10, 20, 3, 10);
        for (ssm, blocks) in [
            (FakeSsm::empty().holiday("2026-10-20"), true),
            (FakeSsm::empty().holiday(" 2026-10-20\n"), true),
            (FakeSsm::empty().holiday("2026-10-19"), false),
            (FakeSsm::empty().holiday("2026-10-02"), false),
            (FakeSsm::empty().holiday(""), false),
            (FakeSsm::empty(), false),
            (FakeSsm::raising(), false),
        ] {
            assert_eq!(
                holiday_stop_is_today(&ssm, DEFAULT_HOLIDAY_STOP_PARAM, now).await,
                blocks,
                "marker {:?} (raises: {})",
                ssm.values,
                ssm.raises
            );
        }
    }

    // -----------------------------------------------------------------------
    // Budget-stop latch (audit PR30). FakeSsm is keyed on the parameter
    // name (2026-10-21), so "2026-06" is the latch for June and only the
    // latch read receives it.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_budget_stop_is_this_month_latch_skips_the_self_start() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::empty().budget("2026-06");
        let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, in_window_now()).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_started"], json!(false));
        assert_eq!(out["skipped"], json!("budget_stop"));
        assert!(ec2.start_calls.borrow().is_empty()); // the budget stop holds
        // One short note, never the Critical "box down" page.
        let published = sns.published.borrow();
        assert_eq!(published.len(), 1);
        assert!(published[0].subject.contains("budget stop holds"));
        assert!(
            published[0]
                .message
                .contains("budget stop for 2026-06 holds")
        );
    }

    #[tokio::test]
    async fn test_budget_stop_is_this_month_last_months_latch_still_self_starts() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::empty().budget("2026-05");
        let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, in_window_now()).await;
        assert_eq!(out["self_started"], json!(true));
        assert_eq!(*ec2.start_calls.borrow(), vec!["i-0test".to_string()]);
    }

    #[tokio::test]
    async fn test_budget_stop_is_this_month_fails_open_on_a_read_error() {
        assert!(
            !budget_stop_is_this_month(
                &FakeSsm::raising(),
                crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM,
                in_window_now()
            )
            .await
        );
    }

    #[tokio::test]
    async fn test_check_stopped_marker_read_error_still_self_starts() {
        // FAIL-OPEN: an unreadable marker (missing param / AccessDenied) must
        // never suppress the trading-day 08:45 rescue.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let ssm = FakeSsm::raising();
        let out = run(json!({"mode": "check"}), &ec2, &ssm, &sns, in_window_now()).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_started"], json!(true));
        assert_eq!(*ec2.start_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("started the box itself")
        );
    }

    // Stop-check window: 00:50 IST Tue-Sat = 19:20 UTC Mon-Fri; the stop
    // trigger is 19:05 UTC (00:35 IST).
    // 2026-12-27 (Quote 71, MCX Choice B): moved from 11:00/11:15 UTC
    // (16:30/16:45 IST) to 19:05/19:20 UTC (00:35/00:50 IST Tue-Sat).
    fn stop_check_now() -> DateTime<Utc> {
        utc(2026, 6, 10, 19, 20) // Thu 00:50 IST — the Wed stop_check slot
    }
    fn morning_launch() -> DateTime<Utc> {
        utc(2026, 6, 10, 3, 13) // Wed 08:43 IST — since morning
    }
    fn evening_launch() -> DateTime<Utc> {
        utc(2026, 6, 10, 19, 16) // manual Thu 00:46 IST — AFTER the 00:35 stop
    }

    #[tokio::test]
    async fn test_stop_check_stopped_box_stays_silent() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run(
            json!({"mode": "stop_check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            stop_check_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(false));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_running_since_morning_self_stops_and_pages() {
        // 2026-06-10 incident: the scheduled stop silently failed; box (up since
        // 08:43) still running. The 16:45 stop_check must stop it + page.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let out = run(
            json!({"mode": "stop_check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            stop_check_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("stopped the box itself")
        );
        // 2026-12-24: the curfew stops an evening start after its grace, so the
        // page must not promise it is left running.
        let page = sns.published.borrow()[0].message.clone();
        assert!(!page.contains("never auto-stopped"), "{page}");
        assert!(
            page.contains(&format!(
                "stopped again after about {CURFEW_START_GRACE_MINUTES} minutes unless keep-alive"
            )),
            "{page}"
        );
    }

    #[tokio::test]
    async fn test_stop_check_manual_evening_session_is_never_touched() {
        // Operator lock: out-of-window runs are manual + deliberate. A box
        // launched AFTER the stop trigger must be left alone, silently.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(evening_launch());
        let out = run(
            json!({"mode": "stop_check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            stop_check_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_unknown_launch_pages_but_never_stops() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"));
        let out = run(
            json!({"mode": "stop_check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            stop_check_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(false));
        // fail-safe: never kill a possible manual session
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow()[0].subject.contains("still running"));
    }

    #[tokio::test]
    async fn test_stop_check_self_stop_failure_pages_manual() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"))
            .launch(morning_launch())
            .stop_raises();
        let out = run(
            json!({"mode": "stop_check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            stop_check_now(),
        )
        .await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(false));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("manual stop NEEDED")
        );
    }

    #[tokio::test]
    async fn test_default_mode_is_check() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(on_time_launch());
        let out = run(json!({}), &ec2, &FakeSsm::raising(), &sns, in_window_now()).await;
        assert_eq!(out["mode"], json!("check"));
    }

    // -----------------------------------------------------------------------
    // Curfew guard (mode="curfew_check") — operator directive 2026-07-03.
    // -----------------------------------------------------------------------

    // Fri 2026-07-03 01:51 IST = Thu 2026-07-02 20:21 UTC — out-of-hours night
    // after the 00:35 IST (19:05 UTC) Quote 71 stop.
    fn curfew_night_now() -> DateTime<Utc> {
        utc(2026, 7, 2, 20, 21)
    }
    // Launched hours earlier (17:30 IST) — well past the 45-min grace.
    fn curfew_old_launch() -> DateTime<Utc> {
        utc(2026, 7, 2, 12, 0)
    }
    // Launched 20 min before now — inside the 45-min grace window.
    fn curfew_fresh_launch() -> DateTime<Utc> {
        utc(2026, 7, 2, 20, 1)
    }
    // Tue 2026-06-30 10:00 IST = 04:30 UTC — mid-market, guard must not act.
    fn market_hours_now() -> DateTime<Utc> {
        utc(2026, 6, 30, 4, 30)
    }
    // Sat 2026-07-04 11:00 IST = 05:30 UTC — weekend, guard active all day.
    fn weekend_now() -> DateTime<Utc> {
        utc(2026, 7, 4, 5, 30)
    }

    #[tokio::test]
    async fn test_curfew_running_no_override_out_of_hours_stops_and_pages() {
        // The 23:51 incident: box left running at night, no keep-alive -> STOP.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        let published = sns.published.borrow();
        assert!(published[0].subject.contains("Curfew auto-stop"));
        assert!(published[0].message.contains("💤"));
        assert!(published[0].message.contains("keep-alive"));
    }

    #[tokio::test]
    async fn test_curfew_keep_alive_override_skips() {
        // Explicit keep-alive in the future -> the operator WANTS it running.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().keep_alive("2026-07-03T06:00:00+05:30"); // tomorrow 6 AM IST
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &ssm,
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["skipped"], json!("keep_alive"));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_expired_keep_alive_still_stops() {
        // A keep-alive that already lapsed no longer protects the box.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().keep_alive("2026-07-02T20:00:00+05:30"); // 8 PM IST — past
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &ssm,
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
    }

    #[tokio::test]
    async fn test_curfew_naive_keep_alive_is_interpreted_as_ist() {
        // Operator pastes a plain IST timestamp with no offset — honored.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().keep_alive("2026-07-03T06:00:00"); // naive -> IST -> future
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &ssm,
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["skipped"], json!("keep_alive"));
    }

    #[test]
    fn test_parse_keep_alive_minute_precision_matches_legacy_oracle() {
        // Oracle: the legacy runtime datetime.fromisoformat (lambda runtime legacy 3.12)
        // ACCEPTS minute-precision forms — verified 2026-07-18:
        //   '2026-07-03T06:00'        -> datetime(2026, 7, 3, 6, 0)
        //   '2026-07-03 06:00'        -> datetime(2026, 7, 3, 6, 0)
        //   '2026-07-03T06:00+05:30'  -> datetime(..., tzinfo=+05:30)
        //   '2026-07-03T06:00+0530'   -> datetime(..., tzinfo=+05:30)
        //   '2026-07-03T06:00Z'       -> datetime(..., tzinfo=UTC)
        // Naive forms are the operator's plain IST paste -> 06:00 IST
        // == 00:30 UTC.
        let ist_0030_utc = utc(2026, 7, 3, 0, 30);
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03 06:00"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00+05:30"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03 06:00+0530"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00Z"),
            Some(utc(2026, 7, 3, 6, 0))
        );
    }

    #[test]
    fn test_parse_keep_alive_hour_only_matches_legacy_312_oracle() {
        // Oracle: legacy 3.11+/3.12 fromisoformat ALSO accepts hour-only
        // times (rejected in <=3.10; the lambda runtime is legacy 3.12) —
        // verified 2026-07-18:
        //   '2026-07-03T06'        -> datetime(2026, 7, 3, 6, 0)
        //   '2026-07-03 06'        -> datetime(2026, 7, 3, 6, 0)
        //   '2026-07-03T06+05:30'  -> datetime(..., tzinfo=+05:30)
        //   '2026-07-03T06Z'       -> datetime(..., tzinfo=UTC)
        let ist_0030_utc = utc(2026, 7, 3, 0, 30);
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03 06"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06+05:30"),
            Some(ist_0030_utc)
        );
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06Z"),
            Some(utc(2026, 7, 3, 6, 0))
        );
    }

    #[test]
    fn test_parse_keep_alive_garbage_still_rejected() {
        // Garbage must keep returning None — the curfew guard stays armed.
        for garbage in [
            "not-a-timestamp",
            "2026-07-03Tgarbage",
            "2026-07-03T99:99",
            "2026-13-40T06:00",
            "T06:00",
            "",
            // Leap-second `:60` — legacy fromisoformat raises
            // "ValueError: second must be in 0..59" (oracle-verified);
            // chrono would otherwise accept it as nanosecond >= 1e9.
            "2026-07-03T23:59:60",
            "2026-06-30 23:59:60.5",
        ] {
            assert_eq!(parse_keep_alive_timestamp(garbage), None, "{garbage:?}");
        }
    }

    #[test]
    fn test_parse_keep_alive_accepted_parity_vectors_match_legacy_oracle() {
        // Differential-sweep ACCEPTED-PARITY set (legacy 3.12 oracle,
        // 2026-07-18): every shape below is accepted by BOTH legacy
        // fromisoformat and this parser, with identical values.
        let ist_0030_utc = utc(2026, 7, 3, 0, 30);
        for accepted in [
            // Any single separator char (legacy 3.11+ rule) — lowercase
            // 't', 'x', even a digit — all normalize to the same instant.
            "2026-07-03t06:00",
            "2026-07-03x06:00",
            "2026-07-03606:00",
        ] {
            assert_eq!(
                parse_keep_alive_timestamp(accepted),
                Some(ist_0030_utc),
                "{accepted:?}"
            );
        }
        // Hour-only offset "+05" (the legacy runtime reads +05:00).
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00:00+05"),
            Some(utc(2026, 7, 3, 1, 0))
        );
        // Basic 4-digit offset without a colon, negative sign.
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00:00-0530"),
            Some(utc(2026, 7, 3, 11, 30))
        );
        // "-0000" == UTC (legacy-accepted; RFC3339 would reject it).
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00:00-0000"),
            Some(utc(2026, 7, 3, 6, 0))
        );
        // Bare date -> midnight IST == 18:30 UTC the previous day.
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03"),
            Some(utc(2026, 7, 2, 18, 30))
        );
    }

    #[test]
    fn test_parse_keep_alive_fraction_truncates_to_microseconds_like_legacy() {
        // G1-3: the legacy runtime truncates fractional seconds to microseconds
        // (".9999999" -> .999999, ".123456789012" -> .123456 —
        // oracle-verified 2026-07-18). This parser keeps exactly the first
        // 6 fraction digits so the values match legacy EXACTLY (the
        // previous nanosecond-preserving behavior diverged sub-micro).
        let expect = ist()
            .with_ymd_and_hms(2026, 7, 3, 6, 0, 0)
            .unwrap()
            .with_nanosecond(999_999_000)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00:00.9999999"),
            Some(expect)
        );
        let expect = utc(2026, 7, 3, 6, 0).with_nanosecond(123_456_000).unwrap();
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03T06:00:00.123456789012Z"),
            Some(expect)
        );
    }

    #[test]
    fn test_parse_keep_alive_lowercase_z_rejected_like_legacy() {
        // G1-1: legacy fromisoformat REJECTS a lowercase 'z' designator in
        // EVERY shape (oracle-verified 2026-07-18) — chrono's RFC3339 arm
        // and the old ['Z', 'z'] normalization used to accept these four,
        // silently suppressing the curfew. The shape gate now refuses them
        // before any chrono call.
        for lower_z in [
            "2026-07-03T06:00:00z",
            "2026-07-03T06:00z",
            "2026-07-03T06z",
            "2026-07-03 06:00z",
            "2026-07-03T06:00:00.5z",
        ] {
            assert_eq!(parse_keep_alive_timestamp(lower_z), None, "{lower_z:?}");
        }
        // The SEPARATOR position still accepts 'z' (the legacy runtime accepts any
        // single separator char there — parity, not a designator).
        assert_eq!(
            parse_keep_alive_timestamp("2026-07-03z06:00"),
            Some(utc(2026, 7, 3, 0, 30))
        );
    }

    #[test]
    fn test_parse_keep_alive_legacy_rejected_shapes_stay_rejected() {
        // Differential-sweep UNSAFE-DIRECTION set: the legacy runtime REJECTS all of
        // these (oracle-verified 2026-07-18); accepting any of them would
        // suppress the curfew on a shape the legacy lambda never honored.
        // chrono's lenient 1..=2-digit numeric parsing (and year-0 support)
        // would accept several without the strict shape gate.
        for rejected in [
            "2026-07-03T6:00",           // 1-digit hour
            "2026-07-03T06:0",           // 1-digit minute
            "2026-7-03T06:00",           // 1-digit month
            "2026-07-3T06:00",           // 1-digit day
            "126-07-03T06:00",           // 3-digit year
            "02026-07-03T06:00",         // 5-digit year
            "0000-01-01T00:00",          // legacy MINYEAR is 1
            "2026-07-03T 06:00",         // space after the separator
            "2026-07-03T06:00:00+5:30",  // 1-digit offset hour
            "2026-07-03T06:00:00+24:00", // offset magnitude >= 24h
            "2026-07-03T06:00:00.",      // bare trailing fraction dot
        ] {
            assert_eq!(parse_keep_alive_timestamp(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn test_parse_keep_alive_documented_failsafe_divergences_reject() {
        // Deliberate fail-closed divergences: legacy 3.12 ACCEPTS every
        // shape below (oracle-verified 2026-07-18); this parser REJECTS
        // them (None -> the curfew guard stays armed — the budget-safe
        // direction). Full list on `parse_keep_alive_timestamp`'s doc.
        for divergent in [
            "2026-07-03T06:00:00,5",        // comma fraction
            "20260703",                     // basic-format date
            "20260703T060708",              // basic date+time
            "2026-07-03T060708",            // basic time, extended date
            "20260703T06:07:08",            // extended time, basic date
            "2026-W27-5",                   // ISO week date
            "2026-W27-5T06:07:08",          // ISO week date + time
            "2026-07-03T06.5",              // fractional hour
            "2026-07-03T06:07.5",           // fractional minute
            "2026-07-03T06:00:00+05:30:00", // offset with seconds
            "2026-07-03T06:00:00+053015",   // basic offset with seconds
            "2026-07-03T06:00:00+05:99",    // offset minutes >= 60
            "2026-07-03T06:00:00 +05:30",   // space before the offset
            "2026-07-03T06:07:08xZ",        // arbitrary char before tz
            "2026-07-03T06:07:08.Z",        // empty fraction before tz
        ] {
            assert_eq!(parse_keep_alive_timestamp(divergent), None, "{divergent:?}");
        }
    }

    #[tokio::test]
    async fn test_curfew_malformed_keep_alive_treated_as_no_override() {
        // Garbage in the param must not silently disable budget protection.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().keep_alive("not-a-timestamp");
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &ssm,
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
    }

    #[tokio::test]
    async fn test_curfew_grace_window_skips_fresh_manual_start() {
        // Launched 20 min ago (<45 min grace) -> operator actively working.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_fresh_launch());
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["skipped"], json!("grace"));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_never_fires_during_operating_hours() {
        // 08:00-17:00 IST Mon-Fri belongs to the normal schedule — the
        // curfew guard must return WITHOUT touching EC2, SSM, or SNS.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            market_hours_now(),
        )
        .await;
        assert_eq!(out["skipped"], json!("operating_hours"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_active_on_weekend_midday() {
        // Saturday 11:00 IST is OUTSIDE operating hours (Mon-Fri only) —
        // a forgotten weekend box is stopped.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            weekend_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
    }

    #[tokio::test]
    async fn test_curfew_stopped_box_stays_silent() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_unknown_launch_time_pages_but_never_stops() {
        // Fail-safe (same idiom as stop_check): can't prove it isn't a
        // seconds-old manual start -> page, don't stop; next hour retries.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"));
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["alerted"], json!(true));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("could not verify start time")
        );
    }

    #[tokio::test]
    async fn test_curfew_stop_failure_pages_manual() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"))
            .launch(curfew_old_launch())
            .stop_raises();
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            curfew_night_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["alerted"], json!(true));
        let published = sns.published.borrow();
        assert!(published[0].subject.contains("manual stop NEEDED"));
        assert!(published[0].message.contains("stop-instances"));
    }

    #[test]
    fn test_operating_hours_boundaries() {
        // Pin the exact Quote 71 window: [08:00 IST, 00:35 D+1 IST] =
        // [02:30 UTC, 19:05 UTC] inclusive on NSE trading days (UTC date D).
        let ist_tz = FixedOffset::east_opt(crate::time::IST_OFFSET_SECS).expect("ist offset");
        let at = |y: i32, mo: u32, d: u32, h: u32, mi: u32| {
            ist_tz
                .with_ymd_and_hms(y, mo, d, h, mi, 0)
                .single()
                .expect("valid IST timestamp")
                .with_timezone(&Utc)
        };
        // Wed 2026-07-01 boundaries (trading day).
        assert!(!is_within_operating_hours(at(2026, 7, 1, 7, 59)));
        assert!(is_within_operating_hours(at(2026, 7, 1, 8, 0)));
        assert!(is_within_operating_hours(at(2026, 7, 1, 16, 30)));
        assert!(is_within_operating_hours(at(2026, 7, 1, 23, 55)));
        // Thu 2026-07-02 00:35 IST = Wed 2026-07-01 19:05 UTC (INCLUSIVE so
        // hourly curfew_check at cron(5 * * * ? *) never races daily_stop!).
        assert!(is_within_operating_hours(at(2026, 7, 2, 0, 35)));
        assert!(!is_within_operating_hours(at(2026, 7, 2, 0, 36)));
        assert!(!is_within_operating_hours(at(2026, 7, 2, 1, 30)));
        // Midnight-IST weekday regression:
        // Sat 2026-07-04 00:20 / 00:35 IST = Fri 2026-07-03 18:50 / 19:05 UTC -> IN!
        assert!(is_within_operating_hours(at(2026, 7, 4, 0, 20)));
        assert!(is_within_operating_hours(at(2026, 7, 4, 0, 35)));
        assert!(!is_within_operating_hours(at(2026, 7, 4, 0, 36)));
        // Mon 2026-07-06 00:20 / 00:35 IST = Sun 2026-07-05 18:50 / 19:05 UTC -> OUT!
        assert!(!is_within_operating_hours(at(2026, 7, 6, 0, 20)));
        assert!(!is_within_operating_hours(at(2026, 7, 6, 0, 35)));
        // Sunday midday is never operating hours.
        assert!(!is_within_operating_hours(at(2026, 7, 5, 12, 0)));
        // Holiday boundary: Thu 2026-12-24 18:50 UTC (Fri Christmas 00:20 IST) is Thu's session -> IN;
        // Fri 2026-12-25 18:50 UTC (Sat 00:20 IST) is Christmas (non-trading) -> OUT.
        assert!(is_within_operating_hours(utc(2026, 12, 24, 18, 50)));
        assert!(!is_within_operating_hours(utc(2026, 12, 25, 18, 50)));
    }

    #[tokio::test]
    async fn test_curfew_at_1905_utc_skips_so_it_never_races_daily_stop() {
        // Fri 2026-07-03 19:05 UTC = Sat 2026-07-04 00:35 IST: both daily_stop
        // (cron(5 19 ? * MON-FRI *)) and hourly curfew_check (cron(5 * * * ? *))
        // fire at 19:05 UTC. Curfew MUST skip as operating_hours so daily_stop
        // owns the stop + Quote 31 drain_hold decision.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 7, 3, 3, 0));
        let out = run(
            json!({"mode": "curfew_check"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 7, 3, 19, 5),
        )
        .await;
        assert_eq!(out["skipped"], json!("operating_hours"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    // -----------------------------------------------------------------------
    // Drain hold (operator Quote 31, 2026-10-21): the 00:35 daily_stop, the
    // 00:50 stop_check and the hourly curfew leave the box running while the
    // app holds it, and stop it WITHOUT a page once a hold has ended.
    // -----------------------------------------------------------------------

    fn hold(state: &str, until: DateTime<Utc>, written: DateTime<Utc>) -> String {
        format!(
            r#"{{"v":1,"state":"{state}","until_unix":{},"written_unix":{},"left":"12 buckets"}}"#,
            until.timestamp(),
            written.timestamp()
        )
    }

    // Wed 2026-06-10 19:05 UTC = Thu 2026-06-11 00:35 IST — the daily_stop slot.
    fn daily_stop_now() -> DateTime<Utc> {
        utc(2026, 6, 10, 19, 5)
    }

    #[tokio::test]
    async fn test_daily_stop_stopped_box_is_a_silent_noop() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run(
            json!({"mode": "daily_stop"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            daily_stop_now(),
        )
        .await;
        assert_eq!(out["mode"], json!("daily_stop"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    // Regression: 2026-10-26 (audit PR L4) — the 16:30 daily_stop and the
    // 16:45 stop_check did not skip a Muhurat window (only the curfew and the
    // hard-stop guard did), so a weekday Muhurat session was stopped mid-run.
    #[tokio::test]
    async fn test_regression_daily_stop_and_stop_check_skip_a_muhurat_window() {
        // Monday 9 Nov 2026, session 15:00-16:30 IST: box window 14:00-17:30.
        let raw = "2026-11-09@15:00-16:30";
        for (mode, now) in [
            ("daily_stop", utc(2026, 11, 9, 11, 0)),  // 16:30 IST
            ("stop_check", utc(2026, 11, 9, 11, 15)), // 16:45 IST
        ] {
            let sns = FakeSns::default();
            let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 11, 9, 8, 30));
            let out = run_watchdog(
                &json!({ "mode": mode }),
                &muhurat_env(raw),
                &ec2,
                &FakeSsm::empty(),
                &sns,
                now,
            )
            .await
            .expect("run_watchdog");
            assert_eq!(out["skipped"], json!("muhurat"), "{mode}");
            assert!(ec2.stop_calls.borrow().is_empty(), "{mode} must not stop");
            assert!(sns.published.borrow().is_empty(), "{mode} must not page");
        }
        // Outside the window (a later date) the same daily_stop stops.
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 11, 10, 3, 0));
        let out = run_watchdog(
            &json!({"mode": "daily_stop"}),
            &muhurat_env(raw),
            &ec2,
            &FakeSsm::empty(),
            &FakeSns::default(),
            utc(2026, 11, 10, 11, 0),
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["stopped"], json!(true));
    }

    #[tokio::test]
    async fn test_daily_stop_with_no_hold_stops_silently() {
        // The old SSM stop automation sent no page; neither does this.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let out = run(
            json!({"mode": "daily_stop"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            daily_stop_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_daily_stop_with_an_unreadable_hold_still_stops() {
        // Fail toward stopping: an SSM error is no hold.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let out = run(
            json!({"mode": "daily_stop"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            daily_stop_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(true));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_daily_stop_with_an_active_hold_keeps_the_box_running() {
        let now = daily_stop_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(10),
            now - Duration::minutes(1),
        ));
        let out = run(json!({"mode": "daily_stop"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_daily_stop_with_a_released_hold_stops_silently() {
        let now = daily_stop_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::minutes(1),
            now - Duration::minutes(1),
        ));
        let out = run(json!({"mode": "daily_stop"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(true));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_daily_stop_failure_is_left_to_the_stop_check_without_a_page() {
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"))
            .launch(morning_launch())
            .stop_raises();
        let out = run(
            json!({"mode": "daily_stop"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            daily_stop_now(),
        )
        .await;
        assert_eq!(out["stopped"], json!(false));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_active_hold_is_silent_and_never_stops() {
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(20),
            now - Duration::minutes(2),
        ));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_active_hold_also_covers_an_unknown_launch_time() {
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"));
        let ssm = FakeSsm::empty().drain_hold(&hold("holding", now + Duration::minutes(20), now));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_ended_hold_stops_without_a_page() {
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        // An expired "holding" record written minutes ago: the hold lapsed.
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now - Duration::minutes(1),
            now - Duration::minutes(4),
        ));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["self_stopped"], json!(true));
        assert_eq!(out["drain_hold"], json!("ended"));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_ended_hold_with_unknown_launch_still_pages_without_stopping() {
        // The existing never-kill-a-possible-manual-session rule still wins.
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"));
        let ssm = FakeSsm::empty().drain_hold(&hold("released", now, now));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(true));
        assert!(ec2.stop_calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_stop_check_stale_hold_keeps_the_existing_page() {
        // A record from yesterday is no hold: unchanged stop + page.
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::hours(20),
            now - Duration::hours(20),
        ));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(true));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("stopped the box itself")
        );
    }

    #[tokio::test]
    async fn test_curfew_active_hold_leaves_the_box_alone() {
        let now = curfew_night_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(15),
            now - Duration::minutes(3),
        ));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_ended_hold_stops_without_a_page() {
        let now = curfew_night_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::minutes(40),
            now - Duration::minutes(40),
        ));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["drain_hold"], json!("ended"));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_at_0735_ist_stops_a_box_still_held_overnight() {
        // The hard bound: from 07:30 IST a hold is ignored, so the 07:35
        // curfew stops the box (silently, it was held tonight) and the 08:30
        // start boots it fresh.
        let now = utc(2026, 7, 3, 2, 5); // Fri 07:35 IST
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(30),
            now - Duration::minutes(6), // 07:29 IST, inside [00:30, 07:30)
        ));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_curfew_keep_alive_and_drain_hold_are_distinct_parameters() {
        // A drain-hold value is never read as the keep-alive, and a stale
        // drain hold leaves the existing curfew page in place.
        let now = curfew_night_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(curfew_old_launch());
        let ssm = FakeSsm::empty()
            .keep_alive("2026-07-02T20:00:00+05:30") // expired
            .drain_hold(&hold(
                "released",
                now - Duration::days(2),
                now - Duration::days(2),
            ));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["alerted"], json!(true));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("Curfew auto-stop")
        );
    }

    #[tokio::test]
    async fn test_read_drain_hold_reads_its_own_parameter_and_fails_toward_no_hold() {
        use crate::drain_hold::{DEFAULT_DRAIN_HOLD_PARAM, DrainHold};
        let now = curfew_night_now();
        let raw = hold("holding", now + Duration::minutes(5), now);
        let active = FakeSsm::empty().drain_hold(&raw);
        assert_eq!(
            read_drain_hold(&active, DEFAULT_DRAIN_HOLD_PARAM, now).await,
            DrainHold::Active {
                until_unix: (now + Duration::minutes(5)).timestamp()
            }
        );
        // The same record under ANOTHER name is not the drain hold.
        let elsewhere = FakeSsm::empty().keep_alive(&raw);
        assert_eq!(
            read_drain_hold(&elsewhere, DEFAULT_DRAIN_HOLD_PARAM, now).await,
            DrainHold::None
        );
        assert_eq!(
            read_drain_hold(&FakeSsm::raising(), DEFAULT_DRAIN_HOLD_PARAM, now).await,
            DrainHold::None
        );
    }

    // --- Review fixes (2026-10-21): silence only a SUCCESSFUL stop of the box
    // that was running when the hold was written; daily_stop on an unknown
    // state still attempts the stop.

    #[tokio::test]
    async fn test_stop_check_ended_hold_failed_stop_still_pages_manual() {
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"))
            .launch(morning_launch())
            .stop_raises();
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::minutes(2),
            now - Duration::minutes(2),
        ));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(false));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("manual stop NEEDED")
        );
    }

    #[tokio::test]
    async fn test_stop_check_ended_hold_does_not_silence_a_later_session() {
        // Launched 00:20 IST (18:50 UTC), after the 00:10 IST (18:40 UTC) hold
        // write and before the 00:35 IST (19:05 UTC) stop: another session.
        let now = stop_check_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 6, 10, 18, 50));
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            utc(2026, 6, 10, 18, 40),
            utc(2026, 6, 10, 18, 40),
        ));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["alerted"], json!(true));
        assert_eq!(out["self_stopped"], json!(true));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("stopped the box itself")
        );
    }

    #[tokio::test]
    async fn test_curfew_ended_hold_failed_stop_still_pages_manual() {
        let now = curfew_night_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running"))
            .launch(curfew_old_launch())
            .stop_raises();
        let ssm = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::minutes(40),
            now - Duration::minutes(40),
        ));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["alerted"], json!(true));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("manual stop NEEDED")
        );
    }

    #[tokio::test]
    async fn test_curfew_ended_hold_does_not_silence_a_later_session() {
        // Box launched 50 min ago (past the 45-min grace), 5 min AFTER the
        // hold record was written: a different session, so it pages.
        let now = curfew_night_now();
        let sns = FakeSns::default();
        let launch = now - Duration::minutes(50);
        let ec2 = FakeEc2::new(Some("running")).launch(launch);
        let written = launch - Duration::minutes(5);
        let ssm = FakeSsm::empty().drain_hold(&hold("released", written, written));
        let out = run(json!({"mode": "curfew_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["alerted"], json!(true));
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("Curfew auto-stop")
        );
    }

    #[tokio::test]
    async fn test_daily_stop_unknown_state_still_attempts_the_stop() {
        // describe failed: the stop is idempotent, so attempt it.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(None);
        let out = run(
            json!({"mode": "daily_stop"}),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            daily_stop_now(),
        )
        .await;
        assert_eq!(out["state"], json!("unknown"));
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_daily_stop_unknown_state_with_an_active_hold_is_skipped() {
        let now = daily_stop_now();
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(None);
        let ssm = FakeSsm::empty().drain_hold(&hold("holding", now + Duration::minutes(10), now));
        let out = run(json!({"mode": "daily_stop"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert!(ec2.stop_calls.borrow().is_empty());
    }

    // ---- plan item J8: Muhurat session start/stop (muhurat_check) --------

    /// 2026-11-08 (Sunday) 14:05-15:30 IST: box window 13:05-16:30 IST =
    /// 07:35-11:00 UTC.
    const MUHURAT: &str = "2026-11-08@14:05-15:30";

    fn muhurat_env(raw: &str) -> WatchdogEnv {
        WatchdogEnv {
            muhurat_sessions: raw.to_string(),
            ..test_env()
        }
    }

    async fn run_muhurat(
        raw: &str,
        ec2: &FakeEc2,
        ssm: &FakeSsm,
        sns: &FakeSns,
        now: DateTime<Utc>,
    ) -> Value {
        run_watchdog(
            &json!({"mode": "muhurat_check"}),
            &muhurat_env(raw),
            ec2,
            ssm,
            sns,
            now,
        )
        .await
        .expect("run_watchdog")
    }

    #[tokio::test]
    async fn test_muhurat_check_starts_a_stopped_box_inside_the_window() {
        let (ec2, sns) = (FakeEc2::new(Some("stopped")), FakeSns::default());
        let out = run_muhurat(
            MUHURAT,
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 11, 8, 7, 45),
        )
        .await;
        assert_eq!(out["phase"], json!("in_window"));
        assert_eq!(out["started"], json!(true));
        assert_eq!(*ec2.start_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_muhurat_check_leaves_a_running_box_alone() {
        let ec2 = FakeEc2::new(Some("running"));
        let out = run_muhurat(
            MUHURAT,
            &ec2,
            &FakeSsm::empty(),
            &FakeSns::default(),
            utc(2026, 11, 8, 8, 0),
        )
        .await;
        assert_eq!(out["started"], json!(false));
        assert!(ec2.start_calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_muhurat_check_before_window_and_other_day_never_start() {
        for (raw, now, phase) in [
            (MUHURAT, utc(2026, 11, 8, 7, 30), "before"), // 13:00 IST
            (MUHURAT, utc(2026, 11, 9, 8, 0), "not_today"),
            ("", utc(2026, 11, 8, 8, 0), "not_today"),
        ] {
            let ec2 = FakeEc2::new(Some("stopped"));
            let out = run_muhurat(raw, &ec2, &FakeSsm::empty(), &FakeSns::default(), now).await;
            assert_eq!(out["phase"], json!(phase), "{raw} {now}");
            assert!(ec2.start_calls.borrow().is_empty(), "{raw} {now}");
        }
    }

    // Regression: 2026-10-26 (audit PR L4) — an unset or malformed Muhurat
    // session returned Ok, so the box stayed off and no alarm fired. It now
    // returns Err (the Lambda Errors alarm pages) and still never starts.
    #[tokio::test]
    async fn test_regression_muhurat_config_error_returns_err_and_never_starts() {
        for (raw, phase) in [
            ("2026-11-08@-", "timing_unset"),
            ("2026-11-08@15:30-14:05", "malformed"),
        ] {
            let ec2 = FakeEc2::new(Some("stopped"));
            let out = run_watchdog(
                &json!({"mode": "muhurat_check"}),
                &muhurat_env(raw),
                &ec2,
                &FakeSsm::empty(),
                &FakeSns::default(),
                utc(2026, 11, 8, 8, 0),
            )
            .await;
            let err = out.expect_err("a Muhurat config error must fail the invocation");
            assert!(err.contains(phase), "{raw}: {err}");
            assert!(ec2.start_calls.borrow().is_empty(), "{raw}");
        }
    }

    #[tokio::test]
    async fn test_muhurat_check_respects_the_budget_stop_and_holiday_marker() {
        let now = utc(2026, 11, 8, 8, 0);
        let budget = FakeSsm::empty().budget("2026-11");
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run_muhurat(MUHURAT, &ec2, &budget, &FakeSns::default(), now).await;
        assert_eq!(out["skipped"], json!("budget_stop"));
        assert!(ec2.start_calls.borrow().is_empty());

        let holiday = FakeSsm::empty().holiday("2026-11-08");
        let ec2 = FakeEc2::new(Some("stopped"));
        let out = run_muhurat(MUHURAT, &ec2, &holiday, &FakeSns::default(), now).await;
        assert_eq!(out["skipped"], json!("holiday_stop"));
        assert!(ec2.start_calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_muhurat_check_failed_start_pages_once_at_the_first_attempt() {
        let ec2 = FakeEc2::new(Some("stopped")).start_raises();
        let sns = FakeSns::default();
        let out = run_muhurat(
            MUHURAT,
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 11, 8, 7, 35),
        )
        .await;
        assert_eq!(out["started"], json!(false));
        assert_eq!(sns.published.borrow().len(), 1);
        assert!(sns.published.borrow()[0].subject.contains("Muhurat"));
        // A later retry logs, no second page.
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("stopped")).start_raises();
        run_muhurat(
            MUHURAT,
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 11, 8, 8, 5),
        )
        .await;
        assert!(sns.published.borrow().is_empty());
    }

    #[tokio::test]
    async fn test_muhurat_check_stops_its_own_box_after_the_window() {
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 11, 8, 7, 36));
        let sns = FakeSns::default();
        let out = run_muhurat(
            MUHURAT,
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 11, 8, 11, 15),
        )
        .await;
        assert_eq!(out["phase"], json!("after"));
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert!(
            sns.published.borrow().is_empty(),
            "the planned stop pages nobody"
        );
    }

    #[tokio::test]
    async fn test_muhurat_check_after_window_honours_hold_and_keep_alive() {
        // Wave 47 RT4-#3: test the REAL configured Muhurat session
        // (`2026-11-08@14:05-15:40`, box_start = 13:05 IST = 07:35 UTC,
        // box_stop = 16:40 IST = 11:10 UTC) at 16:45 IST (11:15 UTC), proving
        // Muhurat drain_hold truly works in production via
        // `MUHURAT_HOLD_EARLIEST_IST_SECS` (16:25 IST) even though regular
        // weekdays open at 00:30 IST.
        let real_muhurat = "2026-11-08@14:05-15:40";
        let now = utc(2026, 11, 8, 11, 15); // 2026-11-08 16:45 IST (5 min past 16:40 box_stop)
        let launched = utc(2026, 11, 8, 7, 36); // 13:06 IST
        let held = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(10),
            now - Duration::minutes(1),
        ));
        let ec2 = FakeEc2::new(Some("running")).launch(launched);
        let out = run_muhurat(real_muhurat, &ec2, &held, &FakeSns::default(), now).await;
        assert_eq!(out["phase"], json!("after"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());

        let kept = FakeSsm::empty().keep_alive("2026-11-08T20:00:00+05:30");
        let ec2 = FakeEc2::new(Some("running")).launch(launched);
        let out = run_muhurat(real_muhurat, &ec2, &kept, &FakeSns::default(), now).await;
        assert_eq!(out["phase"], json!("after"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
    }

    /// Wave 47 RT4-#3: `curfew_check` on a configured Muhurat date honours an
    /// active drain hold at `17:05 IST` (past `16:40` box_stop) via
    /// `MUHURAT_HOLD_EARLIEST_IST_SECS` (`16:25 IST`), and stops silently once
    /// that Muhurat hold releases.
    #[tokio::test]
    async fn test_curfew_check_after_muhurat_window_honours_drain_hold_and_silences_release() {
        let real_muhurat = "2026-11-08@14:05-15:40";
        let now = utc(2026, 11, 8, 11, 35); // Sunday 17:05 IST
        let launched = utc(2026, 11, 8, 7, 36); // 13:06 IST (well past 45m grace)

        let active = FakeSsm::empty().drain_hold(&hold(
            "holding",
            now + Duration::minutes(15),
            now - Duration::minutes(2),
        ));
        let ec2 = FakeEc2::new(Some("running")).launch(launched);
        let sns = FakeSns::default();
        let out = run_watchdog(
            &json!({"mode": "curfew_check"}),
            &muhurat_env(real_muhurat),
            &ec2,
            &active,
            &sns,
            now,
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["skipped"], json!("drain_hold"));
        assert_eq!(out["stopped"], json!(false));
        assert!(ec2.stop_calls.borrow().is_empty());
        assert!(sns.published.borrow().is_empty());

        let released = FakeSsm::empty().drain_hold(&hold(
            "released",
            now - Duration::minutes(5),
            now - Duration::minutes(5), // 17:00 IST, inside [16:25, 07:30)
        ));
        let ec2 = FakeEc2::new(Some("running")).launch(launched);
        let sns = FakeSns::default();
        let out = run_watchdog(
            &json!({"mode": "curfew_check"}),
            &muhurat_env(real_muhurat),
            &ec2,
            &released,
            &sns,
            now,
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["alerted"], json!(false));
        assert_eq!(out["drain_hold"], json!("ended"));
        assert!(sns.published.borrow().is_empty());
    }

    /// Wave 47 RT4-#4: an early `18:30 IST` released hold on a regular weekday
    /// NEVER silences a broken `00:35` `daily_stop` in `stop_check` at `00:50
    /// IST`, even though `6h20m < RECENT_HOLD_WINDOW_SECS` (`8h`).
    #[tokio::test]
    async fn test_stop_check_early_1830_release_never_silences_broken_0035_daily_stop() {
        let now = stop_check_now(); // Thu 2026-06-11 00:50 IST (Wed 2026-06-10 19:20 UTC)
        let released_1830 = utc(2026, 6, 10, 13, 0); // Wed 18:30 IST
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(morning_launch());
        let ssm = FakeSsm::empty().drain_hold(&hold("released", released_1830, released_1830));
        let out = run(json!({"mode": "stop_check"}), &ec2, &ssm, &sns, now).await;
        assert_eq!(
            out["alerted"],
            json!(true),
            "18:30 IST release must NEVER silence a broken 00:35 daily_stop"
        );
        assert_eq!(out["self_stopped"], json!(true));
        assert_eq!(*ec2.stop_calls.borrow(), vec!["i-0test".to_string()]);
        assert_eq!(sns.published.borrow().len(), 1);
        assert!(
            sns.published.borrow()[0]
                .subject
                .contains("stopped the box itself")
        );
    }

    #[test]
    fn test_muhurat_after_window_should_stop_table() {
        let box_start = utc(2026, 11, 8, 7, 35);
        let ours = Some(box_start + Duration::minutes(1));
        let slack_edge = Some(box_start - Duration::minutes(MUHURAT_OWN_START_SLACK_MINUTES));
        let earlier = Some(box_start - Duration::minutes(MUHURAT_OWN_START_SLACK_MINUTES + 1));
        assert!(muhurat_after_window_should_stop(
            "running", ours, box_start, false, false
        ));
        assert!(muhurat_after_window_should_stop(
            "running", slack_edge, box_start, false, false
        ));
        assert!(!muhurat_after_window_should_stop(
            "running", earlier, box_start, false, false
        ));
        assert!(!muhurat_after_window_should_stop(
            "running", None, box_start, false, false
        ));
        assert!(!muhurat_after_window_should_stop(
            "stopped", ours, box_start, false, false
        ));
        assert!(!muhurat_after_window_should_stop(
            "running", ours, box_start, true, false
        ));
        assert!(!muhurat_after_window_should_stop(
            "running", ours, box_start, false, true
        ));
    }

    #[tokio::test]
    async fn test_curfew_never_stops_the_box_inside_a_muhurat_window() {
        // Sunday 2026-11-08 14:35 IST, launched 13:06 IST: outside the weekday
        // operating hours and past the 45-minute grace, but inside the window.
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 11, 8, 7, 36));
        let out = run_watchdog(
            &json!({"mode": "curfew_check"}),
            &muhurat_env(MUHURAT),
            &ec2,
            &FakeSsm::empty(),
            &FakeSns::default(),
            utc(2026, 11, 8, 9, 5),
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["skipped"], json!("operating_hours"));
        assert!(ec2.stop_calls.borrow().is_empty());
        // Without the session configured the same box is curfew-stopped.
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 11, 8, 7, 36));
        let out = run_watchdog(
            &json!({"mode": "curfew_check"}),
            &muhurat_env("2026-11-08@-"),
            &ec2,
            &FakeSsm::empty(),
            &FakeSns::default(),
            utc(2026, 11, 8, 9, 5),
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["stopped"], json!(true));
    }

    #[tokio::test]
    async fn test_w32_a5_04_muhurat_check_17m_jitter_window_and_capacity_refusal_alert() {
        // MUHURAT = "2026-11-08@14:05-15:30" -> box_start = 07:35 UTC.
        let box_start = utc(2026, 11, 8, 7, 35);

        // 1) Inside the 14-minute single-slot SOS window: +0m and +13m59s MUST page.
        for offset in [
            Duration::minutes(0),
            Duration::minutes(13) + Duration::seconds(59),
        ] {
            let ec2 = FakeEc2::new(Some("stopped")).start_raises();
            let sns = FakeSns::default();
            let out = run_muhurat(MUHURAT, &ec2, &FakeSsm::empty(), &sns, box_start + offset).await;
            assert_eq!(out["started"], json!(false));
            assert_eq!(
                sns.published.borrow().len(),
                1,
                "offset {offset:?} must page within 14m single-slot window"
            );
            assert!(sns.published.borrow()[0].subject.contains("Muhurat"));
        }

        // 2) Exact 14m edge, the +15m second cron slot, and beyond: logs without duplicate SOS page.
        for offset in [
            Duration::minutes(14),
            Duration::minutes(15),
            Duration::minutes(16),
            Duration::minutes(30),
        ] {
            let ec2 = FakeEc2::new(Some("stopped")).start_raises();
            let sns = FakeSns::default();
            run_muhurat(MUHURAT, &ec2, &FakeSsm::empty(), &sns, box_start + offset).await;
            assert!(
                sns.published.borrow().is_empty(),
                "offset {offset:?} must not fire a duplicate SOS page"
            );
        }

        // 3) CapacityRefusal inside 14m window pages zone-move alert (NOT retry advice).
        let cap_ec2 = FakeEc2::new(Some("stopped")).start_raises_with(
            "InsufficientInstanceCapacity: no r8g.large capacity in ap-south-1b",
        );
        let sns = FakeSns::default();
        let out = run_muhurat(
            MUHURAT,
            &cap_ec2,
            &FakeSsm::empty(),
            &sns,
            box_start + Duration::minutes(13),
        )
        .await;
        assert_eq!(out["mode"], json!("muhurat_check"));
        assert_eq!(out["phase"], json!("in_window"));
        assert_eq!(out["started"], json!(false));
        assert_eq!(out["action"], json!("start_refused_no_capacity"));
        assert_eq!(out["remedy"], json!("move_availability_zone"));
        assert_eq!(sns.published.borrow().len(), 1);
        {
            let published = sns.published.borrow();
            let page = &published[0];
            assert!(page.subject.contains("Muhurat"), "{}", page.subject);
            assert!(
                page.subject.contains("no machines free"),
                "{}",
                page.subject
            );
            assert!(page.message.contains("zone"), "{}", page.message);
            assert!(page.message.contains("snapshot"), "{}", page.message);
            assert!(
                page.message.contains("Retrying is not the answer"),
                "{}",
                page.message
            );
            assert!(
                !page.message.contains("I will retry every 15 minutes"),
                "capacity refusal must not promise futile retries: {}",
                page.message
            );
        }

        // 4) CapacityRefusal at +15m and +30m still returns typed action/remedy without duplicate page.
        for late_offset in [Duration::minutes(15), Duration::minutes(30)] {
            let cap_ec2_late = FakeEc2::new(Some("stopped"))
                .start_raises_with("InsufficientInstanceCapacity: still empty");
            let sns_late = FakeSns::default();
            let out_late = run_muhurat(
                MUHURAT,
                &cap_ec2_late,
                &FakeSsm::empty(),
                &sns_late,
                box_start + late_offset,
            )
            .await;
            assert_eq!(out_late["action"], json!("start_refused_no_capacity"));
            assert_eq!(out_late["remedy"], json!("move_availability_zone"));
            assert!(sns_late.published.borrow().is_empty());
        }

        // 5) Late evening session rolling past IST midnight: yesterday AfterWindow stops the box.
        let late_raw = "2026-11-08@21:00-22:45"; // box_start 14:30 UTC, box_stop 18:15 UTC (23:45 IST)
        let ec2_late = FakeEc2::new(Some("running")).launch(utc(2026, 11, 8, 14, 31));
        let out_stop = run_muhurat(
            late_raw,
            &ec2_late,
            &FakeSsm::empty(),
            &FakeSns::default(),
            utc(2026, 11, 8, 18, 30), // 2026-11-09 00:00 IST (15m after box_stop)
        )
        .await;
        assert_eq!(out_stop["phase"], json!("after"));
        assert_eq!(out_stop["stopped"], json!(true));
        assert_eq!(*ec2_late.stop_calls.borrow(), vec!["i-0test".to_string()]);
    }

    #[test]
    fn test_is_within_operating_hours_rejects_weekday_nse_holidays() {
        // Fri 2026-12-25 (Christmas) is a weekday NSE holiday: 11:00 IST (05:30 UTC)
        // must be outside operating hours.
        assert!(!is_within_operating_hours(utc(2026, 12, 25, 5, 30)));
        assert!(!is_within_operating_hours(utc(2026, 11, 10, 4, 30)));
        // Thu 2026-12-24 11:00 IST (05:30 UTC) is an ordinary trading day.
        assert!(is_within_operating_hours(utc(2026, 12, 24, 5, 30)));
    }

    #[test]
    fn test_parse_keep_alive_timestamp_parses_iso_and_rejects_garbage() {
        let dt = parse_keep_alive_timestamp("2026-12-24T22:00:00+05:30").expect("valid iso");
        assert_eq!(dt, utc(2026, 12, 24, 16, 30));
        let date_only = parse_keep_alive_timestamp("2026-12-25").expect("date only");
        assert_eq!(date_only, utc(2026, 12, 24, 18, 30));
        assert!(parse_keep_alive_timestamp("not-a-date").is_none());
        assert!(parse_keep_alive_timestamp("   ").is_none());
    }

    #[test]
    fn test_format_ist_12h_strips_leading_zero() {
        // 03:30 UTC = 9:00 AM IST; 07:15 UTC = 12:45 PM IST.
        assert_eq!(format_ist_12h(utc(2026, 12, 24, 3, 30)), "9:00 AM");
        assert_eq!(format_ist_12h(utc(2026, 12, 24, 7, 15)), "12:45 PM");
    }

    #[tokio::test]
    async fn test_instance_info_try_self_start_try_self_stop_and_holiday_stop_is_today() {
        let launch = utc(2026, 12, 24, 3, 0);
        let ec2 = FakeEc2::new(Some("running")).launch(launch);
        let (state, got_launch) = instance_info(&ec2, "i-0test").await;
        assert_eq!(state, "running");
        assert_eq!(got_launch, Some(launch));

        let err_ec2 = FakeEc2::new(None);
        let (err_state, err_launch) = instance_info(&err_ec2, "i-0test").await;
        assert_eq!(err_state, "unknown");
        assert_eq!(err_launch, None);

        assert_eq!(try_self_start(&ec2, "i-0test").await, StartAttempt::Started);
        assert_eq!(ec2.start_calls.borrow().len(), 1);
        assert!(try_self_stop(&ec2, "i-0test").await);
        assert_eq!(ec2.stop_calls.borrow().len(), 1);

        let fail_ec2 = FakeEc2::new(Some("stopped")).start_raises().stop_raises();
        assert_ne!(
            try_self_start(&fail_ec2, "i-0test").await,
            StartAttempt::Started
        );
        assert!(!try_self_stop(&fail_ec2, "i-0test").await);

        let ssm = FakeSsm::empty().holiday("2026-12-25");
        assert!(
            holiday_stop_is_today(&ssm, DEFAULT_HOLIDAY_STOP_PARAM, utc(2026, 12, 25, 4, 30)).await
        );
        assert!(
            !holiday_stop_is_today(&ssm, DEFAULT_HOLIDAY_STOP_PARAM, utc(2026, 12, 24, 4, 30))
                .await
        );
    }

    #[tokio::test]
    async fn test_run_watchdog_curfew_stops_box_on_weekday_nse_holiday() {
        // Fri 2026-12-25 (Christmas): box launched 2h ago at 09:00 IST (03:30 UTC),
        // curfew runs at 11:00 IST (05:30 UTC).
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 12, 25, 3, 30));
        let sns = FakeSns::default();
        let out = run_watchdog(
            &json!({"mode": "curfew_check"}),
            &test_env(),
            &ec2,
            &FakeSsm::empty(),
            &sns,
            utc(2026, 12, 25, 5, 30),
        )
        .await
        .expect("run_watchdog");
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(ec2.stop_calls.borrow().len(), 1);
    }

    #[tokio::test]
    async fn test_wave42_budget_stop_latch_72h_and_digest_day3_and_holiday_watchdog() {
        // 1. budget_stop_latch & budget_killswitch agree on 72h lag (UTC days 1-3).
        assert_eq!(
            crate::budget_stop_latch::KILLSWITCH_NOTIFICATION_LAG_HOURS,
            72
        );
        assert_eq!(
            crate::budget_stop_latch::killswitch_billing_month(utc(2026, 10, 3, 23, 59)),
            "2026-09"
        );
        assert_eq!(
            crate::budget_stop_latch::killswitch_billing_month(utc(2026, 10, 4, 0, 0)),
            "2026-10"
        );
        assert_eq!(
            crate::budget_killswitch::notice_for_an_ended_month(
                utc(2026, 12, 3, 23, 0),
                utc(2026, 12, 3, 23, 30),
            )
            .as_deref(),
            Some("2026-11")
        );
        assert_eq!(
            crate::budget_killswitch::notice_for_an_ended_month(
                utc(2026, 12, 4, 0, 0),
                utc(2026, 12, 4, 0, 15),
            ),
            None
        );
        let ended = crate::budget_killswitch::ended_month_payload(
            "i-0test",
            "2026-11",
            "2026-12",
            "notice body",
        );
        assert!(
            ended.message.contains("from the 4th on"),
            "ended-month message must say 'from the 4th on': {}",
            ended.message
        );

        // 2. budget_digest suppresses red emoji and 100%+ percentage on UTC days 1-3
        // when spend may still be last month's total; day 4+ renders red normally.
        for day in 1..=3 {
            let d = chrono::NaiveDate::from_ymd_opt(2027, 1, day).unwrap();
            let (msg, _) = crate::budget_digest::render_digest(d, 90.0, Some(f64::from(day)));
            assert!(
                msg.starts_with("ℹ️ *AWS Cost — tickvault*"),
                "day {day} must use neutral emoji: {msg}"
            );
            assert!(!msg.contains("🔴"), "day {day} must not show red: {msg}");
            assert!(
                !msg.contains("100%") && !msg.contains("113%"),
                "day {day} must not show alarming percentage: {msg}"
            );
            assert!(
                msg.contains("stop-budget_: pending (may still be last month's total)"),
                "day {day} must mark stop-budget pending: {msg}"
            );
        }
        let day4 = chrono::NaiveDate::from_ymd_opt(2027, 1, 4).unwrap();
        let (msg_day4, _) = crate::budget_digest::render_digest(day4, 90.0, Some(4.0));
        assert!(
            msg_day4.starts_with("🔴 *AWS Cost — tickvault*"),
            "day 4 over-budget must render red: {msg_day4}"
        );

        // 3. start_watchdog mode=check on a weekday NSE holiday (Tue 2026-11-10)
        // when the box was manually started late (03:12 UTC = 08:42 IST) during
        // the 03:15 UTC check window MUST NOT emit LAMBDA-START-01 or page.
        let holiday_check_now = utc(2026, 11, 10, 3, 15);
        assert!(!crate::nse_calendar::is_nse_trading_day_at(
            holiday_check_now
        ));
        let holiday_manual_launch = utc(2026, 11, 10, 3, 12);
        let sns = FakeSns::default();
        let ec2 = FakeEc2::new(Some("running")).launch(holiday_manual_launch);
        let out = run(
            json!({"mode": "check"}),
            &ec2,
            &FakeSsm::raising(),
            &sns,
            holiday_check_now,
        )
        .await;
        assert_eq!(out["alerted"], json!(false), "{out}");
        assert_eq!(out["self_started"], json!(false), "{out}");
        assert_eq!(out["skipped"], json!("non_trading_day"), "{out}");
        assert!(
            sns.published.borrow().is_empty(),
            "manual start on NSE weekday holiday must never page"
        );
    }

    #[tokio::test]
    async fn test_wave48_weekday_muhurat_daily_stop_and_stop_check_honor_drain_hold() {
        // Wednesday 2026-10-21 has an evening Muhurat session 18:00-19:15 IST.
        // A drain hold written at 19:30 IST (14:00 UTC) and released at 19:30 IST
        // falls inside [16:25, 07:30) IST for Muhurat and within the 8h recent window
        // at 00:50 IST the next morning (19:20 UTC on 2026-10-21).
        let mut env = test_env();
        env.muhurat_sessions = "2026-10-21@18:00-19:15".to_string();

        // 1. daily_stop at 20:30 IST (15:00 UTC, after 20:15 box_stop) with an active
        //    drain hold: must honor the Muhurat 16:25 IST earliest floor and skip stop.
        let now_daily = utc(2026, 10, 21, 15, 0);
        let active_hold = json!({
            "v": 1,
            "state": "holding",
            "written_unix": (now_daily - Duration::minutes(5)).timestamp(),
            "until_unix": (now_daily + Duration::minutes(20)).timestamp(),
            "left": "muhurat wal drain"
        })
        .to_string();
        let ssm_active =
            FakeSsm::empty().set(crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM, &active_hold);
        let ec2_daily = FakeEc2::new(Some("running")).launch(utc(2026, 10, 21, 12, 0));
        let sns_daily = FakeSns::default();
        let out_daily = run_watchdog(
            &json!({"mode": "daily_stop"}),
            &env,
            &ec2_daily,
            &ssm_active,
            &sns_daily,
            now_daily,
        )
        .await
        .expect("daily_stop ok");
        assert_eq!(out_daily["skipped"], json!("drain_hold"), "{out_daily}");
        assert!(ec2_daily.stop_calls.borrow().is_empty());

        // 2. stop_check at 00:50 IST Thu (19:20 UTC Wed) after a weekday Muhurat
        //    drain hold released at 19:30 IST (14:00 UTC): must recognize RecentlyHeld
        //    via earliest_ist_secs_for and self-stop SILENTLY (zero false page!).
        let now_check = utc(2026, 10, 21, 19, 20);
        let released_at = utc(2026, 10, 21, 14, 0);
        let released_hold = json!({
            "v": 1,
            "state": "released",
            "written_unix": released_at.timestamp(),
            "until_unix": released_at.timestamp(),
            "left": ""
        })
        .to_string();
        let ssm_released =
            FakeSsm::empty().set(crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM, &released_hold);
        let ec2_check = FakeEc2::new(Some("running")).launch(utc(2026, 10, 21, 12, 0));
        let sns_check = FakeSns::default();
        let out_check = run_watchdog(
            &json!({"mode": "stop_check"}),
            &env,
            &ec2_check,
            &ssm_released,
            &sns_check,
            now_check,
        )
        .await
        .expect("stop_check ok");
        assert_eq!(out_check["self_stopped"], json!(true), "{out_check}");
        assert_eq!(out_check["alerted"], json!(false), "{out_check}");
        assert_eq!(ec2_check.stop_calls.borrow().len(), 1);
        assert!(
            sns_check.published.borrow().is_empty(),
            "weekday Muhurat drain hold must silence stop_check without a false page"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave48_stalled_ssm_times_out_at_5s_without_blocking_daily_stop() {
        struct HangingSsm;
        impl SsmApi for HangingSsm {
            async fn get_parameter(&self, _name: &str) -> Result<String, String> {
                std::future::pending::<Result<String, String>>().await
            }
        }

        // daily_stop reads drain_hold + keep_alive; both hang forever on HangingSsm,
        // yet each must time out at AWS_OPTIONAL_SSM_TIMEOUT_SECS (5s) so EC2 stop runs.
        let now = utc(2026, 6, 10, 19, 5); // 00:35 IST
        let ec2 = FakeEc2::new(Some("running")).launch(utc(2026, 6, 10, 3, 1));
        let sns = FakeSns::default();
        let started = tokio::time::Instant::now();
        let out = run_watchdog(
            &json!({"mode": "daily_stop"}),
            &test_env(),
            &ec2,
            &HangingSsm,
            &sns,
            now,
        )
        .await
        .expect("daily_stop finishes despite hanging SSM");
        assert_eq!(out["stopped"], json!(true), "{out}");
        assert_eq!(ec2.stop_calls.borrow().len(), 1);
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(AWS_OPTIONAL_SSM_TIMEOUT_SECS),
            "timeout must trigger at AWS_OPTIONAL_SSM_TIMEOUT_SECS"
        );
    }
}

// ---------------------------------------------------------------------------
// The live SDK adapters and `handle`, driven through the REAL AWS SDK against
// a loopback account (crate::test_support). The decision logic above is
// covered with fakes; these prove the adapters turn real EC2 / SSM / SNS
// replies into the values that logic reads.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod sdk_loopback_tests {
    use super::*;
    use crate::test_support::{
        EnvVarGuard, Fleet, aws_env_guards, ec2_error, env_lock, loopback_sdk_config, operations,
        recorded, start_fleet, start_loopback_aws,
    };

    async fn adapters(
        fleet: Fleet,
    ) -> (
        SdkEc2,
        SdkSsm,
        SdkSns,
        std::sync::Arc<std::sync::Mutex<Vec<crate::test_support::LoopbackRequest>>>,
    ) {
        let (endpoint, requests) = start_fleet(fleet).await;
        let config = loopback_sdk_config(&endpoint).await;
        (
            SdkEc2 {
                client: aws_sdk_ec2::Client::new(&config),
                sdk_config: config.clone(),
            },
            SdkSsm {
                client: aws_sdk_ssm::Client::new(&config),
            },
            SdkSns {
                client: aws_sdk_sns::Client::new(&config),
            },
            requests,
        )
    }

    #[tokio::test]
    async fn test_sdk_ec2_describe_reads_state_launch_time_and_public_ip() {
        let (ec2, _, _, requests) = adapters(Fleet::default()).await;
        let desc = ec2
            .describe("i-0loopback")
            .await
            .expect("describe succeeds")
            .expect("one instance");
        assert_eq!(desc.state, "running");
        assert_eq!(desc.public_ip.as_deref(), Some("203.0.113.7"));
        assert_eq!(
            desc.launch_time.map(|t| t.to_rfc3339()),
            Some("2026-10-30T03:00:00+00:00".to_string())
        );
        let seen = recorded(&requests);
        assert_eq!(
            seen[0].form_value("InstanceId.1").as_deref(),
            Some("i-0loopback")
        );
    }

    #[tokio::test]
    async fn test_sdk_ec2_describe_with_no_reservation_is_not_found() {
        let (ec2, _, _, _) = adapters(Fleet {
            instance_state: None,
            ..Fleet::default()
        })
        .await;
        assert!(
            ec2.describe("i-0gone")
                .await
                .expect("describe succeeds")
                .is_none()
        );
        assert_eq!(instance_info(&ec2, "i-0gone").await.0, "not-found");
    }

    #[tokio::test]
    async fn test_sdk_ec2_errors_surface_as_text() {
        let (ec2, _, _, _) = adapters(Fleet {
            fail: vec!["DescribeInstances", "StartInstances", "StopInstances"],
            ..Fleet::default()
        })
        .await;
        assert!(ec2.describe("i-0x").await.is_err());
        assert!(ec2.start_instances("i-0x").await.is_err());
        assert!(ec2.stop_instances("i-0x").await.is_err());
    }

    /// The real client against the EC2 error reply AWS sends for a capacity
    /// refusal (HTTP 500, the code in the XML body). `SdkError::to_string()`
    /// is only "service error", which classified this as `Other`.
    #[tokio::test]
    async fn test_regression_sdk_capacity_refusal_is_classified() {
        let (endpoint, _requests) = start_loopback_aws(|_req| {
            let mut reply = ec2_error(
                "InsufficientInstanceCapacity",
                "We currently do not have sufficient r8g.large capacity in the \
                 Availability Zone you requested (ap-south-1b).",
            );
            reply.status = 500;
            reply
        })
        .await;
        let config = loopback_sdk_config(&endpoint).await;
        let ec2 = SdkEc2 {
            client: aws_sdk_ec2::Client::new(&config),
            sdk_config: config,
        };
        assert_eq!(
            try_self_start(&ec2, "i-0x").await,
            StartAttempt::Failed(StartFailureKind::CapacityRefusal)
        );
    }

    /// Any other refusal still classifies as `Other` and names its code.
    #[tokio::test]
    async fn test_sdk_permission_refusal_is_not_capacity_and_names_its_code() {
        let (ec2, _, _, _) = adapters(Fleet {
            fail: vec!["StartInstances"],
            ..Fleet::default()
        })
        .await;
        let text = ec2
            .start_instances("i-0x")
            .await
            .expect_err("the start is refused");
        assert!(text.contains("UnauthorizedOperation"), "{text}");
        assert_eq!(classify_start_failure(&text), StartFailureKind::Other);
    }

    #[tokio::test]
    async fn test_sdk_ec2_start_and_stop_send_the_instance_id() {
        let (ec2, _, _, requests) = adapters(Fleet::default()).await;
        ec2.start_instances("i-0loopback")
            .await
            .expect("start succeeds");
        ec2.stop_instances("i-0loopback")
            .await
            .expect("stop succeeds");
        assert_eq!(
            operations(&requests),
            vec!["StartInstances", "StopInstances"]
        );
        assert!(
            recorded(&requests)
                .iter()
                .all(|r| r.form_value("InstanceId.1").as_deref() == Some("i-0loopback"))
        );
    }

    #[tokio::test]
    async fn test_sdk_ssm_get_parameter_reads_the_value_and_surfaces_a_miss() {
        let mut ssm_values = std::collections::HashMap::new();
        ssm_values.insert(
            DEFAULT_KEEP_ALIVE_PARAM.to_string(),
            "2026-10-30T18:00:00+05:30".to_string(),
        );
        let (_, ssm, _, _) = adapters(Fleet {
            ssm: ssm_values,
            ..Fleet::default()
        })
        .await;
        assert_eq!(
            ssm.get_parameter(DEFAULT_KEEP_ALIVE_PARAM).await.as_deref(),
            Ok("2026-10-30T18:00:00+05:30")
        );
        let miss = ssm
            .get_parameter("/tickvault/prod/absent")
            .await
            .expect_err("an absent parameter is an error");
        assert!(miss.contains("ParameterNotFound"), "{miss}");
    }

    #[tokio::test]
    async fn test_sdk_sns_publish_sends_topic_subject_and_message() {
        let (_, _, sns, requests) = adapters(Fleet::default()).await;
        sns.publish(
            "arn:aws:sns:ap-south-1:1:tv",
            "subject line",
            "body text",
            false,
        )
        .await
        .expect("publish succeeds");
        let seen = recorded(&requests);
        assert_eq!(
            seen[0].form_value("TopicArn").as_deref(),
            Some("arn:aws:sns:ap-south-1:1:tv")
        );
        assert_eq!(
            seen[0].form_value("Subject").as_deref(),
            Some("subject line")
        );
        assert_eq!(seen[0].form_value("Message").as_deref(), Some("body text"));
        assert!(
            seen[0]
                .form_value("MessageAttributes.entry.1.Name")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_sdk_morning_sns_logs_only_the_accepted_message_receipt() {
        use crate::telegram_webhook::START_NOTICE_SUBJECT;
        use crate::test_support::{Captured, LoopbackResponse, start_loopback_aws};

        let id = "b5b1cc77-914a-57c5-a0ba-2515c6a30e93";
        for (wire_id, status, subject, tagged) in [
            (Some(id), 200, START_NOTICE_SUBJECT, true),
            (Some(id), 200, START_NOTICE_SUBJECT, false),
            (None, 200, START_NOTICE_SUBJECT, true),
            (
                Some("private-unexpected-text"),
                200,
                START_NOTICE_SUBJECT,
                true,
            ),
            (Some(id), 403, START_NOTICE_SUBJECT, true),
            (Some(id), 200, "another notice", false),
        ] {
            let (endpoint, requests) = start_loopback_aws(move |_| {
                if status == 403 {
                    return LoopbackResponse::xml(status, "<ErrorResponse><Error><Code>AccessDenied</Code></Error></ErrorResponse>");
                }
                let element = wire_id.map_or_else(String::new, |value| format!("<MessageId>{value}</MessageId>"));
                LoopbackResponse::xml(status, format!("<PublishResponse><PublishResult>{element}</PublishResult><ResponseMetadata><RequestId>different-request-id</RequestId></ResponseMetadata></PublishResponse>"))
            }).await;
            let sdk = SdkSns {
                client: aws_sdk_sns::Client::new(&loopback_sdk_config(&endpoint).await),
            };
            let captured = Captured::default();
            let writer = captured.clone();
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_env_filter("tickvault_aws_lambdas::start_watchdog=info")
                .with_writer(move || writer.clone())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            let result = sdk
                .publish(
                    "arn:aws:sns:ap-south-1:1:tv",
                    subject,
                    "private notice body",
                    tagged,
                )
                .await;
            assert_eq!(result.is_ok(), status == 200);
            assert_eq!(operations(&requests), vec!["Publish"]);
            let log = captured.text();
            assert!(
                !log.contains("private")
                    && !log.contains("different-request-id")
                    && !log.contains("arn:")
            );
            if status != 200 || subject != START_NOTICE_SUBJECT {
                assert!(log.is_empty());
            } else {
                assert_eq!(log.lines().count(), 1);
                let event: Value = serde_json::from_str(&log).expect("one JSON log event");
                assert_eq!(event["fields"]["operator_entry_tagged"], tagged);
                if wire_id == Some(id) {
                    assert_eq!(event["level"], "INFO");
                    assert_eq!(event["fields"]["sns_message_id"], id);
                } else {
                    assert_eq!(event["level"], "WARN");
                    assert!(event["fields"].get("sns_message_id").is_none());
                }
            }
        }
    }

    #[tokio::test]
    async fn test_sdk_sns_publish_failure_is_an_error() {
        let (_, _, sns, _) = adapters(Fleet {
            fail: vec!["Publish"],
            ..Fleet::default()
        })
        .await;
        let refused = sns
            .publish("arn:x", "s", "m", false)
            .await
            .expect_err("a refused publish is an error");
        assert!(refused.contains("AuthorizationError"), "{refused}");
    }

    #[test]
    fn test_watchdog_env_from_process_env_reads_overrides_and_defaults() {
        let _lock = env_lock();
        let keys = [
            "EC2_INSTANCE_ID",
            "ALERTS_TOPIC_ARN",
            "OPERATOR_PORTAL_URL",
            "KEEP_ALIVE_PARAM",
            "HOLIDAY_STOP_PARAM",
            "BUDGET_STOP_PARAM",
            "OWNER_STOP_PARAM",
            "DRAIN_HOLD_PARAM",
            crate::muhurat_window::MUHURAT_SESSIONS_ENV,
        ];
        {
            let _unset: Vec<EnvVarGuard> = keys.iter().map(|k| EnvVarGuard::set(k, None)).collect();
            let env = WatchdogEnv::from_process_env();
            assert_eq!(env.instance_id, "");
            assert_eq!(env.alerts_topic_arn, "");
            assert!(env.operator_portal_url.is_none());
            assert_eq!(env.keep_alive_param, DEFAULT_KEEP_ALIVE_PARAM);
            assert_eq!(env.holiday_stop_param, DEFAULT_HOLIDAY_STOP_PARAM);
            assert_eq!(
                env.budget_stop_param,
                crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM
            );
            assert_eq!(
                env.owner_stop_param,
                crate::owner_stop::DEFAULT_OWNER_STOP_PARAM
            );
            assert_eq!(
                env.drain_hold_param,
                crate::drain_hold::DEFAULT_DRAIN_HOLD_PARAM
            );
            assert_eq!(env.muhurat_sessions, "");
        }
        let _set: Vec<EnvVarGuard> = keys
            .iter()
            .map(|k| EnvVarGuard::set(k, Some(&format!("v-{k}"))))
            .collect();
        let env = WatchdogEnv::from_process_env();
        assert_eq!(env.instance_id, "v-EC2_INSTANCE_ID");
        assert_eq!(env.alerts_topic_arn, "v-ALERTS_TOPIC_ARN");
        assert!(
            env.operator_portal_url.is_none(),
            "unusable operator URL must fail closed"
        );
        assert_eq!(env.keep_alive_param, "v-KEEP_ALIVE_PARAM");
        assert_eq!(env.holiday_stop_param, "v-HOLIDAY_STOP_PARAM");
        assert_eq!(env.budget_stop_param, "v-BUDGET_STOP_PARAM");
        assert_eq!(env.owner_stop_param, "v-OWNER_STOP_PARAM");
        assert_eq!(env.drain_hold_param, "v-DRAIN_HOLD_PARAM");
        assert_eq!(
            env.muhurat_sessions,
            format!("v-{}", crate::muhurat_window::MUHURAT_SESSIONS_ENV)
        );
    }

    /// `address_check` never reaches the box start/stop dispatch, and with no
    /// kept address configured it makes no AWS call at all. A Muhurat run
    /// keeps its own reply.
    #[test]
    fn test_handle_routes_the_address_check_and_keeps_the_muhurat_reply() {
        let _lock = env_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread fixture runtime")
            .block_on(async {
                let (endpoint, requests) = start_fleet(Fleet::default()).await;
                let _aws = aws_env_guards(&endpoint);
                let _id = EnvVarGuard::set("EC2_INSTANCE_ID", Some("i-0loopback"));
                let _kept =
                    EnvVarGuard::set(crate::address_check::KEPT_EIP_ALLOCATION_ID_ENV, None);
                let _sessions = EnvVarGuard::set(crate::muhurat_window::MUHURAT_SESSIONS_ENV, None);

                let out = handle(json!({"mode": "address_check"}))
                    .await
                    .expect("quiet");
                assert_eq!(out["mode"], json!("address_check"));
                assert_eq!(out["decision"], json!("no_kept_address"));
                let out = handle(json!({"mode": "muhurat_check"}))
                    .await
                    .expect("quiet");
                assert_eq!(out["mode"], json!("muhurat_check"));
                assert_eq!(out["phase"], json!("not_today"));
                assert!(operations(&requests).is_empty());
            });
    }

    #[test]
    fn test_handle_ping_publishes_the_tagged_portal_in_the_sns_request() {
        let _lock = env_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread fixture runtime")
            .block_on(async {
                let (endpoint, requests) = start_fleet(Fleet::default()).await;
                let _aws = aws_env_guards(&endpoint);
                let _id = EnvVarGuard::set("EC2_INSTANCE_ID", Some("i-0loopback"));
                let _topic =
                    EnvVarGuard::set("ALERTS_TOPIC_ARN", Some("arn:aws:sns:ap-south-1:1:tv"));
                let _portal =
                    EnvVarGuard::set("OPERATOR_PORTAL_URL", Some("https://portal.example.org/"));

                let out = handle(json!({"mode": "ping"}))
                    .await
                    .expect("ping succeeds");
                assert!(out.is_object(), "{out}");
                // `handle` reads the real clock. Since 2026-11-07 the ping is
                // silent on a weekend or NSE holiday, so on such a day the
                // SDK path ends at the calendar check (the publish path is
                // covered by the fake-clock ping tests above).
                if !crate::nse_calendar::is_nse_trading_day_at(Utc::now()) {
                    assert_eq!(out["skipped"], json!("non_trading_day"), "{out}");
                    return;
                }
                let ops = operations(&requests);
                assert!(!ops.iter().any(|o| o == "DescribeInstances"), "{ops:?}");
                let publish = recorded(&requests)
                    .into_iter()
                    .find(|r| r.query_action().as_deref() == Some("Publish"))
                    .expect("the ping publishes");
                let message = publish.form_value("Message").unwrap_or_default();
                assert!(
                    message.contains("https://portal.example.org/"),
                    "the start message carries the dashboard link: {message}"
                );
                assert_eq!(
                    publish
                        .form_value("MessageAttributes.entry.1.Name")
                        .as_deref(),
                    Some("TickvaultEntry")
                );
                assert_eq!(
                    publish
                        .form_value("MessageAttributes.entry.1.Value.DataType")
                        .as_deref(),
                    Some("String")
                );
                assert_eq!(
                    publish
                        .form_value("MessageAttributes.entry.1.Value.StringValue")
                        .as_deref(),
                    Some("operator-portal")
                );
            });
    }
}
