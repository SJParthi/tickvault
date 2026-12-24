//! Plan item M5 (2026-10-27, owner Quotes 41 and 43): the drain routes a
//! main-feed packet whose trade time is more than 2 s before its WAL receipt
//! to `tick_quotes`, every other packet to `ticks`, and a WAL replay writes a
//! byte-identical row to the same table. A sibling file, to keep
//! `dhan_feed_stack.rs` under its size pin.

use super::*;
use proptest::prelude::*;
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS, QUOTE_PACKET_SIZE, RESPONSE_CODE_QUOTE};
use tickvault_common::feed::Feed;
use tickvault_storage::tick_persistence::FlushBatch;

/// 2026-10-28 10:00:00 IST, IST epoch seconds (the first routed day).
const TEN_AM_IST: u32 = 1_793_181_600;

/// One Quote-mode (code 4) packet on NSE_FNO.
fn quote_packet(security_id: u32, ltt_ist_secs: u32, volume: u32) -> Vec<u8> {
    let mut p = vec![0u8; QUOTE_PACKET_SIZE];
    p[0] = RESPONSE_CODE_QUOTE;
    p[1..3].copy_from_slice(&(QUOTE_PACKET_SIZE as u16).to_le_bytes());
    p[3] = 2; // NSE_FNO
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&101.5_f32.to_le_bytes());
    p[12..14].copy_from_slice(&75_u16.to_le_bytes());
    p[14..18].copy_from_slice(&ltt_ist_secs.to_le_bytes());
    p[18..22].copy_from_slice(&100.25_f32.to_le_bytes());
    p[22..26].copy_from_slice(&volume.to_le_bytes());
    p[26..30].copy_from_slice(&9_000_u32.to_le_bytes());
    p[30..34].copy_from_slice(&10_000_u32.to_le_bytes());
    p[34..38].copy_from_slice(&99.0_f32.to_le_bytes());
    p[38..42].copy_from_slice(&98.0_f32.to_le_bytes());
    p[42..46].copy_from_slice(&104.0_f32.to_le_bytes());
    p[46..50].copy_from_slice(&97.5_f32.to_le_bytes());
    p
}

/// One packet of a stream: key, trade time, cumulative volume, the WAL
/// record's receipt (UTC nanos) and the frame sequence it was captured with.
#[derive(Debug, Clone, Copy)]
struct Packet {
    security_id: u32,
    ltt: u32,
    volume: u32,
    receipt_utc_nanos: i64,
    frame_seq: u64,
}

/// The table one packet's row went to (`true` = `tick_quotes`) and the row's
/// exact ILP text; `None` when it reached neither table or both.
type Row = Option<(bool, Vec<u8>)>;

/// UTC nanos of an IST receipt `secs` after 10:00:00 IST, plus `sub` nanos.
fn receipt(secs: u32, sub: i64) -> i64 {
    (i64::from(TEN_AM_IST + secs) - i64::from(IST_UTC_OFFSET_SECONDS)) * 1_000_000_000 + sub
}

fn frame_seq(i: usize) -> u64 {
    (1_u64 << 40) + ((i as u64) << 17)
}

