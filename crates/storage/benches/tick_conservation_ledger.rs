//! Criterion benchmark for the tick conservation ledger's per-row call (plan
//! ITEM DT, side stores, 2026-10-30).
//!
//! `TickConservationLedger::note_row_appended` runs on the frame drain for
//! every `ticks` / `tick_quotes` row the Dhan writer appends (inside
//! `TickWriter::append_tick_with_seq`).
//!
//! Targets (budget key `tick_conservation_ledger` in
//! `quality/benchmark-budgets.toml`, one call per iteration):
//!   - `tick_conservation_ledger/note_row_appended_same_day`: the steady
//!     state, every row on the slot's day.
//!   - `tick_conservation_ledger/note_row_appended_day_rollover`: every call
//!     lands on a different day than its slot holds, so each pays the reset
//!     (the worst case; production pays it once per day per slot).
//!
//! After Criterion, the same two cases are timed one call at a time and a
//! p99 over the budget exits 1 (`../../core/benches/support/tail_gate.rs`).
//! Only under `cargo bench` (`--bench`).

#![allow(clippy::unwrap_used)] // APPROVED: bench harness
#![allow(clippy::expect_used)] // APPROVED: bench harness
#![allow(missing_docs)] // APPROVED: criterion_group! macro

use std::hint::black_box;

#[path = "../../core/benches/support/batched_tail_gate.rs"]
mod batched_tail_gate;
#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

use criterion::{Criterion, criterion_group};
use tickvault_storage::tick_conservation_ledger::{LEDGER_DAY_SLOTS, TickConservationLedger};
use tickvault_storage::wal_applied_watermark::{DURABILITY_SAMPLE_SPACING_NANOS, DurabilityLag};

/// Budget key in `quality/benchmark-budgets.toml`.
const BUDGET_KEY: &str = "tick_conservation_ledger";
/// Budget key in `quality/benchmark-budgets.toml` for WAL durability lag tracking.
const WAL_DURABILITY_LAG_BUDGET_KEY: &str = "wal_durability_lag";
const DURABILITY_LAG_NANOS: u64 = 60 * DURABILITY_SAMPLE_SPACING_NANOS;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;
const ROLLOVER_CYCLE: u64 = 1_000;
/// 2026-10-30 10:00 IST as IST-epoch nanoseconds (IST day 20,756).
const TS: i64 = 20_756 * NANOS_PER_DAY + 36_000 * 1_000_000_000;

fn same_day(n: u64) -> i64 {
    TS + (n % 1_000_000) as i64
}

/// Keep advancing the same slot without exhausting the timestamp range. At
/// each cycle boundary seed the fixture with the preceding colliding day.
fn append_rollover(ledger: &mut TickConservationLedger, n: u64) {
    let step = (n % ROLLOVER_CYCLE) as i64;
    let span = LEDGER_DAY_SLOTS as i64 * NANOS_PER_DAY;
    if step == 0 {
        *ledger = TickConservationLedger::new();
        ledger.note_row_appended(TS - span);
    }
    ledger.note_row_appended(black_box(TS + step * span));
}

fn warmed_durability_lag() -> (DurabilityLag, u64) {
    let mut lag = DurabilityLag::new();
    for step in 1..=120_u64 {
        let now = step.saturating_mul(DURABILITY_SAMPLE_SPACING_NANOS);
        let hwm = step.saturating_mul(10);
        lag.record(now, hwm, hwm);
    }
    (lag, 120)
}

fn bench_ledger(c: &mut Criterion) {
    let mut group = c.benchmark_group("tick_conservation_ledger");
    let ledger = TickConservationLedger::new();
    let mut n = 0u64;
    group.bench_function("note_row_appended_same_day", |b| {
        b.iter(|| {
            n = n.wrapping_add(1);
            ledger.note_row_appended(black_box(same_day(n)));
        });
    });
    let mut rolling = TickConservationLedger::new();
    let mut turn = 0u64;
    group.bench_function("note_row_appended_day_rollover", |b| {
        b.iter(|| {
            append_rollover(&mut rolling, turn);
            turn = turn.wrapping_add(1);
        });
    });
    group.finish();
    black_box(ledger.accepted_rows_on(TickConservationLedger::ist_day_of(TS)));
    black_box(rolling);
}

fn bench_wal_durability_lag(c: &mut Criterion) {
    let (mut lag, mut step) = warmed_durability_lag();
    let mut group = c.benchmark_group("wal_durability_lag");
    group.bench_function("record_and_durable_at", |b| {
        b.iter(|| {
            step = step.saturating_add(1);
            let now = step.saturating_mul(DURABILITY_SAMPLE_SPACING_NANOS);
            let hwm = step.saturating_mul(10);
            lag.record(black_box(now), black_box(hwm), black_box(hwm));
            black_box(lag.durable_at(black_box(now), DURABILITY_LAG_NANOS))
        });
    });
    group.finish();
    black_box(lag);
}

fn tail_gate() -> Result<(), String> {
    let mut gate = tail_gate::Gate::new("tick_conservation_ledger", BUDGET_KEY)?;
    let ledger = TickConservationLedger::new();
    // `note_row_appended` returns nothing; every call is its own path, so
    // the path check is the day's count after the same-day case.
    gate.case("note_row_appended_same_day", |n| {
        ledger.note_row_appended(black_box(same_day(n)));
        true
    });
    let day = TickConservationLedger::ist_day_of(TS);
    let counted = ledger.accepted_rows_on(day);
    if counted != tail_gate::PERCENTILE_SAMPLES as u64 {
        return Err(format!(
            "note_row_appended_same_day counted {counted} rows, expected {}",
            tail_gate::PERCENTILE_SAMPLES
        ));
    }
    let mut rolling = TickConservationLedger::new();
    gate.case("note_row_appended_day_rollover", |n| {
        append_rollover(&mut rolling, n);
        true
    });
    let last_step = (tail_gate::PERCENTILE_SAMPLES as u64 - 1) % ROLLOVER_CYCLE;
    let last_day = day + last_step as i64 * LEDGER_DAY_SLOTS as i64;
    if rolling.accepted_rows_on(last_day) != 1 {
        return Err("rollover did not count exactly one row on its last day".into());
    }
    gate.finish()
}

fn wal_durability_lag_tail_gate() -> Result<(), String> {
    let mut gate =
        batched_tail_gate::BatchedGate::new("wal_durability_lag", WAL_DURABILITY_LAG_BUDGET_KEY)?;
    let (mut lag, mut step) = warmed_durability_lag();
    gate.case("record_and_durable_at", 64, 5_000, |_| {
        step = step.saturating_add(1);
        let now = step.saturating_mul(DURABILITY_SAMPLE_SPACING_NANOS);
        let hwm = step.saturating_mul(10);
        lag.record(black_box(now), black_box(hwm), black_box(hwm));
        let (ticks, depth) = black_box(lag.durable_at(black_box(now), DURABILITY_LAG_NANOS));
        ticks > 0 && depth > 0
    });
    gate.finish()
}

criterion_group!(benches, bench_ledger, bench_wal_durability_lag);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("tick_conservation_ledger", tail_gate);
    batched_tail_gate::run_under_bench("wal_durability_lag", wal_durability_lag_tail_gate);
}
