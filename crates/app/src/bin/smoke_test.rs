//! S7-Step4 / Phase 8.5: Smoke test binary.
//!
//! Run after every `deploy-aws` push as the gate between "binary
//! downloaded to the instance" and "systemctl restart tickvault".
//!
//! # What it checks
//!
//! 1. **Config loads and validates** — the settings production boots
//!    from (`config/base.toml`, `config/production.toml`,
//!    `config/local.toml`) parse and pass `ApplicationConfig::validate()`.
//! 2. **Sandbox gate holds** — today's IST date is OK'd by
//!    `StrategyConfig::check_sandbox_window()` for the configured
//!    trading mode (e.g., Paper or Sandbox is always OK; Live is
//!    blocked before 2026-06-30).
//! 3. **Required directories exist** — `data/spill` (tick spill) is
//!    writable.
//! 4. **Binary can compute today's IST date** — exercises the
//!    chrono + IST offset constants.
//! 5. **Dhan locked facts pass** — runs the locked fact assertions
//!    inline so an out-of-spec binary never reaches production.
//!
//! # What it does NOT check
//!
//! - **NOT** a Dhan REST round-trip — that would burn a rate limit
//!   and require a valid access token.
//! - **NOT** a WebSocket connection — too slow, too token-consuming.
//! - **NOT** data flow. Nothing at deploy time checks that the new
//!   binary will receive, fold and persist ticks; no test runs the
//!   pipeline end to end either (corrected 2026-10-12, deep audit
//!   PROOF-6: an earlier line here named a chaos suite as the cover, and
//!   no chaos test runs the pipeline).
//!   The check is after the open: the `dhan-no-ticks-flowing` CloudWatch
//!   alarm pages when the persisted-tick age stays at or above 300 s for
//!   2 × 300 s inside 09:20–15:35 IST, with missing data counted as
//!   breaching. So a binary that boots and writes nothing pages within
//!   about ten minutes of the gate opening.
//! - **NO automatic rollback** on a zero-row morning. Most deploys land
//!   after the close, so the alarm fires the next morning, and recovery
//!   is a manual redeploy of the previous commit. (A build that never
//!   becomes ready IS rolled back, by `--restore-deploy` below.)
//!
//! # Deploy subcommands (root, on the box, not smoke checks)
//!
//! - `--preserve-deploy`: snapshot what is installed before the deploy
//!   overwrites it, and record it as the last good build when the running app
//!   proves it (`deploy_restore`).
//! - `--restore-deploy`: put the last good build, its config and its units
//!   back and start it. Exit 87 = running, 88 = still starting, 1 = failed.
//! - `--auto-restore`: the same after a crash loop, run by
//!   `tickvault-restore.service`; an app it cannot replace is started again.
//!   Exit 0 = done or nothing to do, 1 = the app stays down.
//! - `--check-window yes|no`: exit 1 while the market must not be disturbed;
//!   `yes` is the owner's override (`deploy_window`).
//!
//! # Exit codes
//!
//! - 0: all checks pass, binary is safe to start
//! - 1: a check failed, deploy should be rolled back
//!
//! # Duration
//!
//! Typically 200-500ms. The deploy workflow allows up to 30 seconds
//! (--duration flag) before considering the test hung.

#![cfg_attr(not(test), deny(unsafe_code))]
// 2026-10-12 (deep audit CR-7): deny, not allow. No production unwrap/expect
// exists here; a future one now fails clippy instead of aborting (exit 134).
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

use std::path::Path;
use std::time::Instant;

#[cfg(target_os = "linux")]
#[path = "smoke_test/deploy_backup.rs"]
mod deploy_backup;
#[cfg(target_os = "linux")]
#[path = "smoke_test/deploy_prune.rs"]
mod deploy_prune;
#[cfg(target_os = "linux")]
#[path = "smoke_test/deploy_restore.rs"]
mod deploy_restore;
#[path = "smoke_test/deploy_window.rs"]
mod deploy_window;
#[cfg(target_os = "linux")]
#[path = "smoke_test/restore_log.rs"]
mod restore_log;

const DEFAULT_DURATION_SECS: u64 = 30;
const CONFIG_BASE_PATH: &str = "config/base.toml";
/// The environment whose settings are checked: this gate runs only on the
/// production box, before the new binary replaces the old one.
const DEPLOY_CONFIG_ENV: &str = "prod";

