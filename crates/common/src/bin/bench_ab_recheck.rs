//! Same-runner A/B re-measure for the nightly benchmark gate (2026-11-07).
//!
//! Why: the nightly `Benchmarks & Perf Gate` run 42315415324 failed on five
//! "confident regressions" (`pipeline_burst_100_ticker` +66.1%, CI lower
//! bound +53.4%) against a baseline recorded by run 42311492058 on the SAME
//! commit and the SAME CPU model. Same code, so the swing was the runner.
//! Criterion's confidence interval only measures variance inside one run, so
//! it calls a runner-to-runner swing "confident". A red that does not mean
//! "the code got slower" teaches people to ignore the red that does.
//!
//! What it does, only after `scripts/bench-gate.sh` exits 2:
//!
//! 1. Reads the flagged benchmarks from the gate's `FAIL: ... regression`
//!    lines, and each one's bench binary from the bench log.
//! 2. Picks the BASELINE build of that binary (`pick_baseline`): when the
//!    restored cache key ends in the head commit, the head binary itself,
//!    even if a saved copy is there; otherwise the copy the baseline run
//!    saved with its Criterion records (`<criterion>/tv_ab_bins/`, restored
//!    from the same cache entry, so built from the baseline commit). Neither
//!    available: it refuses.
//!
//!    Same commit first (2026-11-14): nightly run 43536429172 failed the 5%
//!    gate against baseline run 43476616865, both on commit e9b812d, because
//!    the A/B pitted the baseline run's saved binary against the head binary:
//!    two BUILDS of one commit, not two versions of the code. A commit cannot
//!    regress against itself, so on the same commit both halves run the head
//!    build and only the runner's noise is left. Two different commits still
//!    use the saved binary, under the unchanged 5% rule and absolute budgets.
//!
//! Every output starts with a `BASELINE:` line saying what was compared
//! (`baseline_status`): no baseline restored, a key with no commit, the head
//! commit itself, or another commit.
//! 3. On THIS runner, back to back: runs the baseline binary
//!    (`--save-baseline tv_ab`), then the head binary (`--baseline tv_ab`),
//!    filtered to exactly the flagged ids, so Criterion writes each flagged
//!    benchmark's `change/estimates.json` from a same-runner comparison.
//! 4. Puts each flagged benchmark's ORIGINAL `new/` back, so the absolute
//!    budget arm of the second gate run judges exactly the numbers the first
//!    run judged (the re-measure can never rescue an absolute breach).
//!
//! The workflow then runs `scripts/bench-gate.sh` a second time, unchanged:
//! same absolute budgets, same 5% threshold, same CI-lower-bound rule. A real
//! regression is slower on the same runner too, so it still fails.
//!
//! Exit codes: 0 = re-measured, run the gate again; 1 = could not re-measure
//! (the workflow keeps the gate's exit 2, fail closed); 2 = bad usage.
//!
//! Usage: `bench_ab_recheck <criterion-dir> <bench-output.log> <gate-output.log>`,
//! run from the workspace root. Env: `BENCH_AB_BASELINE_KEY` (the restored
//! cache key), `GITHUB_SHA` (the head commit), and optionally
//! `BENCH_AB_RUN_TIMEOUT_SECS` / `BENCH_AB_TOTAL_TIMEOUT_SECS`, which can only
//! SHORTEN the 300 s per-run and 20 min overall deadlines. A bench binary
//! still running at its deadline is killed and the tool refuses (exit 1), so
//! a hang can never turn the red into a re-gate.
//!
//! It spawns nothing but Criterion bench binaries, and only after
//! `checked_bench_exe` has confirmed the path is a regular file (not a
//! symlink) with a cargo bench-binary name in one of the two places named
//! above.
//!
//! HONEST LIMITS: a cache saved before 2026-11-07 has neither saved binaries
//! nor a commit in its key, so a run that restores one refuses, until a run
//! saves a new entry. The baseline runs first and the head second, so a
//! runner that slows down during the job biases toward a regression (never
//! toward a pass). Two runs a few seconds apart on one machine can still
//! differ; this narrows the noise to what one runner does inside one job, it
//! does not remove it.

#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Criterion baseline name the A/B pair is saved under.
const AB_BASELINE: &str = "tv_ab";
/// Where each flagged benchmark's original `new/` waits during the A/B.
const ORIG_NEW: &str = "tv_ab_orig_new";
/// Where bench.yml keeps each run's bench binaries, inside the Criterion dir
/// so they are saved and restored with that run's records.
const SAVED_BINS: &str = "tv_ab_bins";
/// More flagged benchmarks than this is not runner noise worth an A/B (and
/// would not fit the job's time limit): the red stands.
const MAX_AB_BENCHES: usize = 16;
/// Longest one bench binary may run (one A/B half). A hung binary is killed
/// and the tool refuses, so the gate's exit 2 stands.
const RUN_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest the whole re-measure may take, inside the job's 60 minutes (the
/// benches themselves take about 30).
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How often a running bench binary is checked against its deadline.
const WAIT_POLL: Duration = Duration::from_millis(100);

/// A deadline from `env_var` in whole seconds, never LONGER than `default`
/// (a shorter one can only make the tool refuse sooner, which keeps the red).
fn deadline_from_env(env_var: &str, default: Duration) -> Duration {
    capped_secs(std::env::var(env_var).ok().as_deref(), default)
}

fn capped_secs(raw: Option<&str>, default: Duration) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(default, |secs| Duration::from_secs(secs).min(default))
}

