//! DHAT zero-allocation ratchet for building one tick's database row (plan
//! ITEM DT, 2026-10-30): `TickWriter::append_tick_with_seq` and
//! `append_tick_quote_with_seq`, the per-tick row build on the frame drain.
//!
//! Each call builds the `TickRow` (price conversions), runs the session-window
//! gate, looks up the contract name and writes one ILP line into the writer's
//! pre-sized buffer. None of it may allocate: at ~5,000 ticks a second an
//! allocation per row would be millions per session on the task that empties
//! the sockets. Pinned at zero across `ticks` rows (Full and Quote shapes, a
//! named and an unnamed contract) and `tick_quotes` rows, for BOTH encoders:
//! the questdb-rs library and our own (`[tick_storage] own_ilp_encoder`,
//! plan ITEM DT, owner 2026-10-30).
//!
//! ⚠ CHANGED 2026-11-06 (plan item PF-4): the drain no longer writes the ILP
//! line; it stages the row (and pins the contract-name table) in a pre-sized,
//! pre-touched batch, and the writer thread writes the text. The gate is the
//! same: zero allocation per tick, now also across a contract-name republish.
//!
//! Companion bench: `benches/tick_row_append.rs`.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::sync::Arc;

use tickvault_common::feed::Feed;
use tickvault_common::tick_types::ParsedTick;
use tickvault_storage::candle_contract_labels::{
    CandleContractLabels, publish_candle_contract_labels,
};
use tickvault_storage::tick_ilp::TickIlpEncoder;
use tickvault_storage::tick_persistence::TickWriter;

mod dhat_support;

const BUDGET_BYTES: u64 = 0;
const BUDGET_BLOCKS: u64 = 0;

/// Rows per measured attempt. Three attempts plus the warm-up stay well inside
/// the writer's 2 MiB pre-sized buffer, so no append regrows it.
const ROWS_PER_ATTEMPT: usize = 1_200;

/// 2026-10-29 10:00:00 IST, IST epoch seconds (how Dhan sends LTT).
const SESSION_IST_SECS: u32 = 1_793_268_000;

fn tick(i: usize) -> ParsedTick {
    let ltt = SESSION_IST_SECS + (i as u32 / 10);
    let fno = i.is_multiple_of(2);
    ParsedTick {
        security_id: 40_000 + (i as u64 % 64),
        exchange_segment_code: if fno { 2 } else { 1 },
        last_traded_price: 245.35 + i as f32 * 0.05,
        last_trade_quantity: 75,
        exchange_timestamp: ltt,
        received_at_nanos: (i64::from(ltt) - 19_800) * 1_000_000_000 + 250_000_000,
        average_traded_price: 244.1,
        volume: 1_250_000 + i as u32,
        total_sell_quantity: 98_250,
        total_buy_quantity: 112_500,
        day_open: 238.05,
        day_close: 240.95,
        day_high: 251.2,
        day_low: 236.6,
        open_interest: if fno { 4_512_300 } else { 0 },
        oi_day_high: if fno { 4_600_125 } else { 0 },
        oi_day_low: if fno { 4_401_000 } else { 0 },
        ..ParsedTick::default()
    }
}

/// Appends `ticks` through `writer`, a third on the `tick_quotes` route,
/// inside the measured window; returns (bytes, blocks).
fn measure_rows(writer: &mut TickWriter, ticks: &[ParsedTick], seq_base: i64) -> (u64, u64) {
    let mut seq = seq_base;
    dhat_support::measure_with_phantom_retry(
        BUDGET_BYTES,
        BUDGET_BLOCKS,
        || {},
        || {
            for (i, t) in ticks.iter().enumerate() {
                seq += 1;
                let appended = if i % 3 == 0 {
                    writer.append_tick_quote_with_seq(t, seq)
                } else {
                    writer.append_tick_with_seq(t, seq)
                };
                std::hint::black_box(appended.is_ok());
            }
        },
    )
}

/// A writer warmed outside the window: first-use statics (counters, the
/// label snapshot, our encoder's f64 scratch buffer) are initialised here,
/// not inside the measurement.
fn warmed_writer(encoder: TickIlpEncoder, ticks: &[ParsedTick]) -> TickWriter {
    let mut writer = TickWriter::for_test_with_encoder(Feed::Dhan, encoder);
    for (i, t) in ticks.iter().take(16).enumerate() {
        writer
            .append_tick_with_seq(t, 1 + i as i64)
            .expect("warm-up row");
        writer
            .append_tick_quote_with_seq(t, 100 + i as i64)
            .expect("warm-up quote row");
    }
    writer
}

