//! Fatal boot errors that happen before logging is on (2026-12-24).
//!
//! `main` installs its log subscriber after the config load, the WAL claim
//! and the WAL open. An `error!` before that point goes nowhere, so a boot
//! that halted there left no reason behind: a refused WAL claim and a WAL
//! that would not open both ended in a silent exit. This module writes the
//! reason itself, synchronously, to three places: stderr (the unit sends it
//! to the journal), `errors.log`, and the hourly `errors.jsonl` file that is
//! shipped to CloudWatch. Cold path: at most once per process, then it exits.
//!
//! No alarm reads the codes used here; a halted boot is still paged by the
//! existing boot-heartbeat and market-hours liveness alarms.

use std::io::Write;
use std::path::Path;

use tickvault_common::error_code::ErrorCode;

use crate::observability::{
    ERRORS_JSONL_DIR, LOG_GUARD_FLUSH_BUDGET, append_whole_line_best_effort,
    errors_jsonl_hour_path, flush_log_worker_guards,
};

/// `target` of every line this module writes.
const TARGET: &str = "tickvault_app::boot_fatal";

/// `source` (and `stage`) of a refused WAL folder claim. The process that
/// writes it exits before it connects to Dhan, so the feed scoreboard does not
/// take the line as dual-instance evidence for the day.
pub const WAL_DIR_OWNED: &str = "wal_dir_owned";

/// `source` of an error that `async_main` returned before logging was on.
const RETURNED_SOURCE: &str = "boot_error_returned";

/// Writes why boot is about to halt. Call it right before the exit, and only
/// before the log subscriber is installed (after that, use `error!`).
/// Best-effort: a line that cannot be written is ignored, the exit stands.
pub fn record_fatal_boot_error(code: ErrorCode, source: &str, message: &str, detail: &str) {
    let _best_effort =
        write_stderr_line(&mut std::io::stderr().lock(), code, source, message, detail);
    append_to_error_files(
        Path::new(crate::boot_helpers::ERROR_LOG_FILE_PATH),
        Path::new(ERRORS_JSONL_DIR),
        code,
        source,
        message,
        detail,
    );
}

/// Records an error `async_main` returned while logging was still off (a bad
/// config, the metrics listener). `main` returns the same error, so Rust
/// prints it to stderr already; this adds the two files. Once logging is on it
/// does nothing.
///
/// PROC-03 is the "this process died, here is why" code. `source` tells such a
/// line from a panic.
pub fn record_returned_boot_error<T>(outcome: &anyhow::Result<T>) {
    if let (false, Err(err)) = (crate::boot_log_capture::logging_is_on(), outcome) {
        append_to_error_files(
            Path::new(crate::boot_helpers::ERROR_LOG_FILE_PATH),
            Path::new(ERRORS_JSONL_DIR),
            ErrorCode::Proc03Panicked,
            RETURNED_SOURCE,
            "BOOT FAILED before logging was on (not a panic)",
            &format!("{err:#}"),
        );
    }
}

/// Lets the log threads write what they still hold when `async_main` returned
/// an error, so the coded line naming the reason reaches the files. `main`
/// ends the process right after. Does nothing for a normal stop, which
/// flushes them itself. Bounded by [`LOG_GUARD_FLUSH_BUDGET`].
pub async fn flush_logs_after_failed_boot<T>(outcome: &anyhow::Result<T>) {
    if outcome.is_err() {
        let _finished_in_time = flush_log_worker_guards(LOG_GUARD_FLUSH_BUDGET).await;
    }
}

/// Gives a page sent just before a boot refuses to go on the time to leave.
/// `notify` only starts a background send, and the process ends milliseconds
/// after the refusal, which cut the send off (audit 2026-12-24). Bounded by
/// the notifier's own shutdown limit.
pub async fn send_alerts_before_refusing_boot(
    notifier: &tickvault_core::notification::NotificationService,
) {
    notifier.shutdown_flush().await;
}

/// One plain line for the journal.
fn write_stderr_line(
    out: &mut impl Write,
    code: ErrorCode,
    source: &str,
    message: &str,
    detail: &str,
) -> std::io::Result<()> {
    writeln!(
        out,
        "tickvault boot halted: {} [{source}] {message} ({detail})",
        code.code_str()
    )
}

