//! Order-runtime dry-run PR (2026-07-14) — Criterion benchmarks for the
//! order-runtime mark-forward tap (`order_runtime::MarkForwarder`).
//! 2026-07-17 truth-sync: the mark source is the Groww per-minute REST
//! legs' persist-confirm points (re-homed 2026-07-16 — the live-bridge
//! per-tick source died with #1581); the hot-path-grade budgets are KEPT
//! as ratchets so a future higher-rate source needs no re-budget.
//!
//! Three targets, budget key `order_gate_mark_forward` in
//! `quality/benchmark-budgets.toml` (substring-matches all three ids):
//!   - `order_gate/mark_forward_disarmed` — the DOMINANT per-mark path
//!     (no positions / no pending paper orders): one `Relaxed` load.
//!   - `order_gate/mark_forward_armed_full` — the backpressure drop arm:
//!     bounded `try_send` against a full channel + static-key counter.
//!   - `order_gate/mark_forward_armed_accept` — the armed accepted arm
//!     (send/drain steady state — tokio mpsc block reuse).
//!
//! Companion zero-alloc evidence: `tests/dhat_mark_forward.rs`.
//!
//! Run: `cargo bench --bench order_gate -p tickvault-app`

use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use criterion::{Criterion, criterion_group};

use tickvault_app::order_runtime::MarkForwarder;

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

const BUDGET_KEY: &str = "order_gate_mark_forward";

fn bench_mark_forward(c: &mut Criterion) {
    // Disarmed: the dominant per-mark cost — a single Relaxed load.
    {
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(false)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        c.bench_function("order_gate/mark_forward_disarmed", |b| {
            let mut i: u32 = 0;
            b.iter(|| {
                i = i.wrapping_add(37);
                forwarder.mark_forward(
                    black_box(u64::from(i % 8)),
                    black_box((i % 3) as u8),
                    black_box(100.5),
                );
            });
        });
    }

    // Armed + full channel: the backpressure drop arm (counted, never
    // blocking). Channel filled once; every iteration takes the Full path.
    {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        for i in 0..4_u32 {
            forwarder.mark_forward(u64::from(i), 0, 1.0);
        }
        c.bench_function("order_gate/mark_forward_armed_full", |b| {
            let mut i: u32 = 0;
            b.iter(|| {
                i = i.wrapping_add(37);
                forwarder.mark_forward(
                    black_box(u64::from(i % 8)),
                    black_box((i % 3) as u8),
                    black_box(100.5),
                );
            });
        });
    }

    // Armed + accepted: send/drain steady state (a same-thread try_recv
    // keeps depth ~0 so tokio's block list is reused, mirroring the live
    // runtime's batch-drain consumer).
    {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8192);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        c.bench_function("order_gate/mark_forward_armed_accept", |b| {
            let mut i: u32 = 0;
            b.iter(|| {
                i = i.wrapping_add(37);
                forwarder.mark_forward(
                    black_box(u64::from(i % 8)),
                    black_box((i % 3) as u8),
                    black_box(100.5),
                );
                let _ = black_box(rx.try_recv());
            });
        });
    }
}

fn order_gate_tail_gate() -> Result<(), String> {
    let mut gate = tail_gate::Gate::new("order_gate", BUDGET_KEY)?;

    {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(false)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        gate.case("mark_forward_disarmed", |n| {
            forwarder.mark_forward(black_box(n % 8), black_box((n % 3) as u8), black_box(100.5));
            forwarder.dropped.load(Ordering::Relaxed) == 0
        });
        if rx.try_recv().is_ok() {
            return Err(
                "order_gate/mark_forward_disarmed unexpectedly enqueued a mark".to_string(),
            );
        }
    }

    {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        for i in 0..4_u32 {
            forwarder.mark_forward(u64::from(i), 0, 1.0);
        }
        gate.case("mark_forward_armed_full", |n| {
            forwarder.mark_forward(black_box(n % 8), black_box((n % 3) as u8), black_box(100.5));
            forwarder.dropped.load(Ordering::Relaxed) == n + 1
        });
    }

    {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8192);
        let forwarder = MarkForwarder {
            marks_wanted: Arc::new(AtomicBool::new(true)),
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        gate.case("mark_forward_armed_accept", |n| {
            forwarder.mark_forward(black_box(n % 8), black_box((n % 3) as u8), black_box(100.5));
            black_box(rx.try_recv()).is_ok()
        });
    }

    gate.finish()
}

criterion_group!(benches, bench_mark_forward);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("order_gate", order_gate_tail_gate);
}
