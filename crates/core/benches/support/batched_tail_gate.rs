//! Batched per-call p99 tail gate for ultra-fast (`<= 50 ns`) and slow cold-boot
//! (`config_toml_load`) benches where `tail_gate::Gate`'s fixed `200,000 × 1`
//! shape either lets a single `Instant::now()` pair (`20–48 ns`) swamp the
//! measured call or runs for seconds on a millisecond cold-path parser.
//!
//! Included by path (`#[path]`), so each bench crate compiles its own copy and
//! no crate gains a dependency. Mirrors `support/tail_gate.rs` on every
//! contract:
//!   - Reads the bench's `[budgets]` key in `quality/benchmark-budgets.toml`
//!     multiplied by `BENCH_BUDGET_MULTIPLIER` (same multiplier `bench-gate.sh`
//!     and `tail_gate.rs` use).
//!   - Runs a fail-closed self-test first (`over` fails, `at` passes).
//!   - Checks `on_path` on every timed call (branchless `&=` per batch); any
//!     off-path call fails the gate.
//!   - Under `BENCH_TAIL_GATE_DEFER=1` (`bench.yml`), prints
//!     `BENCH-TAIL-GATE-FAILED` to stderr and exits 0 so the median gate and
//!     Criterion baseline save still complete before the tail-gate check step
//!     fails the job. Locally (unset), exits 1 immediately.

use std::time::Instant;

/// Largest accepted `BENCH_BUDGET_MULTIPLIER`.
const MAX_MULTIPLIER: f64 = 10.0;

/// The value at 1-based rank `ceil(len × num / den)` of an ascending slice.
fn quantile(sorted: &[u64], num: usize, den: usize) -> u64 {
    if sorted.is_empty() || den == 0 {
        return 0;
    }
    let rank = sorted
        .len()
        .saturating_mul(num)
        .div_ceil(den)
        .clamp(1, sorted.len());
    sorted[rank - 1]
}

/// The per-call ceiling in nanoseconds: `key`'s budget times the multiplier.
fn ceiling_ns(key: &str) -> Result<f64, String> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../quality/benchmark-budgets.toml"
    );
    let text = std::fs::read_to_string(path).map_err(|e| format!("reading {path}: {e}"))?;
    let mut in_budgets = false;
    let mut budget = None;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_budgets = line == "[budgets]";
            continue;
        }
        if let (true, Some((name, value))) = (in_budgets, line.split_once('='))
            && name.trim() == key
        {
            budget = value.trim().parse::<u64>().ok().filter(|v| *v > 0);
        }
    }
    let budget = budget.ok_or_else(|| format!("no positive `{key}` in [budgets] of {path}"))?;
    let multiplier = match std::env::var("BENCH_BUDGET_MULTIPLIER") {
        Err(_) => 1.0,
        Ok(v) => v
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|m| m.is_finite() && (1.0..=MAX_MULTIPLIER).contains(m))
            .ok_or_else(|| {
                format!("BENCH_BUDGET_MULTIPLIER = {v:?} is not in [1, {MAX_MULTIPLIER}]")
            })?,
    };
    Ok(budget as f64 * multiplier)
}

/// Whether the p99 of `sorted` is at or under `ceiling`.
fn within(sorted: &[u64], ceiling: f64) -> bool {
    (quantile(sorted, 99, 100) as f64) <= ceiling
}

/// Collects batched p99 verdicts for one bench's gated cases.
pub struct BatchedGate {
    group: &'static str,
    ceiling: f64,
    failures: Vec<String>,
}

impl BatchedGate {
    /// Reads the ceiling for `key` and verifies the gate can fail.
    pub fn new(group: &'static str, key: &str) -> Result<Self, String> {
        let ceiling = ceiling_ns(key)?;
        // 98 fast samples, then the p99 sample and one more, both over.
        let mut over = vec![1u64; 98];
        let bad = (ceiling as u64).saturating_add(1);
        over.extend([bad, bad]);
        if within(&over, ceiling) {
            return Err(format!("{group}: self-test: an over-budget p99 passed"));
        }
        let mut at = vec![1u64; 98];
        at.extend([ceiling as u64, ceiling as u64]);
        if !within(&at, ceiling) {
            return Err(format!("{group}: self-test: an at-budget p99 failed"));
        }
        Ok(Self {
            group,
            ceiling,
            failures: Vec::new(),
        })
    }

