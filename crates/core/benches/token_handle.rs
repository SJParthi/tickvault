//! Benchmark: TokenHandle (ArcSwap) read latency.
//!
//! Measures `handle.load()` performance for JWT token reads on the hot path.
//! AUTH-GAP-01: Every tick processor reads the current JWT via `handle.load()`.
//! Budget: < 50ns per read (same tier as registry.get()).

use std::hint::black_box;
use std::sync::Arc;

use arc_swap::ArcSwap;
use criterion::{Criterion, criterion_group};

#[path = "support/batched_tail_gate.rs"]
mod batched_tail_gate;

const BUDGET_KEY: &str = "token_handle";
const BATCH_CALLS: usize = 128;
const BATCH_SAMPLES: usize = 20_000;

/// Simulates the `TokenHandle` type used in auth module:
/// `Arc<ArcSwap<Option<TokenState>>>` — here simplified to `Option<String>`.
type TokenHandle = Arc<ArcSwap<Option<String>>>;

fn bench_token_handle_load(c: &mut Criterion) {
    let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(Some(
        "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzUxMiJ9.test-jwt-token".to_string(),
    ))));

    // Warmup: first load initializes hazard pointer (one-time per thread).
    let _warmup = handle.load();

    c.bench_function("token_handle/load", |b| {
        b.iter(|| {
            let guard = handle.load();
            let token = guard.as_ref().as_ref();
            black_box(token);
        });
    });
}

fn bench_token_handle_load_none(c: &mut Criterion) {
    let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
    let _warmup = handle.load();

    c.bench_function("token_handle/load_none", |b| {
        b.iter(|| {
            let guard = handle.load();
            let is_some = guard.as_ref().is_some();
            black_box(is_some);
        });
    });
}

fn bench_token_handle_clone_arc(c: &mut Criterion) {
    let handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(Some(
        "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzUxMiJ9.test-jwt-token".to_string(),
    ))));

    c.bench_function("token_handle/clone_arc", |b| {
        b.iter(|| {
            let cloned = Arc::clone(&handle);
            black_box(cloned);
        });
    });
}

fn token_handle_tail_gate() -> Result<(), String> {
    let some_handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(Some(
        "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzUxMiJ9.test-jwt-token".to_string(),
    ))));
    let none_handle: TokenHandle = Arc::new(ArcSwap::new(Arc::new(None)));
    let _w1 = some_handle.load();
    let _w2 = none_handle.load();

    let mut gate = batched_tail_gate::BatchedGate::new("token_handle", BUDGET_KEY)?;
    gate.case("load", BATCH_CALLS, BATCH_SAMPLES, |_| {
        let guard = some_handle.load();
        black_box(guard.as_ref().as_ref()).is_some()
    });
    gate.case("load_none", BATCH_CALLS, BATCH_SAMPLES, |_| {
        let guard = none_handle.load();
        black_box(guard.as_ref().is_none())
    });
    gate.case("clone_arc", BATCH_CALLS, BATCH_SAMPLES, |_| {
        let cloned = black_box(Arc::clone(&some_handle));
        Arc::strong_count(&cloned) >= 2
    });
    gate.finish()
}

criterion_group!(
    benches,
    bench_token_handle_load,
    bench_token_handle_load_none,
    bench_token_handle_clone_arc
);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    batched_tail_gate::run_under_bench("token_handle", token_handle_tail_gate);
}
