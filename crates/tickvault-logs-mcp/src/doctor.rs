//! The health check behind `make doctor` and the `run_doctor` tool.
//!
//! Ported 2026-12-24 from the 292-line shell script it replaces; the checks,
//! their names and the `[STATUS] section name` lines are unchanged, except
//! that the web addresses and the log folder now come from the same settings
//! the other tools use, so a health check and a query look at the same place.
//!
//! It only reads: it starts `docker compose ps` and, in full mode, the
//! compile check and the guard suite. Nothing here starts, stops or repairs
//! anything, and no secret value is ever printed. It has no CloudWatch call,
//! so it never shows a firing alarm.
//!
//! - `--doctor`: every section, the compile check and guard suite included.
//! - `--doctor --runtime`: what is running now. The `run_doctor` tool uses
//!   this one; the compile check alone can take minutes on a cold tree.
//! - `--doctor --gate`: a check that could not be made counts as a failure,
//!   for a live session where the app is supposed to be running.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::config::{self, Ctx, Env, RealEnv};
use crate::legacy_compat::legacy_tail_chars;
use crate::tools::{local_http_client, run_with_timeout};

/// The app rewrites its error summary every 60 s; older than this, it is the
/// summary of an app that stopped.
const SUMMARY_MAX_AGE_SECS: u64 = 180;
/// Budget of one web request.
const HTTP_TIMEOUT_SECS: u64 = 3;
/// Budget of `docker compose ps`.
const DOCKER_TIMEOUT_SECS: u64 = 15;
/// Budget of the compile check and of the guard suite, each.
const SOURCE_TIMEOUT_SECS: u64 = 3_600;
/// Printed before the long part, which shows nothing until it is over.
const FULL_RUN_NOTICE: &str =
    "running the compile check and the guard suite first; this can take many minutes\n";
/// Characters of the printed report the tool reply carries.
const REPLY_TAIL_CHARS: usize = 2_000;
/// Settings the app needs to start in live mode. Only whether they are set is
/// reported, never the value.
const LIVE_MODE_VARS: [&str; 2] = ["TV_QUESTDB_PG_USER", "TV_QUESTDB_PG_PASSWORD"];

/// Which sections run and how a check that could not be made counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DoctorOptions {
    /// Leave out the compile check and the guard suite.
    pub runtime_only: bool,
    /// Count a check whose precondition is not met as a failure.
    pub gate: bool,
}

impl DoctorOptions {
    /// Reads `--runtime` and `--gate` from the command line.
    pub fn from_args(args: &[String]) -> Self {
        Self {
            runtime_only: args.iter().any(|a| a == "--runtime"),
            gate: args.iter().any(|a| a == "--gate"),
        }
    }
}

/// The outcome of one check. A check that was not made is `Skip`, never
/// `Pass`: "we did not test this" and "this passed" are different facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Fail,
    Warn,
    Skip,
}

impl Status {
    /// The word printed between the brackets.
    const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Warn => "WARN",
            Self::Skip => "SKIP",
        }
    }
}

/// One printed line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    status: Status,
    section: &'static str,
    name: String,
}

impl Row {
    fn detail(&self) -> String {
        format!("{:<14} {}", self.section, self.name)
    }
}

/// Maximum bytes read from `errors.summary.md` (2 MiB) so an oversized or
/// corrupt summary file can never exhaust doctor's heap.
const SUMMARY_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum bytes read from an HTTP health/probe response body (64 KiB).
pub(crate) const HEALTH_BODY_MAX_BYTES: u64 = 64 * 1024;

/// Runs a program in the repository folder and gives its exit code and output,
/// or `None` when it could not be started or ran past its budget in seconds.
type RunProgram<'a> = dyn Fn(&str, &[&str], u64) -> Option<(i64, String)> + 'a;

/// How the checks reach the outside world. Tests replace both.
struct Probes<'a> {
    run: &'a RunProgram<'a>,
    /// Returns the bounded response body when the address answered with a
    /// success status in time, or `None` on transport/non-2xx failure.
    get: &'a dyn Fn(&str) -> Option<String>,
}

/// True only when `/health` returned valid JSON whose top-level `"status"` is
/// `"healthy"` or `"ok"` (never `"degraded"`, missing, or malformed).
fn app_health_body_is_ok(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|s| matches!(s.as_str(), "healthy" | "ok"))
}

/// True only when QuestDB `/exec?query=SELECT%201` returned valid JSON whose
/// `dataset` first row begins with integer `1` (rejecting HTML error pages,
/// JSON error envelopes, or empty tables).
pub(crate) fn questdb_select_one_body_is_ok(body: &str) -> bool {
    serde_json::from_str::<Value>(body).ok().and_then(|v| {
        v.get("dataset")?
            .as_array()?
            .first()?
            .as_array()?
            .first()?
            .as_i64()
    }) == Some(1)
}

