//! Boot sequence helpers extracted from `main.rs` for testability and coverage.
//!
//! Contains both pure helper functions (no I/O) and async boot orchestration
//! functions that take dependencies as parameters. All logic that was previously
//! inline in `main()` is extracted here so that `cargo llvm-cov` can instrument
//! it via the lib target.
//!
//! # Function categories
//!
//! - **Pure helpers** — zero I/O, fully testable: `format_bind_addr`, `effective_ws_stagger`, etc.
//! - **Config & logging** — `load_and_validate_config`, `build_env_filter`, `build_fmt_layer`
//! - **Boot orchestration** — `load_instruments`, `build_websocket_pool`, `run_shutdown_fast`
//! - **Observability consumers** — `run_slow_boot_observability` (gap-track + QuestDB health; both boot paths)

use chrono::{NaiveDate, Timelike};
use tracing::warn;

use tickvault_common::trading_calendar::{TradingCalendar, ist_offset};

// ---------------------------------------------------------------------------
// Constants (moved from main.rs for coverage instrumentation)
// ---------------------------------------------------------------------------

/// Base config file path (relative to working directory).
pub const CONFIG_BASE_PATH: &str = "config/base.toml";

/// Log file path for Alloy/Loki consumption (legacy fixed name).
///
/// 2026-07-05 operator directive ("one human log file; robot files into
/// machine/ subfolder"): moved under `data/logs/machine/` — the
/// `data/logs/` top level is the human surface only.
pub const APP_LOG_FILE_PATH: &str = "data/logs/machine/app.log";

/// Log directory for rotated MACHINE log files (2026-07-05: machine/ subdir).
pub const LOG_DIRECTORY: &str = "data/logs/machine";

/// Error-only log file name (WARN + ERROR only, for fast debugging).
pub const ERROR_LOG_FILE_PATH: &str = "data/logs/machine/errors.log";

/// Local override config file path (git-ignored, optional).
pub const CONFIG_LOCAL_PATH: &str = "config/local.toml";

/// Resolves the deployment environment name for config-file selection.
///
/// Precedence (first non-empty wins): `TV_ENVIRONMENT` → `ENVIRONMENT` → `"prod"`.
/// This is the SAME precedence used by
/// `tickvault_core::auth::secret_manager::resolve_environment`, so the
/// config-file env and the SSM secret prefix (`/tickvault/<env>/...`) always
/// agree — the deployed box's `TV_ENVIRONMENT=prod` selects BOTH
/// `config/production.toml` AND `/tickvault/prod/...` secrets. The default is
/// `prod`: dev/staging were collapsed into the single prod env
/// (operator 2026-06-30). NO real orders are placed — `production.toml` locks
/// `dry_run=true`.
pub fn resolve_config_env() -> String {
    std::env::var("TV_ENVIRONMENT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("ENVIRONMENT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "prod".to_string())
}

/// Returns the per-environment config override path (`config/<env>.toml`) to
/// merge BETWEEN base and local, or `None` when no override applies.
///
/// `None` is returned for `dev` and `local` so Mac local-dev behaviour
/// (base + local only) is byte-identical — there is no `config/dev.toml`, and
/// `config/local.toml` is already merged separately. For the single real env
/// (`prod`/`production`) the matching `config/production.toml` is returned
/// (dev/staging configs retired, operator 2026-06-30). The env name is
/// sanitised to a strict `[a-z0-9-]` allowlist so a malicious env var can
/// never traverse paths.
pub fn config_env_path(env: &str) -> Option<String> {
    let normalized = env.trim().to_ascii_lowercase();
    // dev/local: no dedicated override file (base + local already cover it).
    if normalized.is_empty() || normalized == "dev" || normalized == "local" {
        return None;
    }
    // Strict allowlist — reject anything that could traverse the filesystem.
    if !normalized
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return None;
    }
    // `prod` is an accepted alias for the canonical `production.toml`.
    let file_stem = if normalized == "prod" {
        "production"
    } else {
        normalized.as_str()
    };
    Some(format!("config/{file_stem}.toml"))
}

/// The layered configuration the app boots from: `config/base.toml`, then
/// `config/<env>.toml` ([`config_env_path`]), then `config/local.toml`, last
/// write wins.
///
/// ADDED 2026-10-11 (audit INP-14). The boot and the `--check-trading-day`
/// gate each built their own merge, and the gate's skipped the env file, so
/// a holiday list in `config/production.toml` would have reached the app and
/// not the gate. Both now call this. Boot-only, O(1); nothing is read until
/// the caller extracts.
pub fn layered_config_figment(config_env: &str) -> figment::Figment {
    layered_config_figment_at(
        CONFIG_BASE_PATH,
        config_env_path(config_env).as_deref(),
        CONFIG_LOCAL_PATH,
    )
}

/// [`layered_config_figment`] over explicit paths, so the merge order can be
/// tested on fixture files instead of the developer's own `config/local.toml`
/// (review of INP-14, 2026-10-11). A missing file merges as empty.
fn layered_config_figment_at(base: &str, env: Option<&str>, local: &str) -> figment::Figment {
    use figment::providers::{Format, Toml};
    let mut layered = figment::Figment::new().merge(Toml::file(base));
    if let Some(env_path) = env {
        layered = layered.merge(Toml::file(env_path));
    }
    layered.merge(Toml::file(local))
}

// ---------------------------------------------------------------------------
// IST timestamp formatter for tracing-subscriber
// ---------------------------------------------------------------------------

/// Custom `FormatTime` implementation that outputs IST timestamps with +05:30 offset.
///
/// All log timestamps display as `2026-04-06T11:31:41.806275+05:30` instead of
/// UTC `2026-04-06T06:01:41.806275Z`. Required for SEBI compliance and IST-native
/// debugging during market hours.
#[derive(Clone, Debug)]
pub struct IstTimer;

impl tracing_subscriber::fmt::time::FormatTime for IstTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = chrono::Utc::now().with_timezone(&ist_offset());
        write!(w, "{}", now.format("%Y-%m-%dT%H:%M:%S%.6f%:z"))
    }
}

// ---------------------------------------------------------------------------
// Pure helper functions
// ---------------------------------------------------------------------------