    /// Times `sample_count` batches of `calls_per_sample` calls each (one
    /// `Instant` pair per batch) and compares the batch p99 against
    /// `ceiling * calls_per_sample`. Every call returns whether it stayed on
    /// its expected path; any `false` fails the gate.
    pub fn case(
        &mut self,
        name: &str,
        calls_per_sample: usize,
        sample_count: usize,
        mut call: impl FnMut(u64) -> bool,
    ) {
        if calls_per_sample == 0 || sample_count == 0 {
            self.failures.push(format!(
                "{name}: invalid batch shape {sample_count}x{calls_per_sample}"
            ));
            return;
        }
        let mut out = Vec::with_capacity(sample_count);
        let mut off_path_batches = 0u64;
        for sample_idx in 0..sample_count as u64 {
            let base = sample_idx.saturating_mul(calls_per_sample as u64);
            let mut batch_on_path = true;
            let start = Instant::now();
            for offset in 0..calls_per_sample as u64 {
                batch_on_path &= call(base + offset);
            }
            out.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
            off_path_batches += u64::from(!batch_on_path);
        }
        out.sort_unstable();
        if off_path_batches > 0 {
            self.failures.push(format!(
                "{name}: {off_path_batches} batches had an off-path call"
            ));
        }
        let k = calls_per_sample as f64;
        let batch_ceiling = self.ceiling * k;
        let p99_batch = quantile(&out, 99, 100);
        let p99_per_call = p99_batch as f64 / k;
        let ok = within(&out, batch_ceiling);
        println!(
            "{}/{name}: p50 = {:.2} ns/call, p99 = {p99_per_call:.2} ns/call, \
             p99.9 = {:.2} ns/call, max = {:.2} ns/call over {} samples x {} calls/sample \
             (one Instant pair per batch); p99 ceiling {:.0} ns: {}",
            self.group,
            quantile(&out, 1, 2) as f64 / k,
            quantile(&out, 999, 1_000) as f64 / k,
            out.last().copied().unwrap_or(0) as f64 / k,
            out.len(),
            calls_per_sample,
            self.ceiling,
            if ok { "PASS" } else { "FAIL" },
        );
        if !ok {
            self.failures
                .push(format!("{name} p99 {p99_per_call:.2} ns/call"));
        }
    }

    /// `Err` when any case exceeded the ceiling or took an off-path branch.
    pub fn finish(self) -> Result<(), String> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{} over {:.0} ns: {}",
                self.group,
                self.ceiling,
                self.failures.join(", ")
            ))
        }
    }
}

/// Set to `1` by `bench_ab_recheck`: the first-pass `cargo bench` run already
/// judged the p99 tail gates, so a same-runner A/B re-measure skips re-running
/// the tail-gate loop (preventing extra WAL writes from thrashing `/tmp`
/// between half A and half B).
const TAIL_GATE_SKIP_ENV: &str = "BENCH_TAIL_GATE_SKIP";

/// Set to `1` by `bench.yml`: a p99 miss prints [`TAIL_GATE_FAILED_MARKER`]
/// and exits 0, so the median gate and the Criterion baseline save still run;
/// a step after the save fails the job on the marker. Unset (a local
/// `cargo bench`), a miss exits 1 as before.
const TAIL_GATE_DEFER_ENV: &str = "BENCH_TAIL_GATE_DEFER";

/// The line `bench.yml` greps for after the baseline save.
const TAIL_GATE_FAILED_MARKER: &str = "BENCH-TAIL-GATE-FAILED";

/// Runs `gate` only under `cargo bench` (`--bench`), unless skipped by
/// `BENCH_TAIL_GATE_SKIP=1` during same-runner A/B re-measurement. On failure
/// it prints the marker, then exits 1 unless `BENCH_TAIL_GATE_DEFER=1`.
pub fn run_under_bench(name: &str, gate: impl FnOnce() -> Result<(), String>) {
    if std::env::var(TAIL_GATE_SKIP_ENV).as_deref() == Ok("1") {
        return;
    }
    if std::env::args().any(|a| a == "--bench")
        && let Err(why) = gate()
    {
        eprintln!("{TAIL_GATE_FAILED_MARKER} {name} p99 gate: {why}");
        if std::env::var(TAIL_GATE_DEFER_ENV).as_deref() != Ok("1") {
            std::process::exit(1);
        }
    }
}
