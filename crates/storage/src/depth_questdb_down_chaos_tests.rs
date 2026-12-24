//! The order-book writer against a QuestDB that is down, refuses, freezes or
//! drops the connection in the middle of a write (2026-12-24).
//!
//! The book rows are the largest payload in the process and ride their own
//! writer, their own binary spill format and their own replay, so the tick
//! tests next door say nothing about them. Each test runs the live offloaded
//! `market_depth_book` writer with a real network sender, then the production
//! replay once QuestDB is back, and checks every row lands exactly once.
//!
//! A child of `depth_persistence`, so it can reach the spill directory and
//! see that the sink really holds a sender.

use super::*;
use crate::faulty_questdb::{Fault, FaultyQuestDb};

/// 12:30:00 IST on a trading day, inside the depth arrival window.
const TS_NANOS: i64 = 1_699_965_000_000_000_000;
const PACKETS_PER_BATCH: i64 = 100;
const BATCHES: i64 = DEPTH_FLUSH_QUEUE_DEPTH as i64;
const LEVELS: usize = 5;

fn scratch_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "tv-book-qdb-down-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Appends both sides of one packet's book; the prices move per packet, so no
/// two packets share their bytes.
fn append_packet(writer: &mut DepthWriter, seq: i64) {
    #[allow(clippy::cast_precision_loss)] // APPROVED: test fixture, small numbers
    let base = 24_000.0 + (seq % 1_000) as f64;
    let bid: [f64; LEVELS] = std::array::from_fn(|i| base - i as f64 * 0.05);
    let ask: [f64; LEVELS] = std::array::from_fn(|i| base + 0.05 + i as f64 * 0.05);
    let size: [f64; LEVELS] = std::array::from_fn(|i| 75.0 * (i + 1) as f64);
    let (a, b) = writer.append_book_pair(&DepthBookPair {
        security_id: 52_175,
        segment: "NSE_FNO",
        depth_kind: DEPTH_KIND_5,
        bid_prices: &bid,
        bid_quantities: &size,
        bid_orders: &size,
        ask_prices: &ask,
        ask_quantities: &size,
        ask_orders: &size,
        capture_seq: seq,
        ts_nanos: TS_NANOS,
    });
    a.expect("bid row");
    b.expect("ask row");
}

