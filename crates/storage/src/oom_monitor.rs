//! BP-07 — PROC-01 OOM-kill monitor.
//!
//! Closes the audit gap (`.claude/plans/permutation-coverage-audit-2026-07-01.md`
//! §146): an OOM kill has **no dedicated signal** today. `wave-4-error-codes.md`
//! named PROC-01 "Reserved" with a `Source (planned): crates/app/src/oom_monitor.rs`
//! that never existed, and there was no `Proc01` ErrorCode variant. An OOM was
//! therefore only caught indirectly (process dies → systemd → market-hours
//! liveness page on a missing SLO), so an OOM-loop was indistinguishable from a
//! panic-loop with zero OOM attribution.
//!
//! This module reads a cgroup-v2 `memory.events` file, which the kernel
//! updates with an `oom_kill` counter (monotonic within the cgroup's lifetime,
//! kills in child cgroups included). Every 60s the monitor re-reads the counter
//! and compares it against a baseline; a positive delta means one or more
//! processes under that cgroup were killed by the kernel OOM killer.
//!
//! ⚠ CHANGED 2026-12-24 (audit, id 285): the monitor read the counter of the
//! `tickvault.service` cgroup and took its first reading as the baseline. A
//! kill of tickvault kills this monitor with it, and systemd gives the new
//! process a fresh cgroup, so the kill was never reported; QuestDB runs in
//! its own cgroup and was never seen at all. It now reads the SLICE the unit
//! sits in (`system.slice`), which outlives a service restart and counts every
//! unit and container under it, and keeps its last reading on disk
//! ([`OOM_BASELINE_STATE_PATH`]) with the host boot it belongs to, so the next
//! process reports a kill that took the previous one. **Honest limits:** a
//! kill in the minute before the host itself went down is not reported (a new
//! host boot starts from the first reading); any other service killed in the
//! slice is reported too; QuestDB's container counts only where Docker places
//! it under the slice (the systemd cgroup driver, Assumed on the box).
//! On a positive delta it emits:
//!   * `error!(code = "PROC-01", …)` → Telegram Critical via the 5-sink pipeline
//!   * `tv_oom_kills_total` — counter incremented by the delta
//!
//! Probe failures (cgroup-v1 host, non-Linux dev box, missing file, parse error)
//! increment `tv_oom_monitor_probe_failed_total` and log a `warn!` — an honest
//! "no signal" (the disk_health_watcher precedent), never a spurious page and
//! never a panic. The monitor is observability-only: it NEVER blocks boot or the
//! hot path.
//!
//! The module mirrors [`crate::disk_health_watcher`] exactly: a fully-unit-tested
//! pure parser + decision, a thin `spawn_*` task, and a supervised wrapper that
//! respawns on death (mirrors WS-GAP-05 / DISK-WATCHER-01) so OOM monitoring can
//! never vanish silently.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::{debug, error, info, warn};

/// Cadence of the OOM probe. 60s matches the disk-health watcher — an OOM kill
/// is a rare, already-happened event, so a minute of latency to the alert is
/// immaterial while CPU cost stays negligible.
pub const OOM_MONITOR_POLL_INTERVAL_SECS: u64 = 60;

/// Backoff between a supervised OOM-monitor death and its respawn. Small so
/// monitoring resumes quickly, non-zero so a task that panics instantly on every
/// start cannot busy-spin the CPU — it respawns at most once per this interval,
/// and the `tv_oom_monitor_respawn_total` counter rate surfaces the flap to the
/// operator via CloudWatch. Mirrors [`crate::disk_health_watcher::DISK_WATCHER_RESPAWN_BACKOFF_SECS`].
pub const OOM_MONITOR_RESPAWN_BACKOFF_SECS: u64 = 5;