/// Non-vacuity: every measured tick became a `ticks` or `tick_quotes` row
/// (none was refused to `feed_aux_packets`, which also counts as pending),
/// and the `tick_quotes` route really ran.
fn assert_rows_landed(writer: &TickWriter, before: usize, encoder: TickIlpEncoder) {
    assert!(
        writer.pending() >= before + ROWS_PER_ATTEMPT,
        "{encoder:?}: the measured appends wrote no rows"
    );
    assert_eq!(
        writer.aux_rows_appended(),
        0,
        "{encoder:?}: a tick was refused by the window"
    );
    assert!(
        writer.quote_rows_appended() >= (ROWS_PER_ATTEMPT / 3) as u64,
        "{encoder:?}: the tick_quotes route wrote no rows"
    );
}

#[test]
fn dhat_tick_row_append_is_zero_allocation() {
    // Names for half the instruments, so both the named and the unnamed
    // `contract` arm run. Published before the window opens.
    let mut labels = CandleContractLabels::default();
    for id in (40_000_i64..40_064).step_by(2) {
        labels.insert((id, "NSE_FNO"), Arc::from("NIFTY-25Nov2026-24500-CE"));
    }
    assert!(publish_candle_contract_labels(labels) > 0);

    let ticks: Vec<ParsedTick> = (0..ROWS_PER_ATTEMPT).map(tick).collect();
    // Both encoders: the questdb-rs library (default) and our own
    // (`[tick_storage] own_ilp_encoder`, plan ITEM DT, owner 2026-10-30).
    let mut library = warmed_writer(TickIlpEncoder::Library, &ticks);
    let mut own = warmed_writer(TickIlpEncoder::Own, &ticks);
    let (lib_before, own_before) = (library.pending(), own.pending());

    let _profiler = dhat::Profiler::builder().testing().build();
    for (encoder, writer, before) in [
        (TickIlpEncoder::Library, &mut library, lib_before),
        (TickIlpEncoder::Own, &mut own, own_before),
    ] {
        let (bytes, blocks) = measure_rows(writer, &ticks, 1_000);
        assert!(
            bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
            "{encoder:?}: the tick row build allocated {bytes} bytes / {blocks} blocks over \
             {ROWS_PER_ATTEMPT} rows. It runs on the frame drain for every tick and must \
             write into the pre-sized buffer only — no String, no Vec, no format!."
        );
        assert_rows_landed(writer, before, encoder);
    }

    // PF-4 (2026-11-06): the drain stages typed rows and PINS the contract-
    // name table each row saw. A publish mid-stream (here, between windows)
    // makes the next row pin the new table: one `Arc` increment, never an
    // allocation. Measured with the table published before the window.
    let mut republished = CandleContractLabels::default();
    for id in (40_001_i64..40_064).step_by(2) {
        republished.insert((id, "NSE_EQ"), Arc::from("RELIANCE"));
    }
    assert!(publish_candle_contract_labels(republished) > 0);
    for (encoder, writer) in [
        (TickIlpEncoder::Library, &mut library),
        (TickIlpEncoder::Own, &mut own),
    ] {
        let before = writer.pending();
        let (bytes, blocks) = measure_rows(writer, &ticks, 100_000);
        assert!(
            bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
            "{encoder:?}: staging across a contract-name republish allocated {bytes} bytes / \
             {blocks} blocks over {ROWS_PER_ATTEMPT} rows; pinning the new table must be one \
             reference-count increment, never an allocation."
        );
        assert!(writer.pending() >= before + ROWS_PER_ATTEMPT);
    }

    // Speed fix 6 (2026-11-17): an aux burst. Ticks stamped 16:30 IST are
    // refused by the window and staged as `feed_aux_packets` SIDE rows (the
    // whole post-close shape), which a pre-sized batch reserves too: no
    // allocation either. Every attempt stages into a FRESH writer (swapped in
    // outside the window), so a side row store that grows on first use
    // allocates on every attempt and cannot hide behind the phantom retry.
    let late: Vec<ParsedTick> = (0..ROWS_PER_ATTEMPT)
        .map(|i| {
            let mut t = tick(i);
            t.exchange_timestamp += 23_400;
            t.received_at_nanos += 23_400 * 1_000_000_000;
            t
        })
        .collect();
    for encoder in [TickIlpEncoder::Library, TickIlpEncoder::Own] {
        let mut fresh: Vec<TickWriter> = (0..3).map(|_| warmed_writer(encoder, &ticks)).collect();
        let writer = std::cell::RefCell::new(fresh.pop().expect("a fresh writer"));
        let mut seq = 200_000_i64;
        let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
            BUDGET_BYTES,
            BUDGET_BLOCKS,
            || {
                if let Some(next) = fresh.pop() {
                    drop(writer.replace(next));
                }
            },
            || {
                let mut w = writer.borrow_mut();
                for t in &late {
                    seq += 1;
                    std::hint::black_box(w.append_tick_with_seq(t, seq).is_ok());
                }
            },
        );
        assert!(
            bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
            "{encoder:?}: staging {ROWS_PER_ATTEMPT} aux side rows allocated {bytes} bytes / \
             {blocks} blocks; the side rows are reserved with the batch."
        );
        assert!(
            writer.borrow().aux_rows_appended() >= ROWS_PER_ATTEMPT as u64,
            "{encoder:?}: the late ticks were not staged as aux rows"
        );
    }

    // Wave-21: CAS snapshot staging (`append_cas_stock` with all 5 depth levels,
    // Code 10 `append_cas_index`, and Code 11 `from_by_name`) plus direct
    // `OwnIlpBuffer` encoding must allocate 0 bytes / 0 blocks.
    tickvault_storage::cas_persistence::prewarm_cas_counters();
    let cas_depth = [tickvault_common::tick_types::MarketDepthLevel {
        bid_quantity: 12_500,
        ask_quantity: 14_250,
        bid_orders: 45,
        ask_orders: 52,
        bid_price: 842.10,
        ask_price: 793.10,
    }; 5];
    let cas_stock = tickvault_storage::cas_persistence::CasStockRow::from_wire(
        1333,
        1,
        1_795_447_800_000_000_000,
        500_001,
        817.80,
        5_137_854,
        3_872_091,
        53_857,
        817.60,
        true,
        cas_depth,
    )
    .expect("valid CAS stock row");
    let cas_idx = tickvault_storage::cas_persistence::CasIndexRow::from_by_id(
        13,
        0,
        1_795_447_800_000_000_000,
        500_002,
        24_852.45,
    )
    .expect("valid CAS index row");
    let mut name_arr = [0u8; tickvault_common::constants::CAS_INDEX_NAME_LEN];
    name_arr[..10].copy_from_slice(b"NIFTY 50?=");
    // Parser replaces ',' and '=' with '?' on the stack before staging.
    name_arr[9] = b'?';
    let cas_idx_name = tickvault_storage::cas_persistence::CasIndexRow::from_by_name(
        0,
        1_795_447_800_000_000_000,
        500_003,
        name_arr,
        10,
        24_852.45,
    )
    .expect("valid CAS index-by-name row");
    for encoder in [TickIlpEncoder::Library, TickIlpEncoder::Own] {
        let mut w = warmed_writer(encoder, &ticks);
        w.append_cas_stock(&cas_stock).expect("warm cas stock");
        w.append_cas_index(&cas_idx).expect("warm cas index");
        w.append_cas_index(&cas_idx_name)
            .expect("warm cas index name");
        let before = w.pending();
        let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
            BUDGET_BYTES,
            BUDGET_BLOCKS,
            || {},
            || {
                for i in 0..256_i64 {
                    if let Some(s) = tickvault_storage::cas_persistence::CasStockRow::from_wire(
                        1333,
                        1,
                        1_795_447_800_000_000_000 + i,
                        600_000 + i,
                        817.80,
                        5_137_854,
                        3_872_091,
                        53_857,
                        817.60,
                        true,
                        cas_depth,
                    ) {
                        std::hint::black_box(w.append_cas_stock(&s).is_ok());
                    }
                    if let Some(ix) = tickvault_storage::cas_persistence::CasIndexRow::from_by_id(
                        13,
                        0,
                        1_795_447_800_000_000_000 + i,
                        700_000 + i,
                        24_852.45,
                    ) {
                        std::hint::black_box(w.append_cas_index(&ix).is_ok());
                    }
                    if let Some(ixn) = tickvault_storage::cas_persistence::CasIndexRow::from_by_name(
                        0,
                        1_795_447_800_000_000_000 + i,
                        800_000 + i,
                        name_arr,
                        10,
                        24_852.45,
                    ) {
                        std::hint::black_box(w.append_cas_index(&ixn).is_ok());
                    }
                }
            },
        );
        assert!(
            bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
            "{encoder:?}: CAS from_wire + recent-ring + staging allocated {bytes} bytes / {blocks} blocks"
        );
        assert!(w.pending() >= before + 768);
    }
    // Wave-25: populate `CandleContractLabels` with >32B labels containing
    // spaces and backslashes so symbol-escaping & contract-lookup paths are
    // measured under DHAT for BOTH `OwnIlpBuffer` and `Library` buffers, plus
    // replay constructors, aux-NaN depth, and drop paths (all 0B / 0 blocks).
    let mut cas_labels = CandleContractLabels::default();
    cas_labels.insert(
        (1333, "NSE_EQ"),
        std::sync::Arc::<str>::from("HDFCBANK EQ SERIES LONG CONTRACT\\LABEL 2026"),
    );
    cas_labels.insert(
        (13, "IDX_I"),
        std::sync::Arc::<str>::from("NIFTY 50 INDEX LONG CONTRACT\\LABEL 2026"),
    );
    let mut nan_depth = cas_depth;
    nan_depth[2].bid_price = f32::NAN;
    nan_depth[2].ask_price = f32::INFINITY;
    let cas_stock_nan = tickvault_storage::cas_persistence::CasStockRow::from_wire(
        1333,
        1,
        1_795_447_800_000_000_000,
        500_004,
        817.80,
        5_137_854,
        3_872_091,
        53_857,
        f32::NAN,
        false,
        nan_depth,
    )
    .expect("valid CAS stock row with NaN aux fields");
    let mut cas_buf = tickvault_storage::tick_ilp::OwnIlpBuffer::new();
    cas_buf.reserve(8_192);
    let mut lib_buf = tickvault_storage::tick_ilp::TickRowBuffer::new(
        tickvault_storage::tick_ilp::TickIlpEncoder::Library,
    );
    lib_buf.reserve(8_192);
    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
        &mut cas_buf,
        "dhan",
        &cas_stock,
        &cas_labels,
    )
    .expect("warm own cas stock encode");
    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
        &mut cas_buf,
        "dhan",
        &cas_stock_nan,
        &cas_labels,
    )
    .expect("warm own cas stock nan encode");
    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
        &mut cas_buf,
        "dhan",
        &cas_idx,
        &cas_labels,
    )
    .expect("warm own cas index encode");
    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
        &mut cas_buf,
        "dhan",
        &cas_idx_name,
        &cas_labels,
    )
    .expect("warm own cas index name encode");
    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
        &mut lib_buf,
        "dhan",
        &cas_stock,
        &cas_labels,
    )
    .expect("warm lib cas stock encode");
    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
        &mut lib_buf,
        "dhan",
        &cas_idx_name,
        &cas_labels,
    )
    .expect("warm lib cas index name encode");
    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        BUDGET_BYTES,
        BUDGET_BLOCKS,
        || {},
        || {
            for i in 0..256_i64 {
                cas_buf.clear();
                lib_buf.clear();
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
                        &mut cas_buf,
                        "dhan",
                        &cas_stock,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
                        &mut cas_buf,
                        "dhan",
                        &cas_stock_nan,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
                        &mut cas_buf,
                        "dhan",
                        &cas_idx,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
                        &mut cas_buf,
                        "dhan",
                        &cas_idx_name,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_stock_row_with_labels(
                        &mut lib_buf,
                        "dhan",
                        &cas_stock,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::append_cas_index_row_with_labels(
                        &mut lib_buf,
                        "dhan",
                        &cas_idx_name,
                        &cas_labels,
                    )
                    .is_ok(),
                );
                // Replay constructors + drop paths (non-finite IEP, non-positive ts)
                std::hint::black_box(
                    tickvault_storage::cas_persistence::CasStockRow::from_wire_replay(
                        1333,
                        1,
                        1_795_447_800_000_000_000 + i,
                        900_000 + i,
                        817.80,
                        10,
                        10,
                        0,
                        817.60,
                        false,
                        cas_depth,
                    )
                    .is_some(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::CasStockRow::from_wire(
                        1333,
                        1,
                        1_795_447_800_000_000_000 + i,
                        900_000 + i,
                        f32::NAN,
                        10,
                        10,
                        0,
                        817.60,
                        false,
                        cas_depth,
                    )
                    .is_none(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::CasIndexRow::from_by_id_replay(
                        13,
                        0,
                        1_795_447_800_000_000_000 + i,
                        950_000 + i,
                        25_000.0,
                    )
                    .is_some(),
                );
                std::hint::black_box(
                    tickvault_storage::cas_persistence::CasIndexRow::from_by_name_replay(
                        0,
                        1_795_447_800_000_000_000 + i,
                        960_000 + i,
                        name_arr,
                        10,
                        25_000.0,
                    )
                    .is_some(),
                );
            }
        },
    );
    assert!(
        bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
        "OwnIlpBuffer + Library CAS encoding (populated labels + aux-NaN + replay + drop paths) allocated {bytes} bytes / {blocks} blocks"
    );
}