/// Every `capture_seq` in `bytes`, sorted. The rows are binary (ILP v2), so
/// the column name is searched for instead of splitting lines.
fn capture_seqs(bytes: &[u8]) -> Vec<i64> {
    const NAME: &[u8] = b"capture_seq=";
    let mut seqs: Vec<i64> = bytes
        .windows(NAME.len())
        .enumerate()
        .filter(|(_, window)| *window == NAME)
        .map(|(at, _)| {
            bytes[at + NAME.len()..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .fold(0_i64, |n, b| n * 10 + i64::from(b - b'0'))
        })
        .collect();
    seqs.sort_unstable();
    seqs
}

/// Each packet's number twice: its bid row and its ask row.
fn both_sides(seqs: impl Iterator<Item = i64>) -> Vec<i64> {
    seqs.flat_map(|n| [n, n]).collect()
}

fn spilled_bytes(dir: &Path) -> Vec<u8> {
    super::depth_stage_oracle_tests::read_v2_spill_dir(dir)
}

/// The live offloaded book writer against `config`, whose every write fails:
/// every row must be in the spill exactly once and none reported landed.
fn assert_offloaded_book_rows_spill(config: &QuestDbConfig, tag: &str) -> PathBuf {
    let dir = scratch_dir(tag);
    let mut writer = DepthWriter::new_book(config, Feed::Dhan).with_spill_dir_for_test(dir.clone());
    // The free-disk floor is not what is tested here.
    writer.spill_min_free_headroom = 0;
    let (mut producer, sink, rx) = writer.split_for_offload();
    assert!(
        sink.sender.is_some(),
        "{tag}: a real sender, so the failed send causes the rescue"
    );
    let writer_thread = std::thread::spawn(move || {
        let mut sink = sink;
        let mut landed = 0_usize;
        for mut batch in rx {
            landed += sink.write(&mut batch);
        }
        landed
    });
    for batch in 0..BATCHES {
        for packet in 1..=PACKETS_PER_BATCH {
            append_packet(&mut producer, batch * PACKETS_PER_BATCH + packet);
        }
        producer.flush().expect("hand-off to the writer thread");
    }
    // A full queue keeps the rows; hand off until nothing is pending.
    for _ in 0..200 {
        if producer.pending() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _retained_or_rescued = producer.flush();
    }
    assert_eq!(producer.pending(), 0, "{tag}: every row left the producer");
    producer.close_offload();
    let landed = writer_thread.join().expect("writer thread");
    assert_eq!(
        landed, 0,
        "{tag}: nothing landed, so nothing may be reported"
    );
    assert_eq!(
        capture_seqs(&spilled_bytes(&dir)),
        both_sides(1..=PACKETS_PER_BATCH * BATCHES),
        "{tag}: the spill holds every row exactly once"
    );
    dir
}

/// QuestDB is back: the production replay posts exactly the spilled bytes,
/// once, and empties the files after the acknowledgements are confirmed.
fn assert_spilled_book_rows_land_once(dir: &Path, tag: &str) {
    let spilled = spilled_bytes(dir);
    let back = FaultyQuestDb::healthy();
    let url = crate::tick_spill_replay::write_url("127.0.0.1", back.port());
    let client = crate::http_client::build_probe_client(5).expect("client");
    let mut view = crate::tick_spill_replay::tests::test_spill_view();
    view.market_data_floor_unix_nanos = None;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let replay = |view: &crate::tick_spill_replay::SpillSinkView| {
        runtime.block_on(crate::depth_spill_frame::replay_framed_spill_dir(
            dir, &url, &client, view,
        ))
    };
    let first = replay(&view);
    assert_eq!(first.files_failed, 0, "{tag}: {first:?}");
    assert_eq!(first.files_quarantined, 0, "{tag}: {first:?}");
    assert!(first.files_replayed >= 1, "{tag}: {first:?}");
    assert!(
        back.acked().concat() == spilled,
        "{tag}: the replay must post exactly the spilled rows, once"
    );
    let second = replay(&crate::tick_spill_replay::tests::confirmed_spill_view(
        &view,
    ));
    assert_eq!(second.files_failed, 0, "{tag}: {second:?}");
    assert_eq!(second.bytes_replayed, 0, "{tag}: nothing is sent again");
    assert_eq!(back.acked().concat().len(), spilled.len(), "{tag}");
    assert!(
        spilled_bytes(dir).is_empty(),
        "{tag}: the files are emptied"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn assert_a_broken_questdb_loses_no_book_row(fault: Fault) {
    let tag = format!("{fault:?}");
    let broken = FaultyQuestDb::start(fault);
    let dir = assert_offloaded_book_rows_spill(&broken.config(), &tag);
    assert!(
        broken.faults_met() >= usize::try_from(BATCHES).expect("small"),
        "{tag}: every batch must have met the fault, or this proves nothing"
    );
    assert!(broken.acked().is_empty(), "{tag}");
    if fault == Fault::FreezeAfterBody {
        // QuestDB may have kept these rows although it never answered: the
        // replay sends the same bytes, so each falls on its own DEDUP key.
        assert!(broken.unanswered().concat() == spilled_bytes(&dir), "{tag}");
    }
    assert_spilled_book_rows_land_once(&dir, &tag);
}

#[test]
fn chaos_questdb_down_loses_no_book_row() {
    // Bound, read, released: nothing listens there, so a connect is refused.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let config = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    let dir = assert_offloaded_book_rows_spill(&config, "down");
    assert_spilled_book_rows_land_once(&dir, "down");
}

#[test]
fn chaos_questdb_refusing_every_batch_loses_no_book_row() {
    assert_a_broken_questdb_loses_no_book_row(Fault::Refuse);
}

#[test]
fn chaos_questdb_frozen_after_reading_the_rows_loses_no_book_row() {
    assert_a_broken_questdb_loses_no_book_row(Fault::FreezeAfterBody);
}

#[test]
fn chaos_questdb_frozen_halfway_through_the_rows_loses_no_book_row() {
    assert_a_broken_questdb_loses_no_book_row(Fault::FreezeMidBody);
}

#[test]
fn chaos_a_connection_cut_halfway_through_the_rows_loses_no_book_row() {
    assert_a_broken_questdb_loses_no_book_row(Fault::CutMidBody);
}

/// R2 (2026-12-24), the depth twin of the tick test: the rescue queue is
/// full, its thread is alive and the frame log has not flushed these rows
/// yet. They park; nothing is written on the drain, and the thread gets them.
#[test]
fn test_regression_book_rows_the_wal_has_not_flushed_park_instead_of_a_drain_write() {
    fn wal_not_flushed(min_seq: u64, max_seq: u64, unbacked: bool) -> bool {
        crate::wal_frame_fate::rescue_may_defer_to_wal_at(min_seq, max_seq, unbacked, 0, 0)
    }
    let dir = scratch_dir("park-unflushed");
    let mut writer = DepthWriter::for_test_book(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .with_wal_defer_check_for_test(wal_not_flushed);
    let (sink, rx) = writer.split_rescue_offload();
    let batches = DEPTH_RESCUE_QUEUE_DEPTH as i64 + 1;
    for n in 1..=batches {
        // A real frame sequence, so the rows read as held by the frame log.
        append_packet(&mut writer, n << 40);
        assert!(!writer.pending_unbacked());
        assert_eq!(writer.discard_pending(), 2 * LEVELS);
    }
    assert_eq!(
        writer.parked_rescue.len(),
        1,
        "the batch past the queue parks"
    );
    assert!(
        crate::depth_spill_frame::list_framed_spill_files(&dir).is_empty(),
        "nothing was written on the drain"
    );
    loop {
        while let Ok(batch) = rx.try_recv() {
            sink.rescue(&batch);
        }
        if writer.parked_rescue.is_empty() {
            break;
        }
        writer
            .flush()
            .expect("nothing pending; the park is handed on");
    }
    assert_eq!(
        capture_seqs(&spilled_bytes(&dir)),
        both_sides((1..=batches).map(|n| n << 40)),
        "the thread wrote every row once"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
