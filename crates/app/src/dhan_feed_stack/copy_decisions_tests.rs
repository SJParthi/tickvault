//! Tests of the drain's side of the copy-decisions log (Quote 68 step 5).

use super::*;
use tickvault_common::feed::Feed;
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_storage::copy_decisions::{CopyVerdict, DayDecisions, decode, list_local_files};
use tickvault_storage::tick_persistence::TickWriter;

const BACKED: u64 = 987_001;
const PLAIN: u64 = 987_002;
const FNO: u8 = 2;
/// 2026-12-28 10:00:00 IST, a frame base (low 17 bits clear).
const SEQ: u64 = (1_798_432_200_000_000_000 >> 17) << 17;

fn tick(id: u64, volume: u32) -> ParsedTick {
    ParsedTick {
        security_id: id,
        exchange_segment_code: FNO,
        last_traded_price: 10.5,
        exchange_timestamp: 1_798_452_000,
        volume,
        ..ParsedTick::default()
    }
}

fn frame(seq: u64, connection_index: u8, received_at_nanos: i64) -> CapturedFrame {
    CapturedFrame {
        seq,
        endpoint: DhanEndpointType::MainFeed,
        connection_index,
        received_at: std::time::Instant::now(),
        received_at_nanos,
        wal_backed: true,
        bytes: bytes::Bytes::new(),
    }
}

fn read_back(dir: &std::path::Path) -> DayDecisions {
    let mut day = DayDecisions::default();
    for (_, path) in list_local_files(dir).expect("list") {
        day.add(&decode(&std::fs::read(path).expect("read")).expect("decode"));
    }
    day
}

/// Two sockets deliver one packet of a backup contract: the kept and the
/// dropped number are both recorded, by the live drain and by a replay; a
/// contract outside the set records nothing.
#[test]
fn test_live_and_replay_verdicts_are_recorded_for_backup_contracts_only() {
    let dir = std::env::temp_dir().join(format!(
        "tv-copy-verdicts-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8)
        .with_copy_decisions(CopyDecisionLog::start(dir.clone(), "test"));
    ingest.backup.install(&[(BACKED, FNO)]);
    let (one, two) = (frame(SEQ, 0, 1), frame(SEQ + (1 << 17), 4, 1));
    let t = tick(BACKED, 100);
    assert!(!ingest.live_backup_drops_tick(&t, b"same", &one, 3, 1));
    assert!(ingest.live_backup_drops_tick(&t, b"same", &two, 0, 2));
    let plain = tick(PLAIN, 100);
    assert!(!ingest.live_backup_drops_tick(&plain, b"p", &one, 4, 1));
    assert!(
        !ingest.replay_backup_drops_tick(&t, b"same", SEQ + (2 << 17), 0),
        "no replay set: folded, and nothing to record"
    );

    let history = crate::main_feed_backup::PersistedBackupHistory {
        publications: vec![crate::main_feed_backup::PersistedBackupSet {
            published_at_nanos: 1,
            process_started_at_nanos: 0,
            contracts: vec![(BACKED, FNO)],
        }],
        trimmed_through_day: None,
    };
    ingest.install_replay_backup(Some(&history));
    let receipt = 1_000_000_000;
    assert!(
        ingest
            .replay_backup
            .as_mut()
            .expect("installed")
            .select(receipt)
    );
    assert!(!ingest.replay_backup_drops_tick(&t, b"same", SEQ + (5 << 17), 0));
    assert!(ingest.replay_backup_drops_tick(&t, b"same", SEQ + (6 << 17), 1));
    ingest.copy_decisions.close();

    let day = read_back(&dir);
    assert_eq!(day.verdict(SEQ + 3), CopyVerdict::Kept);
    assert_eq!(day.verdict(SEQ + (1 << 17)), CopyVerdict::Dropped);
    assert_eq!(
        day.verdict(SEQ + 4),
        CopyVerdict::Unknown,
        "not a backup contract"
    );
    assert_eq!(day.verdict(SEQ + (5 << 17)), CopyVerdict::Kept);
    assert_eq!(day.verdict(SEQ + (6 << 17) + 1), CopyVerdict::Dropped);
    assert_eq!(day.len(), 4);
    assert!(day.holes.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A verdict that decides whether a row is stored must be recorded: no code
/// path of the drain or the replay may judge a tick copy around the helpers.
#[test]
fn test_both_tick_admit_sites_go_through_the_recording_helpers() {
    let stack = include_str!("../dhan_feed_stack.rs");
    let marker = concat!("#[cfg(", "test)]\nmod tests");
    let production = stack.split(marker).next().unwrap_or(stack);
    let admit = concat!(".admit_", "tick(");
    assert!(
        !production.contains(admit),
        "dhan_feed_stack.rs judges a tick copy without recording it"
    );
    assert_eq!(
        production.matches("ingest.live_backup_drops_tick(").count(),
        1
    );
    assert_eq!(
        production
            .matches("ingest.replay_backup_drops_tick(")
            .count(),
        1
    );
    let here = include_str!("copy_decisions.rs");
    assert_eq!(here.matches(admit).count(), 2);
    assert_eq!(here.matches("self.record_copy_verdict(").count(), 2);
    assert!(here.contains("        sink.is_offloaded(),\n"));
    assert!(here.contains("follow_decisions(log.progress());"));
    assert!(production.contains("ingest.copy_decisions.hand_off();"));
    // Each batch's decisions are handed over before the batch: its writer
    // waits for them, and stores the rows when they do not come.
    for opening in [
        "pub fn flush_ticks(&mut self) -> u64 {",
        "fn flush_depth_sink(&mut self) {",
        "if ingest.depth_flush_due() {",
    ] {
        let body = production.split(opening).nth(1).unwrap_or("");
        let first = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("//"));
        assert!(
            first.is_some_and(|l| l.contains("copy_decisions.hand_off();")),
            "{opening}"
        );
    }
    assert!(production.contains("self.copy_decisions.close();"));
}

/// With the switch off (the shipped state) an unstamped frame marks nothing,
/// and the inline book is shed as before.
#[test]
fn test_keep_unstamped_book_stored_changes_nothing_while_off() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8)
        .with_inline_depth(super::super::DepthIngest::for_test_book(0));
    ingest.frame_receipt_is_wal_stamp = false;
    ingest.keep_unstamped_book_stored(SEQ);
    let depth = ingest.inline_depth.as_ref().expect("installed");
    assert!(!inline_book_is_raw_only(depth, SEQ));
    assert!(!depth.has_unbacked_pending());
}

/// Past the table's start the shed is skipped only while a writer thread takes
/// the rows: without one the drain itself would wait on the database.
#[test]
fn test_the_shed_stays_on_without_a_depth_writer_thread() {
    assert!(raw_only_unshed(true, true));
    assert!(!raw_only_unshed(false, true), "no writer thread: shed");
    assert!(!raw_only_unshed(true, false), "the table is stored");
    let depth = super::super::DepthIngest::for_test_book(0);
    assert!(!depth.is_offloaded(), "no thread was started");
}
