//! Benchmark: OBI (Order Book Imbalance) computation latency.
//!
//! Measures `compute_obi()` performance — must be O(1) with no allocation.
//! Budget: < 10μs per computation (similar to signal_processing budget).

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

use std::hint::black_box;

use criterion::{Criterion, criterion_group};

use tickvault_common::tick_types::DeepDepthLevel;
use tickvault_trading::indicator::obi::compute_obi;

/// Creates a realistic 20-level order book side.
fn make_levels(base_price: f64, step: f64, base_qty: u32) -> Vec<DeepDepthLevel> {
    (0..20)
        .map(|i| DeepDepthLevel {
            price: base_price + step * i as f64,
            quantity: base_qty.saturating_sub(i * (base_qty / 25)),
            orders: 20 - i,
        })
        .collect()
}

fn bench_obi_computation(c: &mut Criterion) {
    let bids = make_levels(24500.0, -0.5, 1000);
    let asks = make_levels(24500.5, 0.5, 1000);

    c.bench_function("obi_compute_20_levels", |b| {
        b.iter(|| {
            let snap = compute_obi(
                black_box(49081),
                black_box(2),
                black_box(&bids),
                black_box(&asks),
            );
            black_box(snap);
        });
    });
}

fn bench_obi_empty_book(c: &mut Criterion) {
    let empty: Vec<DeepDepthLevel> = Vec::new();

    c.bench_function("obi_compute_empty_book", |b| {
        b.iter(|| {
            let snap = compute_obi(
                black_box(49081),
                black_box(2),
                black_box(&empty),
                black_box(&empty),
            );
            black_box(snap);
        });
    });
}

fn bench_obi_wall_detection(c: &mut Criterion) {
    let mut bids = make_levels(24500.0, -0.5, 100);
    bids[5] = DeepDepthLevel {
        price: 24497.5,
        quantity: 50000,
        orders: 1,
    };
    let asks = make_levels(24500.5, 0.5, 1000);

    c.bench_function("obi_compute_with_wall", |b| {
        b.iter(|| {
            let snap = compute_obi(
                black_box(49081),
                black_box(2),
                black_box(&bids),
                black_box(&asks),
            );
            black_box(snap);
        });
    });
}

fn obi_tail_gate() -> Result<(), String> {
    let bids = make_levels(24500.0, -0.5, 1000);
    let asks = make_levels(24500.5, 0.5, 1000);
    let mut wall_bids = make_levels(24500.0, -0.5, 100);
    wall_bids[5] = DeepDepthLevel {
        price: 24497.5,
        quantity: 50000,
        orders: 1,
    };

    let empty: Vec<DeepDepthLevel> = Vec::new();
    let mut gate = tail_gate::Gate::new("obi_compute", "obi_compute")?;
    gate.case("20_levels", |_| {
        let snap = compute_obi(
            black_box(49081),
            black_box(2),
            black_box(&bids),
            black_box(&asks),
        );
        black_box(snap.total_bid_qty) > 0
    });
    gate.case("empty_book", |_| {
        let snap = compute_obi(
            black_box(49081),
            black_box(2),
            black_box(&empty),
            black_box(&empty),
        );
        black_box(snap.total_bid_qty) == 0 && black_box(snap.total_ask_qty) == 0
    });
    gate.case("with_wall", |_| {
        let snap = compute_obi(
            black_box(49081),
            black_box(2),
            black_box(&wall_bids),
            black_box(&asks),
        );
        black_box(snap.max_bid_wall_price) > 0.0
    });
    gate.finish()
}

criterion_group!(
    benches,
    bench_obi_computation,
    bench_obi_empty_book,
    bench_obi_wall_detection,
);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("obi", obi_tail_gate);
}