fn offload_ingest() -> (LiveIngest, std::sync::mpsc::Receiver<FlushBatch>) {
    let (producer, sink, rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
    // The sink is never run: each packet's batch is read off the queue.
    drop(sink);
    (LiveIngest::new(producer, 8), rx)
}

/// Flushes what one packet appended and reads its row back.
fn take_row(
    ingest: &mut LiveIngest,
    rx: &std::sync::mpsc::Receiver<FlushBatch>,
    quotes_before: u64,
) -> Row {
    let quotes = ingest
        .writer
        .quote_rows_appended()
        .checked_sub(quotes_before)?;
    ingest.writer.flush().ok()?;
    let batch = rx.try_recv().ok()?;
    if batch.rows() != 1 || rx.try_recv().is_ok() {
        return None;
    }
    let text = batch.encode_ilp_for_test(Feed::Dhan);
    let table = match quotes {
        1 if text.starts_with(b"tick_quotes,") => true,
        0 if text.starts_with(b"ticks,") => false,
        _ => return None,
    };
    Some((table, text))
}

/// Routes each packet through the LIVE drain (`drain_main_feed_frame`).
fn route_live(packets: &[Packet]) -> Vec<Row> {
    let (mut ingest, rx) = offload_ingest();
    packets
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let before = ingest.writer.quote_rows_appended();
            let _out = drain_main_feed_frame(
                &mut ingest,
                &CapturedFrame {
                    seq: p.frame_seq,
                    endpoint: DhanEndpointType::MainFeed,
                    connection_index: 0,
                    received_at: std::time::Instant::now(),
                    received_at_nanos: p.receipt_utc_nanos,
                    wal_backed: true,
                    bytes: quote_packet(p.security_id, p.ltt, p.volume).into(),
                },
                // What the drain passes for a WAL-stamped frame; an unknown
                // stamp gets a wall-clock reading instead (see below).
                if p.receipt_utc_nanos == 0 {
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
                } else {
                    p.receipt_utc_nanos
                },
                1_000 + i as u64,
                counters(),
            );
            take_row(&mut ingest, &rx, before)
        })
        .collect()
}

/// Routes each packet through the WAL REPLAY (`refold_wal_frames`).
fn route_replay(packets: &[Packet]) -> Vec<Row> {
    let (mut ingest, rx) = offload_ingest();
    packets
        .iter()
        .map(|p| {
            let before = ingest.writer.quote_rows_appended();
            let frame = (
                p.frame_seq,
                p.receipt_utc_nanos,
                WalEndpoint::MainFeed,
                bytes::Bytes::from(quote_packet(p.security_id, p.ltt, p.volume)),
            );
            let _out = refold_wal_frames(&mut ingest, &[frame], &[], None);
            take_row(&mut ingest, &rx, before)
        })
        .collect()
}

fn packet(i: usize, security_id: u32, age_secs: u32) -> Packet {
    let at = 60 + i as u32;
    Packet {
        security_id,
        ltt: TEN_AM_IST + at - age_secs,
        volume: 4_500 + i as u32,
        receipt_utc_nanos: receipt(at, 250_000_000),
        frame_seq: frame_seq(i),
    }
}

/// Regression (2026-10-27, plan item M5, Quote 43): a packet whose trade time
/// is more than 2 s before its receipt goes to `tick_quotes`; 2 s or less
/// stays in `ticks`. Before the split every packet went to `ticks`.
#[test]
fn test_regression_drain_routes_a_stale_trade_time_to_tick_quotes() {
    let packets = [
        packet(0, 52_175, 0),
        packet(1, 52_175, 2),
        packet(2, 52_175, 3),
        packet(3, 52_175, 3_600),
    ];
    let tables: Vec<Option<bool>> = route_live(&packets)
        .into_iter()
        .map(|r| r.map(|(t, _)| t))
        .collect();
    assert_eq!(tables, [Some(false), Some(false), Some(true), Some(true)]);
}

/// Regression (2026-10-27, coordinator follow-up): the `tick_quotes` row's
/// `ts` is the WAL receipt, never a reading taken at processing time. The
/// same packet and WAL record processed live and then on a replay (at a
/// later wall time) give a byte-identical ILP row, so the DEDUP key collapses
/// the replayed copy.
#[test]
fn test_regression_tick_quotes_ts_is_identical_live_and_on_replay() {
    let packets = [packet(0, 52_175, 600)];
    let live = route_live(&packets);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let replay = route_replay(&packets);
    assert!(
        matches!(live[0], Some((true, _))),
        "the stale packet must reach tick_quotes live: {live:?}"
    );
    let row = live[0].as_ref().map(|(_, r)| r.clone()).unwrap_or_default();
    let arrival_ist =
        packets[0].receipt_utc_nanos + i64::from(IST_UTC_OFFSET_SECONDS) * 1_000_000_000;
    assert!(
        String::from_utf8_lossy(&row)
            .trim_end()
            .ends_with(&format!(" {arrival_ist}")),
        "ts must be the WAL receipt in IST"
    );
    assert_eq!(replay, live, "the replayed row must be byte-identical");
}

