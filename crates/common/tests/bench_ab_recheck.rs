//! End-to-end proof for the same-runner A/B re-measure of the benchmark gate
//! (`crates/common/src/bin/bench_ab_recheck.rs`, 2026-11-07).
//!
//! Each case runs the REAL `scripts/bench-gate.sh` and the REAL
//! `bench_ab_recheck` binary. Only the Criterion bench binaries are
//! stand-ins: one small std-only program compiled here with `rustc` and
//! copied to cargo's bench-binary names, which writes Criterion's `new/`,
//! `<baseline>/` and `change/` records for the ids it is asked to run. Its
//! mean comes from the environment, per folder (`deps` = the head build,
//! `tv_ab_bins` = the baseline build the previous run saved) and per target.
//!
//! The fixture is the failing nightly of 2026-11-07 (run 42315415324):
//! `pipeline/batch_100_mixed` +54.4% (CI lower bound +43.5%),
//! `pipeline/burst_100_ticker` +66.1% (+53.4%), `seal_path/take_submit`
//! +13.2% (+10.9%), every absolute budget inside its limit.
//!
//! Cases:
//! - same commit, the swing was the runner: re-measured flat, gate passes;
//! - same commit with a saved binary: still the head build on both sides
//!   (2026-11-14, two builds of one commit failed the gate);
//! - a real slowdown between two commits: still slower on the same runner,
//!   gate still fails, and only on the bench that really slowed;
//! - an absolute breach on a flagged bench survives the re-measure;
//! - nothing to compare against (no saved binary, another commit): refused;
//! - the workflow wires it that way.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const HEAD_SHA: &str = "4189e98a8c0ffee00000000000000000000000aa";
const OTHER_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const PIPELINE_BIN: &str = "pipeline-6d4df94fc326a801";
const SEAL_BIN: &str = "seal_path-339cdda5954cbbc8";

const FAKE_SRC: &str = r#"
use std::{env, fs, path::Path, process::exit};
fn field(text: &str, key: &str) -> Option<String> {
    let at = text.find(key)? + key.len();
    let rest = &text[at..];
    let end = rest.find(|c: char| c == ',' || c == '}' || c == '"').unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}
fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.join("new").join("benchmark.json").is_file() { out.push(p.clone()); }
                walk(&p, out);
            }
        }
    }
}
fn main() {
    // <bench binary> --bench --noplot <mode> <name> <filter>
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 5 || args[0] != "--bench" || args[1] != "--noplot" { exit(5); }
    if env::var("BENCH_TAIL_GATE_DEFER").as_deref() != Ok("1") { exit(11); }
    if env::var("BENCH_TAIL_GATE_SKIP").as_deref() != Ok("1") { exit(12); }
    let home = env::var("CRITERION_HOME").unwrap_or_else(|_| exit(4));
    let (mode, name, filter) = (&args[2], &args[3], &args[4]);
    let me = env::current_exe().unwrap();
    let file = me.file_name().unwrap().to_string_lossy().to_string();
    let target = file.rsplit_once('-').unwrap().0.to_string();
    let folder = me.parent().unwrap().file_name().unwrap().to_string_lossy().to_string();
    if let Some(secs) = env::var(format!("FAKE_SLEEP_SECS_{folder}_{target}")).ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
    let sched_key = format!("FAKE_SCHEDULE_FILE_{target}");
    let mean: f64 = if let Ok(sched_path) = env::var(&sched_key) {
        let text = fs::read_to_string(&sched_path).unwrap_or_else(|_| exit(13));
        let mut lines = text.lines();
        let v: f64 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or_else(|| exit(14));
        let rest: Vec<&str> = lines.collect();
        fs::write(&sched_path, rest.join("\n")).unwrap();
        v
    } else {
        env::var(format!("FAKE_MEAN_NS_{folder}_{target}")).ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| exit(7))
    };
    let inner = filter.strip_prefix("^(?:").and_then(|f| f.strip_suffix(")$")).unwrap_or_else(|| exit(6));
    let ids: Vec<String> = inner.split('|').map(|s| s.replace('\\', "")).collect();
    let mut dirs = Vec::new();
    walk(Path::new(&home), &mut dirs);
    for d in dirs {
        let bj = fs::read_to_string(d.join("new").join("benchmark.json")).unwrap();
        let id = field(&bj, "\"full_id\":\"").unwrap();
        if !ids.contains(&id) { continue; }
        let est = format!("{{\"mean\":{{\"point_estimate\":{mean},\"confidence_interval\":{{\"lower_bound\":{},\"upper_bound\":{}}}}},\"median\":{{\"point_estimate\":{mean}}}}}", mean * 0.99, mean * 1.01);
        fs::write(d.join("new").join("estimates.json"), &est).unwrap();
        let named = d.join(name);
        if mode == "--save-baseline" {
            fs::create_dir_all(&named).unwrap();
            fs::write(named.join("estimates.json"), &est).unwrap();
        } else if mode == "--baseline" {
            let base = fs::read_to_string(named.join("estimates.json")).unwrap_or_else(|_| exit(8));
            let b: f64 = field(&base, "\"point_estimate\":").unwrap().parse().unwrap();
            let p = mean / b - 1.0;
            fs::create_dir_all(d.join("change")).unwrap();
            fs::write(d.join("change").join("estimates.json"), format!("{{\"mean\":{{\"point_estimate\":{p},\"confidence_interval\":{{\"lower_bound\":{},\"upper_bound\":{}}}}}}}", p - 0.01, p + 0.01)).unwrap();
        } else { exit(9); }
    }
}
"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A fresh temp directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "tv-bench-ab-test-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("temp dir"); // APPROVED: test
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The stand-in bench program, compiled once per test process into cargo's
/// test scratch folder (inside the target dir, so `cargo clean` removes it).
fn fake_bench() -> &'static Path {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("bench-ab-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fake dir"); // APPROVED: test
        let src = dir.join("fake.rs");
        std::fs::write(&src, FAKE_SRC).expect("write fake source"); // APPROVED: test
        let exe = dir.join("fake");
        let status = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
            .args(["--edition", "2021", "-o"])
            .arg(&exe)
            .arg(&src)
            .status()
            .expect("rustc runs"); // APPROVED: test
        assert!(status.success(), "the fake bench program must compile");
        exe
    })
}