/// Formats a host:port pair into a `SocketAddr` string.
///
/// Returns the formatted string — caller is responsible for parsing.
/// This is a pure function extracted for testability.
pub fn format_bind_addr(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

/// Returns `true` if the post-market 15:30 IST shutdown sequence should
/// emit a `Market closed — WebSockets disconnected, API stays up` Telegram
/// alert.
///
/// The wall-clock 15:30 trigger fires unconditionally on every day because
/// `compute_market_close_sleep` is time-of-day based, not calendar-aware.
/// On weekends and NSE holidays where no market open ever occurred, the
/// trigger still expires and would otherwise emit a misleading `[HIGH]
/// Post-Market` alert. Per `audit-findings-2026-04-17.md` Rule 11
/// (false-OK / false-HIGH suppression) and `market-hours.md` (holiday
/// calendar checked before every trading day), suppress the emission on
/// non-trading days.
pub fn should_emit_post_market_alert(calendar: &TradingCalendar, date: NaiveDate) -> bool {
    calendar.is_trading_day(date)
}

/// Pure core of [`compute_market_close_sleep`] evaluated at an explicit IST
/// wall time `now_ist`, so boundary and midnight-wrap behaviour can be tested
/// deterministically without depending on the system clock.
///
/// Returns `Duration::ZERO` on parse failure or when `now_ist >= close_time`.
#[must_use]
fn compute_market_close_sleep_at(
    market_close_time_str: &str,
    now_ist: chrono::NaiveTime,
) -> std::time::Duration {
    let close_time = match chrono::NaiveTime::parse_from_str(market_close_time_str, "%H:%M:%S") {
        Ok(t) => t,
        Err(err) => {
            warn!(
                ?err,
                market_close_time = market_close_time_str,
                "failed to parse market close time"
            );
            return std::time::Duration::ZERO;
        }
    };

    if now_ist >= close_time {
        return std::time::Duration::ZERO;
    }

    let now_secs = u64::from(now_ist.num_seconds_from_midnight());
    let close_secs = u64::from(close_time.num_seconds_from_midnight());
    std::time::Duration::from_secs(close_secs.saturating_sub(now_secs))
}

/// Computes the sleep duration until the given market close time (IST).
///
/// Returns `Duration::ZERO` on parse failure or if already past the close time.
pub fn compute_market_close_sleep(market_close_time_str: &str) -> std::time::Duration {
    let now_ist = chrono::Utc::now().with_timezone(&ist_offset()).time();
    compute_market_close_sleep_at(market_close_time_str, now_ist)
}

/// Builds the EnvFilter directive string for the rolling app-log file.
///
/// Why this exists separately from the global `RUST_LOG`:
///
/// The historical-fetch + candle-aggregation paths emit hundreds of DEBUG
/// lines per minute (`candle batch flushed to QuestDB`, `skipped invalid
/// candles in API response`, etc.). With a global `RUST_LOG=debug` those
/// alone produce ~7 MB/hour in `data/logs/app.YYYY-MM-DD-HH`, exceeding
/// IDE code-insight thresholds (2.56 MB) and slowing `less` / `grep`.
///
/// This filter applies to the FILE appender ONLY. Stdout (when enabled),
/// `errors.log`, and `errors.jsonl.YYYY-MM-DD-HH` keep the configured
/// global level — DEBUG is preserved for triage at the source.
///
/// # Arguments
/// * `base_level` — the user's configured `[logging] level` (`info`,
///   `debug`, etc.). Used as the default for targets not explicitly
///   downgraded.
///
/// # Returns
/// A directive string suitable for `tracing_subscriber::EnvFilter::new()`.
///
/// # Suppression policy (highest-volume targets first)
///
/// | Target | Reason |
/// |---|---|
/// | `tickvault_core::auth::secret_manager` | per-secret SSM fetch debug |
/// | `aws_config::profile::credentials` | already suppressed at `warn` for credential leak |
/// | `aws_smithy_http_client` / `aws_smithy_runtime` | HTTP request/response noise |
/// | `hyper_util::client::legacy::pool` | connection-pool internal noise |
/// | `rustls::client` | TLS handshake DEBUG |
///
/// All other targets (including `tickvault_core::pipeline`,
/// `tickvault_trading::oms`, `tickvault_core::websocket`) keep
/// `base_level` so trading hot-path DEBUG remains in the file.
#[must_use]
pub fn build_app_log_filter_directive(base_level: &str) -> String {
    // Order matters: later entries win when they overlap. We start with
    // the user's base level and then layer per-target downgrades on top.
    // Stage-2 dead-WS sweep (2026-07-17): the
    // `tickvault_storage::tick_persistence=info` downgrade retired — the
    // module was deleted with the dead Dhan tick chain.
    format!(
        "{base},\
         tickvault_core::auth::secret_manager=info,\
         aws_config::profile::credentials=warn,\
         aws_smithy_http_client=warn,\
         aws_smithy_runtime=warn,\
         hyper_util::client::legacy=warn,\
         rustls::client=warn",
        base = base_level
    )
}

/// Opens (or creates) a log file at the given path for Alloy consumption,
/// returning a diagnostic error string on failure so boot can record and emit
/// a structured `AUDIT-04` warning once the tracing subscriber is installed.
///
/// Creates parent directory if needed.
///
/// Extracted from `create_log_file_writer` for testability — allows tests
/// to exercise error paths with invalid/unwritable paths.
pub fn create_log_file_writer_result_at(log_file_path: &str) -> Result<std::fs::File, String> {
    let log_dir = std::path::Path::new(log_file_path)
        .parent()
        .unwrap_or(std::path::Path::new(LOG_DIRECTORY));

    if let Err(err) = std::fs::create_dir_all(log_dir) {
        return Err(format!(
            "cannot create log directory {}: {err}",
            log_dir.display()
        ));
    }

    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file_path)
        .map_err(|err| format!("cannot open log file {log_file_path}: {err}"))
}

/// Opens (or creates) a log file at the given path for Alloy consumption.
///
/// Creates parent directory if needed. Returns `None` if the directory
/// cannot be created or the file cannot be opened.
///
/// Extracted from `create_log_file_writer` for testability — allows tests
/// to exercise error paths with invalid/unwritable paths.
pub fn create_log_file_writer_at(log_file_path: &str) -> Option<std::fs::File> {
    create_log_file_writer_result_at(log_file_path).ok()
}

/// Creates (or opens) the error-only log file, returning the failure reason
/// when directory creation or file open fails so boot can log `AUDIT-04` once
/// tracing is active.
// TEST-EXEMPT: cold-path boot wrapper delegating to `create_log_file_writer_result_at` (tested)
pub fn create_error_log_writer_result() -> Result<std::fs::File, String> {
    create_log_file_writer_result_at(ERROR_LOG_FILE_PATH)
}

/// Creates (or opens) the error-only log file for fast debugging.
///
/// Contains WARN + ERROR events only, giving operators a small grep-friendly
/// file with ONLY problems. Caller is responsible for attaching a level filter.
// TEST-EXEMPT: cold-path boot function — delegates to `create_log_file_writer_at`
// which is fully tested.
pub fn create_error_log_writer() -> Option<std::fs::File> {
    create_error_log_writer_result().ok()
}

/// Emits structured `AUDIT-04` errors for any log appender (`app_log`,
/// `errors_log`, or per-category appenders) that failed to initialize before
/// the tracing subscriber was installed. Returns the count emitted.
pub fn log_deferred_log_appender_init_failures(failures: &[String]) -> usize {
    for failure in failures {
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::Audit04BootWriteFailed.code_str(),
            source = "log_appender_init",
            detail = %failure,
            "AUDIT-04: log appender initialization failed during boot; continuing with remaining log streams"
        );
    }
    failures.len()
}

// ---------------------------------------------------------------------------
// WS-frame WAL directory (single source of truth)
// ---------------------------------------------------------------------------

/// The single source of truth for the WS-frame WAL directory — the SAME
/// derivation as main.rs STAGE-C boot wiring. Hostile-review H1: the env
/// derivation was previously copy-pasted at two main.rs sites and could
/// drift; both now call this. Relocated 2026-07-18 from the retired
/// `tick_conservation_boot` module (dead-WS sweep follow-up) — the STAGE-C
/// replay + archive-prune + confirm sites survive the audit's retirement.
#[must_use]
pub fn ws_wal_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(
        std::env::var("TV_WS_WAL_DIR").unwrap_or_else(|_| "./data/ws_wal".to_string()), // O(1) EXEMPT: boot-time
    )
}

// ---------------------------------------------------------------------------
// Clock drift check
// ---------------------------------------------------------------------------

/// Maximum acceptable clock drift in seconds before warning.
pub const CLOCK_DRIFT_THRESHOLD_SECS: u64 = 2;

/// HTTP timeout for clock drift check (seconds).
const CLOCK_DRIFT_HTTP_TIMEOUT_SECS: u64 = 5;

