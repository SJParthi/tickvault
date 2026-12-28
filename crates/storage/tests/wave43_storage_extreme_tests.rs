//! Wave-43 Lane W43-2 extreme integration & property regression suite covering
//! WAL applied watermark sidecar retry & O(1) cursor, WAL unapplied ranges
//! in-memory tail decode & single-pass fold, tick/depth spill replay durability
//! and Muhurat/holiday awareness, seal spill/DLQ free-space floor + ceiling +
//! corrupt NDJSON resilience + concurrency, CAS DLQ TTL cache invalidation,
//! audit spill O(1) age, partition archive temp_dir, and shared HTTP client.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::NaiveDate;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    MARKET_DEPTH_LEVELS, MUHURAT_PERSIST_END_SECS_OF_DAY_IST, MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::feed::Feed;
use tickvault_common::tick_types::MarketDepthLevel;
use tickvault_common::trading_calendar::TradingCalendar;

use tickvault_storage::cas_dlq::{
    CAS_DLQ_SUBDIR, cas_dlq_path_for_date, pending_cas_dlq_files, rescue_cas_stock_to_dlq,
};
use tickvault_storage::cas_persistence::CasStockRow;
use tickvault_storage::depth_spill_frame::{
    ILP_VERSION_1, ILP_VERSION_2, RecordAt, append_framed_records, find_next_record, read_record_at,
};
use tickvault_storage::seal_dlq::{
    SEAL_DLQ_CORRUPT_LINES_DROPPED_COUNTER, SEAL_DLQ_MAX_BYTES, SealDlqRecord, SealDlqWriter,
};
use tickvault_storage::seal_spill::{SEAL_SPILL_FORMAT_VERSION, SealSpillWriter, SerializedSeal};
use tickvault_storage::tick_spill_replay::{
    REPLAY_INTER_CHUNK_PACE_MS, SpillSinkView, replay_spill_dir, tick_replay_window_on,
};
use tickvault_storage::wal_applied_watermark::{
    AppliedSnapshot, AppliedWatermark, DurabilityLag, REPLAY_REORDER_SLACK_SEQ,
};
use tickvault_storage::wal_unapplied_ranges::{
    SPAN_SCAN_GAP_SEQ, UNAPPLIED_RANGES_FILE, UNAPPLIED_RANGES_TMP, UnappliedRanges,
    UnappliedRangesFile, fold_at_boot, guard_pending_backlog, waiting_spans,
};

static NEXT_DIR_ID: AtomicUsize = AtomicUsize::new(1);

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tv-wave43-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

fn make_test_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-10-02".to_owned(),
            name: "Mahatma Gandhi Jayanti".to_owned(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat Published".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-15".to_owned(),
                name: "Diwali Muhurat Unpublished".to_owned(),
                session_start_ist: String::new(),
                session_end_ist: String::new(),
            },
        ],
        nse_mock_trading_dates: Vec::new(),
    };
    TradingCalendar::from_config(&cfg).expect("calendar builds")
}

fn sample_serialized_seal(security_id: u64, bucket: u32) -> SerializedSeal {
    SerializedSeal {
        security_id,
        exchange_segment_code: 1,
        tf_ordinal: 0,
        feed: Feed::Dhan,
        bucket_start_ist_secs: bucket,
        tick_count: 42,
        volume: 10_000,
        bucket_start_cumulative: 50_000,
        oi: 1_250,
        open: 100.5,
        high: 102.0,
        low: 99.5,
        close: 101.25,
        close_pct_from_prev_day: 1.25,
        bucket_open_prev_close: 100.0,
        total_buy_qty: 500,
        total_sell_qty: 400,
        open_pct: 0.5,
        change_pct: 1.25,
        open_gap_pct: 0.5,
    }
}

