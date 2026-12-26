//! Benchmark: binary tick parser + depth header + order-update JSON parser latency.
//!
//! Measures `dispatch_frame()` (ticker / quote / LTT-armed / empty error),
//! `parse_full_packet()` (162B code-8 Full packet), `parse_depth_header()`
//! (12B depth-20/200 header), and `parse_order_update()` (Dhan order-update JSON).
//! Budgets from `quality/benchmark-budgets.toml`.

use std::hint::black_box;

use criterion::{Criterion, criterion_group};

use tickvault_common::constants::{
    DEEP_DEPTH_FEED_CODE_BID, DEEP_DEPTH_HEADER_SIZE, FULL_OFFSET_DEPTH_START,
    FULL_QUOTE_PACKET_SIZE, MARKET_DEPTH_LEVEL_SIZE, QUOTE_PACKET_SIZE, RESPONSE_CODE_FULL,
    RESPONSE_CODE_QUOTE, RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE,
};
use tickvault_core::parser::depth::parse_depth_header;
use tickvault_core::parser::dispatcher::dispatch_frame;
use tickvault_core::parser::full_packet::parse_full_packet;
use tickvault_core::parser::header::parse_header;
use tickvault_core::parser::order_update::parse_order_update;

#[path = "support/batched_tail_gate.rs"]
mod batched_tail_gate;

const BUDGET_KEY: &str = "dispatch_frame";
const BATCH_CALLS: usize = 128;
const BATCH_SAMPLES: usize = 20_000;
const ORDER_UPDATE_BATCH_CALLS: usize = 1;
const ORDER_UPDATE_BATCH_SAMPLES: usize = 5_000;

/// Realistic Dhan live order-update WebSocket JSON payload (TRADED fill).
const ORDER_UPDATE_JSON: &str = r#"{"Data":{"Exchange":"NSE","Segment":"D","SecurityId":"49081","ClientId":"100","OrderNo":"1126122600001","ExchOrderNo":"2226122600001","Product":"I","TxnType":"B","OrderType":"LMT","Validity":"DAY","Quantity":65,"TradedQty":65,"RemainingQuantity":0,"Price":123.45,"TriggerPrice":0.0,"TradedPrice":123.40,"AvgTradedPrice":123.40,"Status":"TRADED","Symbol":"NIFTY","DisplayName":"NIFTY 26DEC 24500 CE","CorrelationId":"tv-corr-001","Remarks":"","ReasonDescription":"","OrderDateTime":"2026-12-26 09:15:01","ExchOrderTime":"2026-12-26 09:15:01","LastUpdatedTime":"2026-12-26 09:15:01","Instrument":"OPTIDX","LotSize":65,"StrikePrice":24500.0,"ExpiryDate":"2026-12-26","OptType":"CE","Isin":"","DiscQuantity":0,"DiscQtyRem":0,"LegNo":1,"ProductName":"INTRADAY","refLtp":123.40,"tickSize":0.05,"Series":"","GoodTillDaysDate":"","AlgoId":"","Multiplier":1,"AlgoOrdNo":"","Source":"P"}}"#;

/// Build a minimal valid binary packet.
fn build_packet(response_code: u8, size: usize, segment: u8, security_id: u32) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    buf[0] = response_code;
    buf[1..3].copy_from_slice(&(size as u16).to_le_bytes());
    buf[3] = segment;
    buf[4..8].copy_from_slice(&security_id.to_le_bytes());
    buf
}