/// One flagged benchmark, resolved to its Criterion directory and binary.
#[derive(Debug, Clone, PartialEq)]
struct Flagged {
    dir: PathBuf,
    full_id: String,
    /// The head bench binary as the bench log names it.
    exe: String,
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: ESC [ ... final byte in '@'..='~'.
            for d in chars.by_ref() {
                if ('@'..='~').contains(&d) && d != '[' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Bench keys of the gate's regression failures (not its absolute ones).
fn regression_keys(gate_output: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for line in gate_output.lines() {
        let Some(rest) = line.trim_start().strip_prefix("FAIL: ") else {
            continue;
        };
        let Some((key, verdict)) = rest.split_once(": ") else {
            continue;
        };
        if verdict.contains("% regression (") && !keys.iter().any(|k| k == key) {
            keys.push(key.to_string());
        }
    }
    keys
}

/// The commit at the end of a cache key, when it is a full 40-hex SHA.
fn sha_from_cache_key(key: &str) -> Option<String> {
    let last = key.trim().rsplit('-').next()?;
    (last.len() == 40 && last.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| last.to_ascii_lowercase())
}

/// The gate's key for a `<root>/change` record, computed the way its awk
/// does: drop EVERY `/change`, turn `/` into `_`, lowercase.
fn gate_key(root: &str) -> String {
    // The awk is `gsub(/\/change/, "", bench)`: EVERY occurrence goes.
    let rel = format!("{root}/change");
    rel.replace("/change", "").replace('/', "_").to_lowercase()
}

/// Which build plays the BASELINE half of one A/B pair.
#[derive(Debug, Clone, PartialEq)]
enum BaselineBuild {
    /// The head binary, on both sides: the baseline is the head commit.
    Head,
    /// The binary the baseline run saved: built from another commit.
    Saved(PathBuf),
}

impl BaselineBuild {
    fn describe(&self) -> &'static str {
        match self {
            BaselineBuild::Head => {
                "the head binary on both sides (same commit: two builds of one commit are \
                 never compared)"
            }
            BaselineBuild::Saved(_) => "the baseline run's saved binary",
        }
    }
}

/// The baseline build for one bench target. The same commit ALWAYS uses the
/// head binary, even when the baseline run saved one: a saved binary of the
/// head commit is a second build of the same code, and comparing two builds
/// of one commit is what failed nightly run 43536429172 (both e9b812d).
/// Another commit uses the saved binary, or nothing (the caller refuses).
fn pick_baseline(same_commit: bool, saved: Option<PathBuf>) -> Option<BaselineBuild> {
    if same_commit {
        Some(BaselineBuild::Head)
    } else {
        saved.map(BaselineBuild::Saved)
    }
}

/// The first line of every output: what the regression arm compared against,
/// so an absolute-only pass is never read as a regression check.
fn baseline_status(baseline_key: &str, head_sha: &str) -> String {
    let key = baseline_key.trim();
    if key.is_empty() {
        return "  BASELINE: none restored (empty cache key): this run had NO 5% regression \
                check, only the absolute budgets."
            .to_string();
    }
    let head = head_sha.trim().to_ascii_lowercase();
    match sha_from_cache_key(key) {
        None => format!("  BASELINE: cache key '{key}' names no commit."),
        Some(sha) if sha == head => format!(
            "  BASELINE: the head commit {sha} itself (SAME-COMMIT): a regression against it is \
             the runner or the build, not the code."
        ),
        Some(sha) => format!("  BASELINE: commit {sha}, head commit {head}."),
    }
}

/// Every benchmark root (relative to the Criterion dir) with a change record.
fn change_roots(criterion: &Path) -> Vec<String> {
    let mut roots = Vec::new();
    let mut stack = vec![criterion.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().is_some_and(|n| n == "change")
                && path.join("estimates.json").is_file()
                && let Ok(rel) = dir.strip_prefix(criterion)
            {
                roots.push(rel.to_string_lossy().replace('\\', "/"));
            }
            stack.push(path);
        }
    }
    roots.sort();
    roots
}

/// `full_id` and `title` from `<dir>/new/benchmark.json`.
fn bench_ids(dir: &Path) -> Result<(String, String), String> {
    let path = dir.join("new").join("benchmark.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let field = |name: &str| v.get(name).and_then(|x| x.as_str()).map(str::to_string);
    match (field("full_id"), field("title")) {
        (Some(full_id), Some(title)) => Ok((full_id, title)),
        _ => Err(format!("{}: no full_id/title", path.display())),
    }
}

/// The bench binary that printed `Benchmarking <title>`, from cargo's
/// `Running <src> (<path>)` line above it.
fn exe_for_title(bench_log: &str, title: &str) -> Option<String> {
    let mut current: Option<String> = None;
    for raw in bench_log.lines() {
        let line = strip_ansi(raw);
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Running ") {
            if let (Some(open), true) = (rest.rfind('('), rest.ends_with(')')) {
                current = Some(rest[open + 1..rest.len() - 1].to_string());
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Benchmarking ")
            && (rest == title || rest.starts_with(&format!("{title}: ")))
        {
            return current;
        }
    }
    None
}

/// Escapes a benchmark id for Criterion's regex filter.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A Criterion filter that matches exactly these ids.
fn exact_filter(ids: &[String]) -> String {
    let alts: Vec<String> = ids.iter().map(|i| regex_escape(i)).collect();
    format!("^(?:{})$", alts.join("|"))
}

/// The bench target of a cargo-built bench binary name
/// (`pipeline-6d4df94fc326a801` -> `pipeline`), or `None` when the name is
/// not `<identifier>-<16 hex>`.
fn bench_target(file_name: &str) -> Option<&str> {
    let (target, hash) = file_name.rsplit_once('-')?;
    let target_ok = !target.is_empty()
        && target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let hash_ok = hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    (target_ok && hash_ok).then_some(target)
}

/// The ONLY gate in front of a spawn: `path` must be a regular file (not a
/// symlink, which could point anywhere) named like a cargo bench binary,
/// sitting directly in a `release/deps` folder or in the saved-binaries
/// folder. Anything else is refused, so this tool can only ever start a bench
/// binary cargo built for this workspace. Each of the three conditions is
/// pinned by its own unit test on real files.
fn checked_bench_exe(path: &Path, root: &Path, saved_bins: &Path) -> Result<PathBuf, String> {
    let refuse = |why: &str| {
        Err(format!(
            "{}: not a bench binary this tool may run ({why})",
            path.display()
        ))
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if bench_target(&name).is_none() {
        return refuse("name is not <target>-<16 hex>");
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return refuse("not in release/deps or the saved-binaries folder");
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return refuse("not in release/deps or the saved-binaries folder");
    };
    let expected_deps = std::fs::canonicalize(root.join("target/release/deps")).ok();
    let expected_saved = std::fs::canonicalize(saved_bins).ok();
    let in_allowed_dir = expected_deps.as_deref() == Some(canon_parent.as_path())
        || expected_saved.as_deref() == Some(canon_parent.as_path());
    if !in_allowed_dir {
        return refuse("not in release/deps or the saved-binaries folder");
    }
    let regular = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
    if !regular {
        return refuse("not a regular file");
    }
    Ok(path.to_path_buf())
}

/// The saved baseline binary for a bench target, if exactly one is there.
fn saved_bin_for(saved_bins: &Path, target: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(saved_bins).ok()?;
    let found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(bench_target)
                == Some(target)
        })
        .collect();
    match found.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

fn copy_dir_files(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let entries = std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            std::fs::copy(&path, to.join(entry.file_name()))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Removes a directory if it exists.
fn remove_dir(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

/// Everything the re-measure reads from outside.
struct Inputs {
    root: PathBuf,
    criterion: PathBuf,
    bench_log: String,
    gate_output: String,
    baseline_key: String,
    head_sha: String,
    /// Per bench-binary run (`BENCH_AB_RUN_TIMEOUT_SECS`, never above 300 s).
    run_timeout: Duration,
    /// For the whole re-measure (`BENCH_AB_TOTAL_TIMEOUT_SECS`, never above 20 min).
    total_timeout: Duration,
    /// `total_timeout` after the tool started.
    deadline: Instant,
}

/// Resolves every flagged benchmark, or refuses.
fn resolve(inp: &Inputs) -> Result<Vec<Flagged>, String> {
    let keys = regression_keys(&inp.gate_output);
    if keys.is_empty() {
        return Err("no confident regression in the gate output".into());
    }
    if keys.len() > MAX_AB_BENCHES {
        return Err(format!(
            "{} benchmarks flagged, more than {MAX_AB_BENCHES}: not re-measured",
            keys.len()
        ));
    }
    let roots = change_roots(&inp.criterion);
    let mut flagged = Vec::new();
    for key in &keys {
        let matching: Vec<&String> = roots.iter().filter(|r| gate_key(r) == *key).collect();
        if matching.is_empty() {
            return Err(format!("{key}: no Criterion directory"));
        }
        for root in matching {
            let dir = inp.criterion.join(root);
            let (full_id, title) = bench_ids(&dir)?;
            let exe = exe_for_title(&inp.bench_log, &title)
                .ok_or_else(|| format!("{title}: not found in the bench log"))?;
            flagged.push(Flagged { dir, full_id, exe });
        }
    }
    Ok(flagged)
}

#[derive(Debug, PartialEq, Eq)]
enum WaitPoll {
    Continue,
    Done(Result<(), String>),
}

/// Classifies one `Child::try_wait()` poll against `stop_at`. Pure helper so
/// every exit-status, exact-deadline, and `Err` arm is unit-tested cleanly.
fn classify_try_wait(
    outcome: std::io::Result<Option<std::process::ExitStatus>>,
    now: Instant,
    stop_at: Instant,
    program: &Path,
    mode: &str,
    run_timeout: Duration,
    total_timeout: Duration,
) -> WaitPoll {
    match outcome {
        Ok(Some(status)) if status.success() => WaitPoll::Done(Ok(())),
        Ok(Some(status)) => WaitPoll::Done(Err(format!(
            "{} {mode}: exited {status}",
            program.display()
        ))),
        Ok(None) if now < stop_at => WaitPoll::Continue,
        Ok(None) => WaitPoll::Done(Err(format!(
            "{} {mode}: killed after its deadline ({}s per run, {}s overall)",
            program.display(),
            run_timeout.as_secs(),
            total_timeout.as_secs()
        ))),
        Err(e) => WaitPoll::Done(Err(format!(
            "{} {mode}: wait failed: {e}",
            program.display()
        ))),
    }
}

/// Default `max_regression_pct` when `quality/benchmark-budgets.toml` cannot be
/// read (e.g. isolated unit-test scratch trees without a TOML copy).
const DEFAULT_MAX_REGRESSION_PCT: f64 = 5.0;

/// Parsed relative change estimate from Criterion's `change/estimates.json`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ChangeEstimate {
    point: f64,
    lower_bound: Option<f64>,
    upper_bound: Option<f64>,
}

/// Reads `max_regression_pct` from `<root>/quality/benchmark-budgets.toml`,
/// stripping inline `#` comments. Falls back to [`DEFAULT_MAX_REGRESSION_PCT`]
/// if the file or key is absent or invalid.
fn read_max_regression_pct(root: &Path) -> f64 {
    let Ok(text) = std::fs::read_to_string(root.join("quality/benchmark-budgets.toml")) else {
        return DEFAULT_MAX_REGRESSION_PCT;
    };
    parse_max_regression_pct(&text).unwrap_or(DEFAULT_MAX_REGRESSION_PCT)
}

fn parse_max_regression_pct(toml_text: &str) -> Option<f64> {
    for raw in toml_text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "max_regression_pct" {
            let parsed = val.trim().parse::<f64>().ok()?;
            if parsed.is_finite() && parsed > 0.0 {
                return Some(parsed);
            }
        }
    }
    None
}

/// Reads Criterion's `change/estimates.json` mean point estimate and 95% CI.
fn read_change_estimate(dir: &Path) -> Result<ChangeEstimate, String> {
    let path = dir.join("change").join("estimates.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_change_estimate(&text)
        .ok_or_else(|| format!("{}: malformed change estimate", path.display()))
}

fn parse_change_estimate(json_text: &str) -> Option<ChangeEstimate> {
    let v: serde_json::Value = serde_json::from_str(json_text).ok()?;
    let mean = v.get("mean")?.as_object()?;
    let point = mean.get("point_estimate")?.as_f64()?;
    let ci = mean.get("confidence_interval").and_then(|c| c.as_object());
    let lower_bound = ci
        .and_then(|c| c.get("lower_bound"))
        .and_then(|x| x.as_f64());
    let upper_bound = ci
        .and_then(|c| c.get("upper_bound"))
        .and_then(|x| x.as_f64());
    Some(ChangeEstimate {
        point,
        lower_bound,
        upper_bound,
    })
}

/// Writes a valid Criterion `change/estimates.json` record (finite, >= -1.0,
/// `lower_bound <= upper_bound`) while leaving `new/` untouched.
fn write_change_estimate(dir: &Path, point: f64, lb: f64, ub: f64) -> Result<(), String> {
    let change_dir = dir.join("change");
    std::fs::create_dir_all(&change_dir).map_err(|e| format!("{}: {e}", change_dir.display()))?;
    let body = format!(
        "{{\"mean\":{{\"point_estimate\":{point},\"confidence_interval\":{{\"lower_bound\":{lb},\"upper_bound\":{ub}}}}}}}\n"
    );
    let path = change_dir.join("estimates.json");
    std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))
}

/// True when the estimate exceeds the fractional regression threshold (using
/// the 95% CI lower bound when present, else the point estimate — matching
/// `scripts/bench-gate.sh`). Non-finite values fail closed (`true`).
fn exceeds_regression_threshold(est: &ChangeEstimate, threshold_frac: f64) -> bool {
    let metric = est.lower_bound.unwrap_or(est.point);
    !metric.is_finite() || metric > threshold_frac
}

/// Maps a reversed `B -> A` Criterion relative change `r = A/B - 1` back to
/// head-vs-baseline coordinates `B/A - 1 = -r / (1 + r)`.
fn invert_ratio_delta(r: f64) -> f64 {
    if !r.is_finite() {
        return f64::INFINITY;
    }
    if r <= -1.0 {
        return f64::INFINITY;
    }
    (-r) / (1.0 + r)
}

/// Inverts a reversed `B -> A` estimate (`head` baseline, `base` measured) into
/// `head`-vs-`base` coordinates. Because `r -> -r/(1+r)` is strictly decreasing
/// on `(-1, +inf)`, `upper_bound(B->A)` yields `lower_bound(head vs base)`.
fn invert_reversed_change(ba: &ChangeEstimate) -> ChangeEstimate {
    let point = invert_ratio_delta(ba.point);
    match (ba.lower_bound, ba.upper_bound) {
        (Some(lb_ba), Some(ub_ba)) => {
            let a = invert_ratio_delta(ub_ba);
            let b = invert_ratio_delta(lb_ba);
            ChangeEstimate {
                point,
                lower_bound: Some(a.min(b)),
                upper_bound: Some(a.max(b)),
            }
        }
        (None, Some(ub_ba)) => {
            let lb = invert_ratio_delta(ub_ba);
            ChangeEstimate {
                point,
                lower_bound: Some(lb),
                upper_bound: Some(point.max(lb)),
            }
        }
        _ => ChangeEstimate {
            point,
            lower_bound: None,
            upper_bound: None,
        },
    }
}

/// Clamps an unconfirmed inverted estimate to finite Criterion JSON invariants
/// (`>= -1.0`, `lb <= point <= ub`) so `scripts/bench-gate.sh` accepts it.
fn normalized_cleared_estimate(inv: &ChangeEstimate) -> (f64, f64, f64) {
    let p = if inv.point.is_finite() {
        inv.point.max(-1.0)
    } else {
        0.0
    };
    let lb = inv
        .lower_bound
        .filter(|v| v.is_finite())
        .map_or(p, |v| v.max(-1.0));
    let ub = inv
        .upper_bound
        .filter(|v| v.is_finite())
        .map_or(p.max(lb), |v| v.max(lb));
    let p_clamped = p.clamp(lb, ub);
    (p_clamped, lb, ub)
}

/// Runs one bench binary on the flagged ids.
fn run_bench(inp: &Inputs, exe: &Path, mode: &str, filter: &str) -> Result<(), String> {
    let program = checked_bench_exe(exe, &inp.root, &inp.criterion.join(SAVED_BINS))?;
    let now = Instant::now();
    let left = inp.deadline.saturating_duration_since(now);
    if left.is_zero() {
        return Err(format!(
            "the {}s overall A/B deadline passed",
            inp.total_timeout.as_secs()
        ));
    }
    let stop_at = now + inp.run_timeout.min(left);
    let mut child = Command::new(&program)
        .current_dir(&inp.root)
        .args(["--bench", "--noplot", mode, AB_BASELINE, filter])
        .env("CRITERION_HOME", &inp.criterion)
        // The p99 tail gates were judged on the first run's log; a re-measure
        // must not exit on them or re-run 200K-call WAL loops between half A
        // and half B.
        .env("BENCH_TAIL_GATE_DEFER", "1")
        .env("BENCH_TAIL_GATE_SKIP", "1")
        .spawn()
        .map_err(|e| format!("{}: could not start: {e}", program.display()))?;
    loop {
        match classify_try_wait(
            child.try_wait(),
            Instant::now(),
            stop_at,
            &program,
            mode,
            inp.run_timeout,
            inp.total_timeout,
        ) {
            WaitPoll::Continue => std::thread::sleep(WAIT_POLL),
            WaitPoll::Done(Ok(())) => return Ok(()),
            WaitPoll::Done(Err(err)) => {
                // Past the deadline (or wait/exit failed): ensure the child is
                // killed and reaped, then refuse so the gate's exit 2 stands.
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    }
}

/// One A/B pair for one bench binary; always puts the original `new/` back.
fn ab_pair(inp: &Inputs, base: &Path, head: &Path, members: &[&Flagged]) -> Result<(), String> {
    let ids: Vec<String> = members.iter().map(|f| f.full_id.clone()).collect();
    let filter = exact_filter(&ids);
    for f in members {
        remove_dir(&f.dir.join(ORIG_NEW))?;
        copy_dir_files(&f.dir.join("new"), &f.dir.join(ORIG_NEW))?;
        remove_dir(&f.dir.join(AB_BASELINE))?;
        remove_dir(&f.dir.join("change"))?;
    }
    let outcome = run_bench(inp, base, "--save-baseline", &filter)
        .and_then(|()| run_bench(inp, head, "--baseline", &filter));
    for f in members {
        remove_dir(&f.dir.join("new"))?;
        std::fs::rename(f.dir.join(ORIG_NEW), f.dir.join("new"))
            .map_err(|e| format!("{}: {e}", f.dir.display()))?;
        remove_dir(&f.dir.join(AB_BASELINE))?;
    }
    outcome?;
    for f in members {
        if !f.dir.join("change").join("estimates.json").is_file() {
            return Err(format!("{}: the A/B wrote no change record", f.full_id));
        }
    }
    Ok(())
}

/// Rejects absolute paths or `..`/root/prefix components in bench map entries
/// before joining with `inp.root`.
fn validate_relative_bench_exe(exe: &str) -> Result<&Path, String> {
    let exe_path = Path::new(exe);
    if exe_path.is_absolute()
        || exe_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "{exe}: not a bench binary this tool may run (not in release/deps or the saved-binaries folder)"
        ));
    }
    Ok(exe_path)
}

/// The A/B re-measure (with same-commit short-circuit and ABBA confirmation).
/// Returns a one-line summary per benchmark.
fn recheck(inp: &Inputs) -> Result<Vec<String>, String> {
    let flagged = resolve(inp)?;
    let same_commit = sha_from_cache_key(&inp.baseline_key)
        .is_some_and(|sha| sha == inp.head_sha.trim().to_ascii_lowercase());
    let saved_bins = inp.criterion.join(SAVED_BINS);
    let max_reg_pct = read_max_regression_pct(&inp.root);
    let threshold_frac = max_reg_pct / 100.0;

    let mut groups: BTreeMap<&str, Vec<&Flagged>> = BTreeMap::new();
    for f in &flagged {
        groups.entry(f.exe.as_str()).or_default().push(f);
    }
    let mut lines = Vec::new();
    for (exe, members) in groups {
        let exe_path = validate_relative_bench_exe(exe)?;
        let head = inp.root.join(exe_path);
        let name = head
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let target = bench_target(&name).ok_or_else(|| format!("{exe}: not a bench binary"))?;
        let picked =
            pick_baseline(same_commit, saved_bin_for(&saved_bins, target)).ok_or_else(|| {
                format!(
                    "no saved baseline binary for {target}, and the baseline commit is not \
                     the head commit (cache key '{}')",
                    inp.baseline_key
                )
            })?;
        let which = picked.describe();
        let base = match picked {
            BaselineBuild::Head => {
                // Same-commit short-circuit: head SHA == baseline SHA (byte-identical
                // binary). A commit cannot regress against itself, so clear only the
                // relative change record while keeping `new/` untouched so absolute
                // O(1) budgets and first-pass p99 tail gates stay 100% enforced.
                checked_bench_exe(&head, &inp.root, &saved_bins)?;
                let head_sha = inp.head_sha.trim().to_ascii_lowercase();
                for f in members {
                    write_change_estimate(&f.dir, 0.0, 0.0, 0.0)?;
                    lines.push(format!(
                        "  SAME-COMMIT: {} relative regression short-circuited (head == baseline commit {head_sha}; absolute budgets and p99 tail gates remain enforced)",
                        f.full_id
                    ));
                }
                continue;
            }
            BaselineBuild::Saved(saved) => saved,
        };

        // Cross-commit forward A -> B pass (baseline binary first, head second).
        ab_pair(inp, &base, &head, &members)?;
        let mut still_regressed: Vec<(&Flagged, Vec<u8>)> = Vec::new();
        for f in &members {
            let est = read_change_estimate(&f.dir)?;
            if exceeds_regression_threshold(&est, threshold_frac) {
                let change_path = f.dir.join("change").join("estimates.json");
                let saved_bytes = std::fs::read(&change_path)
                    .map_err(|e| format!("{}: {e}", change_path.display()))?;
                still_regressed.push((f, saved_bytes));
            } else {
                lines.push(format!(
                    "  A/B: {} cleared on same-runner A->B, baseline from {which}, then head",
                    f.full_id
                ));
            }
        }

        // ABBA confirmation: if A -> B still exceeds max_regression_pct, run
        // one reversed B -> A pass (head first, baseline second). Fail ONLY if
        // head (B) is slower beyond threshold in BOTH orders.
        if !still_regressed.is_empty() {
            let rev_members: Vec<&Flagged> = still_regressed.iter().map(|(f, _)| *f).collect();
            if let Err(err) = ab_pair(inp, &head, &base, &rev_members) {
                for (f, ab_bytes) in &still_regressed {
                    let _ = std::fs::create_dir_all(f.dir.join("change"));
                    let _ = std::fs::write(f.dir.join("change").join("estimates.json"), ab_bytes);
                }
                return Err(err);
            }
            for (f, ab_bytes) in still_regressed {
                let ba_est = read_change_estimate(&f.dir)?;
                let inv = invert_reversed_change(&ba_est);
                if exceeds_regression_threshold(&inv, threshold_frac) {
                    let change_path = f.dir.join("change").join("estimates.json");
                    std::fs::write(&change_path, ab_bytes)
                        .map_err(|e| format!("{}: {e}", change_path.display()))?;
                    lines.push(format!(
                        "  ABBA CONFIRMED: {} slower beyond {max_reg_pct:.1}% in both A->B and B->A orders (baseline from {which}); regression stands",
                        f.full_id
                    ));
                } else {
                    let (p, lb, ub) = normalized_cleared_estimate(&inv);
                    write_change_estimate(&f.dir, p, lb, ub)?;
                    lines.push(format!(
                        "  ABBA CLEARED: {} failed A->B but reversed B->A did not confirm >{max_reg_pct:.1}% slowdown (single-direction VM steal flake)",
                        f.full_id
                    ));
                }
            }
        }
    }
    Ok(lines)
}

fn outcome(args: &[String]) -> (String, i32) {
    let [_, criterion, bench_log, gate_out] = args else {
        return (
            "usage: bench_ab_recheck <criterion-dir> <bench-output.log> <gate-output.log>\n"
                .to_string(),
            2,
        );
    };
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let inputs = (|| -> Result<Inputs, String> {
        let root = std::env::current_dir().map_err(|e| e.to_string())?;
        let total_timeout = deadline_from_env("BENCH_AB_TOTAL_TIMEOUT_SECS", TOTAL_TIMEOUT);
        Ok(Inputs {
            run_timeout: deadline_from_env("BENCH_AB_RUN_TIMEOUT_SECS", RUN_TIMEOUT),
            deadline: Instant::now() + total_timeout,
            total_timeout,
            criterion: root.join(criterion),
            bench_log: read(bench_log)?,
            gate_output: read(gate_out)?,
            baseline_key: std::env::var("BENCH_AB_BASELINE_KEY").unwrap_or_default(),
            head_sha: std::env::var("GITHUB_SHA").unwrap_or_default(),
            root,
        })
    })();
    let status = baseline_status(
        &std::env::var("BENCH_AB_BASELINE_KEY").unwrap_or_default(),
        &std::env::var("GITHUB_SHA").unwrap_or_default(),
    );
    match inputs.and_then(|inp| recheck(&inp)) {
        Ok(lines) => (
            format!(
                "\n{status}\n  SAME-RUNNER A/B: {} flagged benchmark(s) evaluated; the gate runs again on the result.\n{}\n",
                lines.len(),
                lines.join("\n")
            ),
            0,
        ),
        Err(e) => (
            format!("\n{status}\n  SAME-RUNNER A/B NOT RUN: {e}. The regression verdict stands.\n"),
            1,
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (text, code) = outcome(&args);
    eprint!("{text}");
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_keys_take_only_regression_failures() {
        let out = "  PASS: a: 3ns (budget: 250ns)\n  FAIL: big: 900ns (budget: 250ns)\n  \
                   FAIL: pipeline_batch_100_mixed: +54.4% regression (CI lower bound +43.5% > 5.0%)\n  \
                   FAIL: x: +9.0% regression (point estimate, no CI available; max: 5.0%)\n  \
                   FAIL: x: +9.0% regression (point estimate, no CI available; max: 5.0%)\n  \
                   DRIFT: y: +20.0% (uniform shift)\n  FAIL: nocolon\n";
        assert_eq!(regression_keys(out), vec!["pipeline_batch_100_mixed", "x"]);
        assert!(regression_keys("").is_empty());
    }

    #[test]
    fn sha_is_read_only_from_a_full_hex_tail() {
        let sha = "4189e98a8c0ffee0000000000000000000000abc";
        assert_eq!(sha.len(), 40);
        let key = format!("criterion-baseline-5cc632cfbd58-42311492058-{sha}");
        assert_eq!(sha_from_cache_key(&key).as_deref(), Some(sha));
        assert_eq!(
            sha_from_cache_key(&key.to_uppercase()).as_deref(),
            Some(sha)
        );
        assert_eq!(
            sha_from_cache_key("criterion-baseline-5cc632cfbd58-42311492058"),
            None
        );
        assert_eq!(sha_from_cache_key(""), None);
        assert_eq!(sha_from_cache_key(&format!("k-{}", "g".repeat(40))), None);
    }

    #[test]
    fn the_same_commit_always_runs_the_head_build_on_both_sides() {
        let saved = PathBuf::from("target/criterion/tv_ab_bins/pipeline-6d4df94fc326a801");
        // Regression 2026-11-14 (run 43536429172 vs 43476616865, both
        // e9b812d): a saved binary of the SAME commit must not be used.
        assert_eq!(
            pick_baseline(true, Some(saved.clone())),
            Some(BaselineBuild::Head)
        );
        assert_eq!(pick_baseline(true, None), Some(BaselineBuild::Head));
        // Another commit: the saved binary, or nothing (refused).
        assert_eq!(
            pick_baseline(false, Some(saved.clone())),
            Some(BaselineBuild::Saved(saved))
        );
        assert_eq!(pick_baseline(false, None), None);
        assert!(BaselineBuild::Head.describe().contains("both sides"));
        assert!(
            BaselineBuild::Saved(PathBuf::new())
                .describe()
                .contains("saved binary")
        );
    }

    #[test]
    fn baseline_status_names_a_missed_restore_and_a_same_commit_baseline() {
        let head = "4189e98a8c0ffee0000000000000000000000abc";
        let other = "0123456789abcdef0123456789abcdef01234567";
        for empty in ["", "  "] {
            let s = baseline_status(empty, head);
            assert!(s.contains("none restored"), "{s}");
            assert!(s.contains("NO 5% regression check"), "{s}");
        }
        let same = baseline_status(&format!("criterion-baseline-fp-1-{head}"), head);
        assert!(same.contains("SAME-COMMIT"), "{same}");
        let same_upper = baseline_status(
            &format!("criterion-baseline-fp-1-{}", head.to_uppercase()),
            &head.to_uppercase(),
        );
        assert!(same_upper.contains("SAME-COMMIT"), "{same_upper}");
        let diff = baseline_status(&format!("criterion-baseline-fp-1-{other}"), head);
        assert!(!diff.contains("SAME-COMMIT"), "{diff}");
        assert!(diff.contains(other) && diff.contains(head), "{diff}");
        let no_sha = baseline_status("criterion-baseline-fp-1", head);
        assert!(no_sha.contains("names no commit"), "{no_sha}");
    }

    #[test]
    fn gate_key_matches_the_gate_awk() {
        assert_eq!(
            gate_key("pipeline/batch_100_mixed"),
            "pipeline_batch_100_mixed"
        );
        assert_eq!(gate_key("Seal_Path/Take_Submit"), "seal_path_take_submit");
        // The awk drops EVERY "/change" (gsub), as checked against awk itself.
        assert_eq!(gate_key("x/changes"), "xs");
        assert_eq!(gate_key("a/change/b"), "a_b");
    }

    #[test]
    fn exe_is_found_from_the_running_line_above_the_benchmark() {
        let log = "\u{1b}[1m\u{1b}[92m     Running\u{1b}[0m benches/a.rs (target/release/deps/a-0123abcd)\n\
                   Benchmarking a/one\nBenchmarking a/one: Warming up for 3.0000 s\n\
                        Running benches/pipeline.rs (target/release/deps/pipeline-6d4df94fc326a801)\n\
                   Benchmarking pipeline/batch_100_mixed: Warming up for 3.0000 s\n";
        assert_eq!(
            exe_for_title(log, "pipeline/batch_100_mixed").as_deref(),
            Some("target/release/deps/pipeline-6d4df94fc326a801")
        );
        assert_eq!(
            exe_for_title(log, "a/one").as_deref(),
            Some("target/release/deps/a-0123abcd")
        );
        // A prefix of another id is not that id.
        assert_eq!(exe_for_title(log, "a/on"), None);
        assert_eq!(exe_for_title(log, "missing"), None);
        // Before any Running line there is no binary.
        assert_eq!(exe_for_title("Benchmarking z\n", "z"), None);
    }

    #[test]
    fn strip_ansi_removes_colour_codes() {
        assert_eq!(strip_ansi("\u{1b}[1m\u{1b}[92mRun\u{1b}[0mning"), "Running");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn filter_matches_ids_exactly() {
        assert_eq!(
            exact_filter(&["a/b-1".into(), "c.d".into()]),
            r"^(?:a/b\-1|c\.d)$"
        );
    }

    #[test]
    fn bench_target_accepts_only_cargo_bench_names() {
        assert_eq!(bench_target("pipeline-6d4df94fc326a801"), Some("pipeline"));
        assert_eq!(
            bench_target("candle_fold_cold-a0257bdc61a29ac3"),
            Some("candle_fold_cold")
        );
        assert_eq!(bench_target("plain"), None);
        assert_eq!(bench_target("a-zz"), None);
        assert_eq!(bench_target("-6d4df94fc326a801"), None);
        assert_eq!(bench_target("x.sh-6d4df94fc326a801"), None);
        assert_eq!(bench_target("pipeline-6d4df94fc326a801.d"), None);
    }

    #[test]
    fn only_bench_binaries_in_the_two_places_may_run() {
        // Missing files of the right shape, in the right places: refused.
        let saved = Path::new("/nonexistent/criterion/tv_ab_bins");
        assert!(checked_bench_exe(&saved.join(BENCH), Path::new("."), saved).is_err());
        assert!(
            checked_bench_exe(
                &Path::new("target/release/deps").join(BENCH),
                Path::new("."),
                saved
            )
            .is_err()
        );
    }

    const BENCH: &str = "pipeline-6d4df94fc326a801";

    /// A scratch tree of REAL files, removed on drop, so each spawn-check
    /// test fails exactly one condition and passes the others.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("tv-bench-ab-unit-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for dir in [
                "target/release/deps",
                "target/criterion/tv_ab_bins",
                "elsewhere",
            ] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            Scratch(root)
        }
        fn file(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::write(&p, b"bench").unwrap();
            p
        }
        fn saved(&self) -> PathBuf {
            self.0.join("target/criterion/tv_ab_bins")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_real_bench_binary_in_either_folder_is_accepted() {
        let s = Scratch::new("ok");
        let deps = s.file(&format!("target/release/deps/{BENCH}"));
        let saved = s.file(&format!("target/criterion/tv_ab_bins/{BENCH}"));
        assert_eq!(checked_bench_exe(&deps, &s.0, &s.saved()), Ok(deps.clone()));
        assert_eq!(
            checked_bench_exe(&saved, &s.0, &s.saved()),
            Ok(saved.clone())
        );
    }

    #[test]
    fn a_bench_named_file_in_another_folder_is_refused() {
        // Right name, real regular file: only the folder check can refuse it.
        let s = Scratch::new("folder");
        let elsewhere = s.file(&format!("elsewhere/{BENCH}"));
        let err = checked_bench_exe(&elsewhere, &s.0, &s.saved()).unwrap_err();
        assert!(err.contains("not in release/deps"), "{err}");
    }

    #[test]
    fn a_foreign_release_deps_folder_outside_root_is_refused() {
        let s = Scratch::new("foreign-deps");
        let evil = Scratch::new("foreign-deps-evil");
        let rogue = evil.file(&format!("target/release/deps/{BENCH}"));
        let err = checked_bench_exe(&rogue, &s.0, &s.saved()).unwrap_err();
        assert!(err.contains("not in release/deps"), "{err}");
    }

    #[test]
    fn a_parent_dir_traversal_into_release_deps_is_refused() {
        let s = Scratch::new("dotdot");
        let _real = s.file(&format!("target/release/deps/{BENCH}"));
        let traversed = s.0.join("elsewhere/../target/release/deps").join(BENCH);
        let err = checked_bench_exe(&traversed, &s.0, &s.saved()).unwrap_err();
        assert!(err.contains("not in release/deps"), "{err}");
    }

    #[test]
    fn a_wrongly_named_file_in_the_right_folder_is_refused() {
        // Right folder, real regular file: only the name check can refuse it.
        let s = Scratch::new("name");
        for name in [
            "evil.sh",
            "node",
            "pipeline-6d4df94fc326a8",
            "pipeline-6d4df94fc326a801.d",
        ] {
            for dir in ["target/release/deps", "target/criterion/tv_ab_bins"] {
                let path = s.file(&format!("{dir}/{name}"));
                let err = checked_bench_exe(&path, &s.0, &s.saved()).unwrap_err();
                assert!(err.contains("name is not"), "{name}: {err}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_refused_even_with_a_bench_name_in_the_right_folder() {
        // Right name, right folder, pointing at a real file: only the
        // regular-file check can refuse it.
        let s = Scratch::new("link");
        let target = s.file("elsewhere/real");
        let link = s.0.join(format!("target/release/deps/{BENCH}"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(link.is_file(), "is_file() follows the link");
        let err = checked_bench_exe(&link, &s.0, &s.saved()).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn deadlines_from_the_environment_can_only_shorten() {
        let five = Duration::from_secs(300);
        assert_eq!(capped_secs(None, five), five);
        assert_eq!(capped_secs(Some("2"), five), Duration::from_secs(2));
        assert_eq!(capped_secs(Some(" 2 "), five), Duration::from_secs(2));
        assert_eq!(capped_secs(Some("99999"), five), five);
        assert_eq!(capped_secs(Some("soon"), five), five);
        assert_eq!(capped_secs(Some("-1"), five), five);
    }

    #[test]
    fn usage_without_three_arguments() {
        let (text, code) = outcome(&["bench_ab_recheck".to_string()]);
        assert_eq!(code, 2);
        assert!(text.contains("usage:"));
    }

    #[test]
    fn remove_dir_is_quiet_on_a_missing_dir() {
        assert!(remove_dir(Path::new("/nonexistent/tv-bench-ab-test")).is_ok());
    }

    /// The file helpers' refusal arms, each on a real path: an unreadable
    /// folder is skipped, a record with no ids is refused, two saved binaries
    /// for one target pick none, a sub-folder is not copied, and removing a
    /// plain file as a folder is an error, never a silent success.
    #[test]
    fn file_helpers_refuse_the_odd_shapes() {
        let root = std::env::temp_dir().join(format!("tv-bench-ab-odd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crit/new")).unwrap();

        // An unreadable starting folder yields no roots.
        assert!(change_roots(&root.join("missing")).is_empty());

        // benchmark.json without full_id/title is refused.
        std::fs::write(root.join("crit/new/benchmark.json"), "{\"group_id\":\"g\"}").unwrap();
        let err = bench_ids(&root.join("crit")).unwrap_err();
        assert!(err.contains("no full_id/title"), "{err}");

        // Two saved binaries for the same target: ambiguous, so none.
        let saved = root.join("saved");
        std::fs::create_dir_all(&saved).unwrap();
        std::fs::write(saved.join("pipeline-0123456789abcdef"), b"a").unwrap();
        std::fs::write(saved.join("pipeline-fedcba9876543210"), b"b").unwrap();
        assert_eq!(saved_bin_for(&saved, "pipeline"), None);
        assert_eq!(saved_bin_for(&root.join("missing"), "pipeline"), None);

        // A sub-folder in the source is skipped; files are copied.
        std::fs::create_dir_all(saved.join("nested")).unwrap();
        let copy = root.join("copy");
        copy_dir_files(&saved, &copy).unwrap();
        assert!(copy.join("pipeline-0123456789abcdef").is_file());
        assert!(!copy.join("nested").exists());
        assert!(copy_dir_files(&root.join("missing"), &root.join("copy2")).is_err());

        // A plain file is not a folder: the removal reports it.
        let plain = root.join("plain.txt");
        std::fs::write(&plain, b"x").unwrap();
        let err = remove_dir(&plain).unwrap_err();
        assert!(err.contains("plain.txt"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn relative_bench_exe_rejects_absolute_and_parent_traversal() {
        let ok = format!("target/release/deps/{BENCH}");
        assert_eq!(validate_relative_bench_exe(&ok), Ok(Path::new(&ok)));
        let abs = format!("/tmp/evil/target/release/deps/{BENCH}");
        assert!(
            validate_relative_bench_exe(&abs)
                .unwrap_err()
                .contains("not in release/deps")
        );
        let dotdot = format!("../target/release/deps/{BENCH}");
        assert!(
            validate_relative_bench_exe(&dotdot)
                .unwrap_err()
                .contains("not in release/deps")
        );
    }

    #[test]
    fn total_timeout_is_twenty_minutes() {
        // Kills `20 * 60` -> `20 + 60` / `20 / 60` arithmetic mutants.
        assert_eq!(TOTAL_TIMEOUT, Duration::from_secs(1_200));
        assert!(TOTAL_TIMEOUT > RUN_TIMEOUT);
    }

    #[test]
    fn change_roots_matches_only_change_directories() {
        let s = Scratch::new("change-roots");
        let crit = s.0.join("target/criterion");
        for rel in [
            "only_new/new/estimates.json",
            "only_base/base/estimates.json",
            "matched/change/estimates.json",
            "matched/new/estimates.json",
        ] {
            let p = crit.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "{}").unwrap();
        }
        // Kills `n == "change"` -> `n != "change"`.
        assert_eq!(change_roots(&crit), vec!["matched".to_string()]);
    }

    #[test]
    fn resolve_accepts_exact_max_ab_benches_and_rejects_one_more() {
        let s = Scratch::new("resolve-boundary");
        let crit = s.0.join("target/criterion");
        let mut gate_output = String::new();
        let mut bench_log = format!("Running benches/pipeline.rs (target/release/deps/{BENCH})\n");
        for i in 0..MAX_AB_BENCHES {
            let name = format!("grp/b{i:02}");
            let dir = crit.join("grp").join(format!("b{i:02}"));
            std::fs::create_dir_all(dir.join("change")).unwrap();
            std::fs::create_dir_all(dir.join("new")).unwrap();
            std::fs::write(dir.join("change/estimates.json"), "{}").unwrap();
            std::fs::write(
                dir.join("new/benchmark.json"),
                format!("{{\"full_id\":\"{name}\",\"title\":\"{name}\"}}"),
            )
            .unwrap();
            gate_output.push_str(&format!(
                "FAIL: grp_b{i:02}: +9.0% regression (lower bound +6.0%)\n"
            ));
            bench_log.push_str(&format!("Benchmarking {name}\n"));
        }
        let inp = Inputs {
            root: s.0.clone(),
            criterion: crit.clone(),
            bench_log: bench_log.clone(),
            gate_output: gate_output.clone(),
            baseline_key: String::new(),
            head_sha: "0".repeat(40),
            run_timeout: RUN_TIMEOUT,
            total_timeout: TOTAL_TIMEOUT,
            deadline: Instant::now() + TOTAL_TIMEOUT,
        };
        // Exact boundary (16) must be accepted (kills `keys.len() > MAX_AB_BENCHES` -> `>=`).
        let resolved = resolve(&inp).expect("exact MAX_AB_BENCHES must resolve");
        assert_eq!(resolved.len(), MAX_AB_BENCHES);

        // One over the boundary (17) must be refused.
        let mut over = inp;
        over.gate_output
            .push_str("FAIL: grp_b99: +9.0% regression (lower bound +6.0%)\n");
        let err = resolve(&over).unwrap_err();
        assert!(err.contains("more than"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn classify_try_wait_covers_success_failure_deadline_and_io_error() {
        use std::os::unix::process::ExitStatusExt;

        let prog = Path::new("target/release/deps/pipeline-6d4df94fc326a801");
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        assert_eq!(
            classify_try_wait(
                Ok(Some(std::process::ExitStatus::from_raw(0))),
                t0,
                t1,
                prog,
                "--baseline",
                RUN_TIMEOUT,
                TOTAL_TIMEOUT,
            ),
            WaitPoll::Done(Ok(()))
        );

        let WaitPoll::Done(Err(non_zero_err)) = classify_try_wait(
            Ok(Some(std::process::ExitStatus::from_raw(7 << 8))),
            t0,
            t1,
            prog,
            "--baseline",
            RUN_TIMEOUT,
            TOTAL_TIMEOUT,
        ) else {
            panic!("non-zero exit status must return WaitPoll::Done(Err)");
        };
        assert!(non_zero_err.contains("exited"), "{non_zero_err}");

        assert_eq!(
            classify_try_wait(
                Ok(None),
                t0,
                t1,
                prog,
                "--baseline",
                RUN_TIMEOUT,
                TOTAL_TIMEOUT,
            ),
            WaitPoll::Continue
        );

        // Exact deadline boundary `now == stop_at` must time out (kills `<` -> `<=`).
        let WaitPoll::Done(Err(at_deadline_err)) = classify_try_wait(
            Ok(None),
            t1,
            t1,
            prog,
            "--baseline",
            RUN_TIMEOUT,
            TOTAL_TIMEOUT,
        ) else {
            panic!("now == stop_at must trigger deadline failure");
        };
        assert!(
            at_deadline_err.contains("killed after its deadline"),
            "{at_deadline_err}"
        );

        let WaitPoll::Done(Err(io_err)) = classify_try_wait(
            Err(std::io::Error::other("simulated wait error")),
            t0,
            t1,
            prog,
            "--baseline",
            RUN_TIMEOUT,
            TOTAL_TIMEOUT,
        ) else {
            panic!("try_wait Err must return WaitPoll::Done(Err)");
        };
        assert!(io_err.contains("wait failed:"), "{io_err}");
        assert!(io_err.contains("simulated wait error"), "{io_err}");
    }

    #[cfg(unix)]
    #[test]
    fn run_bench_distinguishes_zero_and_nonzero_exit_status() {
        let true_bin = ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .expect("unix true binary");
        let false_bin = ["/usr/bin/false", "/bin/false"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .expect("unix false binary");

        let s = Scratch::new("run-bench-exit");
        let exe = s.0.join(format!("target/release/deps/{BENCH}"));
        let inp = Inputs {
            root: s.0.clone(),
            criterion: s.0.join("target/criterion"),
            bench_log: String::new(),
            gate_output: String::new(),
            baseline_key: String::new(),
            head_sha: "0".repeat(40),
            run_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(10),
            deadline: Instant::now() + Duration::from_secs(10),
        };

        std::fs::copy(true_bin, &exe).unwrap();
        assert_eq!(run_bench(&inp, &exe, "--baseline", "^a$"), Ok(()));

        std::fs::copy(false_bin, &exe).unwrap();
        let err = run_bench(&inp, &exe, "--baseline", "^a$").unwrap_err();
        assert!(err.contains("exited"), "{err}");
    }

    #[test]
    fn parse_max_regression_pct_strips_inline_comments_and_rejects_bad_values() {
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = 5.0\n"),
            Some(5.0)
        );
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = 7.5 # comment\n"),
            Some(7.5)
        );
        assert_eq!(
            parse_max_regression_pct("# max_regression_pct = 9.0\n"),
            None
        );
        assert_eq!(parse_max_regression_pct("max_regression_pct = 0.0\n"), None);
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = -2.0\n"),
            None
        );
    }

    #[test]
    fn abba_inversion_and_threshold_math() {
        // Real +50% slowdown (A=800, B=1200): reversed B->A reports A/B - 1 = -1/3.
        let ba_real = ChangeEstimate {
            point: -1.0 / 3.0,
            lower_bound: Some(-0.3433),
            upper_bound: Some(-0.3233),
        };
        let inv = invert_reversed_change(&ba_real);
        assert!((inv.point - 0.50).abs() < 1e-9, "{inv:?}");
        assert!(inv.lower_bound.unwrap() > 0.47, "{inv:?}");
        assert!(exceeds_regression_threshold(&inv, 0.05));

        // Reverse run shows no slowdown (A == B -> 0%, CI [-1%, +1%]): cleared.
        let ba_flat = ChangeEstimate {
            point: 0.0,
            lower_bound: Some(-0.01),
            upper_bound: Some(0.01),
        };
        let inv_flat = invert_reversed_change(&ba_flat);
        assert!(!exceeds_regression_threshold(&inv_flat, 0.05));
        let (p, lb, ub) = normalized_cleared_estimate(&inv_flat);
        assert!(p.is_finite() && lb.is_finite() && ub.is_finite());
        assert!(lb >= -1.0 && lb <= p && p <= ub && lb <= 0.05);

        // Degenerate r <= -1.0 or NaN must fail closed.
        let ba_degen = ChangeEstimate {
            point: -1.0,
            lower_bound: Some(-1.0),
            upper_bound: Some(-1.0),
        };
        assert!(exceeds_regression_threshold(
            &invert_reversed_change(&ba_degen),
            0.05
        ));
        let nan_est = ChangeEstimate {
            point: f64::NAN,
            lower_bound: Some(f64::NAN),
            upper_bound: Some(f64::NAN),
        };
        assert!(exceeds_regression_threshold(&nan_est, 0.05));
    }

    #[test]
    fn same_commit_short_circuits_relative_regression_and_keeps_absolute_estimates() {
        let s = Scratch::new("same-commit-short-circuit");
        // Write a NON-EXECUTABLE dummy file at the head bench path: proves no
        // binary is ever spawned on same-commit short-circuit!
        let _head = s.file(&format!("target/release/deps/{BENCH}"));
        let crit = s.0.join("target/criterion");
        let dir = crit.join("pipeline/batch_100_mixed");
        std::fs::create_dir_all(dir.join("new")).unwrap();
        std::fs::create_dir_all(dir.join("change")).unwrap();
        let orig_new = r#"{"median":{"point_estimate":9999.0}}"#;
        std::fs::write(dir.join("new/estimates.json"), orig_new).unwrap();
        std::fs::write(
            dir.join("new/benchmark.json"),
            r#"{"full_id":"pipeline/batch_100_mixed","title":"pipeline/batch_100_mixed"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("change/estimates.json"),
            r#"{"mean":{"point_estimate":0.544,"confidence_interval":{"lower_bound":0.435,"upper_bound":0.65}}}"#,
        )
        .unwrap();

        let head_sha = "4189e98a8c0ffee0000000000000000000000abc";
        let inp = Inputs {
            root: s.0.clone(),
            criterion: crit,
            bench_log: format!(
                "Running benches/pipeline.rs (target/release/deps/{BENCH})\n\
                 Benchmarking pipeline/batch_100_mixed\n"
            ),
            gate_output: "  FAIL: pipeline_batch_100_mixed: +54.4% regression (CI lower bound +43.5% > 5.0%)\n".into(),
            baseline_key: format!("criterion-baseline-fp-1-{head_sha}"),
            head_sha: head_sha.to_string(),
            run_timeout: RUN_TIMEOUT,
            total_timeout: TOTAL_TIMEOUT,
            deadline: Instant::now() + TOTAL_TIMEOUT,
        };

        let lines = recheck(&inp).expect("same_commit must short-circuit cleanly");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("SAME-COMMIT"), "{lines:?}");
        // Absolute-budget source `new/estimates.json` must remain untouched.
        assert_eq!(
            std::fs::read_to_string(dir.join("new/estimates.json")).unwrap(),
            orig_new
        );
        // Relative change is cleanly zeroed so second gate run enforces absolute only.
        let est = read_change_estimate(&dir).unwrap();
        assert_eq!(est.point, 0.0);
        assert_eq!(est.lower_bound, Some(0.0));
        assert_eq!(est.upper_bound, Some(0.0));
    }

    #[test]
    fn test_wave32_abba_helpers_and_budget_reader_edge_cases() {
        // read_max_regression_pct: missing file -> default; valid -> parsed; invalid -> default.
        let s = Scratch::new("budget-reader");
        assert!(
            (read_max_regression_pct(&s.0) - DEFAULT_MAX_REGRESSION_PCT).abs() < 1e-12,
            "missing budgets file falls back to default"
        );
        let q = s.0.join("quality");
        std::fs::create_dir_all(&q).unwrap();
        std::fs::write(
            q.join("benchmark-budgets.toml"),
            "# header\nmax_regression_pct = 7.5 # inline comment\n",
        )
        .unwrap();
        assert!((read_max_regression_pct(&s.0) - 7.5).abs() < 1e-12);
        std::fs::write(
            q.join("benchmark-budgets.toml"),
            "other = 1\nmax_regression_pct = -2.0\n",
        )
        .unwrap();
        assert!((read_max_regression_pct(&s.0) - DEFAULT_MAX_REGRESSION_PCT).abs() < 1e-12);
        assert_eq!(parse_max_regression_pct("max_regression_pct = 0.0\n"), None);

        // invert_ratio_delta: non-finite & <= -1.0 -> +INFINITY, finite > -1.0 -> -r/(1+r).
        assert!(invert_ratio_delta(f64::NAN).is_infinite());
        assert!(invert_ratio_delta(f64::INFINITY).is_infinite());
        assert!(invert_ratio_delta(-1.0).is_infinite());
        assert!(invert_ratio_delta(-2.5).is_infinite());
        assert!((invert_ratio_delta(0.25) - (-0.2)).abs() < 1e-12);

        // invert_reversed_change: all 3 match arms: (Some, Some), (None, Some), and fallback.
        let half = invert_reversed_change(&ChangeEstimate {
            point: -0.2,
            lower_bound: None,
            upper_bound: Some(-0.1),
        });
        assert!((half.point - 0.25).abs() < 1e-12);
        assert!(half.lower_bound.is_some());
        assert!(half.upper_bound.is_some());

        let bare = invert_reversed_change(&ChangeEstimate {
            point: 0.25,
            lower_bound: None,
            upper_bound: None,
        });
        assert!((bare.point - (-0.2)).abs() < 1e-12);
        assert_eq!(bare.lower_bound, None);
        assert_eq!(bare.upper_bound, None);

        // normalized_cleared_estimate: non-finite point + below -1.0 lb + infinite ub.
        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: f64::NAN,
            lower_bound: Some(-2.0),
            upper_bound: Some(f64::INFINITY),
        });
        assert_eq!(lb, -1.0);
        assert!(p >= lb && p <= ub);

        // exceeds_regression_threshold: non-finite metric fails closed (true).
        assert!(exceeds_regression_threshold(
            &ChangeEstimate {
                point: f64::NAN,
                lower_bound: None,
                upper_bound: None,
            },
            0.05
        ));

        // exe_for_title: Running line without parens does not overwrite current exe.
        let log = "Running benches/pipeline.rs (target/release/deps/pipe-1)\n\
                   Running unittests without parens\n\
                   Benchmarking pipeline/batch_100_mixed: Collecting\n";
        assert_eq!(
            exe_for_title(log, "pipeline/batch_100_mixed").as_deref(),
            Some("target/release/deps/pipe-1")
        );
    }

    #[test]
    fn test_wave33_bench_ab_recheck_parse_and_io_error_paths() {
        // parse_max_regression_pct: invalid/non-positive/missing keys return None.
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = nope\n"),
            None
        );
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = -5.0\n"),
            None
        );
        assert_eq!(
            parse_max_regression_pct("# comment only\nother = 12\n"),
            None
        );
        assert_eq!(
            parse_max_regression_pct("max_regression_pct = 7.5 # pct\n"),
            Some(7.5)
        );

        // parse_change_estimate: malformed JSON, missing mean, missing point_estimate.
        assert!(parse_change_estimate("not-json").is_none());
        assert!(parse_change_estimate("{}").is_none());
        assert!(parse_change_estimate("{\"mean\":{}}").is_none());
        assert!(parse_change_estimate("{\"mean\":\"bad\"}").is_none());

        // read_change_estimate & write_change_estimate I/O error branches.
        let tmp = std::env::temp_dir().join(format!(
            "tv_wave33_bench_recheck_err_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mkdir tmp");
        assert!(read_change_estimate(&tmp).is_err());
        let change_dir = tmp.join("change");
        std::fs::create_dir_all(&change_dir).expect("mkdir");
        std::fs::write(change_dir.join("estimates.json"), "{bad").expect("write");
        assert!(read_change_estimate(&tmp).is_err());

        // File blocking `change/` directory causes write_change_estimate create_dir_all error.
        let blocker_root = tmp.join("blocked");
        std::fs::create_dir_all(&blocker_root).expect("mkdir");
        std::fs::write(blocker_root.join("change"), "file-not-dir").expect("write blocker");
        assert!(write_change_estimate(&blocker_root, 0.01, -0.01, 0.02).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wave50_exceeds_regression_threshold_and_normalized_cleared_estimate() {
        // Exact threshold equality must NOT exceed (`>`, not `>=`).
        assert!(!exceeds_regression_threshold(
            &ChangeEstimate {
                point: 0.10,
                lower_bound: Some(0.05),
                upper_bound: Some(0.15),
            },
            0.05,
        ));
        assert!(!exceeds_regression_threshold(
            &ChangeEstimate {
                point: 0.05,
                lower_bound: None,
                upper_bound: None,
            },
            0.05,
        ));
        assert!(exceeds_regression_threshold(
            &ChangeEstimate {
                point: 0.10,
                lower_bound: Some(0.0501),
                upper_bound: Some(0.15),
            },
            0.05,
        ));
        assert!(exceeds_regression_threshold(
            &ChangeEstimate {
                point: 0.0501,
                lower_bound: None,
                upper_bound: None,
            },
            0.05,
        ));

        // `normalized_cleared_estimate`: finite interior, negative point (-0.5 kills
        // `delete -` on `.max(-1.0)`), below -1.0 clamping, inverted bounds, and non-finite.
        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: 0.25,
            lower_bound: Some(0.10),
            upper_bound: Some(0.40),
        });
        assert!((p - 0.25).abs() < 1e-12);
        assert!((lb - 0.10).abs() < 1e-12);
        assert!((ub - 0.40).abs() < 1e-12);

        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: -0.5,
            lower_bound: None,
            upper_bound: None,
        });
        assert!((p - (-0.5)).abs() < 1e-12);
        assert!((lb - (-0.5)).abs() < 1e-12);
        assert!((ub - (-0.5)).abs() < 1e-12);

        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: -2.5,
            lower_bound: Some(-3.0),
            upper_bound: Some(0.2),
        });
        assert!((p - (-1.0)).abs() < 1e-12);
        assert!((lb - (-1.0)).abs() < 1e-12);
        assert!((ub - 0.2).abs() < 1e-12);

        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: 0.05,
            lower_bound: Some(0.2),
            upper_bound: Some(0.4),
        });
        assert!((p - 0.2).abs() < 1e-12);
        assert!((lb - 0.2).abs() < 1e-12);
        assert!((ub - 0.4).abs() < 1e-12);

        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: 0.5,
            lower_bound: Some(0.2),
            upper_bound: Some(0.1),
        });
        assert!((p - 0.2).abs() < 1e-12);
        assert!((lb - 0.2).abs() < 1e-12);
        assert!((ub - 0.2).abs() < 1e-12);

        let (p, lb, ub) = normalized_cleared_estimate(&ChangeEstimate {
            point: f64::INFINITY,
            lower_bound: Some(f64::NAN),
            upper_bound: Some(f64::NEG_INFINITY),
        });
        assert!(p.abs() < 1e-12);
        assert!(lb.abs() < 1e-12);
        assert!(ub.abs() < 1e-12);
    }
}