/// FALLBACK cgroup-v2 memory-events path — the unified-hierarchy ROOT.
///
/// **This is only right inside a cgroup NAMESPACE** (a Docker container, where
/// the container's own cgroup is mounted at `/sys/fs/cgroup`). For a bare
/// systemd unit — which is how `tickvault.service` runs on the prod box — the
/// root cgroup has NO `memory.events` at all (the kernel exposes it only on
/// non-root cgroups), so a probe against this path fails softly on every poll
/// forever and PROC-01 can never fire. Found by the 2026-09-01 audit: the OOM
/// detector was structurally dead on the one host it exists for.
///
/// Production resolves the REAL path from `/proc/self/cgroup` via
/// [`resolve_memory_events_path`] and uses this constant only when that
/// resolution is impossible (cgroup-v1, macOS dev box, an unreadable
/// `/proc`), which is exactly the case the soft failure was written for.
pub const DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH: &str = "/sys/fs/cgroup/memory.events";

/// Where the kernel reports the calling process's cgroup membership.
pub const PROC_SELF_CGROUP_PATH: &str = "/proc/self/cgroup";

/// Where the last `oom_kill` reading is kept between processes: host boot id,
/// count and the file it was read from, one line. Rewritten only when the
/// count changes (almost never), off the runtime worker.
pub const OOM_BASELINE_STATE_PATH: &str = "data/state/oom-kill-baseline.state";

/// The kernel's id of this host boot: the counter restarts with the host.
const HOST_BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// The cgroup-v2 unified hierarchy mount point.
pub const CGROUP_V2_MOUNT: &str = "/sys/fs/cgroup";

/// PURE: the `memory.events` path of OUR cgroup, from `/proc/self/cgroup`.
///
/// On cgroup v2 the file holds one unified line, `0::<path>`, e.g.
/// `0::/system.slice/tickvault.service`. The `memory.events` we want is that
/// path under [`CGROUP_V2_MOUNT`]. Returns `None` — meaning "use the fallback"
/// — when the line is absent (cgroup v1 lists numbered controllers instead)
/// or names the root (`0::/`, the inside-a-namespace shape, where the root IS
/// our cgroup and the fallback constant is correct).
///
/// O(lines) over a file of a handful of lines, once at boot.
#[must_use]
pub fn memory_events_path_from_proc_cgroup(proc_cgroup: &str) -> Option<PathBuf> {
    let unified = proc_cgroup
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("0::"))?;
    let relative = unified.trim();
    if relative.is_empty() || relative == "/" || !relative.starts_with('/') {
        return None;
    }
    let mut path = PathBuf::from(CGROUP_V2_MOUNT);
    // `relative` starts with `/`; `Path::push` of an absolute path would
    // REPLACE the mount, so join the trimmed remainder.
    path.push(relative.trim_start_matches('/'));
    path.push("memory.events");
    Some(path)
}

/// PURE: the `memory.events` path of the cgroup ABOVE the one `own` belongs
/// to (`…/system.slice/tickvault.service/memory.events` gives
/// `…/system.slice/memory.events`). `None` when that is the hierarchy root,
/// which has no such file. O(path).
#[must_use]
pub fn slice_memory_events_path(own: &Path) -> Option<PathBuf> {
    let slice = own.parent()?.parent()?;
    if slice == Path::new(CGROUP_V2_MOUNT) || !slice.starts_with(CGROUP_V2_MOUNT) {
        return None;
    }
    Some(slice.join("memory.events"))
}

/// The `memory.events` path the monitor should watch on THIS host.
///
/// Reads `/proc/self/cgroup` and delegates to
/// [`memory_events_path_from_proc_cgroup`], then prefers the slice above it
/// ([`slice_memory_events_path`]) when that file can be read; any failure
/// falls back to [`DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH`], never to a panic —
/// the monitor is best-effort by design and its probe reports its own failure.
// TEST-EXEMPT: thin fs-read wrapper over the fully-tested pure resolver; the
// fallback arm is `resolve_memory_events_path_always_ends_in_memory_events`.
#[must_use]
pub fn resolve_memory_events_path() -> PathBuf {
    std::fs::read_to_string(PROC_SELF_CGROUP_PATH)
        .ok()
        .and_then(|body| memory_events_path_from_proc_cgroup(&body))
        .map(|own| {
            slice_memory_events_path(&own)
                .filter(|slice| matches!(probe_oom_kill_count(slice), OomProbeOutcome::Ok { .. }))
                .unwrap_or(own)
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH))
}

