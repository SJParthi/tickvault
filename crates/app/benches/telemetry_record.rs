//! What the hot path pays to measure itself and to log.
//!
//! `hot_path_telemetry` (one call per frame or packet, on the frame drain and
//! the socket read tasks):
//!   - `record_stage_nanos`: every stage.
//!   - `record_stage_nanos_weighted`: the per-tick stage.
//!   - `record_receipt_to_fold_nanos`: the receipt-to-fold stage and its
//!     finer histogram.
//!
//! `log_line` (one call per log line and sink, on whatever thread logs):
//!   - `hand_off`: one finished line given to a production lossy sink
//!     (`observability::init_lossy_non_blocking`): a copy of the line and a
//!     send that never waits. The send wakes the writer thread when it sleeps,
//!     which is a system call, so this has its own, larger budget.
//!
//! NOT measured: formatting the line (it happens before the hand-off), a line
//! dropped at a full buffer, and the once-a-second publish.
//!
//! After Criterion each case is timed one call at a time and a p99 over its
//! budget exits 1 (`../../core/benches/support/tail_gate.rs`), under
//! `cargo bench` only.

#![allow(clippy::unwrap_used)] // APPROVED: bench harness
#![allow(clippy::expect_used)] // APPROVED: bench harness
#![allow(missing_docs)] // APPROVED: criterion_group! macro

use std::hint::black_box;
use std::io::Write as _;

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

use criterion::{Criterion, criterion_group};
use tickvault_app::observability::init_lossy_non_blocking;
use tickvault_storage::hot_path_telemetry::{
    Stage, record_receipt_to_fold_nanos, record_stage_nanos, record_stage_nanos_weighted,
    stage_snapshot,
};

/// Budget keys in `quality/benchmark-budgets.toml`.
const RECORD_KEY: &str = "hot_path_telemetry";
const LOG_KEY: &str = "log_line_hand_off";

/// The size of a short coded line in `errors.jsonl`.
const LINE: [u8; 400] = [b'x'; 400];

/// 0 to about 1 ms, so every call lands in another bucket.
fn nanos(n: u64) -> u64 {
    n.wrapping_mul(7_919) & 0xF_FFFF
}

fn bench_record(c: &mut Criterion) {
    let mut group = c.benchmark_group("hot_path_telemetry");
    let mut n = 0u64;
    group.bench_function("record_stage_nanos", |b| {
        b.iter(|| {
            n += 1;
            record_stage_nanos(Stage::DrainMainFrame, black_box(nanos(n)));
        });
    });
    group.bench_function("record_stage_nanos_weighted", |b| {
        b.iter(|| {
            n += 1;
            record_stage_nanos_weighted(Stage::DrainMainTick, black_box(nanos(n)), black_box(4));
        });
    });
    group.bench_function("record_receipt_to_fold_nanos", |b| {
        b.iter(|| {
            n += 1;
            record_receipt_to_fold_nanos(black_box(nanos(n)));
        });
    });
    group.finish();
}

fn bench_log_line(c: &mut Criterion) {
    let mut group = c.benchmark_group("log_line");
    let (mut sink, _guard) = init_lossy_non_blocking(std::io::sink(), "bench");
    group.bench_function("hand_off", |b| {
        b.iter(|| sink.write(black_box(&LINE)).unwrap());
    });
    group.finish();
}

fn tail_gate() -> Result<(), String> {
    let calls = tail_gate::PERCENTILE_SAMPLES as u64;
    let counts = || {
        [
            Stage::DrainMainFrame,
            Stage::DrainMainTick,
            Stage::ReceiptToFold,
        ]
        .map(|s| stage_snapshot(s).count)
    };
    let before = counts();
    let mut gate = tail_gate::Gate::new("hot_path_telemetry", RECORD_KEY)?;
    gate.case("record_stage_nanos", |n| {
        record_stage_nanos(Stage::DrainMainFrame, black_box(nanos(n)));
        true
    });
    gate.case("record_stage_nanos_weighted", |n| {
        record_stage_nanos_weighted(Stage::DrainMainTick, black_box(nanos(n)), black_box(4));
        true
    });
    gate.case("record_receipt_to_fold_nanos", |n| {
        record_receipt_to_fold_nanos(black_box(nanos(n)));
        true
    });
    let after = counts();
    let counted: [u64; 3] = std::array::from_fn(|i| after[i] - before[i]);
    if counted != [calls, 4 * calls, calls] {
        return Err(format!(
            "the recorders counted {counted:?} of {calls} calls"
        ));
    }
    let recorders = gate.finish();

    let mut gate = tail_gate::Gate::new("log_line", LOG_KEY)?;
    let (mut sink, _guard) = init_lossy_non_blocking(std::io::sink(), "bench_tail");
    gate.case("hand_off", |_| {
        sink.write(black_box(&LINE)).is_ok_and(|n| n == LINE.len())
    });
    recorders.and(gate.finish())
}

criterion_group!(benches, bench_record, bench_log_line);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("telemetry_record", tail_gate);
}
