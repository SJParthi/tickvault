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
use crate::tools::{http_client, run_with_timeout};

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

/// Runs a program in the repository folder and gives its exit code and output,
/// or `None` when it could not be started or ran past its budget in seconds.
type RunProgram<'a> = dyn Fn(&str, &[&str], u64) -> Option<(i64, String)> + 'a;

/// How the checks reach the outside world. Tests replace both.
struct Probes<'a> {
    run: &'a RunProgram<'a>,
    /// True when the address answered with a success status in time.
    answers: &'a dyn Fn(&str) -> bool,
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
            "\nPASS: {}    FAIL: {}    SKIP: {}\n",
            self.count(Status::Pass),
            self.count(Status::Fail),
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
            "rows": rows,
            "raw_stdout_tail": legacy_tail_chars(&self.text(), REPLY_TAIL_CHARS),
        })
    }
}

/// True when `dir` holds a file whose name passes `matches`.
fn dir_has(dir: &Path, matches: impl Fn(&str) -> bool) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_str().is_some_and(&matches))
    })
}

/// True when the app has written an app log here, so it has run.
fn app_has_run(logs: &Path) -> bool {
    let daily = |n: &str| n.starts_with("app.") && n.ends_with(".log");
    dir_has(logs, daily)
        || dir_has(&logs.join("machine"), |n| {
            daily(n) || n.starts_with("app.2")
        })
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
    .find(|p| p.is_file())
}

/// Written within [`SUMMARY_MAX_AGE_SECS`] of `now`. A stamp ahead of `now` counts
/// as fresh.
fn is_fresh(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path)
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
    let ran = app_has_run(logs);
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
        (probes.answers)(&format!(
            "{}/exec?query=SELECT%201",
            questdb.trim_end_matches('/')
        )),
    );
    // Judged only where the app has run: a dead app used to leave every other
    // section green.
    when(&mut r, ran, "endpoint", "app /health", &|| {
        (probes.answers)(&format!("{}/health", api.trim_end_matches('/')))
    });

    let summary = summary_path(logs);
    r.check("logs", "data/logs/ directory exists", logs.is_dir());
    when(
        &mut r,
        ran,
        "logs",
        "errors.jsonl appender wrote at least once",
        &|| {
            let is_error_log = |n: &str| n.starts_with("errors.jsonl");
            dir_has(&logs.join("machine"), is_error_log) || dir_has(logs, is_error_log)
        },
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
    match summary.map(std::fs::read_to_string) {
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
        Some(Ok(text)) => r.add(
            Status::Warn,
            "errors",
            format!(
                "{} active signature(s) — see data/logs/machine/errors.summary.md",
                signature_rows(&text)
            ),
        ),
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
    } else if terraform.join(".terraform.lock.hcl").is_file() {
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
    let answers = |url: &str| {
        http_client(HTTP_TIMEOUT_SECS)
            .and_then(|c| c.get(url).send().map_err(|e| e.without_url().to_string()))
            .is_ok_and(|resp| resp.status().is_success())
    };
    let probes = Probes {
        run: &run,
        answers: &answers,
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
            let answers = |url: &str| {
                self.calls.borrow_mut().push(format!("GET {url}"));
                self.healthy
            };
            let probes = Probes {
                run: &run,
                answers: &answers,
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
}