/// Reads at most `max_bytes` from `reader`, failing closed (`None`) when the
/// body exceeds `max_bytes` (reads `max_bytes + 1` bytes).
pub(crate) fn read_health_body_capped(
    reader: impl std::io::Read,
    max_bytes: u64,
) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads at most [`SUMMARY_MAX_BYTES`] from a regular summary file without
/// following symlinks or blocking on FIFOs (`O_NOFOLLOW | O_NONBLOCK` + FD `fstat`).
#[cfg(test)]
fn read_summary_capped(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = crate::tools::open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.take(SUMMARY_MAX_BYTES).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads a regular summary file without following symlinks or blocking on
/// FIFOs, failing closed if the file exceeds [`SUMMARY_MAX_BYTES`] or is not
/// valid UTF-8.
fn read_summary_checked(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = crate::tools::open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.take(SUMMARY_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SUMMARY_MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("summary exceeds {SUMMARY_MAX_BYTES} bytes"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Every check of one run, in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    rows: Vec<Row>,
    runtime_only: bool,
}

impl Report {
    fn add(&mut self, status: Status, section: &'static str, name: impl Into<String>) {
        self.rows.push(Row {
            status,
            section,
            name: name.into(),
        });
    }

    fn check(&mut self, section: &'static str, name: &str, ok: bool) {
        let status = if ok { Status::Pass } else { Status::Fail };
        self.add(status, section, name);
    }

    /// How many rows have `status`.
    fn count(&self, status: Status) -> usize {
        self.rows.iter().filter(|r| r.status == status).count()
    }

    /// 0 when nothing failed, 1 otherwise.
    fn exit_code(&self) -> i32 {
        i32::from(self.count(Status::Fail) > 0)
    }

    /// The printed report.
    fn text(&self) -> String {
        let mut out = String::from("tickvault doctor\n");
        for row in &self.rows {
            out.push_str(&format!("[{}] {}\n", row.status.label(), row.detail()));
        }
        out.push_str(&format!(
            "\nPASS: {}    FAIL: {}    WARN: {}    SKIP: {}\n",
            self.count(Status::Pass),
            self.count(Status::Fail),
            self.count(Status::Warn),
            self.count(Status::Skip)
        ));
        if self.count(Status::Skip) > 0 {
            out.push_str(
                "A skipped check was not made, which is not the same as passing \
                 (--gate counts a missing app as a failure).\n",
            );
        }
        let failed: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| r.status == Status::Fail)
            .collect();
        if failed.is_empty() {
            out.push_str(if self.runtime_only {
                "Runtime health checks green. Compile and guard checks were not run.\n"
            } else {
                "All health checks green. No operator action required.\n"
            });
        } else {
            out.push_str("Failed checks (runbooks: docs/runbooks/README.md):\n");
            for row in failed {
                out.push_str(&format!("  - {}/{}\n", row.section, row.name));
            }
        }
        out
    }

    /// The `run_doctor` tool reply.
    pub fn reply(&self) -> Value {
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|r| json!({"status": r.status.label(), "detail": r.detail()}))
            .collect();
        json!({
            "ok": self.exit_code() == 0,
            "exit_code": self.exit_code(),
            "pass_count": self.count(Status::Pass),
            "fail_count": self.count(Status::Fail),
            "warn_count": self.count(Status::Warn),
            "skip_count": self.count(Status::Skip),
            "rows": rows,
            "raw_stdout_tail": legacy_tail_chars(&self.text(), REPLY_TAIL_CHARS),
        })
    }
}

/// Maximum directory entries inspected by [`dir_has`] so a runaway directory
/// cannot stall `run_doctor`.
const MAX_DOCTOR_DIR_ENTRIES: usize = 4_096;

/// Hours of direct `lstat` probes performed before falling back to bounded
/// `read_dir`, matching `tools::iter_errors_jsonl_files`.
const DIRECT_PROBE_HOURS: i64 = 48;

/// True when `path` is a regular file (without following symlinks).
fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// True when `dir` holds a file whose name passes `matches` (bounded to
/// [`MAX_DOCTOR_DIR_ENTRIES`] raw `read_dir` entries, including I/O errors).
fn dir_has(dir: &Path, matches: impl Fn(&str) -> bool) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .take(MAX_DOCTOR_DIR_ENTRIES)
            .flatten()
            .any(|e| e.file_name().to_str().is_some_and(&matches))
    })
}

/// True when the app has written an app log here, so it has run.
///
/// Performs O(1) direct `symlink_metadata` probes for today/yesterday daily
/// `app.YYYY-MM-DD.log` (and tomorrow UTC for IST ahead of UTC) plus the last
/// 48 UTC hours of `machine/app.YYYY-MM-DD-HH` before falling back to bounded
/// `read_dir`, so active logs are never missed in directories exceeding
/// [`MAX_DOCTOR_DIR_ENTRIES`] files.
fn app_has_run(logs: &Path, now_utc: chrono::DateTime<chrono::Utc>) -> bool {
    let machine = logs.join("machine");
    for days_offset in [0i64, -1, 1] {
        let day = (now_utc + chrono::Duration::days(days_offset)).format("%Y-%m-%d");
        let name = format!("app.{day}.log");
        if is_regular_file(&logs.join(&name)) || is_regular_file(&machine.join(&name)) {
            return true;
        }
    }
    for hours_ago in 0..DIRECT_PROBE_HOURS {
        let ts = now_utc - chrono::Duration::hours(hours_ago);
        let name = format!("app.{}", ts.format("%Y-%m-%d-%H"));
        if is_regular_file(&machine.join(&name)) {
            return true;
        }
    }
    let daily = |n: &str| n.starts_with("app.") && n.ends_with(".log");
    dir_has(logs, daily) || dir_has(&machine, |n| daily(n) || n.starts_with("app.2"))
}

