//! DHAT allocation tests — enforce zero-allocation on the hot path.
//!
//! These tests verify Principle #1: "Zero allocation on hot path".
//! They use DHAT (Dynamic Heap Analysis Tool) to count heap allocations
//! during critical parsing and dispatch operations.
//!
//! If any hot-path function allocates, these tests fail — mechanically
//! enforcing the zero-allocation invariant.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

mod dhat_support;

use tickvault_common::constants::{
    EXCHANGE_SEGMENT_NSE_FNO, FULL_QUOTE_PACKET_SIZE, MARKET_DEPTH_PACKET_SIZE, QUOTE_PACKET_SIZE,
    TICKER_PACKET_SIZE,
};

// ---------------------------------------------------------------------------
// Helpers — build valid binary packets for each type
// ---------------------------------------------------------------------------

#[allow(clippy::arithmetic_side_effects)]
fn make_ticker_bytes(security_id: u32, ltp: f32, ltt: u32) -> Vec<u8> {
    let mut buf = vec![0u8; TICKER_PACKET_SIZE];
    buf[0] = 2; // RESPONSE_CODE_TICKER
    buf[1..3].copy_from_slice(&(TICKER_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_NSE_FNO;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    buf[8..12].copy_from_slice(&ltp.to_le_bytes());
    buf[12..16].copy_from_slice(&ltt.to_le_bytes());
    buf
}

#[allow(clippy::arithmetic_side_effects)]
fn make_quote_bytes(security_id: u32) -> Vec<u8> {
    let mut buf = vec![0u8; QUOTE_PACKET_SIZE];
    buf[0] = 4; // RESPONSE_CODE_QUOTE
    buf[1..3].copy_from_slice(&(QUOTE_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_NSE_FNO;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    // LTP at offset 8
    buf[8..12].copy_from_slice(&100.0_f32.to_le_bytes());
    buf
}

#[allow(clippy::arithmetic_side_effects)]
fn make_depth_bytes(security_id: u32) -> Vec<u8> {
    let mut buf = vec![0u8; MARKET_DEPTH_PACKET_SIZE];
    buf[0] = 3; // RESPONSE_CODE_MARKET_DEPTH
    buf[1..3].copy_from_slice(&(MARKET_DEPTH_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_NSE_FNO;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    // LTP at offset 8
    buf[8..12].copy_from_slice(&250.5_f32.to_le_bytes());
    // Depth levels: fill with valid finite f32 prices
    for level in 0..5 {
        let base = 12 + level * 20;
        // bid_qty, ask_qty
        buf[base..base + 4].copy_from_slice(&100_u32.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&100_u32.to_le_bytes());
        // bid_orders, ask_orders
        buf[base + 8..base + 10].copy_from_slice(&10_u16.to_le_bytes());
        buf[base + 10..base + 12].copy_from_slice(&10_u16.to_le_bytes());
        // bid_price, ask_price
        let bid = 249.0_f32 + level as f32;
        let ask = 251.0_f32 + level as f32;
        buf[base + 12..base + 16].copy_from_slice(&bid.to_le_bytes());
        buf[base + 16..base + 20].copy_from_slice(&ask.to_le_bytes());
    }
    buf
}

#[allow(clippy::arithmetic_side_effects)]
fn make_full_bytes(security_id: u32) -> Vec<u8> {
    let mut buf = vec![0u8; FULL_QUOTE_PACKET_SIZE];
    buf[0] = 8; // RESPONSE_CODE_FULL
    buf[1..3].copy_from_slice(&(FULL_QUOTE_PACKET_SIZE as u16).to_le_bytes());
    buf[3] = EXCHANGE_SEGMENT_NSE_FNO;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    // LTP at offset 8
    buf[8..12].copy_from_slice(&300.0_f32.to_le_bytes());
    // Depth starts at offset 62 for full packet
    for level in 0..5 {
        let base = 62 + level * 20;
        if base + 20 <= buf.len() {
            buf[base..base + 4].copy_from_slice(&100_u32.to_le_bytes());
            buf[base + 4..base + 8].copy_from_slice(&100_u32.to_le_bytes());
            buf[base + 8..base + 10].copy_from_slice(&10_u16.to_le_bytes());
            buf[base + 10..base + 12].copy_from_slice(&10_u16.to_le_bytes());
            let bid = 299.0_f32 + level as f32;
            let ask = 301.0_f32 + level as f32;
            buf[base + 12..base + 16].copy_from_slice(&bid.to_le_bytes());
            buf[base + 16..base + 20].copy_from_slice(&ask.to_le_bytes());
        }
    }
    buf
}

#[allow(clippy::arithmetic_side_effects)]
fn make_cas_stock_bytes(security_id: u32) -> Vec<u8> {
    let len = tickvault_common::constants::CAS_STOCK_PACKET_SIZE as u16;
    let mut buf = vec![0u8; usize::from(len)];
    buf[0] = tickvault_common::constants::RESPONSE_CODE_CAS_STOCK;
    buf[1..3].copy_from_slice(&len.to_le_bytes());
    buf[3] = tickvault_common::constants::EXCHANGE_SEGMENT_NSE_EQ;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    buf[8..12].copy_from_slice(&817.80_f32.to_le_bytes());
    buf[12..16].copy_from_slice(&5_137_854_i32.to_le_bytes());
    buf[16..20].copy_from_slice(&3_872_091_i32.to_le_bytes());
    // Level 4 carries the -0.01 ATO sentinel
    let base = 20 + 4 * 20;
    buf[base + 12..base + 16].copy_from_slice(&(-0.01_f32).to_le_bytes());
    buf[base + 16..base + 20].copy_from_slice(&(-0.01_f32).to_le_bytes());
    buf[120..124].copy_from_slice(&53_857_i32.to_le_bytes());
    buf[124..128].copy_from_slice(&817.60_f32.to_le_bytes());
    buf
}

fn make_cas_index_value_bytes(security_id: u32) -> Vec<u8> {
    let len = tickvault_common::constants::CAS_INDEX_VALUE_PACKET_SIZE as u16;
    let mut buf = vec![0u8; usize::from(len)];
    buf[0] = tickvault_common::constants::RESPONSE_CODE_CAS_INDEX_VALUE;
    buf[1..3].copy_from_slice(&len.to_le_bytes());
    buf[3] = tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    buf[8..12].copy_from_slice(&25_349.65_f32.to_le_bytes());
    buf
}

fn make_cas_index_name_bytes() -> Vec<u8> {
    let len = tickvault_common::constants::CAS_INDEX_NAME_PACKET_SIZE as u16;
    let mut buf = vec![0u8; usize::from(len)];
    buf[0..2].copy_from_slice(&len.to_le_bytes());
    buf[2] = tickvault_common::constants::RESPONSE_CODE_CAS_INDEX_NAME;
    buf[3] = tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;
    buf[4..12].copy_from_slice(b"NIFTY 50");
    buf[25..33].copy_from_slice(&25_349.65_f64.to_le_bytes());
    buf
}

// ---------------------------------------------------------------------------
// DHAT Test — single profiler, all checks in one test (DHAT allows one profiler per process)
// ---------------------------------------------------------------------------

/// Verify zero allocations across all hot-path parser functions.
///
/// DHAT only allows a single profiler per process, so we consolidate all
/// allocation checks into one test. Each section pre-allocates its data,
/// then measures the dispatch_frame call in isolation.
#[test]
fn dhat_all_parsers_zero_alloc() {
    let _profiler = dhat::Profiler::builder().testing().build();

    // Pre-allocate ALL packets before measuring anything
    let ticker_pkt = make_ticker_bytes(52432, 245.50, 1_700_000_000);
    let quote_pkt = make_quote_bytes(52432);
    let depth_pkt = make_depth_bytes(52432);
    let full_pkt = make_full_bytes(52432);
    let cas_stock_pkt = make_cas_stock_bytes(1333);
    let cas_idx_val_pkt = make_cas_index_value_bytes(13);
    let cas_idx_name_pkt = make_cas_index_name_bytes();
    let cas_stock_trunc = cas_stock_pkt[..cas_stock_pkt.len() - 1].to_vec();
    let cas_idx_val_trunc = cas_idx_val_pkt[..cas_idx_val_pkt.len() - 1].to_vec();
    let cas_idx_name_trunc = cas_idx_name_pkt[..cas_idx_name_pkt.len() - 1].to_vec();
    let mut cas_idx_name_blank = cas_idx_name_pkt.clone();
    cas_idx_name_blank[4..25].fill(0);
    let unknown_opcode = [99u8; 33];
    let burst_pkts: Vec<Vec<u8>> = (0..100)
        .map(|i| make_ticker_bytes(50000 + i, 100.0 + i as f32, 1_700_000_000 + i))
        .collect();
    let empty: &[u8] = &[];

    // Pre-register every Counter handle. The `metrics::counter!()` macro
    // with labels allocates a Vec<Label> on first call per label set; the
    // dispatcher caches the resolved handle in a OnceLock so subsequent
    // calls are zero-allocation. Without this prewarm, the first call to
    // each label arm (ticker/quote/depth/full/cas/unknown) would allocate.
    tickvault_core::parser::prewarm_dispatcher_counters();

    // ---- Measure: all allocations from here must be zero ----
    // 2026-07-09: measured via the bounded phantom-retry helper (roaming
    // 4-block cross-thread flake on 2-core CI runners — see
    // dhat_support/mod.rs). Budget UNCHANGED: exactly 0 blocks.
    let (_, allocs_during) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            // 1. Ticker parse
            assert!(tickvault_core::parser::dispatch_frame(&ticker_pkt, 0).is_ok());

            // 2. Quote parse
            assert!(tickvault_core::parser::dispatch_frame(&quote_pkt, 0).is_ok());

            // 3. Market depth — retired v1 response code 3 (replaced by Full
            //    code 8 in v2). dispatch_frame now REJECTS it; the rejection path
            //    must also be zero-allocation.
            assert!(tickvault_core::parser::dispatch_frame(&depth_pkt, 0).is_err());

            // 4. Full packet parse
            assert!(tickvault_core::parser::dispatch_frame(&full_pkt, 0).is_ok());

            // 5. CAS stock (Code 9), CAS index value (Code 10), swapped-header CAS index name (Code 11)
            assert!(tickvault_core::parser::dispatch_frame(&cas_stock_pkt, 0).is_ok());
            assert!(tickvault_core::parser::dispatch_frame(&cas_idx_val_pkt, 0).is_ok());
            assert!(tickvault_core::parser::dispatch_frame(&cas_idx_name_pkt, 0).is_ok());
            assert!(tickvault_core::parser::dispatch_frame(&cas_idx_name_blank, 0).is_ok());

            // 6. Burst: 100 ticker parses
            for pkt in &burst_pkts {
                assert!(tickvault_core::parser::dispatch_frame(pkt, 0).is_ok());
            }

            // 7. Error paths: empty frame + unknown opcode + truncated CAS Code 9/10/11 frames
            assert!(tickvault_core::parser::dispatch_frame(empty, 0).is_err());
            assert!(tickvault_core::parser::dispatch_frame(&unknown_opcode, 0).is_err());
            assert!(tickvault_core::parser::dispatch_frame(&cas_stock_trunc, 0).is_err());
            assert!(tickvault_core::parser::dispatch_frame(&cas_idx_val_trunc, 0).is_err());
            assert!(tickvault_core::parser::dispatch_frame(&cas_idx_name_trunc, 0).is_err());
        },
    );

    assert_eq!(
        allocs_during, 0,
        "hot-path parsers allocated {} blocks — PRINCIPLE #1 VIOLATED.\n\
         Breakdown: ticker + quote + depth + full + cas(9/10/11 valid + malformed) + 100-burst + error path\n\
         All dispatch_frame calls must be zero-allocation.",
        allocs_during
    );
}