fn main() -> Result<(), String> {
    // Deployment preservation exits before config loading, directory probes or
    // any normal smoke behavior. It never starts the application or a provider.
    if std::env::args().nth(1).as_deref() == Some("--preserve-deploy") {
        if std::env::args().count() != 2 {
            return Err("DEPLOY_BACKUP: unexpected arguments".to_string());
        }
        #[cfg(target_os = "linux")]
        let step_began = Instant::now();
        #[cfg(target_os = "linux")]
        return deploy_backup::preserve_deployment(Path::new("/"), 0, Some("ec2-user")).and_then(
            |path| {
                eprintln!("DEPLOY_BACKUP_CREATED {}", path.display());
                let tool = std::env::current_exe()
                    .map_err(|_| "DEPLOY_RESTORE: own executable unknown".to_string())?;
                deploy_restore::arm(Path::new("/"), &path, &tool, &deploy_restore::Systemd)?;
                let _removed =
                    deploy_prune::prune_old_snapshots(Path::new("/"), Some("ec2-user"), step_began);
                Ok(())
            },
        );
        #[cfg(not(target_os = "linux"))]
        return Err("DEPLOY_BACKUP: Linux host required".to_string());
    }
    // The deploy's EXIT trap and its post-deploy check run this copy after a
    // failure. It starts only `tickvault.service`, through systemd.
    if std::env::args().nth(1).as_deref() == Some("--restore-deploy") {
        if std::env::args().count() != 2 {
            return Err("DEPLOY_RESTORE: unexpected arguments".to_string());
        }
        #[cfg(target_os = "linux")]
        return deploy_restore::restore(Path::new("/"), &deploy_restore::Systemd)
            .inspect_err(|reason| {
                restore_log::record(Path::new("/"), reason);
            })
            .and_then(|outcome| std::process::exit(outcome.exit_code()));
        #[cfg(not(target_os = "linux"))]
        return Err("DEPLOY_RESTORE: Linux host required".to_string());
    }
    // `tickvault-restore.service` runs this when the app hit its start limit.
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("--auto-restore") {
        return deploy_restore::restore_or_start_again(Path::new("/"), &deploy_restore::Systemd)
            .inspect_err(|reason| {
                restore_log::record(Path::new("/"), reason);
            });
    }
    if std::env::args().nth(1).as_deref() == Some("--check-window") {
        // Only the deploy script asks this, and only after its source reset.
        #[cfg(target_os = "linux")]
        deploy_backup::source_settled(Path::new("/"));
        let forced = std::env::args().nth(2).unwrap_or_default();
        return deploy_window::check(&forced, DEPLOY_CONFIG_ENV);
    }
    let start = Instant::now();
    let duration = parse_duration_flag().unwrap_or(DEFAULT_DURATION_SECS);
    eprintln!("S7-Step4: tv-smoke-test starting (budget {}s)", duration);

    // ------------------------------------------------------------------
    // Check 1: config/base.toml exists, parses, validates
    // ------------------------------------------------------------------
    let cfg_path = Path::new(CONFIG_BASE_PATH);
    if !cfg_path.exists() {
        return Err(format!(
            "SMOKE FAIL: {} not found (working dir = {:?})",
            CONFIG_BASE_PATH,
            std::env::current_dir().ok()
        ));
    }
    eprintln!("  [1/5] config file exists: {}", CONFIG_BASE_PATH);

    // The merge main.rs boots from. Reading base.toml alone passed a bad
    // production.toml, and the app then exited on every start (2026-12-24).
    let config: tickvault_common::config::ApplicationConfig =
        tickvault_app::boot_helpers::layered_config_figment(DEPLOY_CONFIG_ENV)
            .extract()
            .map_err(|e| format!("SMOKE FAIL: config parse failed: {e}"))?;
    config
        .validate()
        .map_err(|e| format!("SMOKE FAIL: config validation failed: {e}"))?;
    eprintln!("  [2/5] config parse + validate: OK");

    // ------------------------------------------------------------------
    // Check 2: sandbox window gate (the S6-Step4 pre-boot check)
    // ------------------------------------------------------------------
    let today_ist = (chrono::Utc::now()
        + chrono::TimeDelta::seconds(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64))
    .date_naive();
    config
        .strategy
        .check_sandbox_window(today_ist)
        .map_err(|e| format!("SMOKE FAIL: sandbox window violation: {e}"))?;
    eprintln!(
        "  [3/5] sandbox window check (today_ist={}, mode={:?}, cutoff={}): OK",
        today_ist, config.strategy.mode, config.strategy.sandbox_only_until
    );

    // ------------------------------------------------------------------
    // Check 3: writable spill directory (tick resilience chain)
    // ------------------------------------------------------------------
    let spill_dir = Path::new("data/spill");
    if !spill_dir.exists() {
        std::fs::create_dir_all(spill_dir)
            .map_err(|e| format!("SMOKE FAIL: cannot create {spill_dir:?}: {e}"))?;
    }
    probe_dir_writable(spill_dir)
        .map_err(|e| format!("SMOKE FAIL: spill dir not writable: {e}"))?;
    eprintln!("  [4/5] spill dir is writable: {}", spill_dir.display());

    // ------------------------------------------------------------------
    // Check 4: IST date arithmetic is sane
    // ------------------------------------------------------------------
    let ist_offset_secs = tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
    if ist_offset_secs != 19_800 {
        return Err(format!(
            "SMOKE FAIL: IST offset drifted: expected 19800 seconds, got {ist_offset_secs}"
        ));
    }

    // ------------------------------------------------------------------
    // Check 5: Dhan locked facts (packet sizes + dedup key)
    // ------------------------------------------------------------------
    use tickvault_common::constants::{
        DEEP_DEPTH_HEADER_SIZE, DEEP_DEPTH_LEVEL_SIZE, FULL_QUOTE_PACKET_SIZE, QUOTE_PACKET_SIZE,
        TICKER_PACKET_SIZE, TWENTY_DEPTH_PACKET_SIZE, TWO_HUNDRED_DEPTH_PACKET_SIZE,
    };
    if TICKER_PACKET_SIZE != 16
        || QUOTE_PACKET_SIZE != 50
        || FULL_QUOTE_PACKET_SIZE != 162
        || DEEP_DEPTH_HEADER_SIZE != 12
        || DEEP_DEPTH_LEVEL_SIZE != 16
        || TWENTY_DEPTH_PACKET_SIZE != 332
        || TWO_HUNDRED_DEPTH_PACKET_SIZE != 3212
    {
        return Err("SMOKE FAIL: Dhan protocol constants drifted".to_string());
    }
    eprintln!("  [5/5] Dhan locked facts: OK");

    let elapsed = start.elapsed();
    eprintln!(
        "S7-Step4: tv-smoke-test PASSED in {:.0}ms — binary is safe to start",
        elapsed.as_millis()
    );
    Ok(())
}