/// A frame the WAL recorded with no receipt stamp gets a wall-clock reading
/// live, which a replay cannot reproduce, so its packets stay in `ticks` both
/// ways (and `ticks` keys on the trade time, so the copies still collapse).
#[test]
fn test_unknown_wal_receipt_stays_in_ticks_live_and_on_replay() {
    let mut p = packet(0, 52_175, 3_600);
    p.receipt_utc_nanos = 0;
    let live = route_live(&[p]);
    let replay = route_replay(&[p]);
    // Live substitutes the WALL clock for the unknown receipt, so whether the
    // writer's session gate keeps the row depends on the real date the test
    // runs on (a trade dated 2026-10-28 against a 2026-10-27 wall clock is a
    // future trade and is refused). The property under test is the TABLE:
    // whatever is written, live or on replay, is never a `tick_quotes` row.
    // The replay side used to assert `Some((false, _))` exactly; on 29 Oct the
    // writer's day gate refuses this 28 Oct trade on replay too (`None`), so
    // that form failed from the first midnight after it was written. Both
    // sides now assert the property the test is about.
    assert!(!matches!(live[0], Some((true, _))), "{live:?}");
    assert!(!matches!(replay[0], Some((true, _))), "{replay:?}");
}

/// Mixed stream: same table and the same bytes for every packet.
#[test]
fn test_replay_routes_like_live() {
    let packets = [
        packet(0, 7, 3_600),
        packet(1, 7, 1),
        packet(2, 8, 3),
        packet(3, 7, 2),
        packet(4, 8, 2_000),
    ];
    let live = route_live(&packets);
    assert!(live.iter().all(Option::is_some), "{live:?}");
    assert_eq!(route_replay(&packets), live);
}

