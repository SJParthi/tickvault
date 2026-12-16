//! Wave-31 Lane 3 integration coverage & chaos regression tests for `tickvault-storage`.
//!
//! 1. Part C coverage: tests for all remaining `pub fn`s in `crates/storage/src/`
//!    (`depth_persistence`, `partition_archive`, `tick_ilp`, `tick_persistence`,
//!    `tick_spill_replay`, `wal_suspension_watcher`, `ws_frame_spill`).
//! 2. Part A chaos regressions:
//!    - Non-finite `f64` (`NaN` / `±Inf`) ILP v1 batch-poisoning guards in
//!      `DepthWriter` and `ShadowCandleWriter`.
//!    - Bounded verification byte budget + 4-byte window-boundary magic scan in
//!      `depth_spill_frame::find_next_record`.
//!    - ILP symbol/string sanitization + non-empty fallbacks in
//!      `dhan_live_crossverify_persistence`, `option_contract_1m_rest_persistence`,
//!      and `day_repair_audit_persistence`.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tickvault_common::feed::Feed;
use tickvault_storage::day_repair_audit_persistence::{
    DayRepairAuditRow, DayRepairAuditWriter, DayRepairOutcome, DayRepairStep,
};
use tickvault_storage::depth_persistence::{DepthRow, DepthWriter};
use tickvault_storage::depth_spill_frame::{
    FRAME_HEADER_BYTES, FRAME_MAGIC, ILP_VERSION_1, append_framed_records, find_next_record,
};
use tickvault_storage::dhan_live_crossverify_persistence::{
    DhanLiveXverifyAuditWriter, DhanLiveXverifyCellFinding, DhanLiveXverifyCellKind,
    DhanRestTapeRow,
};
use tickvault_storage::option_contract_1m_rest_persistence::{
    OptionContract1mRestRow, OptionContract1mRestWriter,
};
use tickvault_storage::partition_archive::{
    partition_archive_audit_create_ddl, sidecar_archive_key,
};
use tickvault_storage::shadow_candle_writer::ShadowCandleWriter;
use tickvault_storage::shadow_seal_columns::ShadowSealRow;
use tickvault_storage::tick_ilp::{
    RAW_REQUEST_MAX_TIMEOUT, RawIlpSender, TickIlpEncoder, raw_request_timeout_with,
};
use tickvault_storage::tick_persistence::{TickWriter, tick_spill_max_bytes};
use tickvault_storage::tick_spill_replay::is_permanent_refusal;
use tickvault_storage::wal_applied_watermark::AppliedSnapshot;
use tickvault_storage::wal_suspension_watcher::{
    WAL_APPLY_LAG_GROWING_POLLS, WAL_APPLY_LAG_MIN_TXN, WalLagTracker, WalProbeFailure,
    WalSuspensionTracker, WalTableRow, parse_wal_tables_response,
};
use tickvault_storage::ws_frame_spill::{
    WsFrameSpill, WsType, current_frame_seq, highest_frame_seq_on_disk, lock_wal_dir,
    next_frame_seq, prune_active_segments_at, prune_archived_segments_at, receipt_nanos_from,
    seed_frame_seq_from_disk,
};

fn fresh_temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "tv-wave31-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// Part C — Coverage for all remaining untested pub fns in crates/storage
// ============================================================================

#[test]
fn test_split_rescue_offload_depth_writer_opens_channel() {
    let mut writer = DepthWriter::for_test(Feed::Dhan);
    let (_sink, rx) = writer.split_rescue_offload();
    assert!(
        rx.try_recv().is_err(),
        "fresh depth rescue channel must start empty"
    );
    writer.close_rescue_offload();
    assert!(
        matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ),
        "close_rescue_offload must disconnect the receiver so the rescue thread can exit"
    );
}