/// True when the `errors.jsonl` appender has written at least once under
/// `logs`. Probes bare `errors.jsonl` and the last 48 UTC hours of hourly
/// `errors.jsonl.YYYY-MM-DD-HH` directly via O(1) `symlink_metadata` before
/// falling back to bounded `read_dir`.
fn errors_jsonl_has_written(logs: &Path, now_utc: chrono::DateTime<chrono::Utc>) -> bool {
    let machine = logs.join("machine");
    for dir in [&machine, logs] {
        if is_regular_file(&dir.join("errors.jsonl")) {
            return true;
        }
        for hours_ago in 0..DIRECT_PROBE_HOURS {
            let ts = now_utc - chrono::Duration::hours(hours_ago);
            let name = format!("errors.jsonl.{}", ts.format("%Y-%m-%d-%H"));
            if is_regular_file(&dir.join(&name)) {
                return true;
            }
        }
    }
    let is_error_log = |n: &str| n.starts_with("errors.jsonl");
    dir_has(&machine, is_error_log) || dir_has(logs, is_error_log)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// True when `program` is on the search path.
fn on_path(env: &dyn Env, program: &str) -> bool {
    env.get("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| is_executable_file(&d.join(program))))
}

/// The error summary, in the machine folder or at its older top-level place.
fn summary_path(logs: &Path) -> Option<PathBuf> {
    [
        logs.join("machine").join("errors.summary.md"),
        logs.join("errors.summary.md"),
    ]
    .into_iter()
    .find(|p| is_regular_file(p))
}

/// Written within [`SUMMARY_MAX_AGE_SECS`] of `now`. A stamp ahead of `now` counts
/// as fresh.
fn is_fresh(path: &Path, now: SystemTime) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|at| now.duration_since(at).unwrap_or_default().as_secs() < SUMMARY_MAX_AGE_SECS)
}

/// Rows of the summary's signature table (`| 1 | ...`).
fn signature_rows(summary: &str) -> usize {
    summary
        .lines()
        .filter_map(|l| l.strip_prefix("| ")?.split_once(" | "))
        .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .count()
}

/// Runs every check of `opts` against `root` and `logs`.
fn examine(
    ctx: &Ctx,
    env: &dyn Env,
    logs: &Path,
    now: SystemTime,
    probes: &Probes<'_>,
    opts: DoctorOptions,
) -> Report {
    let mut r = Report {
        rows: Vec::new(),
        runtime_only: opts.runtime_only,
    };
    let root = &ctx.repo_root;
    let now_utc = chrono::DateTime::<chrono::Utc>::from(now);
    let ran = app_has_run(logs, now_utc);
    // A check made only when its precondition holds.
    let when = |r: &mut Report, met: bool, section, name: &str, ok: &dyn Fn() -> bool| {
        if met {
            r.check(section, name, ok());
        } else if opts.gate {
            r.add(
                Status::Fail,
                section,
                format!("{name} (precondition not met, --gate)"),
            );
        } else {
            r.add(
                Status::Skip,
                section,
                format!("{name} (not applicable — app has not run yet)"),
            );
        }
    };
    let exits_zero = |program: &str, args: &[&str]| {
        (probes.run)(program, args, SOURCE_TIMEOUT_SECS).is_some_and(|(code, _)| code == 0)
    };

    if opts.runtime_only {
        r.add(
            Status::Skip,
            "source",
            "compile and guard suite not run (--runtime); use make doctor",
        );
    } else {
        r.check(
            "source",
            "workspace compiles",
            exits_zero("cargo", &["check", "--workspace"]),
        );
        r.check(
            "source",
            "validate-automation (full guard suite)",
            exits_zero("make", &["validate-automation"]),
        );
    }

    if on_path(env, "docker") {
        let args = [
            "compose",
            "-f",
            "deploy/docker/docker-compose.yml",
            "ps",
            "--services",
            "--filter",
            "status=running",
        ];
        let up = (probes.run)("docker", &args, DOCKER_TIMEOUT_SECS)
            .is_some_and(|(code, out)| code == 0 && out.lines().any(|l| l.trim() == "tv-questdb"));
        r.check("docker", "tv-questdb running", up);
    } else {
        r.add(Status::Skip, "docker", "docker CLI not installed");
    }

    let url = |key, var, default| config::endpoint_url(env, &ctx.cfg, key, var, default, None);
    let questdb = url(
        "questdb_url",
        "TICKVAULT_QUESTDB_URL",
        "http://127.0.0.1:9000",
    );
    let api = url(
        "tickvault_api_url",
        "TICKVAULT_API_URL",
        "http://127.0.0.1:3001",
    );
    r.check(
        "endpoint",
        "QuestDB HTTP",
        (probes.get)(&format!(
            "{}/exec?query=SELECT%201",
            questdb.trim_end_matches('/')
        ))
        .is_some_and(|body| questdb_select_one_body_is_ok(&body)),
    );
    // Judged only where the app has run: a dead app used to leave every other
    // section green. Inspect the JSON body (`status == "healthy" | "ok"`) so a
    // 200 OK `"degraded"` response is NEVER reported green.
    when(&mut r, ran, "endpoint", "app /health", &|| {
        (probes.get)(&format!("{}/health", api.trim_end_matches('/')))
            .is_some_and(|body| app_health_body_is_ok(&body))
    });

    let summary = summary_path(logs);
    r.check("logs", "data/logs/ directory exists", logs.is_dir());
    when(
        &mut r,
        ran,
        "logs",
        "errors.jsonl appender wrote at least once",
        &|| errors_jsonl_has_written(logs, now_utc),
    );
    when(&mut r, ran, "logs", "errors.summary.md exists", &|| {
        summary.is_some()
    });
    r.check(
        "hooks",
        "validate-automation script executable",
        is_executable_file(&root.join("scripts/validate-automation.sh")),
    );

    when(
        &mut r,
        summary.is_some(),
        "errors",
        "errors.summary.md written in the last 3 minutes",
        &|| summary.as_deref().is_some_and(|p| is_fresh(p, now)),
    );
    match summary.as_deref().map(read_summary_checked) {
        None => r.add(
            Status::Skip,
            "errors",
            "errors.summary.md not present (app has not run here)",
        ),
        Some(Err(e)) => r.add(
            Status::Fail,
            "errors",
            format!("errors.summary.md unreadable: {}", e.kind()),
        ),
        Some(Ok(text)) if text.contains("Zero ERROR-level events") => {
            r.add(Status::Pass, "errors", "no ERROR events in lookback window")
        }
        Some(Ok(text)) => {
            let count = signature_rows(&text);
            if count == 0 {
                r.add(
                    Status::Fail,
                    "errors",
                    "errors.summary.md malformed or empty (0 active signatures without zero-error marker)",
                );
            } else {
                r.add(
                    Status::Warn,
                    "errors",
                    format!(
                        "{count} active signature(s) — see data/logs/machine/errors.summary.md",
                    ),
                );
            }
        }
    }

    for var in LIVE_MODE_VARS {
        if env.get(var).is_some_and(|v| !v.is_empty()) {
            r.add(Status::Pass, "env", format!("{var} is set"));
        } else {
            r.add(
                Status::Warn,
                "env",
                format!("{var} not set (blocks LIVE mode boot — set before `make run`)"),
            );
        }
    }

    let terraform = root.join("deploy/aws/terraform");
    if !on_path(env, "aws") {
        r.add(Status::Skip, "aws", "aws CLI not installed");
    } else if is_regular_file(&terraform.join(".terraform.lock.hcl")) {
        r.check(
            "aws",
            "terraform init state present",
            terraform.join(".terraform").is_dir(),
        );
    } else {
        r.add(Status::Skip, "aws", "terraform not initialized");
    }
    r
}