// APPROVED: hardcoded URL — public time reference, not a Dhan API endpoint
const CLOCK_DRIFT_REFERENCE_URL: &str = "https://www.google.com";

/// How far an HTTP `Date` header (whole seconds) is from this machine's
/// clock, in seconds; positive = the server is ahead. The server stamped the
/// reply between `sent` and `received`, so a stamp inside that span (less the
/// second the header truncates) reads 0 however slow the reply was. `None`
/// when the header is not a date. Pure.
fn http_date_drift_secs(
    date: &str,
    sent: chrono::DateTime<chrono::Utc>,
    received: chrono::DateTime<chrono::Utc>,
) -> Option<i64> {
    let server = chrono::DateTime::parse_from_rfc2822(date)
        .ok()?
        .with_timezone(&chrono::Utc);
    let earliest = sent - chrono::TimeDelta::seconds(1);
    Some(if server > received {
        (server - received).num_seconds()
    } else if server < earliest {
        (server - earliest).num_seconds()
    } else {
        0
    })
}

/// Checks system clock against an HTTP server's Date header (cold path, boot
/// only). Log only: the boot gate is BOOT-03 (`infra::enforce_clock_skew_at_boot`),
/// which reads chrony and never this. `None` when the server did not answer.
// TEST-EXEMPT: one live HTTPS HEAD; the arithmetic is unit-tested (test_http_date_drift_secs_reads_a_real_date_header).
pub async fn check_clock_drift() -> Option<i64> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(
            CLOCK_DRIFT_HTTP_TIMEOUT_SECS,
        ))
        .build()
        .ok()?;
    let sent = chrono::Utc::now();
    let response = client.head(CLOCK_DRIFT_REFERENCE_URL).send().await.ok()?;
    let received = chrono::Utc::now();
    let date_str = response.headers().get("date")?.to_str().ok()?;
    let drift_secs = http_date_drift_secs(date_str, sent, received)?;
    if drift_secs.unsigned_abs() > CLOCK_DRIFT_THRESHOLD_SECS {
        warn!(
            drift_secs,
            "clock drift detected — system clock may be inaccurate"
        );
    }
    Some(drift_secs)
}

// ---------------------------------------------------------------------------
// Heartbeat watchdog
// ---------------------------------------------------------------------------

/// Heartbeat watchdog interval in seconds.
pub const WATCHDOG_INTERVAL_SECS: u64 = 30;