fn place_fake(at: &Path) {
    std::fs::create_dir_all(at.parent().expect("parent")).expect("dir"); // APPROVED: test
    std::fs::copy(fake_bench(), at).expect("copy fake"); // APPROVED: test
}

/// (Criterion id, new median ns, change point, change lower bound)
const FLAGGED: &[(&str, f64, f64, f64)] = &[
    ("pipeline/batch_100_mixed", 1200.0, 0.544, 0.435),
    ("pipeline/burst_100_ticker", 960.0, 0.661, 0.534),
    ("seal_path/take_submit", 400.0, 0.132, 0.109),
];

/// Benches that did not move.
const FLAT: &[(&str, f64)] = &[
    ("registry/get_hit", 14.0),
    ("oms/state_transition", 38.0),
    ("calendar/is_trading_day", 9.0),
    ("dispatch_frame/ticker", 16.0),
    ("token_handle_load", 6.0),
];

fn write_bench(criterion: &Path, id: &str, median: f64, point: f64, lower: f64) {
    let dir = criterion.join(id);
    std::fs::create_dir_all(dir.join("new")).expect("new"); // APPROVED: test
    std::fs::create_dir_all(dir.join("change")).expect("change"); // APPROVED: test
    std::fs::write(
        dir.join("new/estimates.json"),
        format!("{{\"median\":{{\"point_estimate\":{median}}}}}"),
    )
    .expect("write"); // APPROVED: test
    std::fs::write(
        dir.join("new/benchmark.json"),
        format!("{{\"full_id\":\"{id}\",\"title\":\"{id}\"}}"),
    )
    .expect("write"); // APPROVED: test
    std::fs::write(
        dir.join("change/estimates.json"),
        format!(
            "{{\"mean\":{{\"point_estimate\":{point},\"confidence_interval\":{{\"lower_bound\":{lower},\"upper_bound\":{point}}}}}}}"
        ),
    )
    .expect("write"); // APPROVED: test
}

/// The workspace the tool runs in: fixture Criterion dir, logs, head bench
/// binaries and (optionally) the baseline run's saved binaries.
struct Fixture {
    ws: TempDir,
}

impl Fixture {
    fn criterion(&self) -> PathBuf {
        self.ws.0.join("target/criterion")
    }

    fn new(seal_median: f64, saved_baseline_bins: bool) -> Self {
        let ws = TempDir::new("ws");
        let criterion = ws.0.join("target/criterion");
        for (id, median, point, lower) in FLAGGED {
            let median = if id.starts_with("seal_path") {
                seal_median
            } else {
                *median
            };
            write_bench(&criterion, id, median, *point, *lower);
        }
        for (id, median) in FLAT {
            write_bench(&criterion, id, *median, 0.004, -0.012);
        }
        for bin in [PIPELINE_BIN, SEAL_BIN] {
            place_fake(&ws.0.join("target/release/deps").join(bin));
            if saved_baseline_bins {
                place_fake(&criterion.join("tv_ab_bins").join(bin));
            }
        }
        let log = format!(
            "\u{1b}[1m\u{1b}[92m     Running\u{1b}[0m benches/pipeline.rs (target/release/deps/{PIPELINE_BIN})\n\
             Benchmarking pipeline/batch_100_mixed\nBenchmarking pipeline/batch_100_mixed: Warming up for 3.0000 s\n\
             Benchmarking pipeline/burst_100_ticker: Analyzing\n\
             \u{1b}[1m\u{1b}[92m     Running\u{1b}[0m benches/seal_path.rs (target/release/deps/{SEAL_BIN})\n\
             Benchmarking seal_path/take_submit: Warming up for 3.0000 s\n"
        );
        std::fs::write(ws.0.join("bench-output.log"), log).expect("write"); // APPROVED: test
        Fixture { ws }
    }