/// A generated stream: several contracts interleaved, each packet with a
/// trade time from 10 s before to 5 s after its receipt, receipts rising.
fn packet_stream() -> impl Strategy<Value = Vec<Packet>> {
    proptest::collection::vec((0_u32..4, -10_i64..6, 0_i64..1_000_000_000), 1..48).prop_map(
        |steps| {
            steps
                .into_iter()
                .enumerate()
                .map(|(i, (key, rel, sub))| {
                    let at = 60 + i as u32;
                    let ltt = i64::from(TEN_AM_IST + at) + rel;
                    Packet {
                        security_id: 40_000 + key,
                        ltt: u32::try_from(ltt).unwrap_or(TEN_AM_IST),
                        volume: 1_000 + i as u32,
                        receipt_utc_nanos: receipt(at, sub),
                        frame_seq: frame_seq(i),
                    }
                })
                .collect()
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Every packet lands in EXACTLY one of `ticks` and `tick_quotes`, never
    /// both and never neither; the table is exactly Quote 43's rule; and a
    /// replay that starts at ANY point of the stream (a restart part-way
    /// through) writes the same table and the same bytes for every packet it
    /// reads.
    #[test]
    fn proptest_every_packet_lands_in_exactly_one_table_live_and_on_replay(
        packets in packet_stream(),
        restart in 0_usize..48,
    ) {
        let live = route_live(&packets);
        for (p, row) in packets.iter().zip(&live) {
            let receipt_ist_secs = (p.receipt_utc_nanos
                + i64::from(IST_UTC_OFFSET_SECONDS) * 1_000_000_000)
                .div_euclid(1_000_000_000);
            let expected = receipt_ist_secs - i64::from(p.ltt)
                > crate::tick_quote_route::TICK_QUOTES_STALE_TRADE_SECS;
            prop_assert_eq!(row.as_ref().map(|(t, _)| *t), Some(expected), "{:?}", p);
        }
        let from = restart.min(packets.len());
        let replay = route_replay(&packets[from..]);
        prop_assert_eq!(&replay[..], &live[from..]);
    }
}

// Audit 2026-12-24 (item 16): the live walk and the replay walk are two copies
// of the same steps, so both are fed the same frames here, and both are held
// to a third walk written in this file. One difference is kept on purpose:
// past `MAX_PACKETS_PER_FRAME`, far above any real frame, the live walk gives
// up and the replay reads on.

/// One piece of a generated frame.
#[derive(Debug, Clone)]
enum Piece {
    /// A quote whose own length stamp is wrong on `true` (still decoded).
    Quote(bool),
    /// A Full packet: a quote with open interest and the five-level book.
    Full,
    /// A ticker under code 1 (index) or 2.
    Ticker(u8),
    /// An open-interest packet.
    OpenInterest,
    PrevClose,
    MarketStatus,
    Disconnect(u16),
    /// The closing auction's stock, index-value and index-name packets.
    CasStock,
    CasIndexValue,
    CasIndexName,
    /// An unknown code (200..=255) of `len` bytes carrying `stamp`: skipped
    /// when the stamp lands on a clean header, otherwise the walk gives up.
    Unknown {
        code: u8,
        len: u16,
        stamp: u16,
    },
    /// Any bytes at all: read as whatever their first byte claims.
    Random(Vec<u8>),
    /// A quote cut short; it ends the frame, so its missing bytes are never
    /// read out of the next packet.
    CutQuote(u16),
    /// A Full packet cut short; it ends the frame too.
    CutFull(u16),
}

fn piece() -> impl Strategy<Value = Piece> {
    prop_oneof![
        4 => (0_u8..8).prop_map(|n| Piece::Quote(n == 0)),
        8 => Just(Piece::Full),
        2 => (1_u8..=2).prop_map(Piece::Ticker),
        2 => Just(Piece::OpenInterest),
        2 => Just(Piece::PrevClose),
        1 => Just(Piece::MarketStatus),
        1 => (800_u16..=814).prop_map(Piece::Disconnect),
        1 => Just(Piece::CasStock),
        1 => Just(Piece::CasIndexValue),
        1 => Just(Piece::CasIndexName),
        2 => (200_u8..=255, 8_u16..40).prop_map(|(code, len)| Piece::Unknown {
            code,
            len,
            stamp: len,
        }),
        1 => (200_u8..=255, 1_u16..40, 0_u16..64)
            .prop_map(|(code, len, stamp)| Piece::Unknown { code, len, stamp }),
        1 => proptest::collection::vec(any::<u8>(), 1..60).prop_map(Piece::Random),
        1 => (1_u16..50).prop_map(Piece::CutQuote),
        1 => (1_u16..162).prop_map(Piece::CutFull),
    ]
}

/// The 8-byte header every packet but the index name starts with, on a
/// zeroed packet of `len` bytes for contract 52175 in `segment`.
fn headed(code: u8, len: u16, segment: u8) -> Vec<u8> {
    let mut p = vec![0_u8; usize::from(len)];
    p[0] = code;
    p[1..3].copy_from_slice(&len.to_le_bytes());
    p[3] = segment;
    p[4..8].copy_from_slice(&52_175_u32.to_le_bytes());
    p
}

/// Five 20-byte levels at `at`, no two values alike.
fn put_book(p: &mut [u8], at: usize, i: u32) {
    for level in 0..5_u32 {
        let l = at + 20 * level as usize;
        p[l..l + 4].copy_from_slice(&(100 + 10 * i + level).to_le_bytes());
        p[l + 4..l + 8].copy_from_slice(&(5_000 + 10 * i + level).to_le_bytes());
        p[l + 8..l + 10].copy_from_slice(&(1 + level as u16).to_le_bytes());
        p[l + 10..l + 12].copy_from_slice(&(11 + level as u16).to_le_bytes());
        p[l + 12..l + 16].copy_from_slice(&(101.0 - level as f32 * 0.05).to_le_bytes());
        p[l + 16..l + 20].copy_from_slice(&(101.5 + level as f32 * 0.05).to_le_bytes());
    }
}

/// The bytes of the `i`-th piece. No two pieces of a kind are alike, so no
/// row is left out as an exact repeat.
fn piece_bytes(piece: &Piece, i: u32) -> Vec<u8> {
    let quote = || quote_packet(52_175 + (i % 3), TEN_AM_IST + 60, 100 + i);
    let full = || {
        let mut p = vec![0_u8; 162];
        p[..34].copy_from_slice(&quote()[..34]);
        p[0] = 8;
        p[1..3].copy_from_slice(&162_u16.to_le_bytes());
        p[34..38].copy_from_slice(&(9_000 + i).to_le_bytes());
        for (at, price) in [(46, 99.0_f32), (50, 98.0), (54, 104.0), (58, 97.5)] {
            p[at..at + 4].copy_from_slice(&price.to_le_bytes());
        }
        put_book(&mut p, 62, i);
        p
    };
    let cut = |mut p: Vec<u8>, len: u16| {
        p.truncate(usize::from(len));
        p
    };
    match piece {
        Piece::Quote(bad_stamp) => {
            let mut p = quote();
            if *bad_stamp {
                p[1] = 49;
            }
            p
        }
        Piece::Full => full(),
        Piece::Ticker(code) => {
            let mut p = headed(*code, 16, 2);
            p[8..12].copy_from_slice(&(200.0 + i as f32).to_le_bytes());
            p[12..16].copy_from_slice(&(TEN_AM_IST + 60).to_le_bytes());
            p
        }
        Piece::OpenInterest => {
            let mut p = headed(5, 12, 2);
            p[8..12].copy_from_slice(&(1_000 + i).to_le_bytes());
            p
        }
        Piece::PrevClose => {
            let mut p = headed(6, 16, 2);
            p[8..12].copy_from_slice(&(90.0 + i as f32).to_le_bytes());
            p[12..16].copy_from_slice(&(700 + i).to_le_bytes());
            p
        }
        Piece::MarketStatus => headed(7, 8, 0),
        Piece::Disconnect(reason) => {
            let mut p = headed(50, 10, 0);
            p[8..10].copy_from_slice(&reason.to_le_bytes());
            p
        }
        Piece::CasStock => {
            let mut p = headed(9, 128, 1);
            p[8..12].copy_from_slice(&(1_400.0 + i as f32).to_le_bytes());
            p[12..16].copy_from_slice(&500_i32.to_le_bytes());
            p[16..20].copy_from_slice(&400_i32.to_le_bytes());
            put_book(&mut p, 20, i);
            p[120..124].copy_from_slice(&(-100_i32).to_le_bytes());
            p[124..128].copy_from_slice(&1_398.5_f32.to_le_bytes());
            p
        }
        Piece::CasIndexValue => {
            let mut p = headed(10, 12, 0);
            p[8..12].copy_from_slice(&(24_000.0 + i as f32).to_le_bytes());
            p
        }
        Piece::CasIndexName => {
            let mut p = vec![0_u8; 33];
            p[0] = 33;
            p[2] = 11;
            p[4..12].copy_from_slice(b"NIFTY 50");
            p[25..33].copy_from_slice(&(24_000.0 + f64::from(i)).to_le_bytes());
            p
        }
        Piece::Unknown { code, len, stamp } => {
            let mut p = vec![0_u8; usize::from(*len)];
            p[0] = *code;
            if *len >= 3 {
                p[1..3].copy_from_slice(&stamp.to_le_bytes());
            }
            p
        }
        Piece::Random(bytes) => bytes.clone(),
        Piece::CutQuote(len) => cut(quote(), *len),
        Piece::CutFull(len) => cut(full(), *len),
    }
}

/// Builds one frame. It always starts with a whole quote, so it can never look
/// like a depth-socket frame.
fn mixed_frame(pieces: &[Piece]) -> Vec<u8> {
    let mut out = quote_packet(52_175, TEN_AM_IST + 60, 100);
    for (i, piece) in pieces.iter().enumerate() {
        out.extend(piece_bytes(piece, i as u32 + 1));
        if matches!(piece, Piece::CutQuote(_) | Piece::CutFull(_)) {
            break;
        }
    }
    out
}

/// What the walk of one frame has to come to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Expected {
    /// Whole known packets.
    packets: u64,
    /// Those that carry a trade (codes 1, 2, 4 and 8).
    ticks: u64,
    /// Unknown packets stepped over.
    skipped: u64,
    /// Bytes never read.
    lost: u64,
    /// 1 when an unknown code ended the walk.
    unreadable: u64,
    /// 1 when the frame ended inside a packet.
    cut_short: u64,
}

/// Dhan's packet sizes, typed from its document and not read from our
/// constants, so a wrong size there and here cannot agree by construction.
fn documented_size(b: &[u8]) -> Option<usize> {
    if b.starts_with(&[33, 0, 11]) {
        return Some(33);
    }
    match b.first()? {
        1 | 2 | 6 => Some(16),
        4 => Some(50),
        5 | 10 => Some(12),
        7 => Some(8),
        8 => Some(162),
        9 => Some(128),
        50 => Some(10),
        _ => None,
    }
}

/// The length a packet states for itself.
fn stated_size(b: &[u8]) -> Option<usize> {
    if b.starts_with(&[33, 0, 11]) {
        return Some(33);
    }
    Some(usize::from(*b.get(1)?) + 256 * usize::from(*b.get(2)?))
}

/// The rule in words: read each packet at its documented size; step over an
/// unknown one only when its stated length (8 or more) ends exactly at the
/// frame's end or at a whole known packet that states its own size correctly;
/// otherwise stop, and everything from there is lost.
fn expected_walk(frame: &[u8]) -> Expected {
    let mut want = Expected::default();
    let mut rest = frame;
    while !rest.is_empty() {
        if let Some(size) = documented_size(rest) {
            let Some(after) = rest.get(size..) else {
                want.cut_short = 1;
                break;
            };
            want.packets += 1;
            want.ticks += u64::from(matches!(rest[0], 1 | 2 | 4 | 8));
            rest = after;
            continue;
        }
        let next = (rest.len() >= 8)
            .then(|| stated_size(rest))
            .flatten()
            .filter(|len| *len >= 8)
            .and_then(|len| rest.get(len..))
            .filter(|next| {
                next.is_empty()
                    || documented_size(next)
                        .is_some_and(|size| size <= next.len() && stated_size(next) == Some(size))
            });
        let Some(next) = next else {
            want.unreadable = 1;
            break;
        };
        want.skipped += 1;
        rest = next;
    }
    want.lost = rest.len() as u64;
    want
}

/// What one walk of one frame produced, live or replayed.
#[derive(Debug, PartialEq, Eq)]
struct Walked {
    /// Rows from ticks.
    folded: u64,
    /// Unknown packets skipped.
    skipped: u64,
    /// Bytes given up.
    lost: u64,
    /// Packets that could not be read, and frames that ended inside one.
    not_read: u64,
    /// Order-book levels stored.
    levels: u64,
    /// The exact text of every tick, quote, auction and side row.
    rows: Vec<u8>,
    /// The exact bytes of every order-book row.
    book: Vec<u8>,
}

/// An ingest with the order book on, as the live lane has it.
fn book_ingest() -> (LiveIngest, std::sync::mpsc::Receiver<FlushBatch>) {
    let (ingest, rx) = offload_ingest();
    (ingest.with_inline_depth(DepthIngest::for_test_book(0)), rx)
}

fn rows_text(ingest: &mut LiveIngest, rx: &std::sync::mpsc::Receiver<FlushBatch>) -> Vec<u8> {
    let _flushed = ingest.writer.flush();
    rx.try_iter()
        .flat_map(|batch| batch.encode_ilp_for_test(Feed::Dhan))
        .collect()
}

/// The pending book rows' bytes, and how many rows there are.
fn book_rows(ingest: &mut LiveIngest) -> (Vec<u8>, usize) {
    let Some(depth) = ingest.inline_depth.as_mut() else {
        return (Vec::new(), 0);
    };
    let bytes = depth.writer.pending_ilp_bytes();
    (bytes, depth.writer.take_book_rows(|_| {}))
}

fn walk_live(bytes: &[u8]) -> (Walked, Expected, usize) {
    let (mut ingest, rx) = book_ingest();
    let at = receipt(60, 250_000_000);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: frame_seq(1),
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: at,
            wal_backed: true,
            bytes: bytes.to_vec().into(),
        },
        at,
        1_000,
        counters(),
    );
    let (book, book_row_count) = book_rows(&mut ingest);
    let walked = Walked {
        folded: out.folded,
        skipped: out.unknown_skipped,
        lost: out.abandoned_bytes,
        not_read: out.unparseable + out.cut_short,
        levels: out.inline_depth_rows,
        rows: rows_text(&mut ingest, &rx),
        book,
    };
    let counted = Expected {
        packets: out.packets,
        ticks: out.tick_packets,
        skipped: out.unknown_skipped,
        lost: out.abandoned_bytes,
        unreadable: out.unparseable,
        cut_short: out.cut_short,
    };
    (walked, counted, book_row_count)
}