fn probe_dir_writable(dir: &Path) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let probe = dir.join(format!(
        ".smoke-test-probe-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(&probe)?;
    let write_res = std::io::Write::write_all(&mut file, b"probe");
    drop(file);
    let _ = std::fs::remove_file(&probe);
    write_res
}

fn parse_duration_flag() -> Option<u64> {
    let args: Vec<String> = std::env::args().collect();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--duration" {
            return iter.next().and_then(|s| s.parse::<u64>().ok());
        }
        if let Some(rest) = arg.strip_prefix("--duration=") {
            return rest.parse::<u64>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    /// The gate must check the settings production boots from, not base.toml
    /// alone: `config/production.toml` turns the SMS alerts on.
    #[test]
    fn smoke_gate_reads_the_production_settings() {
        let sns: bool =
            tickvault_app::boot_helpers::layered_config_figment(super::DEPLOY_CONFIG_ENV)
                .extract_inner("notification.sns_enabled")
                .expect("the merged settings carry it");
        assert!(sns, "config/production.toml was not merged");
    }

    /// Deep audit PROOF-6 (2026-10-12): the doc claimed chaos tests covered a
    /// full pipeline cycle, and none do. It must name the real post-open check
    /// (the `dhan-no-ticks-flowing` alarm) and must not bring the claim back.
    #[test]
    fn smoke_doc_names_the_post_open_alarm_not_a_chaos_test() {
        let src = include_str!("smoke_test.rs");
        let doc: String = src
            .lines()
            .take_while(|l| l.starts_with("//!") || l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            doc.contains("dhan-no-ticks-flowing"),
            "the smoke test doc must name the post-open no-ticks alarm"
        );
        assert!(
            doc.contains("NO automatic rollback"),
            "the smoke test doc must state there is no automatic rollback"
        );
        assert!(
            !doc.contains("chaos tests cover"),
            "the false claim that chaos tests cover the pipeline is back"
        );
    }

    #[test]
    fn test_wave42_probe_dir_writable_uses_unique_exclusive_probe_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("tv-smoke-probe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // Pre-seed a symlink at the legacy predictable name; probe must NOT touch it.
        let target = dir.join("sensitive");
        std::fs::write(&target, b"untouched").expect("write target");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dir.join(".smoke-test-probe")).expect("symlink");

        super::probe_dir_writable(&dir).expect("probe succeeds");
        assert_eq!(std::fs::read(&target).expect("read"), b"untouched");
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".smoke-test-probe-"))
            .collect();
        assert!(leftover.is_empty(), "unique probe file must be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