    /// The real gate on the fixture: (exit code, output).
    fn gate(&self) -> (i32, String) {
        let out = Command::new("bash")
            .arg("scripts/bench-gate.sh")
            .arg(self.criterion())
            .current_dir(repo_root())
            .env("BENCH_BUDGET_MULTIPLIER", "2.5")
            .output()
            .expect("bench-gate.sh runs"); // APPROVED: test
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code().unwrap_or(-1), text)
    }

    /// First gate run, as the workflow does it, into gate-output.log.
    fn first_gate(&self) -> (i32, String) {
        let (rc, text) = self.gate();
        std::fs::write(self.ws.0.join("gate-output.log"), &text).expect("write"); // APPROVED: test
        (rc, text)
    }

    /// The tool, with the restored cache key's commit and per-build means
    /// (`deps_<target>` = head, `tv_ab_bins_<target>` = saved baseline).
    fn recheck(&self, key_sha: &str, means: &[(&str, f64)]) -> (i32, String) {
        self.recheck_with(key_sha, means, &[])
    }

    /// As `recheck`, plus extra environment variables.
    fn recheck_with(
        &self,
        key_sha: &str,
        means: &[(&str, f64)],
        extra_env: &[(&str, &str)],
    ) -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bench_ab_recheck"));
        cmd.envs(extra_env.iter().copied());
        cmd.current_dir(&self.ws.0)
            .args(["target/criterion", "bench-output.log", "gate-output.log"])
            .env(
                "BENCH_AB_BASELINE_KEY",
                format!("criterion-baseline-5cc632cfbd58-42311492058-{key_sha}"),
            )
            .env("GITHUB_SHA", HEAD_SHA);
        for (build, mean) in means {
            cmd.env(format!("FAKE_MEAN_NS_{build}"), mean.to_string());
        }
        let out = cmd.output().expect("bench_ab_recheck runs"); // APPROVED: test
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.criterion().join(rel)).expect("read") // APPROVED: test
    }
}

#[test]
fn the_2026_11_07_fixture_fails_the_gate_before_any_re_measure() {
    let fx = Fixture::new(400.0, false);
    let (rc, out) = fx.first_gate();
    assert_eq!(rc, 2, "{out}");
    assert!(
        out.contains("FAIL: pipeline_batch_100_mixed: +54.4% regression"),
        "{out}"
    );
    assert!(
        !out.contains("HARDWARE DRIFT"),
        "three of eight is not drift: {out}"
    );
}

#[test]
fn same_commit_runner_swing_passes_after_a_same_runner_re_measure() {
    let fx = Fixture::new(400.0, false);
    assert_eq!(fx.first_gate().0, 2);
    // Same commit: Wave-32 B-01(a) short-circuits relative regression without
    // spawning any bench binary (passing empty `means` would exit 7 if any
    // child binary were spawned), while keeping `new/estimates.json` intact.
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("3 flagged benchmark(s) evaluated"), "{out}");
    assert!(out.contains("SAME-COMMIT:"), "{out}");
    assert!(out.contains("relative regression short-circuited"), "{out}");
    let (rc, gate) = fx.gate();
    assert_eq!(rc, 0, "the runner swing must not fail the gate: {gate}");
    assert!(gate.contains("All benchmarks within budget."), "{gate}");
    // The original measurement is back and the A/B leaves nothing behind.
    assert_eq!(
        fx.read("pipeline/batch_100_mixed/new/estimates.json"),
        "{\"median\":{\"point_estimate\":1200}}"
    );
    for id in ["pipeline/batch_100_mixed", "seal_path/take_submit"] {
        assert!(!fx.criterion().join(id).join("tv_ab").exists());
        assert!(!fx.criterion().join(id).join("tv_ab_orig_new").exists());
    }
}

#[test]
fn same_commit_with_a_saved_binary_still_runs_the_head_build_on_both_sides() {
    // Regression 2026-11-14: nightly run 43536429172 against baseline run
    // 43476616865, both on commit e9b812d. Even when a saved binary exists for
    // the SAME commit, Wave-32 B-01(a) never pits two builds of one commit
    // against each other and short-circuits relative regression cleanly.
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("BASELINE: the head commit"), "{out}");
    assert!(out.contains("SAME-COMMIT:"), "{out}");
    assert!(!out.contains("the baseline run's saved binary"), "{out}");
    let (rc, gate) = fx.gate();
    assert_eq!(
        rc, 0,
        "two builds of one commit must not fail the gate: {gate}"
    );
}

#[test]
fn a_runner_swing_between_commits_passes_against_the_saved_baseline_binary() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    // Another commit, but the code is as fast as before on this runner.
    let (rc, out) = fx.recheck(
        OTHER_SHA,
        &[
            ("tv_ab_bins_pipeline", 1200.0),
            ("deps_pipeline", 1201.0),
            ("tv_ab_bins_seal_path", 400.0),
            ("deps_seal_path", 401.0),
        ],
    );
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("the baseline run's saved binary"), "{out}");
    assert_eq!(fx.gate().0, 0);
}

