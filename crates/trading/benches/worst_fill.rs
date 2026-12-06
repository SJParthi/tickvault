//! Benchmark: the brutex host's order-side helpers.
//!
//! * `worst_fill/buy_5s_depth`: one buy fill over five fill seconds against a
//!   four-level ask book, deep enough to exhaust it.
//! * `order_price/marketable_limit`: one buy limit with a slot cap and circuit.
//! * `send_queue/push_pop_64`: one push and one pop on a queue held at 63 of
//!   its 64 slots (the deepest sift).
//!
//! After Criterion, under `cargo bench` only, each function is timed one call
//! at a time and p99-gated against `worst_fill`, `order_price`, and
//! `send_queue` in `quality/benchmark-budgets.toml` via `tail_gate`.
//!
//! Run: `cargo bench -p tickvault-trading --bench worst_fill`

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

use std::hint::black_box;

use criterion::{Criterion, criterion_group};

use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::brutex_host::order_price::{DEFAULT_BAND_BPS, marketable_limit};
use tickvault_trading::brutex_host::send_queue::SendQueue;
use tickvault_trading::brutex_host::worst_fill::{
    BookAtDecision, FillParams, FillSchedule, SecondBar, worst_fill,
};

const DECISION: i64 = 33_305;
const SECONDS: [SecondBar; 6] = [
    SecondBar {
        sec: DECISION + 1,
        high_paise: 10_000,
        low_paise: 9_995,
        volume: 400,
    },
    SecondBar {
        sec: DECISION + 2,
        high_paise: 10_005,
        low_paise: 9_995,
        volume: 400,
    },
    SecondBar {
        sec: DECISION + 3,
        high_paise: 10_000,
        low_paise: 9_990,
        volume: 400,
    },
    SecondBar {
        sec: DECISION + 4,
        high_paise: 10_020,
        low_paise: 9_980,
        volume: 400,
    },
    SecondBar {
        sec: DECISION + 5,
        high_paise: 10_000,
        low_paise: 9_995,
        volume: 400,
    },
    SecondBar {
        sec: DECISION + 6,
        high_paise: 10_010,
        low_paise: 9_990,
        volume: 400,
    },
];
const DECISION_BAR: SecondBar = SecondBar {
    sec: DECISION,
    high_paise: 10_010,
    low_paise: 9_990,
    volume: 1_000,
};
const LEVELS: [(i64, u64); 4] = [(10_020, 60), (10_040, 60), (10_060, 60), (10_080, 60)];
const BOOK: BookAtDecision<'static> = BookAtDecision {
    best_paise: 10_000,
    best_qty: 60,
    levels: &LEVELS,
};

fn fill_once(out: &mut FillSchedule) -> u64 {
    let params = FillParams::new(Side::Buy, 450, 5, DECISION, 5);
    match worst_fill(&params, &DECISION_BAR, &SECONDS, Some(&BOOK), out) {
        Ok(s) => s.filled_qty,
        Err(_) => 0,
    }
}

fn limit_once(ltp: i64) -> i64 {
    marketable_limit(
        Side::Buy,
        ltp,
        DEFAULT_BAND_BPS,
        5,
        50,
        Some(600_000),
        Some((9_000, 12_000)),
    )
    .map_or(0, |l| l.price_paise)
}

fn filled_queue() -> SendQueue<u64, 64> {
    let mut q = SendQueue::new();
    for i in 0..63u32 {
        let _ = q.push(u64::from(i), i % 9, 0);
    }
    q
}

fn push_pop(q: &mut SendQueue<u64, 64>, i: u32) -> u64 {
    let _ = q.push(u64::from(i), i % 9, i64::from(i));
    q.pop(i64::from(i)).map_or(0, |(v, w)| v.wrapping_add(w))
}

fn bench_all(c: &mut Criterion) {
    let mut out = FillSchedule::with_capacity(FillSchedule::required_capacity(5, LEVELS.len()));
    assert_eq!(
        fill_once(&mut out),
        450,
        "bench fill must fill (and exhaust the book)"
    );
    c.benchmark_group("worst_fill")
        .bench_function("buy_5s_depth", |b| {
            b.iter(|| black_box(fill_once(&mut out)))
        });

    let mut ltp = 10_000i64;
    assert!(limit_once(ltp) > 0, "bench limit must not be refused");
    c.benchmark_group("order_price")
        .bench_function("marketable_limit", |b| {
            b.iter(|| {
                ltp = 10_000 + (ltp + 7) % 97;
                black_box(limit_once(black_box(ltp)))
            })
        });

    let mut q = filled_queue();
    let mut i = 0u32;
    c.benchmark_group("send_queue")
        .bench_function("push_pop_64", |b| {
            b.iter(|| {
                i = i.wrapping_add(1);
                black_box(push_pop(&mut q, i))
            })
        });
}

fn worst_fill_tail_gate() -> Result<(), String> {
    let mut out = FillSchedule::with_capacity(FillSchedule::required_capacity(5, LEVELS.len()));
    let mut wf_gate = tail_gate::Gate::new("worst_fill", "worst_fill")?;
    wf_gate.case("buy_5s_depth", |_| black_box(fill_once(&mut out)) == 450);

    let mut op_gate = tail_gate::Gate::new("order_price", "order_price")?;
    op_gate.case("marketable_limit", |n| {
        let ltp = 10_000 + (n as i64 % 97);
        black_box(limit_once(black_box(ltp))) > 0
    });

    let mut q = filled_queue();
    let mut sq_gate = tail_gate::Gate::new("send_queue", "send_queue")?;
    sq_gate.case("push_pop_64", |n| {
        let _ = black_box(push_pop(&mut q, n as u32));
        q.len() == 63
    });

    let mut errors = Vec::new();
    for res in [wf_gate.finish(), op_gate.finish(), sq_gate.finish()] {
        if let Err(err) = res {
            errors.push(err);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

criterion_group!(benches, bench_all);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("worst_fill", worst_fill_tail_gate);
}
