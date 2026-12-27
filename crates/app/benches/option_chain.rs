//! Criterion benchmarks for the option chain's one step on the frame drain.
//!
//! * `option_chain/tap_accept` — one Full packet offered and taken again by
//!   the reader (so the ring never fills).
//! * `option_chain/tap_full` — the ring is full: the copy is counted and lost.
//! * `option_chain/tap_not_an_option` — an index tick: one compare.
//!
//! Budget key `option_chain_tap` (matches all three), held for the median by
//! `scripts/bench-gate.sh` and for the p99 of batches of calls by the gate
//! below. Zero allocation is proven by `tests/dhat_option_chain_tap.rs`.
//!
//! Run: `cargo bench -p tickvault-app --bench option_chain`

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group};

use tickvault_app::option_chain::tap::ChainTap;
use tickvault_common::option_chain::{
    ChainSnapshot, latest_option_chain_with_day, publish_option_chain,
};
use tickvault_common::tick_types::ParsedTick;

#[path = "../../core/benches/support/batched_tail_gate.rs"]
mod batched_tail_gate;

const BUDGET_KEY: &str = "option_chain_tap";
const STORE_READ_BUDGET_KEY: &str = "option_chain_store_read";
const STORE_PUBLISH_BUDGET_KEY: &str = "option_chain_store_publish";
const CALLS_PER_SAMPLE: usize = 64;
const SAMPLES: usize = 5_000;

/// One Full packet, its option tick, and an index tick.
fn packets() -> (Vec<u8>, ParsedTick, ParsedTick) {
    let mut full = vec![0u8; 162];
    full[0] = 8;
    full[74..78].copy_from_slice(&99.5f32.to_le_bytes());
    let option = ParsedTick {
        security_id: 1,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        ..ParsedTick::default()
    };
    let index = ParsedTick {
        exchange_segment_code: 0,
        ..option
    };
    (full, option, index)
}

fn empty_chain_snapshot() -> Arc<ChainSnapshot> {
    Arc::new(ChainSnapshot {
        minute_ist_secs: 1_793_268_000,
        built_ist_ns: 1_793_268_002_000_000_000,
        since_ist_ns: None,
        packets_missed: 0,
        unplaced: 0,
        old_after_secs: 90,
        groups: Vec::new(),
        rows: Vec::new(),
    })
}

fn bench_tap(c: &mut Criterion) {
    let (full, option, index) = packets();
    let tap = ChainTap::new();
    let mut rx = tap.arm(1_024).expect("armed");
    c.bench_function("option_chain/tap_accept", |b| {
        b.iter(|| {
            tap.offer(black_box(&full), black_box(&option), 1);
            black_box(rx.try_recv())
        });
    });
    c.bench_function("option_chain/tap_not_an_option", |b| {
        b.iter(|| tap.offer(black_box(&full), black_box(&index), 1));
    });
    let held = ChainTap::new();
    let _rx = held.arm(1).expect("armed");
    held.offer(&full, &option, 1);
    c.bench_function("option_chain/tap_full", |b| {
        b.iter(|| held.offer(black_box(&full), black_box(&option), 1));
    });
}

fn bench_option_chain_store(c: &mut Criterion) {
    let snap = empty_chain_snapshot();
    publish_option_chain(Arc::clone(&snap));

    let mut read_group = c.benchmark_group("option_chain_store_read");
    read_group.bench_function("latest_with_day", |b| {
        b.iter(|| black_box(latest_option_chain_with_day()));
    });
    read_group.finish();

    let mut publish_group = c.benchmark_group("option_chain_store_publish");
    publish_group.bench_function("empty", |b| {
        b.iter(|| publish_option_chain(black_box(Arc::clone(&snap))));
    });
    publish_group.finish();
}

fn tap_tail_gate() -> Result<(), String> {
    let (full, option, index) = packets();
    let mut gate = batched_tail_gate::BatchedGate::new("option_chain", BUDGET_KEY)?;
    let tap = ChainTap::new();
    let mut rx = tap.arm(1_024).ok_or("the tap was already on")?;
    gate.case("tap_accept", CALLS_PER_SAMPLE, SAMPLES, |_| {
        tap.offer(black_box(&full), black_box(&option), 1);
        black_box(rx.try_recv()).is_some()
    });
    gate.case("tap_not_an_option", CALLS_PER_SAMPLE, SAMPLES, |_| {
        tap.offer(black_box(&full), black_box(&index), 1);
        true
    });
    if tap.missed() > 0 || rx.try_recv().is_some() {
        return Err("option_chain: an index tick was copied, or a copy was lost".to_owned());
    }
    let held = ChainTap::new();
    let _rx = held.arm(1).ok_or("the second tap was already on")?;
    held.offer(&full, &option, 1);
    gate.case("tap_full", CALLS_PER_SAMPLE, SAMPLES, |_| {
        let before = held.missed();
        held.offer(black_box(&full), black_box(&option), 1);
        held.missed() == before + 1
    });
    gate.finish()
}

fn option_chain_store_tail_gate() -> Result<(), String> {
    let snap = empty_chain_snapshot();
    publish_option_chain(Arc::clone(&snap));
    let mut failures = Vec::new();

    match batched_tail_gate::BatchedGate::new("option_chain_store_read", STORE_READ_BUDGET_KEY) {
        Ok(mut read_gate) => {
            read_gate.case("latest_with_day", CALLS_PER_SAMPLE, SAMPLES, |_| {
                black_box(latest_option_chain_with_day()).is_some()
            });
            if let Err(err) = read_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match batched_tail_gate::BatchedGate::new(
        "option_chain_store_publish",
        STORE_PUBLISH_BUDGET_KEY,
    ) {
        Ok(mut publish_gate) => {
            publish_gate.case("empty", CALLS_PER_SAMPLE, SAMPLES, |_| {
                publish_option_chain(black_box(Arc::clone(&snap)));
                true
            });
            if let Err(err) = publish_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

criterion_group!(benches, bench_tap, bench_option_chain_store);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    batched_tail_gate::run_under_bench("option_chain", tap_tail_gate);
    batched_tail_gate::run_under_bench("option_chain_store", option_chain_store_tail_gate);
}