#[test]
fn a_real_slowdown_between_commits_still_fails_on_the_same_runner() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    // Same runner: the pipeline code really is 50% slower in BOTH A->B and
    // B->A orders (ABBA CONFIRMED); seal_path is not.
    let (rc, out) = fx.recheck(
        OTHER_SHA,
        &[
            ("tv_ab_bins_pipeline", 800.0),
            ("deps_pipeline", 1200.0),
            ("tv_ab_bins_seal_path", 400.0),
            ("deps_seal_path", 400.0),
        ],
    );
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("ABBA CONFIRMED:"), "{out}");
    let (rc, gate) = fx.gate();
    assert_eq!(rc, 2, "a real regression must still fail: {gate}");
    assert!(
        gate.contains("FAIL: pipeline_batch_100_mixed: +50.0% regression"),
        "{gate}"
    );
    assert!(
        gate.contains("FAIL: pipeline_burst_100_ticker: +50.0% regression"),
        "{gate}"
    );
    assert!(!gate.contains("FAIL: seal_path_take_submit"), "{gate}");
}

#[test]
fn abba_clears_single_direction_flake_between_commits_and_passes_second_gate() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    // Pipeline suffers a single-direction VM-steal burst during A->B
    // (baseline=1000, head=1400 -> +40%), then runs flat during reversed B->A
    // (head=1000, baseline=1000 -> 0%). ABBA clears the flake and the second
    // gate passes.
    let sched_path = fx.ws.0.join("pipeline_abba_schedule.txt");
    std::fs::write(&sched_path, "1000\n1400\n1000\n1000\n").expect("write schedule"); // APPROVED: test
    let sched_str = sched_path.to_string_lossy().to_string();
    let (rc, out) = fx.recheck_with(
        OTHER_SHA,
        &[("tv_ab_bins_seal_path", 400.0), ("deps_seal_path", 400.0)],
        &[("FAKE_SCHEDULE_FILE_pipeline", sched_str.as_str())],
    );
    assert_eq!(rc, 0, "{out}");
    assert!(out.contains("ABBA CLEARED:"), "{out}");
    let (rc, gate) = fx.gate();
    assert_eq!(rc, 0, "single-direction ABBA flake must clear: {gate}");
}

#[test]
fn abba_reversed_pass_failure_restores_ab_estimate_and_fails_closed() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    // Provide only 2 schedule entries so A->B succeeds with +40% regression,
    // then the reversed B->A pass fails on empty schedule; recheck must
    // restore the A->B change/estimates.json and return exit 1 (fail-closed).
    let sched_path = fx.ws.0.join("pipeline_abba_short.txt");
    std::fs::write(&sched_path, "1000\n1400\n").expect("write schedule"); // APPROVED: test
    let sched_str = sched_path.to_string_lossy().to_string();
    let (rc, out) = fx.recheck_with(
        OTHER_SHA,
        &[("tv_ab_bins_seal_path", 400.0), ("deps_seal_path", 400.0)],
        &[("FAKE_SCHEDULE_FILE_pipeline", sched_str.as_str())],
    );
    assert_eq!(rc, 1, "reversed pass crash must fail closed: {out}");
    let restored = fx.read("pipeline/batch_100_mixed/change/estimates.json");
    assert!(
        restored.contains("0.4"),
        "A->B +40% estimate must be restored after B->A failure: {restored}"
    );
    assert_eq!(
        fx.gate().0,
        2,
        "second gate run must still see the +40% regression"
    );
}

#[test]
fn an_absolute_breach_on_a_flagged_bench_survives_the_re_measure() {
    // seal_path at 3,000 ns is over its 1,000 ns x 2.5 budget.
    let fx = Fixture::new(3000.0, false);
    let (rc, out) = fx.first_gate();
    assert_eq!(rc, 2, "{out}");
    // Same-commit short-circuit clears only relative regression...
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 0, "{out}");
    // ...but the gate still judges the first measurement against the budget.
    let (rc, gate) = fx.gate();
    assert_eq!(rc, 1, "{gate}");
    assert!(
        gate.contains("FAIL: seal_path_take_submit: 3000ns"),
        "{gate}"
    );
}

#[test]
fn no_saved_binary_and_another_commit_is_not_re_measured() {
    let fx = Fixture::new(400.0, false);
    assert_eq!(fx.first_gate().0, 2);
    let before = fx.read("pipeline/batch_100_mixed/change/estimates.json");
    let (rc, out) = fx.recheck(
        OTHER_SHA,
        &[("deps_pipeline", 1200.0), ("deps_seal_path", 400.0)],
    );
    assert_eq!(rc, 1, "{out}");
    assert!(
        out.contains("no saved baseline binary for pipeline"),
        "{out}"
    );
    assert_eq!(
        before,
        fx.read("pipeline/batch_100_mixed/change/estimates.json"),
        "nothing may change when the tool refuses"
    );
    assert_eq!(fx.gate().0, 2);
    // A cache key from before 2026-11-07 carries no commit at all.
    let (rc, _) = fx.recheck("", &[]);
    assert_eq!(rc, 1);
}