/// This host boot's id, or `None` where the kernel gives none (macOS).
fn host_boot_id() -> Option<String> {
    let id = std::fs::read_to_string(HOST_BOOT_ID_PATH).ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The baseline a starting monitor compares `current` against: the count the
/// previous process kept in `state` when it belongs to this host boot and to
/// the same `events` file, so a kill since then is reported; else `current`
/// itself (nothing to compare with, never a false page).
fn starting_baseline(state: &Path, boot_id: Option<&str>, events: &Path, current: u64) -> u64 {
    let Some(boot_id) = boot_id else {
        return current;
    };
    let Ok(body) = std::fs::read_to_string(state) else {
        return current;
    };
    let mut fields = body.trim_end().splitn(3, ' ');
    let same_boot = fields.next() == Some(boot_id);
    let count = fields.next().and_then(|v| v.parse::<u64>().ok());
    let same_file = fields.next() == events.to_str();
    match count {
        Some(count) if same_boot && same_file => count,
        _ => current,
    }
}

/// Keeps `count` in `state` for the next process ([`starting_baseline`]):
/// temp file, then rename.
fn keep_baseline(state: &Path, boot_id: &str, events: &Path, count: u64) -> std::io::Result<()> {
    if let Some(dir) = state.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = state.with_extension("state.tmp");
    std::fs::write(&tmp, format!("{boot_id} {count} {}\n", events.display()))?;
    std::fs::rename(&tmp, state)
}

/// Outcome of reading + parsing `memory.events`, exposed for unit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OomProbeOutcome {
    /// The `oom_kill` counter was read successfully.
    Ok { oom_kill_count: u64 },
    /// The file could not be read or the `oom_kill` line was missing/malformed.
    /// The baseline is left untouched; the operator has no OOM signal from this
    /// tick, which is honest about the lack of a cgroup-v2 source.
    ProbeFailed { reason: &'static str },
}

/// Result of comparing the current `oom_kill` count against the boot baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OomDelta {
    /// No new kills since the baseline (`current <= baseline`). A `current`
    /// BELOW the baseline (cgroup re-created) also maps here via saturating
    /// subtraction — it can never underflow-panic.
    NoChange,
    /// One or more new OOM kills occurred: `current - baseline == count > 0`.
    NewKills { count: u64 },
}