/// Build a complete 162-byte code-8 Full packet with LTP, volume, OI, OHLC, and 5 depth levels.
fn build_full_packet() -> Vec<u8> {
    let mut buf = build_packet(RESPONSE_CODE_FULL, FULL_QUOTE_PACKET_SIZE, 2, 49_081);
    buf[8..12].copy_from_slice(&123.45_f32.to_le_bytes()); // LTP
    buf[12..14].copy_from_slice(&65_u16.to_le_bytes()); // LTQ
    buf[14..18].copy_from_slice(&1_795_152_600_u32.to_le_bytes()); // LTT
    buf[18..22].copy_from_slice(&122.90_f32.to_le_bytes()); // ATP
    buf[22..26].copy_from_slice(&250_000_u32.to_le_bytes()); // volume
    buf[26..30].copy_from_slice(&50_000_u32.to_le_bytes()); // total_sell_qty
    buf[30..34].copy_from_slice(&55_000_u32.to_le_bytes()); // total_buy_qty
    buf[34..38].copy_from_slice(&1_200_000_u32.to_le_bytes()); // OI
    buf[38..42].copy_from_slice(&1_250_000_u32.to_le_bytes()); // OI day high
    buf[42..46].copy_from_slice(&1_100_000_u32.to_le_bytes()); // OI day low
    buf[46..50].copy_from_slice(&120.0_f32.to_le_bytes()); // open
    buf[50..54].copy_from_slice(&119.5_f32.to_le_bytes()); // close
    buf[54..58].copy_from_slice(&126.0_f32.to_le_bytes()); // high
    buf[58..62].copy_from_slice(&118.0_f32.to_le_bytes()); // low
    for i in 0..5 {
        let base = FULL_OFFSET_DEPTH_START + i * MARKET_DEPTH_LEVEL_SIZE;
        buf[base..base + 4].copy_from_slice(&((1000 - i * 100) as u32).to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&((1100 - i * 100) as u32).to_le_bytes());
        buf[base + 8..base + 10].copy_from_slice(&((10 - i) as u16).to_le_bytes());
        buf[base + 10..base + 12].copy_from_slice(&((12 - i) as u16).to_le_bytes());
        buf[base + 12..base + 16].copy_from_slice(&(123.40_f32 - i as f32 * 0.05).to_le_bytes());
        buf[base + 16..base + 20].copy_from_slice(&(123.45_f32 + i as f32 * 0.05).to_le_bytes());
    }
    buf
}

/// Build a valid 12-byte depth-feed header (depth-20 bid packet for security 49081).
fn build_depth_header() -> [u8; DEEP_DEPTH_HEADER_SIZE] {
    let mut buf = [0u8; DEEP_DEPTH_HEADER_SIZE];
    buf[0..2].copy_from_slice(&332_u16.to_le_bytes()); // 12 + 20 * 16
    buf[2] = DEEP_DEPTH_FEED_CODE_BID;
    buf[3] = 2; // NSE_FNO
    buf[4..8].copy_from_slice(&49_081_u32.to_le_bytes());
    buf[8..12].copy_from_slice(&20_u32.to_le_bytes());
    buf
}

fn bench_ticker_parse(c: &mut Criterion) {
    let packet = build_packet(RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE, 2, 42);
    c.bench_function("dispatch_frame/ticker", |b| {
        b.iter(|| dispatch_frame(black_box(&packet), black_box(0)));
    });
}

fn bench_quote_parse(c: &mut Criterion) {
    let packet = build_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE, 2, 42);
    c.bench_function("dispatch_frame/quote", |b| {
        b.iter(|| dispatch_frame(black_box(&packet), black_box(0)));
    });
}

/// The Dhan trade-time correction after the 2026-11-20 00:00 IST cutover
/// (scope lock 2026-11-21): an index ticker whose raw UTC time is corrected by
/// +19,800 s, a pure function of `(raw, receipt)` with no table. The key keeps
/// its name ("armed" = on the corrected path). Before the cutover the
/// correction is one compare (the two benches above use receipt 0).
fn bench_ticker_parse_ltt_armed(c: &mut Criterion) {
    // 2026-11-20 11:00:00 IST as a UTC receipt; raw time = UTC (the 20 Nov shape).
    let receipt: i64 = 1_795_152_600 * 1_000_000_000;
    let mut packet = build_packet(RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE, 0, 13);
    packet[12..16].copy_from_slice(&1_795_152_600u32.to_le_bytes());
    c.bench_function("dispatch_frame/ticker_ltt_armed", |b| {
        b.iter(|| dispatch_frame(black_box(&packet), black_box(receipt)));
    });
}

fn bench_invalid_empty(c: &mut Criterion) {
    c.bench_function("dispatch_frame/empty_error", |b| {
        b.iter(|| dispatch_frame(black_box(&[]), black_box(0)));
    });
}

fn bench_parse_full_packet(c: &mut Criterion) {
    let packet = build_full_packet();
    let header = parse_header(&packet).expect("valid full packet header");
    c.bench_function("parse_full_packet/full_162b", |b| {
        b.iter(|| parse_full_packet(black_box(&packet), black_box(&header), black_box(0)));
    });
}