#[test]
fn a_failing_bench_binary_keeps_the_verdict_and_restores_new() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    // Cross-commit with no mean for seal_path: the stand-in exits non-zero, as a crashed bench would.
    let (rc, out) = fx.recheck(
        OTHER_SHA,
        &[("tv_ab_bins_pipeline", 1200.0), ("deps_pipeline", 1200.0)],
    );
    assert_eq!(rc, 1, "{out}");
    assert_eq!(
        fx.read("seal_path/take_submit/new/estimates.json"),
        "{\"median\":{\"point_estimate\":400}}"
    );
    assert!(
        !fx.criterion()
            .join("seal_path/take_submit/tv_ab_orig_new")
            .exists()
    );
}

#[test]
fn a_binary_outside_the_two_folders_is_never_started() {
    let fx = Fixture::new(400.0, false);
    assert_eq!(fx.first_gate().0, 2);
    // The bench log names a binary somewhere else: refused, never run.
    let log = fx.ws.0.join("bench-output.log");
    let text = std::fs::read_to_string(&log)
        .expect("read") // APPROVED: test
        .replace("target/release/deps/", "elsewhere/");
    std::fs::write(&log, text).expect("write"); // APPROVED: test
    // Both binaries really exist there and would run cleanly, so only the
    // folder check stands between them and a successful re-measure.
    place_fake(&fx.ws.0.join("elsewhere").join(PIPELINE_BIN));
    place_fake(&fx.ws.0.join("elsewhere").join(SEAL_BIN));
    let (rc, out) = fx.recheck(
        HEAD_SHA,
        &[
            ("elsewhere_pipeline", 1200.0),
            ("elsewhere_seal_path", 400.0),
        ],
    );
    assert_eq!(rc, 1, "{out}");
    assert!(
        out.contains("not in release/deps or the saved-binaries folder"),
        "{out}"
    );
}

#[test]
fn a_hung_bench_binary_is_killed_at_its_deadline_and_the_red_stands() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    let before = fx.read("pipeline/batch_100_mixed/new/estimates.json");
    let started = std::time::Instant::now();
    // Cross-commit: the head pipeline binary hangs for 60 s; the per-run deadline is 1 s.
    let (rc, out) = fx.recheck_with(
        OTHER_SHA,
        &[
            ("tv_ab_bins_pipeline", 1200.0),
            ("deps_pipeline", 1200.0),
            ("tv_ab_bins_seal_path", 400.0),
            ("deps_seal_path", 400.0),
        ],
        &[
            ("FAKE_SLEEP_SECS_deps_pipeline", "60"),
            ("BENCH_AB_RUN_TIMEOUT_SECS", "1"),
        ],
    );
    assert_eq!(rc, 1, "a timeout must never let the gate run again: {out}");
    assert!(out.contains("killed after its deadline"), "{out}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the hung binary was waited for, not killed"
    );
    assert_eq!(
        before,
        fx.read("pipeline/batch_100_mixed/new/estimates.json"),
        "the original measurement is back after a timeout"
    );
}

#[test]
fn the_overall_deadline_stops_the_re_measure() {
    let fx = Fixture::new(400.0, true);
    assert_eq!(fx.first_gate().0, 2);
    let (rc, out) = fx.recheck_with(
        OTHER_SHA,
        &[
            ("tv_ab_bins_pipeline", 1200.0),
            ("deps_pipeline", 1200.0),
            ("tv_ab_bins_seal_path", 400.0),
            ("deps_seal_path", 400.0),
        ],
        &[("BENCH_AB_TOTAL_TIMEOUT_SECS", "0")],
    );
    assert_eq!(rc, 1, "{out}");
    assert!(out.contains("overall A/B deadline passed"), "{out}");
}

#[test]
fn too_many_flagged_benches_are_not_re_measured() {
    let fx = Fixture::new(400.0, false);
    let lines: String = (0..17)
        .map(|i| format!("  FAIL: b{i}: +9.0% regression (CI lower bound +8.0% > 5.0%)\n"))
        .collect();
    std::fs::write(fx.ws.0.join("gate-output.log"), lines).expect("write"); // APPROVED: test
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 1, "{out}");
    assert!(out.contains("17 benchmarks flagged"), "{out}");
}