/// PURE parser of a cgroup-v2 `memory.events` file body. The file is a set of
/// `key value` lines, e.g.:
///
/// ```text
/// low 0
/// high 0
/// max 0
/// oom 3
/// oom_kill 2
/// oom_group_kill 0
/// ```
///
/// Returns `Some(oom_kill_value)` when the `oom_kill` line is present and its
/// value parses as `u64`; `None` when the field is missing or malformed. The
/// `oom` field (allocation failures that did NOT kill) is deliberately ignored —
/// only `oom_kill` (actual kills) triggers PROC-01.
#[must_use]
pub fn parse_oom_kill_count(memory_events: &str) -> Option<u64> {
    for line in memory_events.lines() {
        let mut parts = line.split_whitespace();
        // Match the EXACT field name `oom_kill` — NOT `oom` and NOT
        // `oom_group_kill`, both of which also start with `oom`.
        if parts.next() == Some("oom_kill") {
            return parts.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// PURE decision: compare the current `oom_kill` count against the boot baseline.
///
/// Uses saturating subtraction so a counter reset (the cgroup was re-created and
/// now reports fewer kills than the baseline) yields [`OomDelta::NoChange`]
/// rather than underflowing — the next successful read naturally re-baselines
/// upward at the call site.
#[must_use]
pub fn classify_oom_delta(baseline: u64, current: u64) -> OomDelta {
    match current.saturating_sub(baseline) {
        0 => OomDelta::NoChange,
        count => OomDelta::NewKills { count },
    }
}

/// One-shot probe: read `path` and parse the `oom_kill` counter. Returns the
/// outcome enum so the caller decides what to do (the production task updates the
/// baseline + emits PROC-01; tests assert on the parsed value).
#[must_use]
// This wrapper is a read + delegate to the fully-tested parser: the ProbeFailed
// branch is covered by `test_probe_against_missing_path_returns_probe_failed`,
// the Ok branch by `test_probe_against_temp_fixture_file_parses` + the pure
// `parse_oom_kill_count` tests.
// TEST-EXEMPT: thin fs-read wrapper; both branches covered by the probe tests above.
pub fn probe_oom_kill_count(path: &Path) -> OomProbeOutcome {
    match std::fs::read_to_string(path) {
        Ok(body) => match parse_oom_kill_count(&body) {
            Some(oom_kill_count) => OomProbeOutcome::Ok { oom_kill_count },
            None => OomProbeOutcome::ProbeFailed {
                reason: "oom_kill_field_missing_or_malformed",
            },
        },
        Err(_) => OomProbeOutcome::ProbeFailed {
            reason: "memory_events_read_failed",
        },
    }
}

/// Spawn the background OOM monitor. Idempotent — call once at boot. The returned
/// `JoinHandle` can be aborted on shutdown.
///
/// The first successful probe compares against the count the previous process
/// of this host boot kept ([`starting_baseline`]), so the kill that took it is
/// reported; with nothing kept the current count becomes the baseline, so a
/// pre-existing lifetime OOM count NEVER fires a spurious page. Thereafter
/// each positive delta emits PROC-01 + `tv_oom_kills_total` and the baseline
/// advances so the same kills are not re-reported.
///
/// On a non-cgroup-v2 host (missing file / cgroup-v1 / macOS) every probe fails
/// softly: `tv_oom_monitor_probe_failed_total` increments and the task logs
/// `warn!` — no page, no panic. This is honest about the lack of a signal, the
/// same posture as the disk-health watcher on a non-POSIX host.
// TEST-EXEMPT: tokio task spawn — exercised in production by `crates/app/src/main.rs`.
// The pure `parse_oom_kill_count` / `classify_oom_delta` above are fully unit-tested;
// this wrapper is a probe loop that needs an integration harness to test usefully.
#[must_use]
pub fn spawn_oom_monitor(memory_events_path: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let m_kills = metrics::counter!("tv_oom_kills_total");
        let m_probe_failed = metrics::counter!("tv_oom_monitor_probe_failed_total");

        info!(
            path = %memory_events_path.display(),
            interval_secs = OOM_MONITOR_POLL_INTERVAL_SECS,
            "OOM monitor started (PROC-01)"
        );

        // `None` until the first successful probe establishes the baseline.
        let mut baseline: Option<u64> = None;
        let state_path = Path::new(OOM_BASELINE_STATE_PATH);
        let boot_id = crate::off_worker::off_worker(host_boot_id);
        // The count the state file holds, once this process wrote it.
        let mut kept: Option<u64> = None;

        let mut ticker = tokio::time::interval(Duration::from_secs(OOM_MONITOR_POLL_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            // Plan item 4: one beat per pass; a pass stuck past three cadences
            // reads as missed on tv_task_heartbeat_missed_total.
            crate::task_heartbeat::beat(crate::task_heartbeat::WatchedTask::OomMonitor);
            // Sweep S5: the cgroup read runs off the shared worker.
            match crate::off_worker::off_worker(|| probe_oom_kill_count(&memory_events_path)) {
                OomProbeOutcome::Ok { oom_kill_count } => {
                    let prev = baseline.unwrap_or_else(|| {
                        let start = crate::off_worker::off_worker(|| {
                            starting_baseline(
                                state_path,
                                boot_id.as_deref(),
                                &memory_events_path,
                                oom_kill_count,
                            )
                        });
                        info!(
                            path = %memory_events_path.display(),
                            baseline = start,
                            "OOM monitor baseline established"
                        );
                        start
                    });
                    match classify_oom_delta(prev, oom_kill_count) {
                        OomDelta::NoChange => {
                            debug!(
                                path = %memory_events_path.display(),
                                oom_kill_count,
                                "OOM monitor probe ok — no new kills"
                            );
                        }
                        OomDelta::NewKills { count } => {
                            error!(
                                code = tickvault_common::error_code::ErrorCode::Proc01OomKillDetected
                                    .code_str(),
                                path = %memory_events_path.display(),
                                new_kills = count,
                                total_kills = oom_kill_count,
                                baseline = prev,
                                "PROC-01: OOM kill detected — a process under this cgroup \
                                 (tickvault itself before a restart, the QuestDB container, or \
                                 another service) was killed by the kernel OOM killer (out of \
                                 memory)"
                            );
                            m_kills.increment(count);
                        }
                    }
                    // Advance the baseline so the same kills are not
                    // re-reported, or follow a counter reset downward so a
                    // later real kill above the reset value is detected.
                    baseline = Some(oom_kill_count);
                    // After the report, so a kill in between is reported twice
                    // rather than never.
                    if kept != Some(oom_kill_count)
                        && let Some(boot_id) = boot_id.as_deref()
                    {
                        match crate::off_worker::off_worker(|| {
                            keep_baseline(state_path, boot_id, &memory_events_path, oom_kill_count)
                        }) {
                            Ok(()) => kept = Some(oom_kill_count),
                            Err(err) => warn!(
                                ?err,
                                path = OOM_BASELINE_STATE_PATH,
                                "OOM monitor could not keep its reading; a kill that takes this \
                                 process would not be reported by the next one (tried again next \
                                 pass)"
                            ),
                        }
                    }
                }
                OomProbeOutcome::ProbeFailed { reason } => {
                    m_probe_failed.increment(1);
                    warn!(
                        path = %memory_events_path.display(),
                        reason,
                        "OOM monitor probe failed — no OOM-kill signal from this cgroup \
                         (cgroup-v1 / non-Linux host?)"
                    );
                }
            }
        }
    })
}

/// Supervise the OOM monitor. [`spawn_oom_monitor`] runs an infinite probe loop,
/// so its `JoinHandle` resolves ONLY on a fatal event (panic or external cancel).
/// This supervisor mirrors the WS-GAP-05 pool supervisor and the DISK-WATCHER-01
/// disk-watcher supervisor: on every monitor death it logs, increments
/// `tv_oom_monitor_respawn_total{reason}`, then respawns after
/// [`OOM_MONITOR_RESPAWN_BACKOFF_SECS`] so OOM monitoring can never vanish
/// silently. The returned `JoinHandle` is itself an infinite loop; callers bind
/// it to a `_`-prefixed name. The supervisor body has no panic path of its own
/// (pure-function classification, no `unwrap`/`expect`).
// O(1) EXEMPT: cold-path supervisor — one task per session, fires only on monitor death.
#[must_use]
pub fn spawn_supervised_oom_monitor(memory_events_path: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let handle = spawn_oom_monitor(memory_events_path.clone());
            // Plan item 4: also watches the heartbeat; with
            // respawn_on_missed_beats on, a stuck task is aborted here.
            let exit = crate::task_heartbeat::await_watched(
                crate::task_heartbeat::WatchedTask::OomMonitor,
                handle,
            )
            .await;
            let reason = exit.reason();
            crate::task_heartbeat::note_respawn(
                crate::task_heartbeat::WatchedTask::OomMonitor,
                reason,
            );
            warn!(
                reason,
                backoff_secs = OOM_MONITOR_RESPAWN_BACKOFF_SECS,
                path = %memory_events_path.display(),
                "OOM monitor exited — respawning so OOM-kill (PROC-01) monitoring continues"
            );
            metrics::counter!("tv_oom_monitor_respawn_total", "reason" => reason).increment(1);
            tokio::time::sleep(Duration::from_secs(OOM_MONITOR_RESPAWN_BACKOFF_SECS)).await;
        }
    })
}

