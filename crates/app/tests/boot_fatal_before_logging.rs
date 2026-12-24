//! A boot that halts before logging is on must leave its reason on stderr and
//! in both error files (2026-12-24). Runs the real `tickvault` binary in an
//! empty folder of its own. Until this date the refused WAL claim exited with
//! no output at all, and a bad config never reached an error file.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

/// The boot checks the clock over HTTP (at most 5 s) before the WAL claim.
const BOOT_LIMIT: Duration = Duration::from_secs(90);

/// A fresh folder under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "tv-boot-fatal-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("claim a fresh temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn boot_in(cwd: &Path) -> Output {
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_tickvault"))
        .current_dir(cwd)
        .env("TV_WS_WAL_DIR", cwd.join("wal"))
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("TV_ENVIRONMENT", "dev")
        .env_remove("TICKVAULT_DHAN_LIVE_FEED")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(BOOT_LIMIT, child)
        .await
        .expect("the boot must halt by itself")
        .expect("spawn tickvault")
}

/// The text of `errors.log` and of the hourly `errors.jsonl` file.
fn error_files(cwd: &Path) -> (String, String) {
    let dir = cwd.join("data/logs/machine");
    let log = std::fs::read_to_string(dir.join("errors.log")).unwrap_or_default();
    let jsonl = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("errors.jsonl."))
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect::<String>()
        })
        .unwrap_or_default();
    (log, jsonl)
}

#[tokio::test]
async fn test_regression_record_returned_boot_error_writes_a_config_failure_to_the_error_files() {
    let dir = TempDir::new("config");
    let output = boot_in(&dir.0).await;
    assert!(!output.status.success());
    let reason = "failed to load configuration";
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "stderr: {stderr}");
    let (log, jsonl) = error_files(&dir.0);
    for (name, text) in [("errors.log", log), ("errors.jsonl", jsonl)] {
        assert!(
            text.contains(reason) && text.contains("boot_error_returned"),
            "{name} must hold the reason, got: {text:?}"
        );
    }
}

#[tokio::test]
async fn test_regression_record_fatal_boot_error_explains_a_refused_wal_claim() {
    let dir = TempDir::new("wal");
    let config = dir.0.join("config");
    std::fs::create_dir(&config).expect("config folder");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml"),
        config.join("base.toml"),
    )
    .expect("copy base.toml");
    std::fs::write(
        config.join("local.toml"),
        "[observability]\nmetrics_enabled = false\n\n[infrastructure]\nauto_start_docker = false\n",
    )
    .expect("write local.toml");
    // This test process is the "other live process" that owns the WAL folder.
    let guard = tickvault_storage::ws_frame_spill::lock_wal_dir(&dir.0.join("wal"))
        .expect("claim the WAL folder");
    assert!(guard.is_some(), "the temp folder must support file locks");

    let output = boot_in(&dir.0).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("tickvault boot halted: RESILIENCE-01 [wal_dir_owned]"),
        "stderr: {stderr}"
    );
    let (log, jsonl) = error_files(&dir.0);
    for (name, text) in [("errors.log", log), ("errors.jsonl", jsonl)] {
        assert!(
            text.contains("\"code\":\"RESILIENCE-01\"") && text.contains("wal_dir_owned"),
            "{name} must hold the reason, got: {text:?}"
        );
    }
}

/// Between the panic hook and the log subscriber, an exit must be preceded by
/// the synchronous record: `error!` reaches nothing there.
#[test]
fn test_regression_every_exit_before_logging_records_its_reason() {
    let main = include_str!("../src/main.rs");
    let start = main
        .find("std::panic::set_hook(")
        .expect("the panic hook install");
    let end = start
        + main[start..]
            .find("tracing_subscriber::registry()")
            .expect("the log subscriber install");
    let early = &main[start..end];
    let exits: Vec<usize> = early
        .match_indices("std::process::exit(")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(exits.len(), 2, "the WAL claim and the WAL open");
    let mut from = 0;
    for at in exits {
        assert!(
            early[from..at].contains("boot_fatal::record_fatal_boot_error("),
            "an exit before logging is on must record its reason first"
        );
        from = at;
    }
}

/// Every line boot writes before the log subscriber is up is held and written
/// after it. Until 2026-12-24 they were lost, the coded `boot_replay_failed`
/// line its runbook calls a page among them.
#[test]
fn test_regression_early_lines_are_held_from_the_config_load_to_the_subscriber() {
    let main = include_str!("../src/main.rs");
    let at = |needle: &str| {
        assert_eq!(main.matches(needle).count(), 1, "`{needle}` appears once");
        main.find(needle).unwrap_or_default()
    };
    let order = [
        at("std::panic::set_hook("),
        at("boot_log_capture::start_early_log()"),
        at("tickvault_app::boot_helpers::layered_config_figment(&config_env)"),
        at("source = \"boot_replay_failed\""),
        at("early_log.stop_early_log()"),
        at("    tracing_subscriber::registry()"),
        at("        .init();"),
        at("early_lines.write_early_lines()"),
        at("wal_unapplied_ranges::log_boot_fold_summary()"),
    ];
    assert!(order.is_sorted(), "boot order changed: {order:?}");
}

/// A page sent right before a refusal, and the coded line naming it, must
/// leave before the process ends.
#[test]
fn test_regression_a_refused_boot_waits_for_its_page_and_its_log_lines() {
    let main = include_str!("../src/main.rs");
    let page = main
        .find("notifier.notify(NotificationEvent::BootClockSkewExceeded {")
        .expect("the clock refusal pages");
    let wait = page
        + main[page..]
            .find("boot_fatal::send_alerts_before_refusing_boot(&notifier).await;")
            .expect("and waits for the page");
    let refuse = page
        + main[page..]
            .find("return Err(anyhow::anyhow!(")
            .expect("then refuses");
    assert!(wait < refuse);
    let ended = main
        .find("runtime.block_on(async_main())")
        .expect("main runs the boot");
    let flush = main
        .find("boot_fatal::flush_logs_after_failed_boot(")
        .expect("main flushes the log threads");
    let leak = main.find("std::mem::forget(runtime);").expect("the leak");
    assert!(ended < flush && flush < leak);
}