#[test]
fn missing_inputs_refuse() {
    let fx = Fixture::new(400.0, false);
    // No gate-output.log yet.
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 1, "{out}");
    // A gate output with no regression line.
    std::fs::write(fx.ws.0.join("gate-output.log"), "  PASS: a: 1ns\n").expect("write"); // APPROVED: test
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 1, "{out}");
    assert!(out.contains("no confident regression"), "{out}");
    // A flagged key with no Criterion directory.
    std::fs::write(
        fx.ws.0.join("gate-output.log"),
        "  FAIL: nowhere: +9.0% regression (CI lower bound +8.0% > 5.0%)\n",
    )
    .expect("write"); // APPROVED: test
    let (rc, out) = fx.recheck(HEAD_SHA, &[]);
    assert_eq!(rc, 1, "{out}");
    assert!(out.contains("nowhere: no Criterion directory"), "{out}");
    // Bad usage.
    let out = Command::new(env!("CARGO_BIN_EXE_bench_ab_recheck"))
        .output()
        .expect("runs"); // APPROVED: test
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn the_workflow_runs_the_re_measure_only_on_a_regression_and_regates() {
    let wf = std::fs::read_to_string(repo_root().join(".github/workflows/bench.yml"))
        .expect("bench.yml"); // APPROVED: test
    let key = "key: criterion-baseline-${{ steps.hw.outputs.fingerprint }}-${{ github.run_id }}-${{ github.sha }}";
    assert_eq!(
        wf.matches(key).count(),
        2,
        "the restore and the save key must both end in the commit"
    );
    assert!(wf.contains("id: restore"), "the restore step needs an id");
    // Criterion compares against base/. Restoring new/ or change/ would let
    // a missing measurement from this run be supplied by an earlier run.
    let cache_inputs =
        "path: |\n            target/criterion/**/base\n            target/criterion/tv_ab_bins";
    assert_eq!(wf.matches(cache_inputs).count(), 2);
    assert!(wf.contains("BENCH_AB_BASELINE_KEY: ${{ steps.restore.outputs.cache-matched-key }}"));
    let at = wf.find("- name: Run bench-gate").expect("gate step"); // APPROVED: test
    let gate = &wf[at..];
    let gate = &gate[..gate.find("\n      - name:").unwrap_or(gate.len())];
    let find = |needle: &str| {
        gate.find(needle)
            .unwrap_or_else(|| panic!("gate step lost: {needle}"))
    };
    assert!(gate.contains("BENCH_RECORD_VERDICT: '1'"));
    assert!(gate.contains("BENCH_REQUIRE_ALL_BUDGETS: '1'"));
    let first = find("bash scripts/bench-gate.sh | tee gate-output.log && rc=0 || rc=$?");
    let tool = find(
        "if [ \"$rc\" = 2 ] && grep -Fxq 'measured_rc=2' \"$GITHUB_OUTPUT\" && cargo run -q --profile bench -p tickvault-common --bin bench_ab_recheck",
    );
    let regate =
        find("then rc=0; bash scripts/bench-gate.sh | tee -a gate-output.log || rc=$?; fi");
    // The head binaries are kept for the NEXT run only after this run's A/B
    // has used the restored ones.
    let keep = find("grep -o 'target/release/deps/[^)]*' bench-output.log");
    // gate_rc is written right after the first gate run, so a step killed
    // during the A/B still carries that verdict, and again at the end.
    let rc_line = "echo \"gate_rc=$rc\" >> \"$GITHUB_OUTPUT\"";
    let early = find(rc_line);
    let late = gate.rfind(rc_line).expect("final gate_rc"); // APPROVED: test
    assert!(
        first < early && early < tool,
        "gate_rc must be written before the A/B"
    );
    assert!(tool < regate && regate < keep && keep < late);
    // The saved binaries ride in the Criterion dir, which the save step saves.
    assert!(gate.contains("target/criterion/tv_ab_bins"));
}

#[test]
fn the_step_summary_says_when_no_baseline_was_restored() {
    // Runs the gate step's REAL summary line under bash, with and without a
    // restored cache key: a missed restore means the gate judged absolute
    // budgets only, and the summary must say so.
    let wf = std::fs::read_to_string(repo_root().join(".github/workflows/bench.yml"))
        .expect("bench.yml"); // APPROVED: test
    let line = wf
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("printf '## Bench Gate Results"))
        .expect("summary line"); // APPROVED: test
    let tmp = TempDir::new("summary");
    std::fs::write(
        tmp.0.join("gate-output.log"),
        "  All benchmarks within budget.\n",
    )
    .expect("write"); // APPROVED: test
    let summary = |key: Option<&str>| -> String {
        let out_file = tmp.0.join("summary.md");
        let _ = std::fs::remove_file(&out_file);
        let mut cmd = Command::new("bash");
        cmd.args(["-c", line])
            .current_dir(&tmp.0)
            .env("GITHUB_STEP_SUMMARY", &out_file)
            .env_remove("BENCH_AB_BASELINE_KEY");
        if let Some(k) = key {
            cmd.env("BENCH_AB_BASELINE_KEY", k);
        }
        let st = cmd.status().expect("bash runs"); // APPROVED: test
        assert!(st.success());
        std::fs::read_to_string(&out_file).expect("summary written") // APPROVED: test
    };
    for missed in [None, Some("")] {
        let s = summary(missed);
        assert!(s.contains("NONE (cache restore missed)"), "{s}");
        assert!(s.contains("NO 5% regression check"), "{s}");
        assert!(s.contains("All benchmarks within budget."), "{s}");
    }
    let key = format!("criterion-baseline-5cc632cfbd58-42311492058-{HEAD_SHA}");
    let s = summary(Some(&key));
    assert!(s.contains(&format!("Baseline restored: {key}")), "{s}");
    assert!(!s.contains("NONE"), "{s}");
}