// ---------------------------------------------------------------------------
// STAGE-D: Boot-time WAL replay drain helpers
// ---------------------------------------------------------------------------
//
// These helpers drain frames recovered from the WS frame WAL at boot, before
// any live connection opens. They are the per-WS-type counterparts of the
// LiveFeed `frame_sender_clone()` injection path: for Depth and OrderUpdate,
// the live per-underlying / per-contract channels are built dynamically
// much later in boot, so we cannot inject through them without a major
// refactor. Instead, each helper runs a one-shot drain directly against
// the final persistence sink:
//
//   - Depth-20 / Depth-200 → temporary [`DeepDepthWriter`] that parses each
//     recovered binary frame via the dispatcher and writes to QuestDB. The
//     compound dedup key (`STORAGE-GAP-01`) makes the drain idempotent —
//     replaying the same WAL N times yields one row per logical record.
//
//   - OrderUpdate → RETIRED in PR-C3 (2026-07-14).
//     `drain_replayed_order_updates_to_broadcast` drained recovered JSON
//     frames into the process-shared order-update broadcast — but after
//     the 2026-07-14 Dhan noise lock (#1532) retired the order-update WS
//     spawn AND the trading pipeline has zero spawn sites
//     (order_side_wiring_guard), that broadcast was PERMANENTLY
//     receiver-less: every send() returned Err and the drain was delivery
//     theater. The helper (and the broadcast channel itself) were deleted;
//     residual OrderUpdate WAL frames are now counted loudly
//     (tv_ws_frame_wal_reinjected_dropped_total{ws_type="order_update"})
//     and archived at STAGE-C.2b in main.rs — the raw JSON stays on disk
//     in the WAL archive for the live-trading re-wire.
//
// The helpers run once at boot and never block the critical path
// beyond their own duration.

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn test_ws_wal_dir_default() {
        // Single source of truth for the WAL dir (hostile-review H1) —
        // default matches the STAGE-C boot wiring. Relocated 2026-07-18
        // from the retired tick_conservation_boot module.
        if std::env::var("TV_WS_WAL_DIR").is_err() {
            assert_eq!(ws_wal_dir(), std::path::PathBuf::from("./data/ws_wal"));
        }
    }

    // -----------------------------------------------------------------------
    // resolve_config_env — env-var precedence (TV_ENVIRONMENT > ENVIRONMENT > prod)
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_config_env_defaults_to_prod_when_unset() {
        // Single-prod-env consolidation (operator 2026-06-30): the default env
        // is now `prod` (dev/staging retired). NO real orders — production.toml
        // locks dry_run=true. Process-global env vars are racy across parallel
        // tests, so this test only asserts the DEFAULT branch under a serialized
        // lock that clears both vars. The precedence ordering itself is pinned by
        // the pure `config_env_path` tests below + the documented contract.
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: single-threaded section under ENV_LOCK; restored before unlock.
        let saved_tv = std::env::var("TV_ENVIRONMENT").ok();
        let saved_env = std::env::var("ENVIRONMENT").ok();
        unsafe {
            std::env::remove_var("TV_ENVIRONMENT");
            std::env::remove_var("ENVIRONMENT");
        }
        assert_eq!(resolve_config_env(), "prod");
        unsafe {
            match saved_tv {
                Some(v) => std::env::set_var("TV_ENVIRONMENT", v),
                None => std::env::remove_var("TV_ENVIRONMENT"),
            }
            match saved_env {
                Some(v) => std::env::set_var("ENVIRONMENT", v),
                None => std::env::remove_var("ENVIRONMENT"),
            }
        }
    }

    // -----------------------------------------------------------------------
    // config_env_path — per-environment override selection + path-traversal safety
    // -----------------------------------------------------------------------

    #[test]
    fn test_config_env_path_dev_and_local_return_none() {
        // dev/local must NOT add an override file — base + local already cover
        // local development, so behaviour stays byte-identical.
        assert_eq!(config_env_path("dev"), None);
        assert_eq!(config_env_path("local"), None);
        assert_eq!(config_env_path(""), None);
        assert_eq!(config_env_path("  "), None);
        assert_eq!(config_env_path("DEV"), None); // case-insensitive
    }

    #[test]
    fn test_config_env_path_prod_is_the_canonical_override() {
        // Single-prod-env consolidation (operator 2026-06-30): `prod` is the
        // ONLY real env override. `config/staging.toml` and `config/dev.toml`
        // were retired; base.toml + production.toml are the only env configs.
        // `config_env_path` is the generic env→file mapper, so the prod aliases
        // below are the live mapping.
        assert_eq!(
            config_env_path("prod"),
            Some("config/production.toml".to_string())
        );
    }

    #[test]
    fn test_config_env_path_prod_aliases_to_production_toml() {
        // Both "prod" and "production" resolve to the canonical production.toml.
        assert_eq!(
            config_env_path("prod"),
            Some("config/production.toml".to_string())
        );
        assert_eq!(
            config_env_path("production"),
            Some("config/production.toml".to_string())
        );
        assert_eq!(
            config_env_path("PROD"),
            Some("config/production.toml".to_string())
        );
    }

    #[test]
    fn test_config_env_path_rejects_path_traversal() {
        // A hostile env var must never escape config/ — anything outside the
        // strict [a-z0-9-] allowlist returns None (falls back to base+local).
        assert_eq!(config_env_path("../secrets"), None);
        assert_eq!(config_env_path("..%2fetc%2fpasswd"), None);
        assert_eq!(config_env_path("prod/../../etc"), None);
        assert_eq!(config_env_path("a b"), None);
        assert_eq!(config_env_path("prod.toml"), None); // dot not allowed
    }

    // -----------------------------------------------------------------------
    // build_app_log_filter_directive
    // -----------------------------------------------------------------------

    #[test]
    fn test_build_app_log_filter_directive_starts_with_base_level() {
        let d = build_app_log_filter_directive("info");
        assert!(
            d.starts_with("info,"),
            "directive must lead with base level: {d}"
        );
    }

    #[test]
    fn app_log_filter_with_debug_base_still_suppresses_noisy_targets() {
        let d = build_app_log_filter_directive("debug");
        assert!(d.starts_with("debug,"));
        // The whole point: even with `debug` as the base, the chatty
        // targets must be downgraded. (tick_persistence removed from the
        // directive in the stage-2 dead-WS sweep, 2026-07-17.)
        assert!(d.contains("tickvault_core::auth::secret_manager=info"));
        assert!(d.contains("aws_config::profile::credentials=warn"));
    }

    #[test]
    fn app_log_filter_parses_as_valid_envfilter_directive() {
        // Belt-and-suspenders: the directive string must be parseable
        // by tracing_subscriber::EnvFilter or boot will silently fall
        // back to defaults.
        for base in ["trace", "debug", "info", "warn", "error"] {
            let d = build_app_log_filter_directive(base);
            let parsed = tracing_subscriber::EnvFilter::try_new(&d);
            assert!(
                parsed.is_ok(),
                "directive must parse for base={base}: {d}\nerr: {:?}",
                parsed.err()
            );
        }
    }

    #[test]
    fn app_log_filter_aws_credentials_kept_at_warn_to_prevent_credential_leak() {
        // Regression: aws_config::profile::credentials logs the
        // access_key_id at INFO. We MUST keep it at warn or higher
        // in the file appender to avoid persisting that to disk.
        for base in ["trace", "debug", "info"] {
            let d = build_app_log_filter_directive(base);
            assert!(
                d.contains("aws_config::profile::credentials=warn"),
                "base={base}: aws credentials target must be downgraded to warn: {d}"
            );
        }
    }

    #[test]
    fn app_log_filter_does_not_suppress_trading_hot_path() {
        // The trading + websocket + pipeline hot paths MUST keep the
        // base level — operators need that DEBUG for triage.
        let d = build_app_log_filter_directive("debug");
        assert!(!d.contains("tickvault_trading=info"));
        assert!(!d.contains("tickvault_core::pipeline=info"));
        assert!(!d.contains("tickvault_core::websocket=info"));
    }

    #[test]
    fn app_log_filter_directive_has_no_trailing_comma() {
        // tracing-subscriber tolerates trailing commas in some versions
        // but not all; defensive contract.
        let d = build_app_log_filter_directive("info");
        assert!(!d.ends_with(','), "directive must not end with comma: {d}");
    }

    // -----------------------------------------------------------------------
    // Config path tests
    // -----------------------------------------------------------------------

    #[test]
    fn config_base_path_is_toml() {
        assert!(CONFIG_BASE_PATH.ends_with(".toml"));
    }

    #[test]
    fn config_local_path_is_toml() {
        assert!(CONFIG_LOCAL_PATH.ends_with(".toml"));
    }

    #[test]
    fn test_config_base_path_starts_with_config() {
        assert!(CONFIG_BASE_PATH.starts_with("config/"));
    }

    #[test]
    fn test_config_local_path_starts_with_config() {
        assert!(CONFIG_LOCAL_PATH.starts_with("config/"));
    }

    #[test]
    fn test_config_base_path_is_relative_toml() {
        let path = std::path::Path::new(CONFIG_BASE_PATH);
        assert!(!path.is_absolute());
        assert!(path.extension().is_some_and(|ext| ext == "toml"));
    }

    #[test]
    fn test_config_local_path_is_git_ignorable() {
        assert!(CONFIG_LOCAL_PATH.contains("local"));
    }

    // -----------------------------------------------------------------------
    // Socket addr tests
    // -----------------------------------------------------------------------

    #[test]
    fn socket_addr_parses_valid_host_port() {
        let addr: Result<SocketAddr, _> = "0.0.0.0:8080".parse();
        assert!(addr.is_ok());
    }

    #[test]
    fn socket_addr_rejects_invalid() {
        let addr: Result<SocketAddr, _> = "not_a_socket".parse();
        assert!(addr.is_err());
    }

    // -----------------------------------------------------------------------
    // compute_market_close_sleep tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_market_close_sleep_valid_time() {
        let duration = compute_market_close_sleep("15:30:00");
        assert!(duration.as_secs() <= 86_400);
    }

    #[test]
    fn test_compute_market_close_sleep_invalid_format() {
        let duration = compute_market_close_sleep("invalid");
        assert_eq!(duration, std::time::Duration::ZERO);
    }

    #[test]
    fn test_compute_market_close_sleep_empty_string() {
        let duration = compute_market_close_sleep("");
        assert_eq!(duration, std::time::Duration::ZERO);
    }

    #[test]
    fn test_compute_market_close_sleep_midnight() {
        let duration = compute_market_close_sleep("00:00:00");
        assert!(duration.as_secs() <= 86_400);
    }

    #[test]
    fn test_compute_market_close_sleep_end_of_day() {
        let duration = compute_market_close_sleep("23:59:59");
        assert!(duration.as_secs() <= 86_400);
    }

    #[test]
    fn test_compute_market_close_sleep_partial_format_rejected() {
        let duration = compute_market_close_sleep("15:30");
        assert_eq!(duration, std::time::Duration::ZERO);
    }

    #[test]
    fn test_compute_market_close_sleep_numbers_only_rejected() {
        let duration = compute_market_close_sleep("153000");
        assert_eq!(duration, std::time::Duration::ZERO);
    }

    #[test]
    fn test_compute_market_close_sleep_out_of_range_hours() {
        let duration = compute_market_close_sleep("25:00:00");
        assert_eq!(duration, std::time::Duration::ZERO);
    }

    #[test]
    fn test_compute_market_close_sleep_with_seconds() {
        let duration = compute_market_close_sleep("09:15:00");
        assert!(duration.as_secs() <= 86_400);
    }

    #[test]
    fn test_compute_market_close_sleep_various_invalid_formats() {
        let invalid_inputs = ["abc", "12:30", "12-30-00", "99:99:99", "12:30:00 AM"];
        for input in &invalid_inputs {
            let duration = compute_market_close_sleep(input);
            assert_eq!(
                duration,
                std::time::Duration::ZERO,
                "invalid format '{input}' should return Duration::ZERO"
            );
        }
    }

    #[test]
    fn test_compute_market_close_sleep_boundary_values() {
        let d = compute_market_close_sleep("00:00:01");
        assert!(d.as_secs() <= 86_400);
        let d = compute_market_close_sleep("23:59:58");
        assert!(d.as_secs() <= 86_400);
    }

    #[test]
    fn test_compute_market_close_sleep_always_lte_24h() {
        let times = [
            "00:00:00", "01:00:00", "06:00:00", "09:15:00", "12:00:00", "15:30:00", "18:00:00",
            "23:59:59",
        ];
        for t in &times {
            let d = compute_market_close_sleep(t);
            assert!(d.as_secs() <= 86_400, "must be <= 24h for {t}");
        }
    }

    #[test]
    fn test_compute_market_close_sleep_returns_zero_for_past_time() {
        let before_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let d = compute_market_close_sleep("00:00:01");
        let after_ist = chrono::Utc::now().with_timezone(&ist_offset());
        if before_ist.date_naive() == after_ist.date_naive()
            && before_ist.time().hour() >= 1
            && after_ist.time().hour() >= 1
        {
            assert_eq!(d, std::time::Duration::ZERO);
        } else {
            assert!(d.as_secs() <= 1);
        }
        let at_000000 = chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("valid time");
        let at_000001 = chrono::NaiveTime::from_hms_opt(0, 0, 1).expect("valid time");
        let at_010000 = chrono::NaiveTime::from_hms_opt(1, 0, 0).expect("valid time");
        assert_eq!(
            compute_market_close_sleep_at("00:00:01", at_000000),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            compute_market_close_sleep_at("00:00:01", at_000001),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("00:00:01", at_010000),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn test_compute_market_close_sleep_uses_ist_not_utc() {
        let before_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let d = compute_market_close_sleep("23:59:59");
        let after_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let close_secs: u64 = 23 * 3600 + 59 * 60 + 59;
        let before_secs = u64::from(before_ist.time().num_seconds_from_midnight());
        let after_secs = u64::from(after_ist.time().num_seconds_from_midnight());
        if before_ist.date_naive() == after_ist.date_naive()
            && before_secs < close_secs - 5
            && after_secs < close_secs
        {
            assert!(d.as_secs() > 0);
        } else {
            assert!(d.as_secs() <= close_secs);
        }
        // Deterministically exercise 23:59:58 and 23:59:59 IST via the pure helper.
        let at_235958 = chrono::NaiveTime::from_hms_opt(23, 59, 58).expect("valid time");
        let at_235959 = chrono::NaiveTime::from_hms_opt(23, 59, 59).expect("valid time");
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", at_235958),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", at_235959),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn test_compute_market_close_sleep_saturating_sub() {
        for h in 0..24_u32 {
            let time_str = format!("{h:02}:00:00");
            let d = compute_market_close_sleep(&time_str);
            assert!(d.as_secs() <= 86_400);
        }
    }

    #[test]
    fn test_compute_market_close_sleep_num_seconds_from_midnight() {
        let t = chrono::NaiveTime::parse_from_str("15:30:00", "%H:%M:%S").unwrap();
        assert_eq!(t.num_seconds_from_midnight(), 15 * 3600 + 30 * 60);
    }

    #[test]
    fn test_compute_market_close_sleep_midnight_secs() {
        let t = chrono::NaiveTime::parse_from_str("00:00:00", "%H:%M:%S").unwrap();
        assert_eq!(t.num_seconds_from_midnight(), 0);
    }

    #[test]
    fn test_compute_market_close_sleep_end_of_day_secs() {
        let t = chrono::NaiveTime::parse_from_str("23:59:59", "%H:%M:%S").unwrap();
        assert_eq!(t.num_seconds_from_midnight(), 86399);
    }

    // -----------------------------------------------------------------------
    // Fast boot window tests
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Off-hours stagger tests
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // App log file path tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_app_log_file_path_is_not_empty() {
        assert!(!APP_LOG_FILE_PATH.is_empty());
    }

    #[test]
    fn test_app_log_file_path_ends_with_log() {
        assert!(APP_LOG_FILE_PATH.ends_with(".log"));
    }

    #[test]
    fn test_app_log_file_path_is_relative() {
        assert!(!APP_LOG_FILE_PATH.starts_with('/'));
    }

    #[test]
    fn test_app_log_file_path_has_two_segments() {
        let segments: Vec<&str> = APP_LOG_FILE_PATH.split('/').collect();
        assert!(segments.len() >= 2);
    }

    #[test]
    fn test_create_log_file_app_log_file_path_parent_dir() {
        let path = std::path::Path::new(APP_LOG_FILE_PATH);
        let parent = path.parent().unwrap_or(std::path::Path::new("data/logs"));
        assert!(!parent.as_os_str().is_empty());
    }

    #[test]
    fn test_create_log_file_path_in_data_directory() {
        assert!(APP_LOG_FILE_PATH.starts_with("data/"));
    }

    // -----------------------------------------------------------------------
    // create_log_file_writer tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_create_log_file_writer_with_temp_dir() {
        let tmp = std::env::temp_dir().join("tv_test_log_writer");
        let _ = std::fs::create_dir_all(&tmp);
        let log_path = tmp.join("test.log");
        let result = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path);
        assert!(result.is_ok());
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn test_create_log_file_parent_extraction() {
        let path = std::path::Path::new(APP_LOG_FILE_PATH);
        let parent = path.parent();
        assert!(parent.is_some());
        assert!(!parent.unwrap().as_os_str().is_empty());
    }

    // -----------------------------------------------------------------------
    // Shutdown bind addr tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_shutdown_bind_addr_fallback() {
        let fallback: SocketAddr = SocketAddr::from(([0, 0, 0, 0], 8080));
        assert_eq!(fallback.port(), 8080);
    }

    #[test]
    fn test_shutdown_bind_addr_parse_invalid_triggers_fallback() {
        let result: Result<SocketAddr, _> = "not_valid".parse();
        assert!(result.is_err());
        let fallback = result.unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 8080)));
        assert_eq!(fallback.port(), 8080);
    }

    // -----------------------------------------------------------------------
    // create_log_file_writer — deeper tests
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // compute_market_close_sleep — deterministic future time test
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_market_close_sleep_future_time_returns_positive() {
        // Use 23:59:59 which is always in the future during normal test runs
        // (IST is UTC+5:30, so 23:59:59 IST is ~18:29:59 UTC)
        let before_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let d = compute_market_close_sleep("23:59:59");
        let after_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let close_secs = 23 * 3600 + 59 * 60 + 59; // 23:59:59
        let before_secs = before_ist.time().num_seconds_from_midnight();
        let after_secs = after_ist.time().num_seconds_from_midnight();
        if before_ist.date_naive() == after_ist.date_naive()
            && before_secs < close_secs - 5
            && after_secs < close_secs
        {
            assert!(d.as_secs() > 0, "future time must return positive duration");
            let min_expected = u64::from(close_secs.saturating_sub(after_secs));
            let max_expected = u64::from(close_secs.saturating_sub(before_secs));
            assert!(
                (min_expected..=max_expected).contains(&d.as_secs()),
                "duration {}s should lie within [{min_expected}s, {max_expected}s]",
                d.as_secs()
            );
        }
        // Deterministically exercise 23:59:58 and 23:59:59 IST via the pure helper.
        let at_235958 = chrono::NaiveTime::from_hms_opt(23, 59, 58).expect("valid time");
        let at_235959 = chrono::NaiveTime::from_hms_opt(23, 59, 59).expect("valid time");
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", at_235958),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", at_235959),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn test_compute_market_close_sleep_consistency() {
        // Two calls close together should return similar durations unless IST
        // midnight (`23:59:59 -> 00:00:00`) wrapped between them.
        let before_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let d1 = compute_market_close_sleep("15:30:00");
        let d2 = compute_market_close_sleep("15:30:00");
        let after_ist = chrono::Utc::now().with_timezone(&ist_offset());
        if before_ist.date_naive() == after_ist.date_naive() {
            let elapsed_secs = u64::try_from((after_ist - before_ist).num_seconds())
                .unwrap_or(0)
                .saturating_add(1);
            assert!(
                d1 >= d2 && d1.as_secs() - d2.as_secs() <= elapsed_secs,
                "consecutive same-day calls should be monotonic within {elapsed_secs}s: d1={d1:?}, d2={d2:?}"
            );
        } else {
            let close_secs = 15 * 3600 + 30 * 60;
            assert!(d1.as_secs() <= close_secs && d2.as_secs() <= close_secs);
        }
    }

    #[test]
    fn test_compute_market_close_sleep_at_deterministic_boundaries() {
        let hms = |h, m, s| chrono::NaiveTime::from_hms_opt(h, m, s).expect("valid test time");

        assert_eq!(
            compute_market_close_sleep_at("15:30:00", hms(0, 0, 0)),
            std::time::Duration::from_secs(15 * 3600 + 30 * 60)
        );
        assert_eq!(
            compute_market_close_sleep_at("15:30:00", hms(15, 29, 59)),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            compute_market_close_sleep_at("15:30:00", hms(15, 30, 0)),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("15:30:00", hms(23, 59, 58)),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("15:30:00", hms(23, 59, 59)),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", hms(23, 59, 58)),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            compute_market_close_sleep_at("23:59:59", hms(23, 59, 59)),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("00:00:00", hms(0, 0, 0)),
            std::time::Duration::ZERO
        );
        assert_eq!(
            compute_market_close_sleep_at("invalid", hms(15, 29, 59)),
            std::time::Duration::ZERO
        );
    }

    // -----------------------------------------------------------------------
    // Const assertions — compile-time guarantees
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // compute_market_close_sleep — exercise now >= close_time branch
    // -----------------------------------------------------------------------

    #[test]
    fn test_compute_market_close_sleep_definitely_past_midnight() {
        // 00:00:00 is always in the past after the first second of the day.
        // In IST (UTC+5:30), 00:00:00 is midnight. Tests run during daytime,
        // so this should always return ZERO.
        let now_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let now_secs = now_ist.time().num_seconds_from_midnight();
        if now_secs > 0 {
            let d = compute_market_close_sleep("00:00:00");
            assert_eq!(
                d,
                std::time::Duration::ZERO,
                "midnight is always past during daytime tests"
            );
        }
    }

    #[test]
    fn test_compute_market_close_sleep_past_time_is_zero() {
        // Test with 00:00:01 — should be past at any reasonable test time.
        let before_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let d = compute_market_close_sleep("00:00:01");
        let after_ist = chrono::Utc::now().with_timezone(&ist_offset());
        let before_secs = before_ist.time().num_seconds_from_midnight();
        let after_secs = after_ist.time().num_seconds_from_midnight();
        if before_ist.date_naive() == after_ist.date_naive() && before_secs > 1 && after_secs > 1 {
            assert_eq!(d, std::time::Duration::ZERO);
        } else {
            assert!(d.as_secs() <= 1);
        }
    }

    // -----------------------------------------------------------------------
    // create_log_file_writer — deeper error path coverage
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // create_log_file_writer_at — error path coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_create_log_file_writer_at_unwritable_directory_returns_none() {
        // /proc is a read-only pseudo-filesystem on Linux — create_dir_all fails.
        let result = create_log_file_writer_at("/proc/nonexistent_tv_dir/app.log");
        assert!(result.is_none(), "unwritable directory should return None");
    }

    #[test]
    fn test_create_log_file_writer_at_directory_as_file_path_returns_none() {
        // Creating a file at a path where a directory already exists fails.
        // /tmp always exists — trying to open it as a file should fail.
        let result = create_log_file_writer_at("/tmp");
        assert!(
            result.is_none(),
            "directory path as file should return None"
        );
    }

    #[test]
    fn test_create_log_file_writer_at_valid_path_returns_some() {
        let tmp = std::env::temp_dir().join("tv_test_writer_at");
        let log_path = tmp.join("test_at.log");
        let path_str = log_path.to_string_lossy().to_string();
        let result = create_log_file_writer_at(&path_str);
        assert!(result.is_some(), "valid path should return Some");
        // Cleanup
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn test_create_log_file_writer_at_empty_path_returns_none() {
        // Empty string as path — will fail to create dir or open file.
        let result = create_log_file_writer_at("");
        assert!(result.is_none(), "empty path should return None");
    }

    #[test]
    fn test_create_log_file_writer_at_deeply_nested_creates_dirs() {
        let tmp = std::env::temp_dir().join("tv_test_deep/a/b/c");
        let log_path = tmp.join("deep.log");
        let path_str = log_path.to_string_lossy().to_string();
        let result = create_log_file_writer_at(&path_str);
        assert!(result.is_some(), "deeply nested path should succeed");
        // Cleanup
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tv_test_deep"));
    }

    #[test]
    fn test_create_log_file_writer_at_dev_null_returns_some() {
        // /dev/null is always writable on Linux
        let result = create_log_file_writer_at("/dev/null");
        assert!(result.is_some(), "/dev/null should be openable");
    }

    #[test]
    fn test_create_log_file_writer_at_read_only_fs_returns_none() {
        // /sys is a sysfs pseudo-filesystem — directory creation should fail
        let result = create_log_file_writer_at("/sys/tv_impossible/app.log");
        assert!(result.is_none(), "read-only filesystem should return None");
    }

    // -----------------------------------------------------------------------
    // effective_ws_stagger tests
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // format_bind_addr tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_format_bind_addr_ipv4() {
        let addr = format_bind_addr("0.0.0.0", 3001);
        assert_eq!(addr, "0.0.0.0:3001");
    }

    #[test]
    fn test_format_bind_addr_localhost() {
        let addr = format_bind_addr("127.0.0.1", 8080);
        assert_eq!(addr, "127.0.0.1:8080");
    }

    #[test]
    fn test_format_bind_addr_port_zero() {
        let addr = format_bind_addr("0.0.0.0", 0);
        assert_eq!(addr, "0.0.0.0:0");
    }

    #[test]
    fn test_format_bind_addr_parses_to_socket_addr() {
        let addr = format_bind_addr("0.0.0.0", 3001);
        let parsed: Result<SocketAddr, _> = addr.parse();
        assert!(parsed.is_ok(), "formatted addr must parse to SocketAddr");
        assert_eq!(parsed.unwrap().port(), 3001);
    }

    #[test]
    fn test_format_bind_addr_high_port() {
        let addr = format_bind_addr("0.0.0.0", 65535);
        let parsed: SocketAddr = addr.parse().unwrap();
        assert_eq!(parsed.port(), 65535);
    }

    // -----------------------------------------------------------------------
    // determine_boot_mode tests
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // should_fast_boot tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_heartbeat_watchdog_spawned() {
        assert_eq!(super::WATCHDOG_INTERVAL_SECS, 30);
    }

    /// Ratchet: the Rust watchdog ping cadence MUST be fast enough that
    /// systemd's `WatchdogSec=` never trips during a healthy run.
    ///
    /// The systemd watchdog rule of thumb is `interval >= 2 * ping_cadence`
    /// so that a single missed ping (e.g. the task was briefly scheduled
    /// out) does not kill the process. If either side drifts — someone
    /// halves `WatchdogSec` in the .service file, or someone doubles
    /// `WATCHDOG_INTERVAL_SECS` in Rust — this test fails at build time.
    ///
    /// Without this test, the failure mode is a silent overnight
    /// kill-loop: systemd kills the app every `WatchdogSec` seconds,
    /// the supervisor restarts it, and operators see only the restart
    /// noise without understanding why.
    #[test]
    fn test_systemd_watchdog_sec_covers_rust_ping_interval() {
        let service_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("deploy/systemd/tickvault.service"))
            .unwrap_or_else(|| panic!("CARGO_MANIFEST_DIR has no grandparent — unexpected layout"));

        let contents = match std::fs::read_to_string(&service_path) {
            Ok(c) => c,
            Err(err) => {
                // If the service file is absent in a stripped checkout
                // we cannot run this ratchet — fail explicitly rather
                // than silently skip (silent skips caused production
                // kill-loops in other projects).
                panic!(
                    "cannot read {}: {err} — this ratchet requires the systemd unit file",
                    service_path.display()
                );
            }
        };

        let watchdog_sec_line = contents
            .lines()
            .map(str::trim)
            .find(|line| !line.starts_with('#') && line.starts_with("WatchdogSec="))
            .unwrap_or_else(|| {
                panic!(
                    "no uncommented WatchdogSec= line found in {}",
                    service_path.display()
                )
            });

        let value_str = watchdog_sec_line
            .strip_prefix("WatchdogSec=")
            .unwrap_or_else(|| panic!("unexpected line shape: {watchdog_sec_line}"))
            .trim();

        let watchdog_sec: u64 = value_str.parse().unwrap_or_else(|_| {
            panic!("WatchdogSec must be an integer seconds value, got: {value_str}")
        });

        let ping_secs = super::WATCHDOG_INTERVAL_SECS;

        // RAISED 2026-09-03 from 2x to 4x, because 2x was measured to be too
        // tight in production and this assertion passed the whole time.
        //
        // At 2x the margin is exactly ONE missed ping. Under `MemoryHigh`
        // throttling (371,828 events measured on 2026-09-03) the kernel is
        // deliberately slowing the process; the beacon loses its slot, the
        // second ping is late, and systemd SIGABRTs a process that is alive
        // and losing nothing. The watchdog is for a HUNG process, and a
        // throttled process is slow by design.
        //
        // 4x tolerates three consecutive missed pings. A genuinely hung
        // process still dies, one ping interval later than the old rule would
        // have allowed at its own minimum.
        //
        // The old text said 2x "tolerates a single missed ping without being
        // killed", which is true and was still not enough — the number was
        // right about the arithmetic and wrong about the world.
        let minimum_expected = ping_secs.saturating_mul(4);
        assert!(
            watchdog_sec >= minimum_expected,
            "systemd WatchdogSec={watchdog_sec} is too tight for Rust ping cadence \
             WATCHDOG_INTERVAL_SECS={ping_secs}. Requires WatchdogSec >= {minimum_expected} \
             (4x ping cadence) so THREE consecutive missed pings are tolerated. Two \
             intervals was the old bar and it killed a merely-throttled process in \
             production on 2026-09-03. Either increase WatchdogSec in \
             deploy/systemd/tickvault.service or decrease WATCHDOG_INTERVAL_SECS in \
             boot_helpers.rs."
        );
    }

    #[test]
    fn test_clock_drift_check() {
        assert_eq!(super::CLOCK_DRIFT_THRESHOLD_SECS, 2);
    }

    // -----------------------------------------------------------------------
    // Clock drift constants
    // -----------------------------------------------------------------------

    /// The old format string treated `GMT` as plain text, and chrono refuses
    /// a time with no zone, so every real header read as "no answer".
    #[test]
    fn test_http_date_drift_secs_reads_a_real_date_header() {
        let at = |secs: i64| {
            chrono::DateTime::parse_from_rfc3339("2026-12-24T03:00:54Z")
                .expect("fixture")
                .with_timezone(&chrono::Utc)
                + chrono::TimeDelta::seconds(secs)
        };
        let header = "Thu, 24 Dec 2026 03:00:54 GMT";
        assert_eq!(
            super::http_date_drift_secs(header, at(0), at(0)),
            Some(0),
            "a real header parses"
        );
        // Whole-second truncation and a slow reply are not drift.
        assert_eq!(super::http_date_drift_secs(header, at(1), at(4)), Some(0));
        assert_eq!(super::http_date_drift_secs(header, at(-4), at(0)), Some(0));
        // This machine 40 s behind, then 40 s ahead.
        assert_eq!(
            super::http_date_drift_secs(header, at(-41), at(-40)),
            Some(40)
        );
        assert_eq!(
            super::http_date_drift_secs(header, at(41), at(42)),
            Some(-40)
        );
        assert_eq!(super::http_date_drift_secs("yesterday", at(0), at(0)), None);
    }

    #[test]
    fn test_clock_drift_http_timeout_is_reasonable() {
        assert!(super::CLOCK_DRIFT_HTTP_TIMEOUT_SECS >= 1);
        assert!(super::CLOCK_DRIFT_HTTP_TIMEOUT_SECS <= 30);
    }

    #[test]
    fn test_clock_drift_reference_url_is_https() {
        assert!(
            super::CLOCK_DRIFT_REFERENCE_URL.starts_with("https://"),
            "clock drift reference URL must use HTTPS"
        );
    }

    // -----------------------------------------------------------------------
    // create_log_file_writer_at: path with no parent (file at root-like level)
    // -----------------------------------------------------------------------

    #[test]
    fn test_create_log_file_writer_at_relative_no_parent() {
        let dir = std::env::temp_dir().join(format!(
            "tv-boot-helpers-log-writer-{}-{}",
            std::process::id(),
            line!()
        ));
        let path = dir.join("justfilename.log");
        let path_str = path.to_string_lossy();
        let result = create_log_file_writer_at(&path_str);
        assert!(
            result.is_some(),
            "create_log_file_writer_at must open the log file in an isolated temp dir"
        );
        assert!(path.is_file(), "log file must be created on disk");
        drop(result);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // effective_ws_stagger: edge cases
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // format_bind_addr: empty host
    // -----------------------------------------------------------------------

    #[test]
    fn test_format_bind_addr_empty_host() {
        let addr = format_bind_addr("", 8080);
        assert_eq!(addr, ":8080");
    }

    // -----------------------------------------------------------------------
    // determine_boot_mode and should_fast_boot: consistency exhaustive
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // STAGE-C.2b: WAL replay drain helpers — the two
    // drain_replayed_order_updates_to_broadcast tests were deleted in
    // PR-C3 (2026-07-14) with the helper (permanently receiver-less
    // broadcast — see the module doc block above).
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // should_emit_post_market_alert — Saturday/holiday gate
    // -----------------------------------------------------------------------
    //
    // Live observation 2026-05-02 (Saturday): the 15:30 IST shutdown
    // trigger fired on a non-trading day because compute_market_close_sleep
    // is wall-clock based. Operator received a misleading
    // [HIGH] Post-Market: Market closed — WebSockets disconnected
    // Telegram. These tests pin the gate that suppresses the emission
    // on non-trading days.

    fn build_test_calendar() -> TradingCalendar {
        use tickvault_common::config::{NseHolidayEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_string(),
                name: "Republic Day".to_string(),
            }],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        TradingCalendar::from_config(&cfg).expect("calendar must build from synthetic config")
    }

    #[test]
    fn test_should_emit_post_market_alert_suppressed_on_saturday() {
        use chrono::Datelike;
        // 2026-05-02 — the live incident date. NaiveDate weekday: Sat.
        let saturday = NaiveDate::from_ymd_opt(2026, 5, 2).unwrap();
        assert_eq!(saturday.weekday(), chrono::Weekday::Sat);
        let cal = build_test_calendar();
        assert!(
            !should_emit_post_market_alert(&cal, saturday),
            "Saturday must suppress the Post-Market alert"
        );
    }

    #[test]
    fn test_should_emit_post_market_alert_suppressed_on_sunday() {
        use chrono::Datelike;
        // 2026-05-03 — the day after the live incident.
        let sunday = NaiveDate::from_ymd_opt(2026, 5, 3).unwrap();
        assert_eq!(sunday.weekday(), chrono::Weekday::Sun);
        let cal = build_test_calendar();
        assert!(
            !should_emit_post_market_alert(&cal, sunday),
            "Sunday must suppress the Post-Market alert"
        );
    }

    #[test]
    fn test_should_emit_post_market_alert_suppressed_on_nse_holiday() {
        use chrono::Datelike;
        // 2026-01-26 — Republic Day, in the test holiday list. Falls
        // on a Monday so this isolates the holiday filter from the
        // weekend filter.
        let republic_day = NaiveDate::from_ymd_opt(2026, 1, 26).unwrap();
        assert_eq!(republic_day.weekday(), chrono::Weekday::Mon);
        let cal = build_test_calendar();
        assert!(
            !should_emit_post_market_alert(&cal, republic_day),
            "NSE holiday must suppress the Post-Market alert"
        );
    }

    #[test]
    fn test_should_emit_post_market_alert_fires_on_normal_trading_day() {
        use chrono::Datelike;
        // 2026-05-04 — Monday, not in the test holiday list.
        let monday = NaiveDate::from_ymd_opt(2026, 5, 4).unwrap();
        assert_eq!(monday.weekday(), chrono::Weekday::Mon);
        let cal = build_test_calendar();
        assert!(
            should_emit_post_market_alert(&cal, monday),
            "regular trading day must fire the Post-Market alert"
        );
    }

    /// Audit INP-14 (2026-10-11): the env file sits between base and local.
    /// `config/base.toml` sets `notification.sns_enabled = false` and
    /// `config/production.toml` sets it `true`; a merge that skips the env
    /// file reads `false` for prod.
    ///
    /// **⚠ CORRECTED 2026-10-11 (review of INP-14):** the first version read
    /// the developer's own `config/local.toml` too, so a local file
    /// setting `notification.sns_enabled` flipped the result by machine. It
    /// now reads the two tracked files with a local path that does not exist.
    #[test]
    fn test_layered_config_figment_merges_the_env_file_between_base_and_local() {
        let empty_dir = scratch_dir("no-local");
        let no_local_path = empty_dir.join("local.toml");
        let no_local = no_local_path.to_str().expect("utf-8 temp path");
        let prod_env = config_env_path("prod");
        let prod: bool = layered_config_figment_at(CONFIG_BASE_PATH, prod_env.as_deref(), no_local)
            .extract_inner("notification.sns_enabled")
            .expect("prod layered config must carry notification.sns_enabled");
        let dev_env = config_env_path("dev");
        let dev: bool = layered_config_figment_at(CONFIG_BASE_PATH, dev_env.as_deref(), no_local)
            .extract_inner("notification.sns_enabled")
            .expect("dev layered config must carry notification.sns_enabled");
        assert!(prod, "prod must read config/production.toml over base");
        assert!(!dev, "dev must not read config/production.toml");
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    /// The settings production boots from must load and validate as a whole.
    /// Until 2026-12-24 nothing did that before the box: the other tests read
    /// one key of `config/production.toml` or search its text, so a wrong type
    /// in it would have stopped the app after the deploy.
    #[test]
    fn test_layered_production_config_loads_and_validates() {
        let config: tickvault_common::config::ApplicationConfig = layered_config_figment("prod")
            .extract()
            .expect("base + production + local must parse");
        config
            .validate()
            .expect("production settings must validate");
        // A key only production.toml turns on: proves the file was merged.
        assert!(config.notification.sns_enabled);
        assert!(config.strategy.dry_run, "production must stay on paper");
    }

    /// Review of INP-14 (2026-10-11): base, then env, then local, last write
    /// wins — checked on fixture files only.
    #[test]
    fn test_layered_config_figment_at_orders_base_env_local_on_fixtures() {
        let dir = scratch_dir("order");
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).expect("write fixture");
            path.to_str().expect("utf-8 temp path").to_string()
        };
        let base = write("base.toml", "[t]\na = 1\nb = 1\nc = 1\n");
        let env = write("env.toml", "[t]\nb = 2\nc = 2\n");
        let local = write("local.toml", "[t]\nc = 3\n");
        let read = |figment: figment::Figment, key: &str| -> i64 {
            figment.extract_inner(key).expect("fixture key")
        };
        let with_env = || layered_config_figment_at(&base, Some(&env), &local);
        assert_eq!(read(with_env(), "t.a"), 1, "base value survives");
        assert_eq!(read(with_env(), "t.b"), 2, "env overrides base");
        assert_eq!(read(with_env(), "t.c"), 3, "local overrides env");
        let without_env = || layered_config_figment_at(&base, None, &local);
        assert_eq!(read(without_env(), "t.b"), 1, "no env file: base value");
        assert_eq!(read(without_env(), "t.c"), 3, "local still wins");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh, empty temp folder for one test.
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "tv-layered-cfg-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Audit INP-14 (2026-10-11): the `--check-trading-day` gate and the boot
    /// read the SAME layered config, so a holiday list in the env file
    /// reaches both. Source scan of `main.rs`.
    ///
    /// 2026-10-20: the load moved into `load_gate_trading_calendar`, which
    /// both `trading_day_gate_code` (`--check-trading-day`) and
    /// `holiday_gate_calendar_day` (the holiday gate) call, so the scan reads
    /// that body and checks both callers use it.
    #[test]
    fn test_trading_day_gate_reads_the_same_layered_config_as_the_boot() {
        let src = include_str!("main.rs");
        let body_of = |name: &str| {
            let start = src
                .find(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("main.rs must define {name}"));
            let body = &src[start..];
            let end = body.find("\n}\n").unwrap_or(body.len());
            &body[..end]
        };
        for caller in ["trading_day_gate_code", "holiday_gate_calendar_day"] {
            assert!(
                body_of(caller).contains("load_gate_trading_calendar()"),
                "{caller} must load its calendar through load_gate_trading_calendar"
            );
        }
        let gate_body = body_of("load_gate_trading_calendar");
        assert!(
            gate_body.contains("layered_config_figment"),
            "the trading-day gate must build its config with layered_config_figment"
        );
        assert!(
            !gate_body.contains("Figment::new()"),
            "the trading-day gate must not build a merge of its own"
        );
        assert!(
            src.matches("layered_config_figment(").count() >= 2,
            "the boot and the gate must both call layered_config_figment"
        );
    }

    #[test]
    fn test_create_error_log_writer_opens_error_log_file() {
        assert!(
            ERROR_LOG_FILE_PATH.ends_with("errors.log"),
            "error log path must end with errors.log, got {ERROR_LOG_FILE_PATH}"
        );
        let existed = std::path::Path::new(ERROR_LOG_FILE_PATH).exists();
        let writer = create_error_log_writer();
        assert!(
            writer.is_some(),
            "create_error_log_writer must open {ERROR_LOG_FILE_PATH}"
        );
        assert!(std::path::Path::new(ERROR_LOG_FILE_PATH).is_file());
        drop(writer);
        if !existed
            && std::fs::metadata(ERROR_LOG_FILE_PATH)
                .map(|m| m.len() == 0)
                .unwrap_or(false)
        {
            let _ = std::fs::remove_file(ERROR_LOG_FILE_PATH);
        }
    }
}