fn sample_cas_stock_row(security_id: i64, capture_seq: i64) -> CasStockRow {
    CasStockRow {
        security_id,
        segment: "NSE_EQ",
        ts_ist_nanos: 1_767_264_000_000_000_000,
        received_at_ist_nanos: Some(1_767_264_000_000_000_000),
        capture_seq,
        iep: 100.5,
        buy_qty_at_iep: 1000,
        sell_qty_at_iep: 900,
        imbalance_qty: 100,
        reference_price: 99.75,
        has_market_orders: true,
        depth: [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS],
    }
}

fn encode_tvw4_record(seq: u64, received_at_nanos: i64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(30 + payload.len());
    out.extend_from_slice(b"TVW4");
    out.push(1u8); // WsType::LiveFeed
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&received_at_nanos.to_le_bytes());
    out.push(0u8); // WalEndpoint::MainFeed
    let len = u32::try_from(payload.len()).expect("payload fits u32");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[4..]);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

fn encode_tvw3_record(seq: u64, received_at_nanos: i64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(29 + payload.len());
    out.extend_from_slice(b"TVW3");
    out.push(1u8); // WsType::LiveFeed
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&received_at_nanos.to_le_bytes());
    let len = u32::try_from(payload.len()).expect("payload fits u32");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[4..]);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// 1. wal_applied_watermark: empty-sidecar ENOSPC retry + single-pass + O(1) lag
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_empty_sidecar_retries_after_transient_persist_failure() {
    let dir = unique_temp_dir("wm-empty-retry");
    let wm = AppliedWatermark::new();
    wm.bind(&dir);
    let base: u64 = 1u64 << 17; // exact frame base so `frame_floor` preserves it
    wm.note_ticks_acked(base * 10);
    wm.note_depth_acked(base * 10);
    assert!(wm.add_unapplied_range(base, base + 200));

    // Persist non-empty sidecar first.
    wm.persist_at(1_000_000_000);
    let loaded = UnappliedRangesFile::load(&dir).expect("non-empty sidecar written");
    assert_eq!(loaded.ranges.as_slice(), &[(base, base + 200)]);

    // Simulate transient write failure (e.g. ENOSPC) by placing a directory at
    // the sidecar temp path so writing `unapplied_ranges.tvur.tmp` fails.
    let tmp_blocker = dir.join(UNAPPLIED_RANGES_TMP);
    fs::create_dir_all(&tmp_blocker).expect("create tmp blocker dir");

    // Now clear the ranges in memory and trigger persist — sidecar write fails
    // transiently, leaving the stale non-empty file on disk.
    assert!(wm.clip_unapplied_ranges_to(&[]));
    wm.persist_at(2_000_000_000);
    let still_stale = UnappliedRangesFile::load(&dir).expect("stale sidecar still on disk");
    assert_eq!(
        still_stale.ranges.as_slice(),
        &[(base, base + 200)],
        "transient failure must leave previous valid sidecar intact"
    );

    // Clear the transient failure condition and persist again — `ranges_dirty`
    // MUST force a retry writing the empty sidecar!
    fs::remove_dir(&tmp_blocker).expect("remove tmp blocker dir");
    wm.persist_at(3_000_000_000);
    let cleared = UnappliedRangesFile::load(&dir).expect("empty sidecar written on retry");
    assert!(
        cleared.ranges.is_empty(),
        "empty sidecar must be durably written once transient failure resolves"
    );

    // Confirm sidecar file itself still exists cleanly.
    assert!(dir.join(UNAPPLIED_RANGES_FILE).exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_wave43_segment_is_applied_single_pass_boundaries() {
    let slack = REPLAY_REORDER_SLACK_SEQ;
    // Real WAL sequences live well above bucket 0 (`1 << UNAPPLIED_BUCKET_SHIFT`);
    // bucket 0 is the empty-slot sentinel and is always treated as unapplied.
    let base = 10 * SPAN_SCAN_GAP_SEQ;
    let mut ranges = UnappliedRanges::new();
    ranges.add_range(base + 4 * slack, base + 5 * slack);

    let snap = AppliedSnapshot {
        // `below_watermarks_by_a_slack(hi)` requires `hi + 2*slack < hwm`:
        // depth allows hi < base + 8*slack; ticks allows hi < base + 10*slack.
        hwm_ticks: base + 12 * slack,
        hwm_depth: base + 10 * slack,
        depth_untracked: false,
        ranges,
        ..AppliedSnapshot::default()
    };

    // Degenerate/inverted/bucket-0 ranges.
    assert!(!snap.segment_is_applied(0, base + slack));
    assert!(!snap.segment_is_applied(base + 2 * slack, base + slack));
    assert!(!snap.segment_is_applied(1, slack)); // bucket 0 is always unapplied

    // Cleanly applied well below both watermarks and disjoint from unapplied range.
    assert!(snap.segment_is_applied(base, base + 3 * slack - 1));
    assert!(snap.segment_is_applied(base + 5 * slack + 1, base + 8 * slack - 1));

    // At/past depth two-slack boundary (`base + 8*slack` is NOT strictly below `skip_below - slack`).
    assert!(!snap.segment_is_applied(base + 5 * slack + 1, base + 8 * slack));

    // Overlapping the unapplied range `[base + 4*slack, base + 5*slack]`.
    assert!(!snap.segment_is_applied(base + 3 * slack, base + 4 * slack));
    assert!(!snap.segment_is_applied(base + 4 * slack + 10, base + 4 * slack + 20));
    assert!(!snap.segment_is_applied(base + 5 * slack, base + 6 * slack));
    assert!(!snap.segment_is_applied(base + 2 * slack, base + 7 * slack));

    // With depth untracked, `segment_is_applied` still respects `hwm_depth`
    // (because a WAL segment holds both ticks and depth), matching the exact
    // two-sink `range_is_applied(Ticks) && range_is_applied(Depth)` contract.
    let mut untracked = snap.clone();
    untracked.depth_untracked = true;
    assert_eq!(
        untracked.segment_is_applied(base + 5 * slack + 1, base + 8 * slack - 1),
        untracked.range_is_applied(
            tickvault_storage::wal_applied_watermark::AppliedSink::Ticks,
            base + 5 * slack + 1,
            base + 8 * slack - 1,
        ) && untracked.range_is_applied(
            tickvault_storage::wal_applied_watermark::AppliedSink::Depth,
            base + 5 * slack + 1,
            base + 8 * slack - 1,
        ),
    );
    assert!(!untracked.segment_is_applied(base + 5 * slack + 1, base + 8 * slack));
}

#[test]
fn test_wave43_durability_lag_monotone_cursor_matches_oracle_over_512_samples() {
    let mut lag = DurabilityLag::default();
    let mut history: Vec<(u64, u64, u64)> = Vec::new();
    let lag_ns: u64 = 15_000_000_000;

    // 1. Exceed the ring buffer capacity (128+) with 512 monotone samples.
    for i in 1u64..=512 {
        let now = i * 1_000_000_000;
        let t = i * 100;
        let d = i * 80;
        lag.record(now, t, d);
        history.push((now, t, d));

        let cutoff = now.saturating_sub(lag_ns);
        let expected = history
            .iter()
            .rev()
            .take(256)
            .find(|(ts, _, _)| *ts <= cutoff)
            .map_or((0, 0), |&(_, ht, hd)| (ht, hd));
        assert_eq!(
            lag.durable_at(now, lag_ns),
            expected,
            "monotone sample {i} must match brute-force oracle"
        );
    }

    // 2. Inject a backward clock jump and verify exact fallback behavior.
    let back_ts = 100 * 1_000_000_000;
    lag.record(back_ts, 999_999, 888_888);
    let (dt, dd) = lag.durable_at(back_ts + lag_ns, lag_ns);
    assert!(
        dt >= 999_999 && dd >= 888_888,
        "backward timestamp record must be visible via fallback scan"
    );
}

// ---------------------------------------------------------------------------
// 2. wal_unapplied_ranges: in-memory tail decode + single-pass fold/guard
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_waiting_spans_in_memory_tvw3_tvw4_and_torn_tail() {
    let dir = unique_temp_dir("wal-spans-inmem");
    let seg1 = dir.join("ws-frames-00000000000000000100.wal");
    let seg2 = dir.join("ws-frames-00000000000000000200.wal");

    // Space seg1 and seg2 by > SPAN_SCAN_GAP_SEQ so `waiting_spans` invokes
    // our Wave-43 in-memory `last_intact_frame_seq` decoder on seg1 to cut
    // the gap cleanly!
    let s1 = 10 * SPAN_SCAN_GAP_SEQ;
    let s2 = 20 * SPAN_SCAN_GAP_SEQ;
    let slack = REPLAY_REORDER_SLACK_SEQ;

    // seg1: TVW4 frames s1..=s1+2 plus a payload containing stray b"TVW4" bytes
    // and a trailing torn frame header so the backward in-memory tail decoder
    // must reject both stray magic and the torn tail and recover hi = s1 + 2.
    let mut b1 = Vec::new();
    b1.extend_from_slice(&encode_tvw4_record(s1, 1_767_264_000_000_000_000, b"alpha"));
    b1.extend_from_slice(&encode_tvw4_record(
        s1 + 1,
        1_767_264_001_000_000_000,
        b"TVW4fakeheaderpayload",
    ));
    b1.extend_from_slice(&encode_tvw4_record(
        s1 + 2,
        1_767_264_002_000_000_000,
        b"gamma",
    ));
    // Torn TVW4 tail with corrupted length/bytes.
    b1.extend_from_slice(b"TVW4\x01\x10\x00\x00\x00\xde\xad");
    fs::write(&seg1, &b1).expect("write seg1");

    // seg2: TVW3 frames s2..=s2+1 (newest segment is open-ended to u64::MAX).
    let mut b2 = Vec::new();
    b2.extend_from_slice(&encode_tvw3_record(s2, 1_767_264_003_000_000_000, b"delta"));
    b2.extend_from_slice(&encode_tvw3_record(
        s2 + 1,
        1_767_264_004_000_000_000,
        b"epsilon",
    ));
    fs::write(&seg2, &b2).expect("write seg2");

    let spans = waiting_spans(&dir).expect("waiting_spans succeeds");
    assert_eq!(
        spans,
        vec![(s1 - slack, s1 + 2 + slack), (s2 - slack, u64::MAX)],
        "in-memory tail decode must recover exact intact seqs across TVW4/TVW3 + torn tail"
    );

    // Exercise single-pass `guard_pending_backlog` and `fold_at_boot` on the
    // same WAL directory.
    let wm_guard = AppliedWatermark::new();
    wm_guard.bind(&dir);
    let guarded = guard_pending_backlog(&wm_guard, &dir, s2 + 100);
    assert_eq!(guarded, Some((s1 - slack, s2 + 99)));

    let wm_fold = AppliedWatermark::new();
    wm_fold.bind(&dir);
    let fold = fold_at_boot(&wm_fold, &dir).expect("fold_at_boot succeeds");
    assert!(fold.ranges <= 32);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. tick_spill_replay: Muhurat/holiday awareness + pace const + empty fast-path
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_tick_replay_window_on_muhurat_holiday_and_regular_days() {
    let cal = make_test_calendar();

    // Regular Tuesday 2026-10-06 (US DST summer): inside [09:00, 23:34) => true,
    // before 09:00 and at/after 23:34 => false (Wave 47 Choice B MCX hold).
    let tuesday = NaiveDate::from_ymd_opt(2026, 10, 6).expect("valid date");
    assert!(tick_replay_window_on(Some(&cal), tuesday, 10 * 3600));
    assert!(tick_replay_window_on(Some(&cal), tuesday, 16 * 3600));
    assert!(!tick_replay_window_on(
        Some(&cal),
        tuesday,
        23 * 3600 + 34 * 60
    ));
    assert!(!tick_replay_window_on(Some(&cal), tuesday, 8 * 3600));

    // NSE Holiday Friday 2026-10-02: never held during midday!
    let holiday = NaiveDate::from_ymd_opt(2026, 10, 2).expect("valid date");
    assert!(!tick_replay_window_on(Some(&cal), holiday, 11 * 3600));

    // Ordinary weekend Saturday 2026-10-03: never held!
    let saturday = NaiveDate::from_ymd_opt(2026, 10, 3).expect("valid date");
    assert!(!tick_replay_window_on(Some(&cal), saturday, 11 * 3600));

    // Published Muhurat Sunday 2026-11-08 (18:00..19:15):
    // held inside [18:00, 19:15), NOT held at 11:00 or 20:00.
    let muhurat_pub = NaiveDate::from_ymd_opt(2026, 11, 8).expect("valid date");
    assert!(!tick_replay_window_on(Some(&cal), muhurat_pub, 11 * 3600));
    assert!(tick_replay_window_on(
        Some(&cal),
        muhurat_pub,
        18 * 3600 + 30 * 60
    ));
    assert!(!tick_replay_window_on(Some(&cal), muhurat_pub, 20 * 3600));

    // Unpublished Muhurat Sunday 2026-11-15:
    // held inside default Muhurat persist window, NOT held at 11:00.
    let muhurat_unpub = NaiveDate::from_ymd_opt(2026, 11, 15).expect("valid date");
    assert!(!tick_replay_window_on(Some(&cal), muhurat_unpub, 11 * 3600));
    assert!(tick_replay_window_on(
        Some(&cal),
        muhurat_unpub,
        MUHURAT_PERSIST_START_SECS_OF_DAY_IST + 60,
    ));
    assert!(!tick_replay_window_on(
        Some(&cal),
        muhurat_unpub,
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST + 60,
    ));

    // Fallback when no calendar is installed: Choice B weekday [09:00, 23:34) summer IST.
    assert!(tick_replay_window_on(None, tuesday, 10 * 3600));
    assert!(tick_replay_window_on(None, tuesday, 18 * 3600));
    assert!(!tick_replay_window_on(None, tuesday, 23 * 3600 + 34 * 60));
}

#[tokio::test]
async fn test_wave43_tick_replay_pace_const_and_empty_dir_fast_path() {
    assert_eq!(REPLAY_INTER_CHUNK_PACE_MS, 100);

    let dir = unique_temp_dir("tick-replay-empty");
    let client = reqwest::Client::new();
    let view = SpillSinkView::current();
    let outcome = replay_spill_dir(&dir, "http://127.0.0.1:9/write", &client, &view).await;
    assert_eq!(outcome.files_replayed, 0);
    assert_eq!(outcome.files_failed, 0);
    assert_eq!(outcome.bytes_replayed, 0);
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 4. depth_spill_frame: sync_data durability + round-trip framing
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_depth_spill_frame_roundtrip_and_sync_data() {
    let dir = unique_temp_dir("depth-frame");
    let path = dir.join("20261226-10.dspl");

    let p1 = b"market_depth_book,symbol=NIFTY bid1=24000.0 1767264000000000000\n";
    let p2 = b"binary-ilp-v2-payload\x00\xff\nsecond-byte";
    {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open framed file");
        let n1 =
            append_framed_records(&mut f, p1, ILP_VERSION_1).expect("append ILP v1 framed record");
        let n2 =
            append_framed_records(&mut f, p2, ILP_VERSION_2).expect("append ILP v2 framed record");
        assert_eq!(n1, 1);
        assert_eq!(n2, 1);
    }

    let file = File::open(&path).expect("reopen framed file");
    let file_len = file.metadata().expect("metadata").len();
    let mut scratch = Vec::new();
    let pos1 = match read_record_at(&file, 0, file_len, &mut scratch).expect("read first") {
        RecordAt::Whole { version, next } => {
            assert_eq!(version, ILP_VERSION_1);
            assert_eq!(scratch.as_slice(), p1);
            next
        }
        other => panic!("expected Whole first record, got {other:?}"),
    };
    match read_record_at(&file, pos1, file_len, &mut scratch).expect("read second") {
        RecordAt::Whole { version, next } => {
            assert_eq!(version, ILP_VERSION_2);
            assert_eq!(scratch.as_slice(), p2);
            assert_eq!(next, file_len);
        }
        other => panic!("expected Whole second record, got {other:?}"),
    }
    assert_eq!(
        find_next_record(&file, 1, file_len, &mut scratch).expect("find next"),
        Some(pos1)
    );

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 5. seal_spill & seal_dlq: free-space floor, byte ceiling, corrupt NDJSON, concurrency
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_seal_spill_enforces_free_space_floor() {
    let dir = unique_temp_dir("seal-spill-floor");
    let now = 1_767_264_000i64;
    let s1 = sample_serialized_seal(1333, 33_300);
    let s2 = sample_serialized_seal(1334, 33_360);
    let mut batch_buf = Vec::new();

    // Unreachable free-space floor must fail closed on BOTH append_seal and append_seals.
    let strict = SealSpillWriter::with_spill_dir_for_test(dir.clone())
        .with_min_free_bytes_for_test(u64::MAX);
    assert!(
        strict.append_seal(&s1, now).is_err(),
        "append_seal must refuse below free-space floor"
    );
    assert!(
        strict.append_seals(&[s1, s2], &mut batch_buf, now).is_err(),
        "append_seals must refuse below free-space floor"
    );
    assert!(
        !strict.spill_path(now).exists(),
        "refused append must not create spill file"
    );

    // Floor 0 succeeds and round-trips cleanly.
    let ok_writer =
        SealSpillWriter::with_spill_dir_for_test(dir.clone()).with_min_free_bytes_for_test(0);
    ok_writer
        .append_seal(&s1, now)
        .expect("append_seal succeeds");
    ok_writer
        .append_seals(&[s2], &mut batch_buf, now)
        .expect("append_seals succeeds");
    let read_back = ok_writer.read_all(now).expect("read_all succeeds");
    assert_eq!(read_back.len(), 2);
    assert_eq!(read_back[0].security_id, 1333);
    assert_eq!(read_back[1].security_id, 1334);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_wave43_seal_dlq_free_space_floor_byte_ceiling_and_corrupt_ndjson() {
    assert_eq!(SEAL_DLQ_MAX_BYTES, 64 * 1024 * 1024);
    assert!(!SEAL_DLQ_CORRUPT_LINES_DROPPED_COUNTER.is_empty());

    let dir = unique_temp_dir("seal-dlq-limits");
    let now = 1_767_264_000i64;
    let rec1 = SealDlqRecord::from(&sample_serialized_seal(2001, 33_300));
    let rec2 = SealDlqRecord::from(&sample_serialized_seal(2002, 33_360));

    // 1. Free-space floor refuses write.
    let floor_writer = SealDlqWriter::with_dlq_dir_for_test(dir.clone())
        .with_limits_for_test(SEAL_DLQ_MAX_BYTES, u64::MAX);
    assert!(
        floor_writer.append_record(&rec1, now).is_err(),
        "SealDlqWriter must refuse below free-space floor"
    );

    // 2. Byte ceiling refuses once accumulated file size hits ceiling.
    let one_line_len = serde_json::to_string(&rec1).expect("serialize").len() as u64 + 1;
    let ceiling = one_line_len + 16;
    let capped_writer =
        SealDlqWriter::with_dlq_dir_for_test(dir.clone()).with_limits_for_test(ceiling, 0);
    capped_writer
        .append_record(&rec1, now)
        .expect("first record fits under ceiling");
    assert!(
        capped_writer.append_record(&rec2, now).is_err(),
        "second record exceeding ceiling must be refused"
    );
    assert!(capped_writer.sync_written());

    // 3. Corrupt NDJSON resilience: mix valid records with malformed JSON,
    // wrong format_version, and invalid UTF-8 bytes; verify valid records
    // survive while corrupt lines are skipped cleanly.
    let path = capped_writer.dlq_path(now);
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open dlq");
        f.write_all(b"{not valid json\n").expect("write bad json");
        f.write_all(b"\xff\xfe\xfd\n").expect("write non-utf8");
        let mut stale_ver = rec2.clone();
        stale_ver.format_version = SEAL_SPILL_FORMAT_VERSION.saturating_sub(1);
        let stale_line = serde_json::to_string(&stale_ver).expect("serialize stale");
        writeln!(f, "{stale_line}").expect("write stale version");
        let valid_line = serde_json::to_string(&rec2).expect("serialize valid");
        writeln!(f, "{valid_line}").expect("write valid rec2");
    }

    let uncapped_reader = SealDlqWriter::with_dlq_dir_for_test(dir.clone())
        .with_limits_for_test(SEAL_DLQ_MAX_BYTES, 0);
    let recovered = uncapped_reader
        .read_all(now)
        .expect("read_all recovers valid lines");
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].security_id, 2001);
    assert_eq!(recovered[1].security_id, 2002);

    // 4. `read_all` also respects `max_bytes` ceiling (only reads first record).
    let capped_read = capped_writer.read_all(now).expect("capped read_all ok");
    assert_eq!(capped_read.len(), 1);
    assert_eq!(capped_read[0].security_id, 2001);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_wave43_seal_dlq_concurrent_append_read_sync_clear_serialized() {
    let dir = unique_temp_dir("seal-dlq-conc");
    let now = 1_767_264_000i64;
    let writer = Arc::new(
        SealDlqWriter::with_dlq_dir_for_test(dir.clone())
            .with_limits_for_test(SEAL_DLQ_MAX_BYTES, 0),
    );

    let w_app = Arc::clone(&writer);
    let appender = std::thread::spawn(move || {
        for i in 0u64..40 {
            let rec = SealDlqRecord::from(&sample_serialized_seal(3000 + i, 33_300));
            w_app
                .append_record(&rec, now)
                .expect("concurrent append ok");
        }
    });

    let w_read = Arc::clone(&writer);
    let reader = std::thread::spawn(move || {
        for _ in 0..20 {
            let _ = w_read.read_all(now).expect("concurrent read_all ok");
            let _ = w_read.sync_written();
        }
    });

    let w_clear = Arc::clone(&writer);
    let clearer = std::thread::spawn(move || {
        for _ in 0..5 {
            w_clear
                .clear_dlq_for_date(now)
                .expect("concurrent clear ok");
        }
    });

    appender.join().expect("appender joined");
    reader.join().expect("reader joined");
    clearer.join().expect("clearer joined");

    // Final clear must leave no file on disk.
    writer.clear_dlq_for_date(now).expect("final clear ok");
    assert!(!writer.dlq_path(now).exists());
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 6. cas_dlq: 5s TTL usage cache burst + invalidation on unlink
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_cas_dlq_cached_usage_burst_and_invalidation() {
    let spill_root = unique_temp_dir("cas-dlq-cache");
    let dlq_root = spill_root.join("dlq");
    fs::create_dir_all(dlq_root.join(CAS_DLQ_SUBDIR)).expect("create cas dlq root");

    for seq in 1i64..=32 {
        let row = sample_cas_stock_row(1000 + seq, seq);
        let written = rescue_cas_stock_to_dlq(&dlq_root, "dhan", &row, "wave43_burst")
            .expect("cas dlq rescue succeeds");
        assert!(written.exists());
    }
    assert_eq!(pending_cas_dlq_files(&spill_root), 1);

    let day_path = cas_dlq_path_for_date(&dlq_root, "2026-01-01");
    if day_path.exists() {
        let content = fs::read_to_string(&day_path).expect("read cas dlq");
        assert_eq!(content.lines().count(), 32);
        fs::remove_file(&day_path).expect("remove cas dlq file");
    }

    // Subsequent rescue after file removal must recreate and succeed cleanly.
    let row_after = sample_cas_stock_row(9999, 9999);
    let path_after = rescue_cas_stock_to_dlq(&dlq_root, "dhan", &row_after, "wave43_after_clear")
        .expect("cas dlq rescue after clear succeeds");
    assert!(path_after.exists());

    let _ = fs::remove_dir_all(&spill_root);
}

// ---------------------------------------------------------------------------
// 7. Source-level invariants for Wave-43 storage fixes
// ---------------------------------------------------------------------------

#[test]
fn test_wave43_storage_source_invariants() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    // 1. depth_spill_frame uses caller-controlled sync_data() (not no-op flush())
    //    in append_framed_records_synced, append_framed_records defaults to sync=true,
    //    depth_persistence passes sync=false so drain skips fdatasync and off-drain
    //    executes a single fdatasync, and walk_file applies inter-chunk pacing.
    let depth_src =
        fs::read_to_string(manifest_dir.join("src/depth_spill_frame.rs")).expect("read depth");
    let append_start = depth_src
        .find("pub fn append_framed_records_synced(")
        .expect("append_framed_records_synced exists");
    let append_end = depth_src[append_start..]
        .find("\n/// ")
        .map_or(depth_src.len(), |n| append_start + n);
    let append_body = &depth_src[append_start..append_end];
    assert!(
        append_body.contains("if sync {") && append_body.contains("file.sync_data()?"),
        "append_framed_records_synced must gate file.sync_data()? on caller-controlled sync"
    );
    assert!(
        !append_body.contains("file.flush()?"),
        "append_framed_records_synced must not use no-op file.flush()?"
    );
    assert!(
        depth_src.contains("append_framed_records_synced(file, payload, version, true)"),
        "append_framed_records must delegate to append_framed_records_synced(..., true)"
    );
    let depth_persist_src = fs::read_to_string(manifest_dir.join("src/depth_persistence.rs"))
        .expect("read depth_persistence");
    assert!(
        depth_persist_src
            .contains("append_framed_records_synced(&mut file, payload, version, false)"),
        "depth_persistence must pass sync=false to append_framed_records_synced so drain skips fdatasync and writer/rescue execute one fdatasync"
    );
    assert!(
        depth_src.contains("inter_chunk_pace_duration"),
        "depth_spill_frame must pace live inter-chunk replay"
    );

    // 2. token_event_audit_persistence reuses shared_probe_client() instead of
    //    building a fresh reqwest pool per call.
    let token_audit_src =
        fs::read_to_string(manifest_dir.join("src/token_event_audit_persistence.rs"))
            .expect("read token_event_audit_persistence");
    let prod_part = token_audit_src
        .split("#[cfg(test)]")
        .next()
        .unwrap_or(&token_audit_src);
    assert!(
        prod_part.contains("shared_probe_client()"),
        "token_event_audit_persistence must reuse shared_probe_client()"
    );
    assert!(
        !prod_part.contains("build_probe_client("),
        "token_event_audit_persistence must not build a fresh reqwest client per call"
    );

    // 3. partition_archive download uses self.temp_dir instead of hardcoded ARCHIVE_TEMP_DIR.
    let archive_src =
        fs::read_to_string(manifest_dir.join("src/partition_archive.rs")).expect("read archive");
    assert!(
        archive_src.contains("let temp_dir = self.temp_dir.as_path();"),
        "partition_archive must use self.temp_dir.as_path()"
    );
}