#[test]
fn test_close_rescue_offload_depth_writer_is_idempotent() {
    let mut writer = DepthWriter::for_test(Feed::Dhan);
    let (_sink, rx) = writer.split_rescue_offload();
    writer.close_rescue_offload();
    // Second close on an already-inline writer must be a clean no-op.
    writer.close_rescue_offload();
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn test_sidecar_archive_key_formats_expected_s3_path() {
    let key = sidecar_archive_key("ticks", "2026-12-15", "deadbeef01234567");
    assert!(
        key.ends_with("/ticks/2026-12-15.sha-deadbeef01234567.csv.gz"),
        "{key}"
    );
    assert!(key.contains(".sha-deadbeef01234567.csv.gz"), "{key}");
}

#[test]
fn test_partition_archive_audit_create_ddl_contains_table_and_dedup() {
    let ddl = partition_archive_audit_create_ddl();
    assert!(
        ddl.starts_with("CREATE TABLE IF NOT EXISTS partition_archive_audit"),
        "{ddl}"
    );
    assert!(ddl.contains("timestamp(ts) PARTITION BY DAY"), "{ddl}");
    assert!(ddl.contains("DEDUP UPSERT KEYS("), "{ddl}");
    assert!(ddl.contains("gzip_sha256"), "{ddl}");
    assert!(ddl.contains("s3_key"), "{ddl}");
}

#[test]
fn test_raw_request_timeout_with_respects_throughput_and_cap() {
    let base = Duration::from_secs(5);
    assert_eq!(
        raw_request_timeout_with(1_000_000, base, 0),
        base,
        "zero throughput floor disables extra transfer allowance"
    );
    assert_eq!(
        raw_request_timeout_with(200_000, base, 100_000),
        Duration::from_secs(7),
        "200 KB at 100 KB/s adds exactly 2s to the 5s base"
    );
    assert_eq!(
        raw_request_timeout_with(usize::MAX, base, 1),
        RAW_REQUEST_MAX_TIMEOUT,
        "huge payload must clamp at RAW_REQUEST_MAX_TIMEOUT"
    );
}

#[test]
fn test_timeout_for_matches_configured_sender_bounds() {
    let sender = RawIlpSender::with_timeouts("127.0.0.1", 1, Duration::from_secs(4), 50_000)
        .expect("build RawIlpSender");
    assert_eq!(sender.timeout_for(0), Duration::from_secs(4));
    assert_eq!(sender.timeout_for(100_000), Duration::from_secs(6));
    assert_eq!(sender.timeout_for(usize::MAX), RAW_REQUEST_MAX_TIMEOUT);
}

#[test]
fn test_tick_spill_max_bytes_respects_floor() {
    let cap = tick_spill_max_bytes();
    assert!(
        cap >= 128 * 1024 * 1024,
        "tick spill cap must be at least 128 MiB floor, got {cap}"
    );
    assert_eq!(
        cap,
        tick_spill_max_bytes(),
        "tick_spill_max_bytes must be stable across calls"
    );
}

#[test]
fn test_split_rescue_offload_tick_writer_opens_channel() {
    let mut writer = TickWriter::for_test(Feed::Dhan);
    let (_sink, rx) = writer.split_rescue_offload();
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "fresh tick rescue channel must start open and empty"
    );
    writer.close_rescue_offload();
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn test_close_rescue_offload_tick_writer_closes_channel_cleanly() {
    let mut writer = TickWriter::for_test(Feed::Dhan);
    let (_sink, rx) = writer.split_rescue_offload();
    writer.close_rescue_offload();
    writer.close_rescue_offload();
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn test_is_permanent_refusal_classifies_4xx_vs_5xx() {
    assert!(is_permanent_refusal(400));
    assert!(is_permanent_refusal(422));
    assert!(!is_permanent_refusal(408), "408 timeout is transient");
    assert!(!is_permanent_refusal(429), "429 rate-limit is transient");
    assert!(!is_permanent_refusal(500));
    assert!(!is_permanent_refusal(503));
    assert!(!is_permanent_refusal(204));
}

#[test]
fn test_parse_wal_tables_response_handles_valid_and_malformed() {
    let valid = serde_json::json!({
        "columns": [
            {"name": "name"},
            {"name": "suspended"},
            {"name": "writerTxn"},
            {"name": "sequencerTxn"},
            {"name": "errorTag"},
            {"name": "errorMessage"}
        ],
        "dataset": [
            ["ticks", false, 100, 100, "", ""],
            ["market_depth", true, 50, 90, "DISK_FULL", "no space left"]
        ]
    });
    let (rows, skipped) = parse_wal_tables_response(&valid).expect("valid wal_tables payload");
    assert_eq!(skipped, 0);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "ticks");
    assert!(!rows[0].suspended);
    assert_eq!(rows[1].name, "market_depth");
    assert!(rows[1].suspended);
    assert_eq!(rows[1].error_tag.as_deref(), Some("DISK_FULL"));

    let missing_col = serde_json::json!({
        "columns": [{"name": "name"}],
        "dataset": []
    });
    assert_eq!(
        parse_wal_tables_response(&missing_col),
        Err(WalProbeFailure::MissingColumn)
    );

    let bad_shape = serde_json::json!({"unexpected": true});
    assert_eq!(
        parse_wal_tables_response(&bad_shape),
        Err(WalProbeFailure::Parse)
    );
}

#[test]
fn test_currently_suspended_tracks_rising_and_falling_edges() {
    let mut tracker = WalSuspensionTracker::new();
    assert_eq!(tracker.currently_suspended(), 0);

    let suspended_row = WalTableRow {
        name: "ticks".to_owned(),
        suspended: true,
        writer_txn: Some(10),
        sequencer_txn: Some(20),
        error_tag: Some("ERR".to_owned()),
        error_message: Some("boom".to_owned()),
    };
    let delta1 = tracker.observe(std::slice::from_ref(&suspended_row));
    assert_eq!(delta1.newly_suspended.len(), 1);
    assert_eq!(tracker.currently_suspended(), 1);

    let recovered_row = WalTableRow {
        suspended: false,
        ..suspended_row
    };
    let delta2 = tracker.observe(&[recovered_row]);
    assert_eq!(delta2.recovered, vec!["ticks".to_owned()]);
    assert_eq!(tracker.currently_suspended(), 0);
}

#[test]
fn test_tracked_len_tracks_distinct_tables_under_lag() {
    let mut tracker = WalLagTracker::new();
    assert_eq!(tracker.tracked_len(), 0);
    let rows = vec![
        WalTableRow {
            name: "ticks".to_owned(),
            suspended: false,
            writer_txn: Some(100),
            sequencer_txn: Some(100 + WAL_APPLY_LAG_MIN_TXN),
            error_tag: None,
            error_message: None,
        },
        WalTableRow {
            name: "market_depth".to_owned(),
            suspended: false,
            writer_txn: Some(200),
            sequencer_txn: Some(200 + WAL_APPLY_LAG_MIN_TXN),
            error_tag: None,
            error_message: None,
        },
    ];
    let _ = tracker.observe(&rows);
    assert_eq!(tracker.tracked_len(), 2);
}

#[test]
fn test_reported_count_latches_after_growing_polls_and_releases() {
    let mut tracker = WalLagTracker::new();
    assert_eq!(tracker.reported_count(), 0);
    // Feed strictly growing lag above WAL_APPLY_LAG_MIN_TXN for WAL_APPLY_LAG_GROWING_POLLS + 1 polls.
    for step in 0..=(WAL_APPLY_LAG_GROWING_POLLS as i64) {
        let lag = WAL_APPLY_LAG_MIN_TXN + step * 500;
        let row = WalTableRow {
            name: "ticks".to_owned(),
            suspended: false,
            writer_txn: Some(100),
            sequencer_txn: Some(100 + lag),
            error_tag: None,
            error_message: None,
        };
        let _ = tracker.observe(&[row]);
    }
    assert_eq!(
        tracker.reported_count(),
        1,
        "sustained growing lag must latch reported_count == 1"
    );

    // Dropping lag below floor clears the latch.
    let healthy = WalTableRow {
        name: "ticks".to_owned(),
        suspended: false,
        writer_txn: Some(10_000),
        sequencer_txn: Some(10_000),
        error_tag: None,
        error_message: None,
    };
    let _ = tracker.observe(&[healthy]);
    assert_eq!(
        tracker.reported_count(),
        0,
        "lag falling to 0 must release the latch"
    );
}

#[test]
fn test_receipt_nanos_from_returns_positive_epoch_nanos() {
    let t1 = Instant::now();
    let n1 = receipt_nanos_from(t1);
    let t2 = Instant::now();
    let n2 = receipt_nanos_from(t2);
    assert!(
        n1 > 1_700_000_000_000_000_000,
        "expected modern epoch nanos, got {n1}"
    );
    assert!(
        n2 >= n1,
        "receipt_nanos_from must be monotonic: {n2} < {n1}"
    );
}

#[test]
fn test_lock_wal_dir_acquires_and_detects_contention() {
    let dir = fresh_temp_dir("lock-wal-dir");
    let guard = lock_wal_dir(&dir)
        .expect("first lock must succeed")
        .expect("lock guard must be returned on writable dir");
    assert!(guard.path().exists(), "lock file must exist on disk");
    assert!(
        lock_wal_dir(&dir).is_err(),
        "second lock on same wal_dir while held must fail closed with Err"
    );
    drop(guard);
    let reacquired = lock_wal_dir(&dir)
        .expect("lock after drop must succeed")
        .expect("reacquired guard");
    assert!(reacquired.path().exists());
    drop(reacquired);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_highest_frame_seq_on_disk_reads_max_seq() {
    let dir = fresh_temp_dir("highest-seq");
    assert_eq!(
        highest_frame_seq_on_disk(&dir),
        0,
        "empty dir has high-water 0"
    );
    let spill = WsFrameSpill::new(&dir).expect("open WsFrameSpill");
    let seq1 = next_frame_seq();
    let seq2 = next_frame_seq();
    let _ = spill.append_with_seq(WsType::LiveFeed, Bytes::from_static(b"pkt-1"), seq1);
    let _ = spill.append_with_seq(WsType::LiveFeed, Bytes::from_static(b"pkt-2"), seq2);
    let _ = spill.shutdown(Duration::from_secs(2));
    drop(spill);
    assert_eq!(highest_frame_seq_on_disk(&dir), seq2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_seed_frame_seq_from_disk_advances_generator() {
    let empty = fresh_temp_dir("seed-seq-empty");
    assert_eq!(seed_frame_seq_from_disk(&empty), 0);
    let _ = std::fs::remove_dir_all(&empty);

    let dir = fresh_temp_dir("seed-seq-advance");
    let spill = WsFrameSpill::new(&dir).expect("open WsFrameSpill");
    let future_seq = current_frame_seq().saturating_add(16 << 16);
    let _ = spill.append_with_seq(WsType::LiveFeed, Bytes::from_static(b"seed"), future_seq);
    let _ = spill.shutdown(Duration::from_secs(2));
    drop(spill);

    let found = seed_frame_seq_from_disk(&dir);
    assert_eq!(found, future_seq);
    let minted = next_frame_seq();
    assert!(
        minted > future_seq,
        "next_frame_seq ({minted}) must advance strictly past disk high-water ({future_seq})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_prune_archived_segments_at_removes_aged_files() {
    let dir = fresh_temp_dir("prune-archived");
    let archive = dir.join("archive");
    std::fs::create_dir_all(&archive).expect("mkdir archive");
    let old_seg = archive.join("ws-frames-00000000000000000001.wal");
    std::fs::write(&old_seg, vec![0u8; 256]).expect("seed archived seg");

    let future_now = SystemTime::now() + Duration::from_secs(3_600);
    let outcome = prune_archived_segments_at(&dir, 60, u64::MAX, future_now);
    assert_eq!(outcome.deleted, 1);
    assert!(!old_seg.exists(), "aged archived segment must be pruned");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_prune_active_segments_at_respects_watermark_and_retention() {
    let dir = fresh_temp_dir("prune-active");
    let seq1 = next_frame_seq();
    let seq2 = next_frame_seq();
    {
        let spill = WsFrameSpill::new(&dir).expect("open first WsFrameSpill");
        let _ = spill.append_with_seq(WsType::LiveFeed, Bytes::from_static(b"seg1"), seq1);
        let _ = spill.shutdown(Duration::from_secs(2));
    }
    let seg1 = dir.join("ws-frames-00000000000000000001.wal");
    let created: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("wal"))
        .collect();
    assert_eq!(created.len(), 1, "expected one WAL segment");
    std::fs::rename(&created[0], &seg1).expect("rename first segment");
    {
        let spill = WsFrameSpill::new(&dir).expect("open second WsFrameSpill");
        let _ = spill.append_with_seq(WsType::LiveFeed, Bytes::from_static(b"seg2"), seq2);
        let _ = spill.shutdown(Duration::from_secs(2));
    }

    let now = SystemTime::now();
    // Without an applied watermark and within retention window, active segments are kept.
    let kept = prune_active_segments_at(&dir, 86_400, 10, now, None);
    assert_eq!(kept.deleted, 0);
    assert_eq!(kept.size_deleted, 0);
    assert!(
        seg1.exists(),
        "active segment without watermark must not be byte-pruned"
    );

    // Past retention age with a zero watermark: zero-loss lock refuses deletion.
    let zero_snap = AppliedSnapshot::default();
    let refused = prune_active_segments_at(
        &dir,
        60,
        u64::MAX,
        now + Duration::from_secs(3_600),
        Some(&zero_snap),
    );
    assert_eq!(refused.deleted, 0);
    assert!(refused.age_kept_unapplied >= 1);
    assert!(seg1.exists(), "unapplied segment must never be age-pruned");

    // Once the applied watermark covers [seq1, seq2 - 1] past the reorder slack, the aged older segment is pruned.
    let applied_hwm =
        seq2.saturating_add(3 * tickvault_storage::wal_applied_watermark::REPLAY_REORDER_SLACK_SEQ);
    let applied_snap = AppliedSnapshot {
        hwm_ticks: applied_hwm,
        hwm_depth: applied_hwm,
        ..AppliedSnapshot::default()
    };
    let aged = prune_active_segments_at(
        &dir,
        60,
        u64::MAX,
        now + Duration::from_secs(3_600),
        Some(&applied_snap),
    );
    assert_eq!(aged.deleted, 1);
    assert!(!seg1.exists(), "aged applied segment must be pruned");
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part A — Chaos regressions for Wave-31 storage fixes
// ============================================================================

#[test]
fn test_wave31_depth_writer_omits_nonfinite_price_without_poisoning_ilp_batch() {
    let mut writer = DepthWriter::for_test(Feed::Dhan);
    let ts = 1_793_268_000_000_000_000_i64;
    for bad_price in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        writer
            .append_row(&DepthRow {
                security_id: 13,
                segment: "NSE_EQ",
                depth_kind: "d20",
                side: "bid",
                level: 1,
                price: bad_price,
                quantity: 100,
                orders: 2,
                capture_seq: 1,
                ts_nanos: ts,
            })
            .expect("non-finite price must omit price column instead of erroring or poisoning ILP");
    }
    let ilp = String::from_utf8_lossy(writer.buffer_bytes());
    assert!(
        !ilp.contains("price="),
        "non-finite price must be omitted (SQL NULL), got: {ilp}"
    );
    assert!(
        !ilp.contains("NaN") && !ilp.contains("inf") && !ilp.contains("Inf"),
        "ILP v1 batch must never contain NaN/Inf tokens: {ilp}"
    );
    assert!(ilp.contains("quantity=100i"), "{ilp}");
}

#[test]
fn test_wave31_shadow_candle_writer_omits_nonfinite_floats_on_both_encoders() {
    let row = ShadowSealRow {
        table_name: "candles_1m",
        timestamp_ist_nanos: 1_716_023_700_i64 * 1_000_000_000,
        security_id: 42,
        segment: "NSE_EQ",
        feed: "dhan",
        open: f64::NAN,
        high: f64::INFINITY,
        low: f64::NEG_INFINITY,
        close: 102.5,
        volume: 10,
        oi: 0,
        tick_count: 1,
        close_pct_from_prev_day: f64::NAN,
        open_pct: f64::INFINITY,
        change_pct: f64::NEG_INFINITY,
        open_gap_pct: 0.0,
        total_buy_qty: 5,
        total_sell_qty: 5,
        open_latency_ns: None,
        close_latency_ns: None,
        window_span_latency_ns: None,
    };

    for encoder in [TickIlpEncoder::Library, TickIlpEncoder::Own] {
        let mut w = ShadowCandleWriter::for_test_with_encoder(encoder);
        w.append_row(&row).expect("append non-finite candle row");
        let ilp = String::from_utf8_lossy(w.buffer_bytes());
        assert!(
            !ilp.contains("NaN") && !ilp.contains("inf") && !ilp.contains("Inf"),
            "encoder {encoder:?} emitted non-finite ILP token: {ilp}"
        );
        assert!(
            !ilp.contains("open=")
                && !ilp.contains("high=")
                && !ilp.contains("low=")
                && !ilp.contains("percentage_change=")
                && !ilp.contains("open_percentage_change="),
            "encoder {encoder:?} must omit non-finite float columns: {ilp}"
        );
        assert!(
            ilp.contains("close=102.5"),
            "finite close column must still be written ({encoder:?}): {ilp}"
        );
    }
}

#[test]
fn test_wave31_depth_spill_frame_resync_bounds_fake_magic_and_crosses_window_boundary() {
    let dir = fresh_temp_dir("depth-frame-resync");

    // 1. Adversarial file packed with fake TVDS headers claiming large payloads + bad CRC:
    //    budget cap must bound work and return Ok(None) cleanly instead of O(N^2) I/O.
    let adv_path = dir.join("adversarial.dspl");
    {
        let mut f = std::fs::File::create(&adv_path).expect("create adversarial");
        // Write 512 KiB packed with fake valid-looking headers claiming 64 KiB payload each.
        let mut fake_hdr = [0u8; FRAME_HEADER_BYTES];
        fake_hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        fake_hdr[4] = ILP_VERSION_1;
        fake_hdr[8..12].copy_from_slice(&(65_536_u32).to_le_bytes());
        fake_hdr[12..16].copy_from_slice(&0xDEAD_BEEF_u32.to_le_bytes());
        let mut buf = Vec::with_capacity(512 * 1024);
        while buf.len() < 512 * 1024 {
            buf.extend_from_slice(&fake_hdr);
        }
        f.write_all(&buf).expect("write adversarial");
    }
    let adv_file = std::fs::File::open(&adv_path).expect("open adversarial");
    let adv_len = adv_file.metadata().expect("meta").len();
    let mut scratch = Vec::new();
    let found = find_next_record(&adv_file, 0, adv_len, &mut scratch).expect("resync ok");
    assert_eq!(
        found, None,
        "fake magic flood must exhaust budget and return None so caller quarantines tail"
    );

    // 2. Valid record whose 4-byte FRAME_MAGIC starts at offset (1 MiB - 2),
    //    straddling the 1 MiB RESYNC_WINDOW_BYTES boundary, MUST still be found.
    let boundary_path = dir.join("boundary.dspl");
    let target_offset = (1024 * 1024 - 2) as u64;
    {
        let mut f = std::fs::File::create(&boundary_path).expect("create boundary");
        // Fill prefix with 'T' bytes (FRAME_MAGIC[0]) to also exercise 4-byte magic check.
        f.write_all(&vec![b'T'; target_offset as usize])
            .expect("write prefix");
        append_framed_records(
            &mut f,
            b"market_depth,side=bid quantity=1i 10\n",
            ILP_VERSION_1,
        )
        .expect("append valid record across boundary");
    }
    let b_file = std::fs::File::open(&boundary_path).expect("open boundary");
    let b_len = b_file.metadata().expect("meta").len();
    let located = find_next_record(&b_file, 0, b_len, &mut scratch).expect("resync ok");
    assert_eq!(
        located,
        Some(target_offset),
        "4-byte magic split across 1 MiB window boundary must be found cleanly"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave31_ilp_sanitization_protects_crossverify_option_and_day_repair_writers() {
    let ts = 1_770_000_900_000_000_000_i64;
    let day = 1_769_990_400_000_000_000_i64;

    // 1. dhan_live_crossverify_persistence
    let mut xv = DhanLiveXverifyAuditWriter::for_test();
    xv.append_cell(
        &DhanLiveXverifyCellFinding {
            trading_date_ist_nanos: day,
            run_ts_ist_nanos: ts,
            segment: "NSE,evil=1\nforged".to_owned(),
            security_id: 13,
            minute_ts_ist_nanos: ts,
            kind: DhanLiveXverifyCellKind::Diverged,
            field: ",=\n",
            live_value: 100.0,
            rest_value: 101.0,
            live_volume: 10,
            rest_volume: 10,
            diff_paise: 100,
        },
        ts,
    )
    .expect("append_cell sanitized");
    xv.append_rest_tape(&DhanRestTapeRow {
        trading_date_ist_nanos: day,
        segment: " ,=\n".to_owned(),
        instrument: "EQUITY,bad=tag\r\n".to_owned(),
        security_id: 13,
        minute_ts_ist_nanos: ts,
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close: 100.5,
        volume: 10,
        fetched_at_nanos: ts,
    })
    .expect("append_rest_tape sanitized");
    assert_eq!(xv.pending(), 2);

    // 2. option_contract_1m_rest_persistence
    let mut opt = OptionContract1mRestWriter::for_test();
    opt.append_row(&OptionContract1mRestRow {
        exchange_segment: "NSE_FNO,bad=1\n",
        underlying_symbol: " ,=\r\n",
        leg: "CE,x=1",
        moneyness: "ATM\n",
        groww_symbol: "NIFTY\u{202E}BAD\nLINE".to_owned(),
        trading_date_ist_nanos: day,
        security_id: 42,
        expiry_ist_nanos: day,
        strike: 24_000.0,
        ts_ist_nanos: ts,
        open: 10.0,
        high: 12.0,
        low: 9.0,
        close: 11.0,
        volume: 100,
        oi: 500,
        close_to_data_ms: 0,
        fetched_at_ist_nanos: ts,
        underlying_spot: 24_000.0,
    })
    .expect("option append_row sanitized");
    assert_eq!(opt.pending(), 1);

    // 3. day_repair_audit_persistence
    let mut repair = DayRepairAuditWriter::for_test();
    let mut r = DayRepairAuditRow::now(
        "2026-12-15,bad=1\n",
        DayRepairStep::Done,
        " ,=\n",
        DayRepairOutcome::Ok,
        "run,1=2\n",
    );
    r.sha256 = "abcd\n1234\0".to_owned();
    r.s3_key = "archive/ticks\r\n/evil".to_owned();
    r.detail = "ok\u{202E}clean\nline".to_owned();
    repair
        .append_row(&r)
        .expect("day_repair append_row sanitized");
    assert_eq!(repair.pending(), 1);
}