#[cfg(test)]
mod cgroup_path_tests {
    use super::*;

    #[test]
    fn memory_events_path_from_proc_cgroup_resolves_a_systemd_unit() {
        // The prod-box shape: a bare unit under system.slice.
        let body = "0::/system.slice/tickvault.service\n";
        assert_eq!(
            memory_events_path_from_proc_cgroup(body),
            Some(PathBuf::from(
                "/sys/fs/cgroup/system.slice/tickvault.service/memory.events"
            ))
        );
    }

    #[test]
    fn memory_events_path_from_proc_cgroup_root_means_use_the_fallback() {
        // Inside a cgroup namespace (Docker) the process sees itself at the
        // root, and the root IS its cgroup — the fallback constant is right.
        assert_eq!(memory_events_path_from_proc_cgroup("0::/\n"), None);
        assert_eq!(memory_events_path_from_proc_cgroup("0::"), None);
        assert_eq!(memory_events_path_from_proc_cgroup(""), None);
    }

    #[test]
    fn memory_events_path_from_proc_cgroup_ignores_v1_controller_lines() {
        // cgroup v1 lists numbered controllers and no unified `0::` line.
        let body = "12:memory:/user.slice\n11:cpu,cpuacct:/user.slice\n";
        assert_eq!(memory_events_path_from_proc_cgroup(body), None);
        // A v1 host that ALSO has the unified line (hybrid) still resolves it.
        let hybrid = "12:memory:/user.slice\n0::/system.slice/tickvault.service\n";
        assert!(
            memory_events_path_from_proc_cgroup(hybrid)
                .is_some_and(|p| p.ends_with("tickvault.service/memory.events"))
        );
    }