/// Appends the line to `errors.log` (nested fields) and to the current hourly
/// `errors.jsonl` file (flat), the shapes the log layers and the panic hook
/// use for each. UTC timestamps, like the rest of `errors.jsonl`. The flat line
/// repeats `source` as `stage`, the field the feed scoreboard judges by.
fn append_to_error_files(
    errors_log: &Path,
    jsonl_dir: &Path,
    code: ErrorCode,
    source: &str,
    message: &str,
    detail: &str,
) {
    let now = chrono::Utc::now();
    let timestamp = now.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
    append_whole_line_best_effort(
        errors_log,
        &serde_json::json!({
            "timestamp": &timestamp,
            "level": "ERROR",
            "target": TARGET,
            "fields": {
                "message": message,
                "code": code.code_str(),
                "source": source,
                "detail": detail,
            },
        }),
    );
    append_whole_line_best_effort(
        &errors_jsonl_hour_path(jsonl_dir, now),
        &serde_json::json!({
            "timestamp": &timestamp,
            "level": "ERROR",
            "target": TARGET,
            "code": code.code_str(),
            "message": message,
            "source": source,
            "stage": source,
            "detail": detail,
        }),
    );
}

// `record_fatal_boot_error` and `record_returned_boot_error` are tested on the
// real binary in `crates/app/tests/boot_fatal_before_logging.rs`.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_flush_logs_after_failed_boot_and_send_alerts_before_refusing_boot_return() {
        // Nothing is waiting in a test process; both must end by themselves.
        let limit = std::time::Duration::from_secs(30);
        tokio::time::timeout(limit, async {
            flush_logs_after_failed_boot(&anyhow::Ok(())).await;
            let notifier = tickvault_core::notification::NotificationService::disabled();
            send_alerts_before_refusing_boot(&notifier).await;
        })
        .await
        .expect("both are bounded"); // APPROVED: test
    }

    #[test]
    fn test_write_stderr_line_names_the_code_and_the_reason() {
        let mut out = Vec::new();
        write_stderr_line(
            &mut out,
            ErrorCode::WsSpill03WalInitFailed,
            "wal_init_failed",
            "the WAL would not open",
            "dir=/x err=disk full",
        )
        .expect("a Vec takes every write"); // APPROVED: test
        assert_eq!(
            String::from_utf8_lossy(&out),
            "tickvault boot halted: WS-SPILL-03 [wal_init_failed] the WAL would not open \
             (dir=/x err=disk full)\n"
        );
    }

    #[test]
    fn test_append_to_error_files_creates_the_folder_and_writes_both_shapes() {
        let root = std::env::temp_dir().join(format!(
            "tv-boot-fatal-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let dir = root.join("machine");
        let log = dir.join("errors.log");
        append_to_error_files(
            &log,
            &dir,
            ErrorCode::WsSpill03WalInitFailed,
            "wal_init_failed",
            "halted",
            "disk \"full\"\nsecond line",
        );
        let nested = std::fs::read_to_string(&log).expect("errors.log"); // APPROVED: test
        assert_eq!(nested.matches('\n').count(), 1, "one whole line");
        let nested: serde_json::Value = serde_json::from_str(&nested).expect("json"); // APPROVED: test
        assert_eq!(nested["fields"]["code"], "WS-SPILL-03");
        assert_eq!(nested["fields"]["detail"], "disk \"full\"\nsecond line");

        let flat = std::fs::read_dir(&dir)
            .expect("folder") // APPROVED: test
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("errors.jsonl."))
            .and_then(|e| std::fs::read_to_string(e.path()).ok())
            .expect("the hourly errors.jsonl file"); // APPROVED: test
        assert_eq!(flat.matches('\n').count(), 1, "one whole line");
        let parsed = crate::feed_scoreboard_boot::parse_errors_jsonl_line(&flat)
            .expect("the shipped-stream reader parses it"); // APPROVED: test
        assert_eq!(parsed.code, "WS-SPILL-03");
        assert_eq!(parsed.stage.as_deref(), Some("wal_init_failed"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