#[test]
fn a_full_workspace_gate_requires_current_measurements_for_every_budget_family() {
    let temp = TempDir::new("budget-families");
    let criterion = temp.0.join("criterion");
    let quality = temp.0.join("quality");
    std::fs::create_dir_all(&quality).expect("quality dir"); // APPROVED: test
    std::fs::write(
        quality.join("benchmark-budgets.toml"),
        "[budgets]\nregistry_get = 50\ntoken_handle = 50\n",
    )
    .expect("test budgets"); // APPROVED: test
    let check = |full: bool| {
        Command::new("bash")
            .current_dir(&temp.0)
            .arg(repo_root().join("scripts/bench-gate.sh"))
            .arg(&criterion)
            .env("BENCH_REQUIRE_ALL_BUDGETS", if full { "1" } else { "0" })
            .output()
            .expect("benchmark gate") // APPROVED: test
    };
    write_bench(&criterion, "registry/get_hit", 1.0, -0.2, -0.3);
    write_bench(&criterion, "token_handle/load", 1.0, 0.0, 0.0);
    assert!(
        check(true).status.success(),
        "a signed improvement is valid"
    );
    let token = criterion.join("token_handle/load");
    let change = token.join("change/estimates.json");
    for improvement in [-0.5, -1.0] {
        write_bench(
            &criterion,
            "token_handle/load",
            1.0,
            improvement,
            improvement,
        );
        assert!(check(true).status.success(), "valid change {improvement}");
    }
    for invalid in [
        "{}",
        r#"{"mean":{"point_estimate":0}}"#,
        r#"{"mean":{"point_estimate":0,"confidence_interval":{"lower_bound":0.2,"upper_bound":0.1}}}"#,
        r#"{"mean":{"point_estimate":-2,"confidence_interval":{"lower_bound":-1,"upper_bound":0}}}"#,
        r#"{"mean":{"point_estimate":0,"confidence_interval":{"lower_bound":-2,"upper_bound":0}}}"#,
        r#"{"mean":{"point_estimate":-2,"confidence_interval":{"lower_bound":-2,"upper_bound":-2}}}"#,
    ] {
        std::fs::write(&change, invalid).expect("bad comparison"); // APPROVED: test
        assert!(!check(true).status.success(), "{invalid}");
    }
    std::fs::remove_file(change).expect("cold result"); // APPROVED: test
    assert!(check(true).status.success(), "a new bench has no baseline");
    std::fs::rename(token.join("new"), token.join("base")).expect("restored baseline"); // APPROVED: test
    let full = check(true);
    assert_eq!(full.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&full.stdout).contains("configured budget: token_handle"));
    assert!(check(false).status.success());
}

#[test]
fn restored_and_remeasured_benchmarks_must_produce_comparisons() {
    let temp = TempDir::new("restored-comparisons");
    let criterion = temp.0.join("criterion");
    let manifest = temp.0.join("restored");
    let outputs = temp.0.join("outputs");
    let quality = temp.0.join("quality");
    std::fs::create_dir_all(&quality).expect("quality dir"); // APPROVED: test
    std::fs::write(
        quality.join("benchmark-budgets.toml"),
        "[budgets]\nregistry_get = 50\n",
    )
    .expect("test budgets"); // APPROVED: test
    let run = |cache_key: &str, expected_rc, measured| {
        let output = Command::new("bash")
            .current_dir(&temp.0)
            .arg(repo_root().join("scripts/bench-gate.sh"))
            .arg(&criterion)
            .env("BENCH_REQUIRE_ALL_BUDGETS", "1")
            .env("BENCH_RECORD_VERDICT", "1")
            .env("GITHUB_OUTPUT", &outputs)
            .env("BENCH_BASELINE_MANIFEST", &manifest)
            .env("BENCH_AB_BASELINE_KEY", cache_key)
            .output()
            .expect("gate"); // APPROVED: test
        assert_eq!(output.status.code(), Some(expected_rc), "{output:?}");
        let marks = std::fs::read_to_string(&outputs).expect("gate outputs"); // APPROVED: test
        assert_eq!(marks.lines().last(), Some(measured), "{output:?}");
    };
    let id = "registry/get_hit";
    write_bench(&criterion, id, 2.0, 0.0, 0.0);
    std::fs::remove_file(criterion.join(id).join("change/estimates.json")).expect("cold bench"); // APPROVED: test
    run("", 0, "measured_rc=0");
    run("warm", 3, "measured_rc=unmeasured");
    std::fs::write(&manifest, "").expect("empty manifest"); // APPROVED: test
    run("warm", 3, "measured_rc=unmeasured");
    std::fs::write(&manifest, "retired/bench/base\n").expect("retired bench"); // APPROVED: test
    run("warm", 0, "measured_rc=0");
    std::fs::write(&manifest, format!("{id}/base\nretired/bench/base\n")).expect("warm manifest"); // APPROVED: test
    run("warm", 3, "measured_rc=unmeasured");
    write_bench(&criterion, id, 2.0, 0.0, 0.0);
    run("warm", 0, "measured_rc=0");
}