    #[test]
    fn memory_events_path_from_proc_cgroup_refuses_a_relative_path() {
        // A malformed line must never produce a path outside the mount.
        assert_eq!(
            memory_events_path_from_proc_cgroup("0::system.slice/x.service"),
            None
        );
    }

    #[test]
    fn resolve_memory_events_path_always_ends_in_memory_events() {
        // Whatever this host is (CI container, dev box, prod), the resolver
        // must hand the monitor a `memory.events` path and never panic.
        let path = resolve_memory_events_path();
        assert!(path.ends_with("memory.events"), "{}", path.display());
        assert!(path.starts_with(CGROUP_V2_MOUNT), "{}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A realistic cgroup-v2 `memory.events` fixture (note `oom` and
    // `oom_group_kill` also start with `oom` — the parser must match the EXACT
    // `oom_kill` field, not a prefix).
    const FIXTURE: &str = "low 0\nhigh 0\nmax 4\noom 3\noom_kill 2\noom_group_kill 0\n";

    #[test]
    fn test_parse_oom_kill_count_happy_path() {
        assert_eq!(parse_oom_kill_count(FIXTURE), Some(2));
    }

    #[test]
    fn test_parse_oom_kill_count_zero() {
        // A healthy cgroup with no kills reports `oom_kill 0` — Some(0), NOT None.
        let body = "low 0\nhigh 0\noom 0\noom_kill 0\n";
        assert_eq!(parse_oom_kill_count(body), Some(0));
    }

    #[test]
    fn test_parse_oom_kill_count_missing_field() {
        // cgroup-v1-ish body with no `oom_kill` line at all.
        let body = "low 0\nhigh 0\nmax 0\n";
        assert_eq!(parse_oom_kill_count(body), None);
    }

    #[test]
    fn test_parse_oom_kill_count_malformed_value() {
        let body = "oom 1\noom_kill notanumber\n";
        assert_eq!(parse_oom_kill_count(body), None);
    }

    #[test]
    fn test_parse_oom_kill_count_does_not_match_oom_group_kill() {
        // `oom_group_kill` starts with `oom` and contains `kill` — the parser
        // must NOT confuse it for the `oom_kill` field.
        let body = "oom 5\noom_group_kill 9\n";
        assert_eq!(parse_oom_kill_count(body), None);
    }

    #[test]
    fn test_parse_oom_kill_count_tolerates_other_fields_and_whitespace() {
        // Extra fields, blank lines, leading/trailing whitespace, and the
        // target field last — the parser still finds it.
        let body = "\n  low   0  \nhigh 0\n\noom 7\noom_kill   42\n";
        assert_eq!(parse_oom_kill_count(body), Some(42));
    }

    #[test]
    fn test_parse_oom_kill_count_empty_body() {
        assert_eq!(parse_oom_kill_count(""), None);
    }

    /// Regression (2026-12-24 audit, id 285): the kill that took the previous
    /// process is reported by the next one, on the same host boot only.
    #[test]
    fn test_starting_baseline_reports_the_kill_that_took_the_previous_process() {
        let dir = std::env::temp_dir().join(format!("tv-oom-baseline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("state").join("oom.state");
        let events = Path::new("/sys/fs/cgroup/system.slice/memory.events");
        // Nothing kept: the current count, never a false page.
        assert_eq!(starting_baseline(&state, Some("boot-a"), events, 5), 5);
        keep_baseline(&state, "boot-a", events, 5).expect("keep"); // APPROVED: test
        // Killed at count 5, restarted at 6.
        let start = starting_baseline(&state, Some("boot-a"), events, 6);
        assert_eq!(
            classify_oom_delta(start, 6),
            OomDelta::NewKills { count: 1 }
        );
        // A clean restart, another host boot, another file, no boot id, a
        // damaged record: nothing to report.
        assert_eq!(starting_baseline(&state, Some("boot-a"), events, 5), 5);
        assert_eq!(starting_baseline(&state, Some("boot-b"), events, 9), 9);
        let own = Path::new("/sys/fs/cgroup/system.slice/tickvault.service/memory.events");
        assert_eq!(starting_baseline(&state, Some("boot-a"), own, 9), 9);
        assert_eq!(starting_baseline(&state, None, events, 9), 9);
        std::fs::write(&state, "boot-a x").expect("damage"); // APPROVED: test
        assert_eq!(starting_baseline(&state, Some("boot-a"), events, 9), 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_slice_memory_events_path_is_the_cgroup_above_the_unit() {
        assert_eq!(
            slice_memory_events_path(Path::new(
                "/sys/fs/cgroup/system.slice/tickvault.service/memory.events"
            )),
            Some(PathBuf::from("/sys/fs/cgroup/system.slice/memory.events"))
        );
        // Directly under the root (no `memory.events` there), and the root.
        for own in [
            "/sys/fs/cgroup/tickvault/memory.events",
            DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH,
        ] {
            assert_eq!(slice_memory_events_path(Path::new(own)), None, "{own}");
        }
    }

    #[test]
    fn test_classify_oom_delta_no_change() {
        assert_eq!(classify_oom_delta(5, 5), OomDelta::NoChange);
    }

    #[test]
    fn test_classify_oom_delta_positive_delta() {
        assert_eq!(classify_oom_delta(5, 8), OomDelta::NewKills { count: 3 });
    }

    #[test]
    fn test_classify_oom_delta_single_new_kill() {
        assert_eq!(classify_oom_delta(0, 1), OomDelta::NewKills { count: 1 });
    }

    #[test]
    fn test_classify_oom_delta_counter_reset_saturates() {
        // cgroup re-created: current BELOW baseline. Must NOT underflow-panic;
        // maps to NoChange so the caller can re-baseline downward.
        assert_eq!(classify_oom_delta(10, 3), OomDelta::NoChange);
    }

    #[test]
    fn test_oom_poll_interval_constant_reasonable() {
        // Too short = wasted CPU; too long = operator surprised by an OOM loop.
        assert!(OOM_MONITOR_POLL_INTERVAL_SECS >= 30);
        assert!(OOM_MONITOR_POLL_INTERVAL_SECS <= 300);
    }

    #[test]
    fn test_respawn_backoff_is_small_but_nonzero() {
        assert!(OOM_MONITOR_RESPAWN_BACKOFF_SECS >= 1);
        assert!(OOM_MONITOR_RESPAWN_BACKOFF_SECS <= 30);
    }

    #[test]
    fn test_default_cgroup_path_is_v2() {
        // The cgroup-v2 unified hierarchy exposes `memory.events` at the cgroup
        // root; pin the path so a future edit does not silently point at a
        // cgroup-v1 (`memory.oom_control`) path that this parser cannot read.
        assert!(DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH.ends_with("memory.events"));
        assert!(DEFAULT_CGROUP_V2_MEMORY_EVENTS_PATH.contains("/sys/fs/cgroup"));
    }

    #[test]
    fn test_probe_against_missing_path_returns_probe_failed() {
        // A path that cannot exist on any runner → ProbeFailed with a reason.
        let outcome = probe_oom_kill_count(std::path::Path::new(
            "/nonexistent/tickvault/oom-monitor/memory.events",
        ));
        match outcome {
            OomProbeOutcome::ProbeFailed { reason } => {
                assert!(!reason.is_empty(), "failure must carry a reason string");
            }
            OomProbeOutcome::Ok { .. } => panic!("missing path must not parse as Ok"), // APPROVED: test
        }
    }

    #[test]
    fn test_probe_against_temp_fixture_file_parses() {
        // Write a real fixture file and probe it end-to-end (exercises the Ok
        // branch of the wrapper without depending on the host cgroup).
        let dir = std::env::temp_dir().join("tickvault-oom-monitor-test");
        std::fs::create_dir_all(&dir).expect("mkdir temp"); // APPROVED: test
        let path = dir.join("memory.events");
        std::fs::write(&path, FIXTURE).expect("write fixture"); // APPROVED: test
        match probe_oom_kill_count(&path) {
            OomProbeOutcome::Ok { oom_kill_count } => assert_eq!(oom_kill_count, 2),
            OomProbeOutcome::ProbeFailed { reason } => {
                panic!("real fixture must parse Ok, got ProbeFailed: {reason}") // APPROVED: test
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_spawn_oom_monitor_returns_running_join_handle() {
        // Point at a missing path so the probe loop just fails softly forever;
        // the task must be running immediately after spawn.
        let handle = spawn_oom_monitor(std::path::PathBuf::from(
            "/nonexistent/tickvault/oom-monitor/memory.events",
        ));
        tokio::task::yield_now().await;
        assert!(!handle.is_finished(), "OOM monitor task must be running");
        handle.abort();
    }

    #[tokio::test]
    async fn test_spawn_supervised_oom_monitor_keeps_running() {
        // The supervisor is an infinite loop — its JoinHandle must NOT resolve
        // in normal operation (the inner monitor loops forever). If a future
        // edit makes the supervisor return after one death, this guard fails.
        let handle = spawn_supervised_oom_monitor(std::path::PathBuf::from(
            "/nonexistent/tickvault/oom-monitor/memory.events",
        ));
        tokio::task::yield_now().await;
        assert!(
            !handle.is_finished(),
            "supervisor must keep running, not exit after spawning the monitor"
        );
        handle.abort();
    }
}