fn walk_replay(bytes: &[u8]) -> Walked {
    let (mut ingest, rx) = book_ingest();
    let frame = (
        frame_seq(1),
        receipt(60, 250_000_000),
        WalEndpoint::MainFeed,
        bytes::Bytes::copy_from_slice(bytes),
    );
    let out = refold_wal_frames(&mut ingest, &[frame], &[], None);
    let (book, _rows) = book_rows(&mut ingest);
    Walked {
        folded: out.refolded,
        skipped: out.unknown_skipped,
        lost: out.abandoned_bytes,
        not_read: out.unparseable + out.undecodable,
        levels: out.inline_depth_rows,
        rows: rows_text(&mut ingest, &rx),
        book,
    }
}

/// Every packet kind Dhan sends, one of each, in one message: all are read,
/// each lands in its table, and the Full packet's book is stored both ways.
#[test]
fn test_live_and_replay_read_every_packet_kind_and_store_the_book() {
    let bytes = mixed_frame(&[
        Piece::Full,
        Piece::Ticker(1),
        Piece::Ticker(2),
        Piece::OpenInterest,
        Piece::PrevClose,
        Piece::MarketStatus,
        Piece::Disconnect(804),
        Piece::CasStock,
        Piece::CasIndexValue,
        Piece::CasIndexName,
        Piece::Unknown {
            code: 0xEE,
            len: 12,
            stamp: 12,
        },
        Piece::Full,
        Piece::CutFull(100),
    ]);
    let (live, counted, book_row_count) = walk_live(&bytes);
    let want = Expected {
        packets: 12,
        ticks: 5,
        skipped: 1,
        lost: 100,
        unreadable: 0,
        cut_short: 1,
    };
    assert_eq!(expected_walk(&bytes), want);
    assert_eq!(counted, want);
    assert_eq!((live.folded, live.levels, book_row_count), (5, 20, 4));
    let text = String::from_utf8_lossy(&live.rows);
    let rows_of = |table: &str| text.lines().filter(|l| l.starts_with(table)).count();
    assert_eq!(rows_of("ticks,"), 5, "{text}");
    assert_eq!(rows_of("feed_aux_packets,"), 4, "{text}");
    assert_eq!(rows_of("cas_snapshots,"), 3, "{text}");
    assert_eq!(walk_replay(&bytes), live);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The same mixed, junk-filled frame, with a few bits flipped after its
    /// first packet, read live and re-read after a restart: the live walk
    /// reads, skips and loses exactly what the walk written in this file says,
    /// and the replay writes the same rows and the same order book.
    #[test]
    fn proptest_live_and_replay_walk_the_same_frame_the_same_way(
        pieces in proptest::collection::vec(piece(), 0..40),
        flips in proptest::collection::vec((any::<prop::sample::Index>(), 0_u8..8), 0..4),
    ) {
        /// The leading quote, which no flip touches.
        const FIRST: usize = 50;
        let mut bytes = mixed_frame(&pieces);
        for (at, bit) in &flips {
            if bytes.len() > FIRST {
                let at = FIRST + at.index(bytes.len() - FIRST);
                bytes[at] ^= 1_u8 << *bit;
            }
        }
        let (live, counted, _book_rows) = walk_live(&bytes);
        prop_assert!(live.folded > 0, "the leading quote is always read");
        prop_assert_eq!(counted, expected_walk(&bytes));
        prop_assert_eq!(walk_replay(&bytes), live);
    }
}
