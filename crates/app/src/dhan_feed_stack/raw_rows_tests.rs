#![cfg(test)]
//! The offline rebuild makes the rows the live drain makes (Quote 68 step 5).

use super::*;
use proptest::prelude::*;
use tickvault_common::constants as k;
use tickvault_storage::tick_persistence::FlushBatch;

/// 2026-12-28 12:00:00 IST: IST epoch seconds, and the receipt in UTC nanos.
const NOON_IST_SECS: u32 = 1_798_459_200;
const NOON_UTC_NANOS: i64 = 1_798_439_400_000_000_000;
/// 00:00 IST of the day, fold seconds.
const DAY_START: u32 = 1_798_416_000;

/// Dhan sends the trade time as UTC since 2026-11-20.
fn wire_time(ist_secs: u32) -> u32 {
    ist_secs - 19_800
}

fn header(code: u8, len: usize, security_id: u32) -> Vec<u8> {
    let mut p = vec![0_u8; len];
    p[0] = code;
    p[1..3].copy_from_slice(&u16::try_from(len).expect("fits").to_le_bytes());
    p[3] = 2; // NSE_FNO
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p
}

fn quote_packet(security_id: u32, trade_ist_secs: u32, volume: u32) -> Vec<u8> {
    let mut p = header(k::RESPONSE_CODE_QUOTE, k::QUOTE_PACKET_SIZE, security_id);
    p[8..12].copy_from_slice(&101.35_f32.to_le_bytes());
    p[12..14].copy_from_slice(&75_u16.to_le_bytes());
    p[14..18].copy_from_slice(&wire_time(trade_ist_secs).to_le_bytes());
    p[22..26].copy_from_slice(&volume.to_le_bytes());
    p
}

fn full_packet(security_id: u32, trade_ist_secs: u32, volume: u32) -> Vec<u8> {
    let mut p = header(
        k::RESPONSE_CODE_FULL,
        k::FULL_QUOTE_PACKET_SIZE,
        security_id,
    );
    p[k::QUOTE_OFFSET_LTP..k::QUOTE_OFFSET_LTP + 4].copy_from_slice(&101.35_f32.to_le_bytes());
    p[k::QUOTE_OFFSET_LTT..k::QUOTE_OFFSET_LTT + 4]
        .copy_from_slice(&wire_time(trade_ist_secs).to_le_bytes());
    p[22..26].copy_from_slice(&volume.to_le_bytes());
    for level in 0..k::MARKET_DEPTH_LEVELS {
        let at = k::FULL_OFFSET_DEPTH_START + level * k::MARKET_DEPTH_LEVEL_SIZE;
        let step = u32::try_from(level).expect("small") + 1;
        p[at..at + 4].copy_from_slice(&(100 * step).to_le_bytes());
        p[at + 4..at + 8].copy_from_slice(&(200 * step).to_le_bytes());
        let (bid, ask) = (101.0 - step as f32 * 0.05, 101.5 + step as f32 * 0.05);
        p[at + 12..at + 16].copy_from_slice(&bid.to_le_bytes());
        p[at + 16..at + 20].copy_from_slice(&ask.to_le_bytes());
    }
    p
}

/// `(table, capture_seq, ts, security_id)` of one row, in a comparable form.
type RowId = (String, i64, i64, i64);