fn bench_parse_depth_header(c: &mut Criterion) {
    let hdr = build_depth_header();
    c.bench_function("parse_depth_header/depth_12b", |b| {
        b.iter(|| parse_depth_header(black_box(&hdr)));
    });
}

fn bench_parse_order_update(c: &mut Criterion) {
    c.bench_function("parse_order_update/traded_json", |b| {
        b.iter(|| parse_order_update(black_box(ORDER_UPDATE_JSON)));
    });
}

fn tick_parser_tail_gate() -> Result<(), String> {
    let ticker = build_packet(RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE, 2, 42);
    let quote = build_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE, 2, 42);
    let receipt: i64 = 1_795_152_600 * 1_000_000_000;
    let mut armed = build_packet(RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE, 0, 13);
    armed[12..16].copy_from_slice(&1_795_152_600u32.to_le_bytes());
    let full = build_full_packet();
    let full_header = parse_header(&full).map_err(|e| format!("parse_header: {e}"))?;
    let depth_hdr = build_depth_header();

    let mut failures = Vec::new();

    match batched_tail_gate::BatchedGate::new("dispatch_frame", BUDGET_KEY) {
        Ok(mut gate) => {
            gate.case("ticker", BATCH_CALLS, BATCH_SAMPLES, |_| {
                black_box(dispatch_frame(black_box(&ticker), black_box(0))).is_ok()
            });
            gate.case("quote", BATCH_CALLS, BATCH_SAMPLES, |_| {
                black_box(dispatch_frame(black_box(&quote), black_box(0))).is_ok()
            });
            gate.case("ticker_ltt_armed", BATCH_CALLS, BATCH_SAMPLES, |_| {
                black_box(dispatch_frame(black_box(&armed), black_box(receipt))).is_ok()
            });
            gate.case("empty_error", BATCH_CALLS, BATCH_SAMPLES, |_| {
                black_box(dispatch_frame(black_box(&[]), black_box(0))).is_err()
            });
            if let Err(err) = gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match batched_tail_gate::BatchedGate::new("parse_full_packet", "parse_full_packet") {
        Ok(mut full_gate) => {
            full_gate.case("full_162b", BATCH_CALLS, BATCH_SAMPLES, |_| {
                matches!(
                    black_box(parse_full_packet(
                        black_box(&full),
                        black_box(&full_header),
                        black_box(0),
                    )),
                    Ok((tick, _)) if tick.security_id == 49_081
                )
            });
            if let Err(err) = full_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match batched_tail_gate::BatchedGate::new("parse_depth_header", "parse_depth_header") {
        Ok(mut depth_gate) => {
            depth_gate.case("depth_12b", BATCH_CALLS, BATCH_SAMPLES, |_| {
                matches!(
                    black_box(parse_depth_header(black_box(&depth_hdr))),
                    Ok(h) if h.security_id == 49_081 && h.response_code == DEEP_DEPTH_FEED_CODE_BID
                )
            });
            if let Err(err) = depth_gate.finish() {
                failures.push(err);
            }
        }
        Err(err) => failures.push(err),
    }

    match batched_tail_gate::BatchedGate::new("parse_order_update", "parse_order_update") {
        Ok(mut order_gate) => {
            order_gate.case(
                "traded_json",
                ORDER_UPDATE_BATCH_CALLS,
                ORDER_UPDATE_BATCH_SAMPLES,
                |_| {
                    matches!(
                        black_box(parse_order_update(black_box(ORDER_UPDATE_JSON))),
                        Ok(u) if u.order_no == "1126122600001" && u.traded_qty == 65
                    )
                },
            );
            if let Err(err) = order_gate.finish() {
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
    bench_ticker_parse,
    bench_quote_parse,
    bench_ticker_parse_ltt_armed,
    bench_invalid_empty,
    bench_parse_full_packet,
    bench_parse_depth_header,
    bench_parse_order_update
);

fn main() {
    benches();
    Criterion::default().configure_from_args().final_summary();
    batched_tail_gate::run_under_bench("dispatch_frame", tick_parser_tail_gate);
}