#[test]
fn only_completed_measurements_report_a_cacheable_verdict() {
    let temp = TempDir::new("cache-verdict");
    let criterion = temp.0.join("criterion");
    let outputs = temp.0.join("github-output");
    let check = |verdict| {
        let run = Command::new("bash")
            .arg("scripts/bench-gate.sh")
            .arg(&criterion)
            .current_dir(repo_root())
            .env("BENCH_RECORD_VERDICT", "1")
            .env("BENCH_BUDGET_MULTIPLIER", "1")
            .env("GITHUB_OUTPUT", &outputs)
            .output()
            .expect("bench-gate.sh runs"); // APPROVED: test
        let history = std::fs::read_to_string(&outputs).expect("read step outputs"); // APPROVED: test
        assert_eq!(history.lines().last(), Some(verdict), "{run:?}");
        run.status.code().expect("gate exited normally") // APPROVED: test
    };
    assert_eq!(check("measured_rc=unmeasured"), 3);
    let id = "registry/get_hit";
    // Zero elapsed time and a signed improvement have valid finite estimates.
    // Estimates carry no throughput metadata for this per-call benchmark.
    write_bench(&criterion, id, 0.0, -0.15, -0.21);
    assert_eq!(check("measured_rc=0"), 0);
    write_bench(&criterion, id, 100_000.0, 0.0, 0.0);
    assert_eq!(check("measured_rc=1"), 1);
    write_bench(&criterion, id, 100_000.0, 1.0, 0.9);
    assert_eq!(check("measured_rc=2"), 2);
    // A parsing failure can return the same status as an absolute breach.
    // The last output must invalidate the previous measured verdict.
    std::fs::write(criterion.join(id).join("new/estimates.json"), "{}").expect("write"); // APPROVED: test
    assert_eq!(check("measured_rc=unmeasured"), 1);
    let new_estimate = criterion.join(id).join("new/estimates.json");
    for bad in ["-1", "-1e9999", "1e9999", "NaN", "null", r#""2""#] {
        let json = format!(r#"{{"median":{{"point_estimate":{bad}}}}}"#);
        std::fs::write(&new_estimate, json).expect("write"); // APPROVED: test
        assert_ne!(check("measured_rc=unmeasured"), 0, "{bad}");
    }
    write_bench(&criterion, id, 2.0, 0.0, 0.0);
    let change_estimate = criterion.join(id).join("change/estimates.json");
    for bad in [
        r#"{"mean":{"point_estimate":1e9999}}"#,
        r#"{"mean":{"point_estimate":0,"confidence_interval":{"lower_bound":-1e9999}}}"#,
        "{} {}",
        "",
    ] {
        std::fs::write(&change_estimate, bad).expect("write"); // APPROVED: test
        assert_ne!(check("measured_rc=unmeasured"), 0, "{bad}");
    }
    // Invalid JSON reaches jq's parser, which exits with its parse-error code.
    std::fs::write(criterion.join(id).join("new/estimates.json"), "{").expect("write"); // APPROVED: test
    assert_ne!(check("measured_rc=unmeasured"), 0);
}

#[test]
fn the_baseline_is_saved_only_with_a_verdict_from_a_gate_step_that_finished() {
    let wf = std::fs::read_to_string(repo_root().join(".github/workflows/bench.yml"))
        .expect("bench.yml"); // APPROVED: test
    let at = wf
        .find("- name: Save Criterion baseline")
        .expect("save step"); // APPROVED: test
    let save = &wf[at..];
    let save = &save[..save.find("uses:").expect("save uses")]; // APPROVED: test
    for needed in [
        "steps.bench.outcome == 'success'",
        "steps.gate.outcome != 'cancelled'",
        "steps.gate.outputs.gate_rc != ''",
        "steps.gate.outputs.measured_rc == steps.gate.outputs.gate_rc &&",
        "steps.gate.outputs.gate_rc == '0' || steps.gate.outputs.gate_rc == '1' ||",
        "(steps.gate.outputs.gate_rc == '2' && github.event_name == 'workflow_dispatch' && inputs.reset_baseline == true)",
    ] {
        assert!(
            save.contains(needed),
            "save condition lost `{needed}`:\n{save}"
        );
    }
    // `cmd | tee log && rc=0 || rc=$?` keeps cmd's exit code only under
    // pipefail, which `shell: bash` gives the bench and gate steps.
    for id in ["id: bench", "id: gate"] {
        let at = wf.find(id).expect("step id"); // APPROVED: test
        let step = &wf[at..];
        let step = &step[..step.find("run: |").expect("run block")]; // APPROVED: test
        assert!(
            step.contains("\n        shell: bash\n"),
            "the `{id}` step must run as `bash -eo pipefail`"
        );
    }
}
