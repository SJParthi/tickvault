//! Benchmark: OMS hot-path gates (state machine transitions, freeze-limit check,
//! active order-book lookup, and atomic market-halt switch check).
//!
//! Measures O(1) zero-allocation performance with both Criterion median and
//! per-call p99 tail gates against `quality/benchmark-budgets.toml`.

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

use std::hint::black_box;

use chrono::NaiveDate;
use criterion::{Criterion, criterion_group};

use tickvault_common::market_halt::{HaltDay, HaltSource, HaltState, HaltSwitch};
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::freeze::{
    ContractRef, FreezeBook, FreezeRow, FreezeTable, entry_refusal,
};
use tickvault_trading::oms::rate_limiter::OrderRateLimiter;
use tickvault_trading::oms::state_machine::is_valid_transition;
use tickvault_trading::oms::types::{OmsError, PlaceOrderRequest};

/// All valid transitions in the order lifecycle DAG.
const VALID_TRANSITIONS: &[(OrderStatus, OrderStatus)] = &[
    (OrderStatus::Transit, OrderStatus::Pending),
    (OrderStatus::Transit, OrderStatus::Rejected),
    (OrderStatus::Pending, OrderStatus::Confirmed),
    (OrderStatus::Pending, OrderStatus::PartTraded),
    (OrderStatus::Pending, OrderStatus::Traded),
    (OrderStatus::Pending, OrderStatus::Cancelled),
    (OrderStatus::Pending, OrderStatus::Rejected),
    (OrderStatus::Pending, OrderStatus::Expired),
    (OrderStatus::Confirmed, OrderStatus::PartTraded),
    (OrderStatus::Confirmed, OrderStatus::Traded),
    (OrderStatus::Confirmed, OrderStatus::Cancelled),
    (OrderStatus::Confirmed, OrderStatus::Expired),
    (OrderStatus::PartTraded, OrderStatus::Traded),
    (OrderStatus::PartTraded, OrderStatus::Cancelled),
    (OrderStatus::PartTraded, OrderStatus::Expired),
    (OrderStatus::Triggered, OrderStatus::Pending),
    (OrderStatus::Triggered, OrderStatus::Traded),
    (OrderStatus::Triggered, OrderStatus::Cancelled),
    (OrderStatus::Triggered, OrderStatus::Rejected),
];

const FREEZE_BOOK_CONTRACTS: u64 = 256;
const ORDER_BOOK_ACTIVE_ORDERS: usize = 64;
const HALT_BENCH_DAY: i64 = 20_800;
const HALT_BENCH_NOW: i64 = HALT_BENCH_DAY * 86_400 + 36_000;

struct BenchTokenProvider;

impl TokenProvider for BenchTokenProvider {
    fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
        Ok(secrecy::SecretString::from("bench-placeholder"))
    }
}

fn build_freeze_book() -> (FreezeBook, Vec<u64>) {
    let day = NaiveDate::from_ymd_opt(2026, 12, 26).expect("valid bench date");
    let table = FreezeTable::from_rows([
        FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY".to_owned(),
            effective_from: day,
            units: 1_800,
        },
        FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: "BANKNIFTY".to_owned(),
            effective_from: day,
            units: 900,
        },
    ]);
    let ids: Vec<u64> = (50_000..50_000 + FREEZE_BOOK_CONTRACTS).collect();
    let contracts = ids.iter().enumerate().map(|(i, &security_id)| ContractRef {
        security_id,
        segment: ExchangeSegment::NseFno,
        symbol: if i.is_multiple_of(2) {
            "NIFTY"
        } else {
            "BANKNIFTY"
        },
        lot_size: if i.is_multiple_of(2) { 65 } else { 30 },
    });
    let (book, _report) = FreezeBook::build(&table, day, contracts);
    (book, ids)
}

fn build_populated_oms() -> (OrderManagementSystem, Vec<String>) {
    let api_client = OrderApiClient::new(
        reqwest::Client::new(),
        "https://api.dhan.co/v2".to_owned(),
        "100".to_owned(),
    );
    let mut oms = OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(u32::MAX),
        Box::new(BenchTokenProvider),
        "100".to_owned(),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("bench tokio runtime");
    let mut ids = Vec::with_capacity(ORDER_BOOK_ACTIVE_ORDERS);
    for i in 0..ORDER_BOOK_ACTIVE_ORDERS {
        let req = PlaceOrderRequest {
            security_id: 60_000 + i as u64,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 65,
            price: 120.0,
            trigger_price: 0.0,
            lot_size: 65,
            expiry_date: None,
        };
        let order_id = rt
            .block_on(oms.place_order(req))
            .expect("dry-run paper placement");
        ids.push(order_id);
    }
    (oms, ids)
}

fn build_halt_switch() -> HaltSwitch {
    let sw = HaltSwitch::new();
    sw.set_effects(true, true);
    let day = HaltDay {
        day: HALT_BENCH_DAY,
        state: HaltState::Open,
        source: HaltSource::Rule,
        spent_percent: 0,
        crossing: None,
        windows: Vec::new(),
        resume_at: None,
        trading_from: None,
        trades_back: false,
    };
    sw.publish(&day, HALT_BENCH_NOW);
    sw
}

