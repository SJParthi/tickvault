//! Criterion + per-call p99 tail-gate benchmark for Wave-19B DhanHQ v2.6
//! CAS snapshot ILP encoding (`cas_snapshots` table, `OwnIlpBuffer`).
//!
//! Budget key: `cas_ilp_encode` in `quality/benchmark-budgets.toml` (`< 1_000 ns`
//! per row, median and p99).
//!
//! Run: `cargo bench --bench cas_ilp_encode -p tickvault-storage`

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group};

use tickvault_common::constants::{CAS_INDEX_NAME_LEN, MARKET_DEPTH_LEVELS};
use tickvault_common::tick_types::MarketDepthLevel;
use tickvault_storage::candle_contract_labels::CandleContractLabels;
use tickvault_storage::cas_persistence::{
    CasIndexRow, CasStockRow, append_cas_index_row_with_labels, append_cas_stock_row_with_labels,
    prewarm_cas_counters,
};
use tickvault_storage::tick_ilp::OwnIlpBuffer;

#[path = "../../core/benches/support/tail_gate.rs"]
mod tail_gate;

const BUDGET_KEY: &str = "cas_ilp_encode";

fn sample_stock_row() -> CasStockRow {
    let mut depth = [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS];
    depth[0] = MarketDepthLevel {
        bid_quantity: 100_000,
        ask_quantity: 95_000,
        bid_orders: 42,
        ask_orders: 38,
        bid_price: 842.10,
        ask_price: 793.10,
    };
    depth[4] = MarketDepthLevel {
        bid_quantity: 1_802_786,
        ask_quantity: 2_318_926,
        bid_orders: 696,
        ask_orders: 203,
        bid_price: -0.01,
        ask_price: -0.01,
    };
    CasStockRow::from_wire(
        1333,
        1,
        1_795_447_800_000_000_000,
        42,
        817.80,
        5_137_854,
        3_872_091,
        53_857,
        817.60,
        true,
        depth,
    )
    .expect("valid stock CAS row")
}

fn sample_index_id_row() -> CasIndexRow {
    CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 43, 24_852.45)
        .expect("valid index id CAS row")
}

fn sample_index_name_row() -> CasIndexRow {
    let mut name = [0u8; CAS_INDEX_NAME_LEN];
    let bytes = b"Nifty 50";
    name[..bytes.len()].copy_from_slice(bytes);
    CasIndexRow::from_by_name(
        0,
        1_795_447_800_000_000_000,
        44,
        name,
        bytes.len() as u8,
        24_852.45,
    )
    .expect("valid index name CAS row")
}

fn sample_labels() -> CandleContractLabels {
    let mut labels = CandleContractLabels::default();
    labels.insert((1333, "NSE_EQ"), Arc::from("HDFCBANK"));
    labels.insert((13, "IDX_I"), Arc::from("NIFTY"));
    labels
}

fn cas_ilp_encode(c: &mut Criterion) {
    prewarm_cas_counters();
    let stock = sample_stock_row();
    let idx_id = sample_index_id_row();
    let idx_name = sample_index_name_row();
    let labels = sample_labels();
    let mut buf = OwnIlpBuffer::new();
    buf.reserve(4_096);

    let mut group = c.benchmark_group("cas_ilp_encode");
    group.bench_function("stock_row", |b| {
        b.iter(|| {
            buf.clear();
            let ok = append_cas_stock_row_with_labels(
                &mut buf,
                "dhan",
                black_box(&stock),
                black_box(&labels),
            )
            .is_ok();
            black_box((ok, buf.len()))
        });
    });
    group.bench_function("index_id_row", |b| {
        b.iter(|| {
            buf.clear();
            let ok = append_cas_index_row_with_labels(
                &mut buf,
                "dhan",
                black_box(&idx_id),
                black_box(&labels),
            )
            .is_ok();
            black_box((ok, buf.len()))
        });
    });
    group.bench_function("index_name_row", |b| {
        b.iter(|| {
            buf.clear();
            let ok = append_cas_index_row_with_labels(
                &mut buf,
                "dhan",
                black_box(&idx_name),
                black_box(&labels),
            )
            .is_ok();
            black_box((ok, buf.len()))
        });
    });
    group.finish();
}

fn tail_gate() -> Result<(), String> {
    prewarm_cas_counters();
    let mut gate = tail_gate::Gate::new("cas_ilp_encode", BUDGET_KEY)?;
    let stock = sample_stock_row();
    let idx_id = sample_index_id_row();
    let idx_name = sample_index_name_row();
    let labels = sample_labels();
    let mut buf = OwnIlpBuffer::new();
    buf.reserve(4_096);

    gate.case("stock_row", |_| {
        buf.clear();
        append_cas_stock_row_with_labels(&mut buf, "dhan", black_box(&stock), black_box(&labels))
            .is_ok()
    });
    gate.case("index_id_row", |_| {
        buf.clear();
        append_cas_index_row_with_labels(&mut buf, "dhan", black_box(&idx_id), black_box(&labels))
            .is_ok()
    });
    gate.case("index_name_row", |_| {
        buf.clear();
        append_cas_index_row_with_labels(&mut buf, "dhan", black_box(&idx_name), black_box(&labels))
            .is_ok()
    });
    gate.finish()
}

criterion_group!(benches, cas_ilp_encode);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    tail_gate::run_under_bench("cas_ilp_encode", tail_gate);
}
