//! Wave-43 WAL chaos & durability regression tests kept in a child module so
//! `ws_frame_spill.rs` stays well below its source-size ratchet ceiling.

use super::*;
use std::io::{BufWriter, ErrorKind, Write};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

fn build_v4_segment(seqs: &[u64]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &seq in seqs {
        bytes.extend_from_slice(&encode_v4_record(
            WsType::LiveFeed,
            seq,
            1_700_000_000_000_000_000 + seq as i64,
            WalEndpoint::MainFeed,
            b"tick-payload-wave43",
        ));
    }
    bytes
}

/// 1. A torn tail on a NON-newest WAL segment MUST set `trailing_gap = true`
///    and propagate `after_gap = true` onto the next segment's first frame,
///    while a torn tail on the newest (final) segment keeps `trailing_gap = false`.
#[test]
fn test_wave43_torn_non_newest_tail_sets_trailing_gap_and_propagates_to_successor() {
    let dir = tmp_dir("w43-torn-non-newest");
    let seg1 = dir.join("00000000000000000001.wal");
    let seg2 = dir.join("00000000000000000002.wal");

    // Seg 1 has 2 complete records PLUS a truncated 3rd record at EOF.
    let mut s1_bytes = build_v4_segment(&[100, 101, 102]);
    s1_bytes.truncate(s1_bytes.len() - 7); // tear record 102
    std::fs::write(&seg1, &s1_bytes).expect("write seg1");

    // Seg 2 is clean.
    let s2_bytes = build_v4_segment(&[200, 201]);
    std::fs::write(&seg2, &s2_bytes).expect("write seg2");

    // Direct walk check: has_successor=true => trailing_gap=true; has_successor=false => false.
    let read_non_newest = replay_segment_core_with_successor(&seg1, None, &|_, _| true, true, true)
        .expect("walk non-newest");
    assert_eq!(read_non_newest.frames.len(), 2);
    assert!(
        read_non_newest.trailing_gap,
        "torn tail on non-newest segment must set trailing_gap = true"
    );
    assert!(!read_non_newest.damaged, "torn tail is not mid-file damage");

    let read_newest = replay_segment_core_with_successor(&seg1, None, &|_, _| true, true, false)
        .expect("walk newest");
    assert!(
        !read_newest.trailing_gap,
        "torn tail on newest segment must stay silent (trailing_gap = false)"
    );

    // End-to-end replay check across [seg1, seg2]: seg2's first frame must carry after_gap=true.
    let batch = replay_all_with_report_guarded(&dir, usize::MAX, || None, None, 100)
        .expect("replay succeeds");
    assert_eq!(batch.frames.len(), 4);
    assert_eq!(batch.frames[2].frame_seq, 200);
    assert!(
        batch.frames[2].after_gap,
        "first frame of successor segment after a torn non-newest tail must set after_gap = true"
    );
    assert!(
        !batch.frames[3].after_gap,
        "subsequent contiguous frame inside seg2 must clear after_gap"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 2. Sub-header (< WAL_MIN_RECORD_V1) trailing torn bytes on a non-newest
///    segment also leave `i < buf.len()` and MUST set `trailing_gap = true`.
#[test]
fn test_wave43_short_torn_tail_on_non_newest_sets_trailing_gap() {
    let dir = tmp_dir("w43-short-torn");
    let seg1 = dir.join("00000000000000000001.wal");
    let mut bytes = build_v4_segment(&[500]);
    bytes.extend_from_slice(b"TVW4\x01"); // 5 trailing bytes (< WAL_MIN_RECORD_V1)
    std::fs::write(&seg1, &bytes).expect("write seg1");

    let read = replay_segment_core_with_successor(&seg1, None, &|_, _| true, true, true)
        .expect("walk short torn tail");
    assert_eq!(read.frames.len(), 1);
    assert!(read.trailing_gap);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 3. Adversarial dense-fake-magic buffer cannot trigger quadratic CRC32 CPU DoS:
///    `resync_from_budgeted` stops once the verification byte budget is spent.
#[test]
fn test_wave43_resync_crc_budget_bounds_dense_false_magic_cpu_dos() {
    assert_eq!(
        full_disk::RESYNC_MAX_VERIFY_BUDGET_BYTES,
        128 * 1024 * 1024,
        "resync CRC verification budget must be pinned to 128 MiB"
    );

    // Craft a 64 KiB buffer densely packed with valid-looking TVW4 headers
    // (valid WsType=LiveFeed, declared frame_len = 4096) with bogus CRCs,
    // followed by a genuine valid record at the very end.
    let fake_frame_len: u32 = 4096;
    let fake_record_bytes = WAL_MIN_RECORD_V4 + fake_frame_len as usize;
    let mut buf = vec![0u8; 64 * 1024];
    for pos in (0..buf.len() - fake_record_bytes).step_by(32) {
        buf[pos..pos + 4].copy_from_slice(&WAL_MAGIC_V4);
        buf[pos + 4] = WsType::LiveFeed.as_u8();
        buf[pos + 5..pos + 13].copy_from_slice(&1u64.to_le_bytes());
        buf[pos + 22..pos + 26].copy_from_slice(&fake_frame_len.to_le_bytes());
    }
    let tail_valid = encode_v4_record(
        WsType::LiveFeed,
        9_999,
        1_700_000_000_000_000_000,
        WalEndpoint::MainFeed,
        b"after-dos",
    );
    let tail_offset = buf.len();
    buf.extend_from_slice(&tail_valid);

    // Tight budget (16 KiB = at most 3 candidate CRC verifications) must exhaust
    // and return None well before scanning all ~1,900 candidates!
    let mut tight_budget = 16 * 1024;
    let found_tight = resync_from_budgeted(&buf, 0, &mut tight_budget);
    assert_eq!(
        found_tight, None,
        "tight CRC budget must terminate dense fake-magic scan early"
    );
    assert_eq!(tight_budget, 0, "budget must be zeroed on exhaustion");

    // Full 128 MiB budget recovers the intact tail record on this 64 KiB buffer.
    let mut full_budget = full_disk::RESYNC_MAX_VERIFY_BUDGET_BYTES;
    let found_full = resync_from_budgeted(&buf, 0, &mut full_budget);
    assert_eq!(found_full, Some(tail_offset));
    assert!(
        full_budget < full_disk::RESYNC_MAX_VERIFY_BUDGET_BYTES,
        "CRC bytes spent must be deducted from resync budget"
    );
}

/// 4. An empty / 0-seq successor segment MUST NOT blind its predecessor's upper
///    bound in `segment_bounds`, `segment_applied_states`, `deferred_segment_spans`,
///    or boot replay whole-segment skipping, while the 0-seq segment itself stays
///    safe (`Unknown` / never skipped).
#[test]
fn test_wave43_empty_zero_seq_successor_does_not_blind_predecessor() {
    let dir = tmp_dir("w43-zero-seq-successor");
    let seg0 = dir.join("00000000000000000001.wal");
    let seg1_empty = dir.join("00000000000000000002.wal");
    let seg2 = dir.join("00000000000000000003.wal");

    let s0_lo = 1_000_000_000_000_u64;
    let s2_lo = s0_lo + 10 * crate::wal_applied_watermark::REPLAY_REORDER_SLACK_SEQ;
    std::fs::write(&seg0, build_v4_segment(&[s0_lo])).expect("write seg0");
    std::fs::write(&seg1_empty, []).expect("write empty seg1");
    std::fs::write(&seg2, build_v4_segment(&[s2_lo])).expect("write seg2");

    // segment_bounds: seg0 gets hi = Some(s2_lo - 1), skipping empty seg1!
    let paths = vec![seg0.clone(), seg1_empty.clone(), seg2.clone()];
    let bounds = full_disk::segment_bounds(&paths, first_frame_seq_in_segment);
    assert_eq!(bounds[0], (s0_lo, Some(s2_lo - 1)));
    assert_eq!(bounds[1], (0, Some(s2_lo - 1)));
    assert_eq!(bounds[2], (s2_lo, None));

    // deferred_segment_spans also exposes seg0's non-None upper bound.
    let spans = deferred_segment_spans(&dir).expect("spans");
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].lo, s0_lo);
    assert_eq!(spans[0].hi, Some(s2_lo - 1));
    assert_eq!(spans[1].lo, 0);
    assert_eq!(spans[2].lo, s2_lo);
    assert_eq!(spans[2].hi, None);

    // Watermark well past seg2 marks seg0 as Applied (not blinded to Unknown!),
    // while empty seg1 stays Unknown (never silently treated as applied).
    let wm = crate::wal_applied_watermark::AppliedWatermark::new_for_tests();
    wm.bind(&dir);
    let high = s2_lo + 20 * crate::wal_applied_watermark::REPLAY_REORDER_SLACK_SEQ;
    wm.note_ticks_acked(high);
    wm.note_depth_acked(high);
    wm.persist_now();
    let snap = wm.snapshot();

    let states = segment_applied_states(&paths, PruneAppliedView::Watermark(Some(&snap)));
    assert_eq!(states[0].0, SegmentAppliedState::Applied);
    assert_eq!(states[1].0, SegmentAppliedState::Unknown);
    assert_eq!(states[2].0, SegmentAppliedState::Unknown);

    // Boot replay whole-segment skip skips seg0 instead of reading it!
    // Write a durable watermark file directly (bypassing the 15s DurabilityLag window).
    crate::wal_applied_watermark::write_file_for_test(&dir, high, high);
    let batch = replay_all_with_report_guarded(&dir, usize::MAX, || None, None, 100)
        .expect("replay succeeds");
    assert_eq!(
        batch.skipped_segments, 1,
        "seg0 must be whole-segment skipped despite empty 0-seq seg1 successor"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 5. `full_disk::flush_waiting_for_space` calls `wal_worker_watch::writer_beat()`
///    on every ENOSPC retry iteration so controlled full-disk waits never
///    false-trip `WAL_WRITER_STUCK_SECS`.
#[test]
fn test_wave43_flush_waiting_for_space_calls_writer_beat() {
    #[derive(Debug)]
    struct FailOnceFull {
        failed: bool,
        written: Vec<u8>,
    }
    impl Write for FailOnceFull {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.failed {
                self.failed = true;
                return Err(ErrorKind::StorageFull.into());
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut w = BufWriter::new(FailOnceFull {
        failed: false,
        written: Vec::new(),
    });
    w.write_all(b"frame-bytes").expect("buffer");
    let stop = AtomicBool::new(false);
    let mut waited = 0usize;
    full_disk::flush_waiting_for_space(&mut w, &stop, Duration::from_millis(1), || {
        waited += 1;
    })
    .expect("flushes once space returns");
    assert_eq!(waited, 1);
    assert_eq!(w.into_inner().expect("inner").written, b"frame-bytes");

    // Pin that `full_disk.rs` invokes `wal_worker_watch::writer_beat()` inside
    // `flush_waiting_for_space`.
    let src = include_str!("../full_disk.rs");
    let start = src
        .find("pub(super) fn flush_waiting_for_space")
        .expect("flush_waiting_for_space present");
    let end = src[start..].find("\n}\n").map_or(src.len(), |i| start + i);
    assert!(
        src[start..end].contains("crate::wal_worker_watch::writer_beat()"),
        "flush_waiting_for_space must pulse wal_worker_watch::writer_beat()"
    );
}

/// 6. Wave 50: `shutdown_outcome(Duration::ZERO)` with a non-empty queue and
///    stuck writer reports BOTH queued and unflushed records in `Abandoned`.
#[test]
fn test_wave50_shutdown_outcome_zero_budget_with_non_empty_queue() {
    let dir = tmp_dir("w50-shutdown-zero-budget");
    let dir_guard = lock_wal_dir(&dir).expect("fresh temp dir is never contended");
    let (tx, _rx) = bounded::<WalRecord>(SPILL_CHANNEL_CAPACITY);
    for seq in 1..=2_u64 {
        tx.try_send(WalRecord {
            ws_type: WsType::LiveFeed,
            frame_seq: seq,
            received_at_nanos: 1_700_000_000_000_000_000 + seq as i64,
            endpoint: WalEndpoint::MainFeed,
            frame: Bytes::from_static(b"wave50-queued"),
        })
        .expect("enqueue record");
    }
    let (release_tx, release_rx) = bounded::<()>(1);
    let stuck = thread::spawn(move || {
        let _ = release_rx.recv_timeout(Duration::from_secs(30));
    });
    let spill = WsFrameSpill {
        spill_tx: tx,
        queued_bytes: Arc::new(AtomicU64::new(26)),
        queue_budget_bytes: wal_queue_max_bytes(),
        drop_critical: Arc::new(AtomicU64::new(0)),
        persisted_total: Arc::new(AtomicU64::new(4)),
        flushed_total: Arc::new(AtomicU64::new(1)),
        drop_counters: SpillDropCounters::new(),
        feed_health: None,
        stop: Arc::new(AtomicBool::new(false)),
        writer: std::sync::Mutex::new(Some(stuck)),
        syncer: Arc::new(WalSyncer::new()),
        syncer_thread: std::sync::Mutex::new(None),
        wal_dir: dir.clone(),
        _dir_guard: dir_guard,
        abort_drain: Arc::new(AbortDrain::default()),
    };

    let outcome = spill.shutdown_outcome(Duration::ZERO);
    assert_eq!(
        outcome,
        WalShutdownOutcome::Abandoned {
            queued: 2,
            unflushed: 3
        }
    );
    assert_eq!(outcome.lost_records(), 5);
    let _ = release_tx.send(());
    let _ = std::fs::remove_dir_all(&dir);
}