fn bench_valid_transition(c: &mut Criterion) {
    c.bench_function("oms/state_transition", |b| {
        b.iter(|| {
            for &(from, to) in VALID_TRANSITIONS {
                black_box(is_valid_transition(black_box(from), black_box(to)));
            }
        });
    });
}

fn bench_invalid_transition(c: &mut Criterion) {
    c.bench_function("oms/invalid_transition", |b| {
        b.iter(|| {
            // Terminal states: all outgoing transitions are invalid
            black_box(is_valid_transition(
                black_box(OrderStatus::Traded),
                black_box(OrderStatus::Pending),
            ));
            black_box(is_valid_transition(
                black_box(OrderStatus::Rejected),
                black_box(OrderStatus::Pending),
            ));
            black_box(is_valid_transition(
                black_box(OrderStatus::Cancelled),
                black_box(OrderStatus::Pending),
            ));
            black_box(is_valid_transition(
                black_box(OrderStatus::Expired),
                black_box(OrderStatus::Pending),
            ));
        });
    });
}

fn bench_freeze_gate_check(c: &mut Criterion) {
    let (book, ids) = build_freeze_book();
    let mut idx = 0usize;
    c.bench_function("oms/freeze_gate_check", |b| {
        b.iter(|| {
            let i = idx & (ids.len() - 1);
            idx = idx.wrapping_add(1);
            let sec_id = ids[i];
            let (qty, lot) = if i.is_multiple_of(2) {
                (1_300, 65)
            } else {
                (600, 30)
            };
            let limit = book.limit(black_box(sec_id), black_box(ExchangeSegment::NseFno));
            black_box(entry_refusal(
                black_box(limit),
                black_box(qty),
                black_box(lot),
            ))
        });
    });
}

fn bench_order_book_lookup(c: &mut Criterion) {
    let (oms, ids) = build_populated_oms();
    let mut idx = 0usize;
    c.bench_function("oms/order_book_lookup", |b| {
        b.iter(|| {
            let i = idx & (ids.len() - 1);
            idx = idx.wrapping_add(1);
            black_box(oms.order(black_box(ids[i].as_str())).is_some())
        });
    });
}

fn bench_halt_switch_check(c: &mut Criterion) {
    let sw = build_halt_switch();
    c.bench_function("oms/halt_switch_check", |b| {
        b.iter(|| black_box(sw.state_at(black_box(HALT_BENCH_NOW))));
    });
}

fn oms_tail_gate() -> Result<(), String> {
    let mut failures = Vec::new();

    match tail_gate::Gate::new("oms", "oms_state_transition") {
        Ok(mut gate) => {
            gate.case("valid_transition", |n| {
                let (from, to) = VALID_TRANSITIONS[(n as usize) % VALID_TRANSITIONS.len()];
                black_box(is_valid_transition(black_box(from), black_box(to)))
            });
            if let Err(err) = gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match tail_gate::Gate::new("oms_invalid_transition", "oms_invalid_transition") {
        Ok(mut invalid_gate) => {
            const TERMINAL_STATES: [OrderStatus; 4] = [
                OrderStatus::Traded,
                OrderStatus::Rejected,
                OrderStatus::Cancelled,
                OrderStatus::Expired,
            ];
            invalid_gate.case("invalid_transition", |n| {
                let from = TERMINAL_STATES[(n as usize) & 3];
                !black_box(is_valid_transition(
                    black_box(from),
                    black_box(OrderStatus::Pending),
                ))
            });
            if let Err(err) = invalid_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match tail_gate::Gate::new("oms_freeze_gate_check", "oms_freeze_gate_check") {
        Ok(mut freeze_gate) => {
            let (book, freeze_ids) = build_freeze_book();
            freeze_gate.case("entry_accept", |n| {
                let i = (n as usize) & (freeze_ids.len() - 1);
                let (qty, lot) = if i.is_multiple_of(2) {
                    (1_300, 65)
                } else {
                    (600, 30)
                };
                let limit =
                    book.limit(black_box(freeze_ids[i]), black_box(ExchangeSegment::NseFno));
                black_box(entry_refusal(
                    black_box(limit),
                    black_box(qty),
                    black_box(lot),
                ))
                .is_none()
            });
            if let Err(err) = freeze_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match tail_gate::Gate::new("oms_order_book_lookup", "oms_order_book_lookup") {
        Ok(mut lookup_gate) => {
            let (oms, order_ids) = build_populated_oms();
            lookup_gate.case("active_hit", |n| {
                let i = (n as usize) & (order_ids.len() - 1);
                black_box(oms.order(black_box(order_ids[i].as_str()))).is_some()
            });
            if let Err(err) = lookup_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match tail_gate::Gate::new("oms_halt_switch_check", "oms_halt_switch_check") {
        Ok(mut halt_gate) => {
            let sw = build_halt_switch();
            halt_gate.case("open_fresh", |_| {
                black_box(sw.state_at(black_box(HALT_BENCH_NOW))) == HaltState::Open
            });
            if let Err(err) = halt_gate.finish() {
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

criterion_group!(
    benches,
    bench_valid_transition,
    bench_invalid_transition,
    bench_freeze_gate_check,
    bench_order_book_lookup,
    bench_halt_switch_check
);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("oms", oms_tail_gate);
}
