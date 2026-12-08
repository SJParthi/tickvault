//! Benchmark: DhanHQ v2.6 CAS binary packet parser latency (Codes 9, 10, 11).
//!
//! Enforces O(1) sub-50 ns p99 parsing budget (`cas_parser` in
//! `quality/benchmark-budgets.toml`) across Code 9 (128B stock CAS with crossed
//! book + `-0.01` ATO sentinel), Code 10 (12B live index value), and Code 11
//! (33B swapped-header index name).

use std::hint::black_box;

use criterion::{Criterion, criterion_group};

use tickvault_common::constants::{
    CAS_INDEX_NAME_PACKET_SIZE, CAS_INDEX_VALUE_PACKET_SIZE, CAS_STOCK_PACKET_SIZE,
    EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ, RESPONSE_CODE_CAS_INDEX_NAME,
    RESPONSE_CODE_CAS_INDEX_VALUE, RESPONSE_CODE_CAS_STOCK,
};
use tickvault_core::parser::dispatcher::dispatch_frame_uncounted;

#[path = "support/batched_tail_gate.rs"]
mod batched_tail_gate;

const BUDGET_KEY: &str = "cas_parser";
const BATCH_CALLS: usize = 128;
const BATCH_SAMPLES: usize = 20_000;

fn build_cas_stock_packet() -> [u8; CAS_STOCK_PACKET_SIZE] {
    let mut buf = [0u8; CAS_STOCK_PACKET_SIZE];
    buf[0] = RESPONSE_CODE_CAS_STOCK;
    buf[1..3].copy_from_slice(&(CAS_STOCK_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_NSE_EQ;
    buf[4..8].copy_from_slice(&1333u32.to_le_bytes());
    buf[8..12].copy_from_slice(&817.80_f32.to_le_bytes());
    buf[12..16].copy_from_slice(&5_137_854_i32.to_le_bytes());
    buf[16..20].copy_from_slice(&3_872_091_i32.to_le_bytes());
    let base = 20 + 4 * 20;
    buf[base + 12..base + 16].copy_from_slice(&(-0.01_f32).to_le_bytes());
    buf[base + 16..base + 20].copy_from_slice(&(-0.01_f32).to_le_bytes());
    buf[120..124].copy_from_slice(&53_857_i32.to_le_bytes());
    buf[124..128].copy_from_slice(&817.60_f32.to_le_bytes());
    buf
}

fn build_cas_index_value_packet() -> [u8; CAS_INDEX_VALUE_PACKET_SIZE] {
    let mut buf = [0u8; CAS_INDEX_VALUE_PACKET_SIZE];
    buf[0] = RESPONSE_CODE_CAS_INDEX_VALUE;
    buf[1..3].copy_from_slice(&(CAS_INDEX_VALUE_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_IDX_I;
    buf[4..8].copy_from_slice(&13u32.to_le_bytes());
    buf[8..12].copy_from_slice(&25_349.65_f32.to_le_bytes());
    buf
}

fn build_cas_index_name_packet() -> [u8; CAS_INDEX_NAME_PACKET_SIZE] {
    let mut buf = [0u8; CAS_INDEX_NAME_PACKET_SIZE];
    buf[0..2].copy_from_slice(&(CAS_INDEX_NAME_PACKET_SIZE as u16).to_le_bytes());
    buf[2] = RESPONSE_CODE_CAS_INDEX_NAME;
    buf[3] = EXCHANGE_SEGMENT_IDX_I;
    buf[4..12].copy_from_slice(b"NIFTY 50");
    buf[25..33].copy_from_slice(&25_349.65_f64.to_le_bytes());
    buf
}

fn bench_cas_parser(c: &mut Criterion) {
    let stock = build_cas_stock_packet();
    let idx_val = build_cas_index_value_packet();
    let idx_name = build_cas_index_name_packet();

    let mut group = c.benchmark_group("cas_parser");
    group.bench_function("code9_stock_128b", |b| {
        b.iter(|| dispatch_frame_uncounted(black_box(&stock), black_box(0)));
    });
    group.bench_function("code10_index_value_12b", |b| {
        b.iter(|| dispatch_frame_uncounted(black_box(&idx_val), black_box(0)));
    });
    group.bench_function("code11_index_name_33b_swapped", |b| {
        b.iter(|| dispatch_frame_uncounted(black_box(&idx_name), black_box(0)));
    });
    group.finish();
}

fn cas_parser_tail_gate() -> Result<(), String> {
    let stock = build_cas_stock_packet();
    let idx_val = build_cas_index_value_packet();
    let idx_name = build_cas_index_name_packet();

    let mut gate = batched_tail_gate::BatchedGate::new("cas_parser", BUDGET_KEY)?;
    gate.case("code9_stock_128b", BATCH_CALLS, BATCH_SAMPLES, |_| {
        black_box(dispatch_frame_uncounted(black_box(&stock), black_box(0))).is_ok()
    });
    gate.case("code10_index_value_12b", BATCH_CALLS, BATCH_SAMPLES, |_| {
        black_box(dispatch_frame_uncounted(black_box(&idx_val), black_box(0))).is_ok()
    });
    gate.case(
        "code11_index_name_33b_swapped",
        BATCH_CALLS,
        BATCH_SAMPLES,
        |_| black_box(dispatch_frame_uncounted(black_box(&idx_name), black_box(0))).is_ok(),
    );
    gate.finish()
}

criterion_group!(benches, bench_cas_parser);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    batched_tail_gate::run_under_bench("cas_parser", cas_parser_tail_gate);
}