/// Runs the checks against this machine.
pub fn run(ctx: &Ctx, opts: DoctorOptions) -> Report {
    let run = |program: &str, args: &[&str], budget_secs: u64| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        run_with_timeout(
            program,
            &args,
            &ctx.repo_root,
            Duration::from_secs(budget_secs),
        )
        .ok()
        .map(|out| (out.code, out.stdout))
    };
    let get = |url: &str| {
        let resp = local_http_client()
            .and_then(|c| {
                c.get(url)
                    .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
                    .send()
                    .map_err(|e| e.without_url().to_string())
            })
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        read_health_body_capped(resp, HEALTH_BODY_MAX_BYTES)
    };
    let probes = Probes {
        run: &run,
        get: &get,
    };
    examine(
        ctx,
        &RealEnv,
        &ctx.logs_dir(),
        SystemTime::now(),
        &probes,
        opts,
    )
}

/// Runs the checks, prints the report and returns the exit code.
pub fn run_cli(ctx: &Ctx, args: &[String]) -> i32 {
    let opts = DoctorOptions::from_args(args);
    if !opts.runtime_only {
        let mut out = std::io::stdout();
        let _ignored = out.write_all(FULL_RUN_NOTICE.as_bytes());
        let _ignored = out.flush();
    }
    let report = run(ctx, opts);
    let _ignored = std::io::stdout().write_all(report.text().as_bytes());
    report.exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EndpointsConfig, MapEnv};
    use std::cell::RefCell;

    struct Fixture {
        root: PathBuf,
        calls: RefCell<Vec<String>>,
        healthy: bool,
        health_body: String,
        vars: Vec<(String, String)>,
    }

    impl Fixture {
        /// A machine where every check passes.
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("tv-doctor-{tag}-{}", std::process::id()));
            let _ignored = std::fs::remove_dir_all(&root);
            let f = Self {
                vars: vec![(
                    "PATH".to_string(),
                    root.join("bin").to_string_lossy().into_owned(),
                )],
                root,
                calls: RefCell::new(Vec::new()),
                healthy: true,
                health_body: r#"{"status":"healthy"}"#.to_string(),
            };
            f.program("bin/docker");
            f.program("scripts/validate-automation.sh");
            f.write("data/logs/machine/app.2026-12-24-10", "line\n");
            f.write("data/logs/machine/errors.jsonl.2026-12-24-10", "");
            f.write(
                "data/logs/machine/errors.summary.md",
                "Zero ERROR-level events\n",
            );
            f
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn program(&self, rel: &str) {
            use std::os::unix::fs::PermissionsExt;
            self.write(rel, "");
            std::fs::set_permissions(self.root.join(rel), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }

        fn examine_at(&self, now: SystemTime, opts: DoctorOptions) -> Report {
            let ctx = Ctx {
                repo_root: self.root.clone(),
                cfg: EndpointsConfig::default(),
            };
            let run = |program: &str, args: &[&str], _: u64| {
                self.calls
                    .borrow_mut()
                    .push(format!("{program} {}", args.join(" ")));
                Some((0, "tv-questdb\n".to_string()))
            };
            let get = |url: &str| {
                self.calls.borrow_mut().push(format!("GET {url}"));
                if !self.healthy {
                    return None;
                }
                if url.ends_with("/health") {
                    Some(self.health_body.clone())
                } else {
                    Some(r#"{"dataset":[[1]]}"#.to_string())
                }
            };
            let probes = Probes {
                run: &run,
                get: &get,
            };
            examine(
                &ctx,
                &MapEnv(self.vars.iter().cloned().collect()),
                &self.root.join("data/logs"),
                now,
                &probes,
                opts,
            )
        }

        fn examine(&self, opts: DoctorOptions) -> Report {
            self.examine_at(SystemTime::now(), opts)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ignored = std::fs::remove_dir_all(&self.root);
        }
    }

    const FULL: DoctorOptions = DoctorOptions {
        runtime_only: false,
        gate: false,
    };
    const RUNTIME: DoctorOptions = DoctorOptions {
        runtime_only: true,
        gate: false,
    };

    fn status_of(report: &Report, name: &str) -> Status {
        report
            .rows
            .iter()
            .find(|r| r.name.contains(name))
            .unwrap_or_else(|| panic!("no row {name}: {}", report.text()))
            .status
    }

    /// The health check may compile and probe; it must never start, stop or
    /// repair anything, and it must never print a secret.
    #[test]
    fn examine_only_reads_and_never_discloses_a_secret() {
        for (user, password) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut f = Fixture::new(&format!("readonly-{user}-{password}"));
            for (var, value, set) in [
                (LIVE_MODE_VARS[0], "doctor-user-canary", user),
                (
                    LIVE_MODE_VARS[1],
                    "doctor-secret-canary-$(make run)",
                    password,
                ),
            ] {
                if set {
                    f.vars.push((var.to_string(), value.to_string()));
                }
            }
            let report = f.examine(FULL);
            let text = report.text();
            assert_eq!(report.exit_code(), 0, "{text}");
            assert_eq!(
                *f.calls.borrow(),
                [
                    "cargo check --workspace",
                    "make validate-automation",
                    "docker compose -f deploy/docker/docker-compose.yml ps --services --filter status=running",
                    "GET http://127.0.0.1:9000/exec?query=SELECT%201",
                    "GET http://127.0.0.1:3001/health",
                ]
            );
            for (var, set) in LIVE_MODE_VARS.into_iter().zip([user, password]) {
                let want = if set { Status::Pass } else { Status::Warn };
                assert_eq!(status_of(&report, var), want, "{text}");
            }
            assert!(!text.contains("canary"), "{text}");
            assert!(!report.reply().to_string().contains("canary"));
            assert!(text.contains("All health checks green"), "{text}");
        }
    }

    #[test]
    fn a_dead_service_fails_and_so_does_the_exit_code() {
        let mut f = Fixture::new("dead");
        f.healthy = false;
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "QuestDB HTTP"), Status::Fail);
        assert_eq!(status_of(&report, "app /health"), Status::Fail);
        assert_eq!(report.exit_code(), 1);
        assert!(!report.text().contains("green"), "{}", report.text());
        let reply = report.reply();
        assert_eq!(reply["ok"], json!(false));
        assert_eq!(reply["fail_count"], json!(2));
    }

    /// A summary the app stopped rewriting says "zero errors" for ever.
    #[test]
    fn doctor_refuses_an_old_error_summary() {
        let f = Fixture::new("old");
        let path = f.root.join("data/logs/machine/errors.summary.md");
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        for (age, want) in [(179, Status::Pass), (180, Status::Fail)] {
            let report = f.examine_at(written + Duration::from_secs(age), RUNTIME);
            assert_eq!(
                status_of(&report, "written in the last 3 minutes"),
                want,
                "age {age}"
            );
        }
        // A stamp ahead of the clock is not old.
        let report = f.examine_at(written - Duration::from_secs(60), RUNTIME);
        assert_eq!(
            status_of(&report, "written in the last 3 minutes"),
            Status::Pass
        );
    }

    #[test]
    fn doctor_runtime_mode_skips_the_compile_and_guard_checks_and_says_so() {
        let f = Fixture::new("runtime");
        let report = f.examine(RUNTIME);
        assert!(
            f.calls
                .borrow()
                .iter()
                .all(|c| !c.starts_with("cargo") && !c.starts_with("make"))
        );
        let text = report.text();
        assert!(text.contains("[SKIP] source         compile and guard suite not run"));
        assert!(text.contains("[PASS] endpoint       app /health"), "{text}");
        assert!(text.contains("were not run"), "{text}");
        assert!(text.contains("not the same as passing"), "{text}");
        assert!(!text.contains("All health checks green"), "{text}");
        assert_eq!(
            report.reply()["rows"][0],
            json!({
                "status": "SKIP",
                "detail": "source         compile and guard suite not run (--runtime); use make doctor"
            })
        );
    }

    /// Before the app has run, its checks are SKIP; in a live session the
    /// missing app is itself the fault.
    #[test]
    fn an_app_that_never_ran_is_skipped_and_fails_under_gate() {
        let f = Fixture::new("gate");
        std::fs::remove_dir_all(f.root.join("data/logs/machine")).unwrap();
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "app /health"), Status::Skip);
        assert_eq!(
            status_of(&report, "errors.jsonl appender wrote"),
            Status::Skip
        );
        assert_eq!(report.exit_code(), 0, "{}", report.text());
        let gated = f.examine(DoctorOptions {
            runtime_only: true,
            gate: true,
        });
        assert_eq!(status_of(&gated, "app /health"), Status::Fail);
        assert_eq!(gated.exit_code(), 1);
    }

    #[test]
    fn active_signatures_are_counted_and_only_warn() {
        let f = Fixture::new("signatures");
        f.write(
            "data/logs/machine/errors.summary.md",
            "## Top 2\n\n| # | signature | code |\n|---|---|---|\n| 1 | `a` | DH-901 |\n| 2 | `b` | - |\n",
        );
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "2 active signature(s)"), Status::Warn);
        assert_eq!(report.exit_code(), 0);
    }

    #[test]
    fn docker_and_aws_are_judged_only_where_installed() {
        let mut f = Fixture::new("tools");
        f.program("bin/aws");
        f.write("deploy/aws/terraform/.terraform.lock.hcl", "");
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "tv-questdb running"), Status::Pass);
        assert_eq!(status_of(&report, "terraform init state"), Status::Fail);
        f.vars.clear();
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "docker CLI"), Status::Skip);
        assert_eq!(status_of(&report, "aws CLI"), Status::Skip);
    }

    #[test]
    fn test_from_args_reads_both_flags() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(DoctorOptions::from_args(&args(&["x", "--doctor"])), FULL);
        assert_eq!(
            DoctorOptions::from_args(&args(&["x", "--doctor", "--runtime", "--gate"])),
            DoctorOptions {
                runtime_only: true,
                gate: true
            }
        );
    }

    /// The real probes: an empty folder has no app, no database and no logs,
    /// so the command line run fails and says so.
    #[test]
    fn test_run_cli_fails_on_an_empty_folder() {
        let root = std::env::temp_dir().join(format!("tv-doctor-cli-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let ctx = Ctx {
            repo_root: root.clone(),
            cfg: EndpointsConfig::default(),
        };
        let args = vec!["--doctor".to_string(), "--runtime".to_string()];
        assert_eq!(run_cli(&ctx, &args), 1);
        let report = run(&ctx, DoctorOptions::from_args(&args));
        assert_eq!(report.count(Status::Fail), report.reply()["fail_count"]);
        let _ignored = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_wave42_mcp_doctor_degraded_health_is_not_green_and_sql_gate_files() {
        // 1. Degraded /health (even with HTTP 200) MUST FAIL and NEVER report green.
        let mut f = Fixture::new("w42-degraded");
        f.health_body = r#"{"status":"degraded","degraded_reasons":["questdb_down"]}"#.to_string();
        let report = f.examine(RUNTIME);
        assert_eq!(status_of(&report, "app /health"), Status::Fail);
        assert_eq!(report.exit_code(), 1);
        let text = report.text();
        assert!(
            !text.contains("green"),
            "degraded must not say green: {text}"
        );
        let reply = report.reply();
        assert_eq!(reply["ok"], json!(false));
        assert_eq!(reply["fail_count"], json!(1));
        assert_eq!(reply["warn_count"], json!(report.count(Status::Warn)));
        assert_eq!(reply["skip_count"], json!(report.count(Status::Skip)));
        assert!(
            text.contains(&format!(
                "WARN: {}    SKIP: {}",
                report.count(Status::Warn),
                report.count(Status::Skip)
            )),
            "summary line must include WARN and SKIP counts: {text}"
        );

        // 2. /health status body permutations: "ok" and "healthy" pass; empty/malformed/other fail.
        for (body, want) in [
            (r#"{"status":"ok"}"#, true),
            (r#"{"status":"healthy"}"#, true),
            (r#"{"status":"degraded"}"#, false),
            (r#"{"status":"starting"}"#, false),
            (r#"{}"#, false),
            ("not-json", false),
            ("", false),
        ] {
            assert_eq!(app_health_body_is_ok(body), want, "body={body:?}");
        }
        f.health_body = r#"{"status":"ok"}"#.to_string();
        let ok_report = f.examine(RUNTIME);
        assert_eq!(status_of(&ok_report, "app /health"), Status::Pass);
        assert_eq!(ok_report.exit_code(), 0);

        // 3. Capped errors.summary.md read enforces SUMMARY_MAX_BYTES (2 MiB).
        let big_path = f.root.join("data/logs/machine/errors.summary.md");
        let oversize_len = usize::try_from(SUMMARY_MAX_BYTES).unwrap() + 16_384;
        std::fs::write(&big_path, vec![b'x'; oversize_len]).unwrap();
        let capped = read_summary_capped(&big_path).expect("capped read succeeds");
        assert_eq!(capped.len() as u64, SUMMARY_MAX_BYTES);

        // 4. sql_gate blocks QuestDB `files(...)`, `parquet_metadata`, and
        // double-quoted identifier quote-desync attacks while allowing
        // single-quoted keyword literals like `'resume'` and failing closed on unclosed quotes.
        for blocked in [
            "SELECT * FROM files('/')",
            "SELECT * FROM FILES ('/etc/passwd')",
            "SELECT * FROM files\t('/proc')",
            "WITH d AS (SELECT * FROM files('.')) SELECT * FROM d",
            "SELECT * FROM parquet_metadata('x')",
            r#"SELECT 1 AS "'", flush_query_cache(), 1 AS "'""#,
            r#"SELECT * FROM "files"('/')"#,
            r#"SELECT 1 AS "unclosed"#,
            "ALTER TABLE ticks RESUME WAL",
            "SELECT * FROM market_halt_events WHERE action = 'resume",
            "SELECT * FROM market_halt_events WHERE action = 'it''s unclosed",
            "SELECT resume FROM market_halt_events",
        ] {
            assert!(
                !crate::sql_gate::is_safe_sql(blocked),
                "must block: {blocked:?}"
            );
        }
        for allowed in [
            "SELECT * FROM market_halt_events WHERE action = 'resume'",
            r#"SELECT * FROM market_halt_events WHERE "action" = 'resume'"#,
            "SELECT * FROM market_halt_events WHERE action = 'RESUME' AND note = 'it''s resume'",
            "SELECT files_count FROM stats LIMIT 10",
            "SELECT 'files(''/etc'')' AS literal_text",
        ] {
            assert!(
                crate::sql_gate::is_safe_sql(allowed),
                "must allow: {allowed:?}"
            );
        }

        // 5. Shared OnceLock blocking http_client and local_http_client reuse their instances.
        let c1 = crate::tools::http_client().expect("first http_client succeeds");
        let c2 = crate::tools::http_client().expect("second http_client succeeds");
        assert!(
            std::ptr::eq(c1, c2),
            "http_client must reuse OnceLock client"
        );
        let l1 = crate::tools::local_http_client().expect("first local_http_client succeeds");
        let l2 = crate::tools::local_http_client().expect("second local_http_client succeeds");
        assert!(
            std::ptr::eq(l1, l2),
            "local_http_client must reuse OnceLock client"
        );

        // 6. MCP tools allowlist & IST schema wording.
        for ok_path in [
            "/chain",
            "/chain/NIFTY?expiry=20261229",
            "/flow",
            "/flow/NIFTY-29Dec2026-24000-CE",
            "/premarket",
            "/premarket?format=html",
        ] {
            assert!(
                crate::tools::api_path_is_allowed(ok_path),
                "must allow MCP path: {ok_path:?}"
            );
        }
        for bad_path in ["/chainz", "/flower", "/premarketz", "/premarket/sub"] {
            assert!(
                !crate::tools::api_path_is_allowed(bad_path),
                "must reject MCP path: {bad_path:?}"
            );
        }
        let tools_json = crate::tools::tools_list_json();
        let tail_desc = tools_json
            .as_array()
            .and_then(|arr| arr.iter().find(|t| t["name"] == "app_log_tail"))
            .and_then(|t| t["inputSchema"]["properties"]["date"]["description"].as_str())
            .expect("app_log_tail date description");
        assert!(
            tail_desc.contains("today IST") && !tail_desc.contains("today UTC"),
            "app_log_tail date description must say IST: {tail_desc:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wave43_doctor_read_summary_capped_rejects_symlinks_and_fifos_without_blocking() {
        let base = std::env::temp_dir().join(format!("tv-doctor-w43-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let target = base.join("real_summary.md");
        std::fs::write(&target, "Zero ERROR-level events\n").unwrap();
        assert_eq!(
            read_summary_capped(&target).unwrap(),
            "Zero ERROR-level events\n"
        );

        let link = base.join("errors.summary.md.link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            read_summary_capped(&link).is_err(),
            "symlink summary must be refused via O_NOFOLLOW"
        );

        let fifo = base.join("errors.summary.md.fifo");
        crate::test_fifo::create_fifo(&fifo).unwrap();
        assert!(
            read_summary_capped(&fifo).is_err(),
            "FIFO summary must fail immediately via O_NONBLOCK + fstat regular-file check"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave44_dir_has_is_bounded_and_matches_filenames() {
        assert_eq!(MAX_DOCTOR_DIR_ENTRIES, 4_096);
        let base =
            std::env::temp_dir().join(format!("tv-doctor-w44-dirhas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        assert!(!dir_has(&base, |n| n.starts_with("app.")));
        std::fs::write(base.join("app.2026-12-26.log"), b"ok\n").unwrap();
        assert!(dir_has(&base, |n| n.starts_with("app.") && n.ends_with(".log")));
        assert!(!dir_has(&base, |n| n.starts_with("other.")));
        assert!(!dir_has(&base.join("nonexistent"), |_| true));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave44_doctor_direct_probes_find_active_logs_past_dir_cap_and_reject_symlinks() {
        use chrono::TimeZone as _;

        let base =
            std::env::temp_dir().join(format!("tv-doctor-w44-direct-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let machine = base.join("machine");
        std::fs::create_dir_all(&machine).unwrap();

        // Populate more than MAX_DOCTOR_DIR_ENTRIES unrelated files so bounded
        // read_dir alone cannot be relied upon to reach active logs.
        for i in 0..(MAX_DOCTOR_DIR_ENTRIES + 256) {
            std::fs::write(machine.join(format!("noise-{i:05}.tmp")), b"").unwrap();
        }

        let now_utc = chrono::Utc
            .with_ymd_and_hms(2026, 12, 26, 15, 30, 0)
            .single()
            .unwrap();
        assert!(!app_has_run(&base, now_utc));
        assert!(!errors_jsonl_has_written(&base, now_utc));

        // 1) Hourly app log 47h ago inside flooded `machine/` is found in O(1).
        let hourly_app = machine.join("app.2026-12-24-16");
        std::fs::write(&hourly_app, b"ok\n").unwrap();
        assert!(app_has_run(&base, now_utc));
        std::fs::remove_file(&hourly_app).unwrap();

        // 2) Yesterday daily app log in top-level `logs/` is found in O(1).
        let daily_app = base.join("app.2026-12-25.log");
        std::fs::write(&daily_app, b"ok\n").unwrap();
        assert!(app_has_run(&base, now_utc));
        std::fs::remove_file(&daily_app).unwrap();

        // 3) Hourly errors.jsonl inside flooded `machine/` and bare errors.jsonl are found in O(1).
        let hourly_err = machine.join("errors.jsonl.2026-12-26-15");
        std::fs::write(&hourly_err, b"{}\n").unwrap();
        assert!(errors_jsonl_has_written(&base, now_utc));
        std::fs::remove_file(&hourly_err).unwrap();

        let bare_err = machine.join("errors.jsonl");
        std::fs::write(&bare_err, b"{}\n").unwrap();
        assert!(errors_jsonl_has_written(&base, now_utc));
        std::fs::remove_file(&bare_err).unwrap();

        // 4) Direct probe rejects symlinks and directories (is_regular_file == false).
        #[cfg(unix)]
        {
            let real_file = base.join("real.txt");
            std::fs::write(&real_file, b"ok\n").unwrap();
            let sym = base.join("sym.txt");
            std::os::unix::fs::symlink(&real_file, &sym).unwrap();
            assert!(is_regular_file(&real_file));
            assert!(!is_regular_file(&sym));
            assert!(!is_regular_file(&machine));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_questdb_select_one_body_is_ok_validates_dataset() {
        assert!(questdb_select_one_body_is_ok(
            r#"{"query":"SELECT 1","dataset":[[1]],"count":1}"#
        ));
        for bad in [
            "<html>502 Bad Gateway</html>",
            r#"{"error":"syntax error"}"#,
            r#"{"dataset":[]}"#,
            r#"{"dataset":[[0]]}"#,
            r#"{"dataset":[["1"]]}"#,
            "",
        ] {
            assert!(
                !questdb_select_one_body_is_ok(bad),
                "unexpectedly accepted `{bad}`"
            );
        }
    }

    #[test]
    fn test_read_health_body_capped_enforces_limit() {
        let exact = vec![b'x'; HEALTH_BODY_MAX_BYTES as usize];
        let body = read_health_body_capped(std::io::Cursor::new(exact), HEALTH_BODY_MAX_BYTES)
            .expect("exact-cap body must succeed");
        assert_eq!(body.len(), HEALTH_BODY_MAX_BYTES as usize);

        let over = vec![b'x'; HEALTH_BODY_MAX_BYTES as usize + 1];
        assert!(
            read_health_body_capped(std::io::Cursor::new(over), HEALTH_BODY_MAX_BYTES).is_none(),
            "body exceeding HEALTH_BODY_MAX_BYTES must fail closed"
        );
    }

    #[test]
    fn test_wave50_doctor_summary_checked_rejects_oversize_utf8_and_malformed() {
        let f = Fixture::new("w50-summary");
        let summary_path = f.root.join("data/logs/machine/errors.summary.md");

        // 1. Oversize (> SUMMARY_MAX_BYTES) fails closed in read_summary_checked & examine().
        let oversize = vec![b'a'; usize::try_from(SUMMARY_MAX_BYTES).unwrap() + 1];
        std::fs::write(&summary_path, &oversize).unwrap();
        let err = read_summary_checked(&summary_path).expect_err("oversize summary must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "errors.summary.md unreadable"),
            Status::Fail
        );
        assert_eq!(report.exit_code(), 1);

        // 2. Invalid UTF-8 fails closed in read_summary_checked & examine().
        std::fs::write(&summary_path, b"Zero ERROR-level events \xff\xfe\n").unwrap();
        let err = read_summary_checked(&summary_path).expect_err("invalid UTF-8 must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "errors.summary.md unreadable"),
            Status::Fail
        );
        assert_eq!(report.exit_code(), 1);

        // 3. Empty summary (0 signature rows, no zero-error marker) -> Status::Fail.
        std::fs::write(&summary_path, "").unwrap();
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "errors.summary.md malformed or empty"),
            Status::Fail
        );
        assert_eq!(report.exit_code(), 1);

        // 4. Malformed summary without table rows or zero-error marker -> Status::Fail.
        std::fs::write(&summary_path, "## Corrupted summary header only\n").unwrap();
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "errors.summary.md malformed or empty"),
            Status::Fail
        );
        assert_eq!(report.exit_code(), 1);

        // 5. Exact `SUMMARY_MAX_BYTES`-byte valid summary passes cleanly
        //    (kills `>` -> `>=` boundary mutant in `read_summary_checked`).
        let marker = "Zero ERROR-level events\n";
        let exact_cap = format!(
            "{marker}{}",
            " ".repeat(usize::try_from(SUMMARY_MAX_BYTES).unwrap() - marker.len())
        );
        assert_eq!(exact_cap.len() as u64, SUMMARY_MAX_BYTES);
        std::fs::write(&summary_path, &exact_cap).unwrap();
        let read_exact = read_summary_checked(&summary_path)
            .expect("exact SUMMARY_MAX_BYTES valid summary must succeed");
        assert_eq!(read_exact.len() as u64, SUMMARY_MAX_BYTES);
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "no ERROR events in lookback window"),
            Status::Pass
        );
        assert_eq!(report.exit_code(), 0);

        // 6. Valid zero-error marker still passes cleanly.
        std::fs::write(&summary_path, marker).unwrap();
        let report = f.examine(RUNTIME);
        assert_eq!(
            status_of(&report, "no ERROR events in lookback window"),
            Status::Pass
        );
        assert_eq!(report.exit_code(), 0);
    }
}