/// The rows the LIVE drain staged and its writer thread would post, read back
/// from the exact line text.
fn live_rows(frames: &[(u64, i64, bytes::Bytes)]) -> Vec<RowId> {
    let (producer, sink, rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
    // The sink is never run: each frame's batch is read off the queue.
    drop(sink);
    let mut ingest = LiveIngest::new(producer, 64).with_inline_depth(DepthIngest::for_test_book(0));
    let mut out = Vec::new();
    for (seq, receipt, bytes) in frames {
        let frame = CapturedFrame {
            seq: *seq,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: *receipt,
            wal_backed: true,
            bytes: bytes.clone(),
        };
        let _outcome = drain_main_feed_frame(&mut ingest, &frame, *receipt, 1, counters());
        ingest.writer.flush().expect("hand off");
        while let Ok(batch) = rx.try_recv() {
            out.extend(lines_of(&batch));
        }
        if let Some(depth) = ingest.inline_depth.as_mut() {
            depth.writer.take_book_rows(|b| {
                out.push((
                    format!("market_depth_book {}", b.side),
                    b.capture_seq,
                    b.ts_nanos,
                    b.security_id,
                ));
            });
        }
    }
    out.sort();
    out
}

fn lines_of(batch: &FlushBatch) -> Vec<RowId> {
    let field = |line: &str, name: &str| -> i64 {
        line.split(&format!("{name}="))
            .nth(1)
            .and_then(|r| r.split(['i', ',', ' ']).next())
            .and_then(|v| v.parse().ok())
            .expect("field")
    };
    String::from_utf8(batch.encode_ilp_for_test(Feed::Dhan))
        .expect("text")
        .lines()
        .filter(|l| !l.starts_with("feed_aux_packets"))
        .map(|l| {
            let ts = l.rsplit(' ').next().expect("ts");
            (
                l.split(',').next().unwrap_or("").to_owned(),
                field(l, "capture_seq"),
                ts.trim_end_matches('n').parse().expect("ts"),
                field(l, "security_id"),
            )
        })
        .collect()
}

fn rebuilt_rows(frames: &[(u64, i64, bytes::Bytes)]) -> Vec<RowId> {
    let mut source = RawRowSource::new(DAY_START);
    let (mut ticks, mut books) = (Vec::new(), Vec::new());
    for (seq, receipt, bytes) in frames {
        let outcome = source.frame(
            (*seq, *receipt, WalEndpoint::MainFeed, bytes.clone()),
            &mut |t| {
                ticks.push((
                    t.table.to_owned(),
                    t.row.capture_seq,
                    t.row.ts_ist_nanos,
                    t.row.security_id,
                ));
            },
            &mut |b| {
                books.push((
                    format!("market_depth_book {}", b.side),
                    b.capture_seq,
                    b.ts_nanos,
                    b.security_id,
                ));
            },
        );
        assert!(outcome.is_some());
    }
    ticks.append(&mut books);
    ticks.sort();
    ticks
}

#[test]
fn test_a_full_frame_rebuilds_its_tick_its_quote_and_both_book_sides() {
    let mut bytes = full_packet(910_001, NOON_IST_SECS, 100);
    // Nine seconds old on arrival: a repeat quote.
    bytes.extend_from_slice(&quote_packet(910_002, NOON_IST_SECS - 9, 100));
    let frames = [(5_u64 << 17, NOON_UTC_NANOS + 40_000_000, bytes.into())];
    let rows = rebuilt_rows(&frames);
    let tables: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        tables,
        vec![
            "market_depth_book ask",
            "market_depth_book bid",
            "tick_quotes",
            "ticks"
        ]
    );
    assert_eq!(rows[2].1, (5 << 17) + 1, "the second packet of the frame");
    assert_eq!(rows, live_rows(&frames));
}

#[test]
fn test_frame_skips_another_socket_kind() {
    let mut source = RawRowSource::new(DAY_START);
    let skipped = source.frame(
        (1, NOON_UTC_NANOS, WalEndpoint::Depth20, bytes::Bytes::new()),
        &mut |_| panic!("no tick"),
        &mut |_| panic!("no book"),
    );
    assert!(skipped.is_none());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Any mix of packets, stale or fresh, stacked or not: the same rows, with
    /// the same table, number and timestamp, come out of both.
    #[test]
    fn proptest_rebuilt_rows_equal_the_live_drains_rows(
        frames in proptest::collection::vec(
            proptest::collection::vec((0_u32..5, 0_u32..12, any::<bool>()), 1..5),
            1..12,
        ),
    ) {
        let recorded: Vec<(u64, i64, bytes::Bytes)> = frames
            .iter()
            .enumerate()
            .map(|(i, packets)| {
                let mut bytes = Vec::new();
                for (id, age, full) in packets {
                    // Its own contract per age, so no bar ever seals here.
                    let id = 920_000 + id * 100 + age;
                    let traded = NOON_IST_SECS - age;
                    let volume = u32::try_from(i).expect("small") + 1;
                    bytes.extend_from_slice(&if *full {
                        full_packet(id, traded, volume)
                    } else {
                        quote_packet(id, traded, volume)
                    });
                }
                (
                    (i as u64 + 1) << 17,
                    NOON_UTC_NANOS + i as i64 * 1_000_000,
                    bytes.into(),
                )
            })
            .collect();
        let rows = rebuilt_rows(&recorded);
        prop_assert!(!rows.is_empty());
        prop_assert_eq!(rows, live_rows(&recorded));
    }
}
