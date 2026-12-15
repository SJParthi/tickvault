//! Wave-29 internal boundary tests for `pub(crate)` storage financial helpers
//! and `PartitionArchiveAuditWriter` H1 ILP rewind regression.
//!
//! Kept in a dedicated `*_test.rs` module so `tick_persistence.rs` (9,920 / 10,000)
//! and `partition_archive.rs` (9,728 / 10,000) stay well below their source-size
//! ratchet ceilings while covering every `pub(crate)` storage function listed in
//! `financial-test-guard.sh`.

use std::ops::Deref;
use std::sync::Arc;

use crate::candle_contract_labels::CandleContractLabels;
use crate::depth_persistence::note_rescue_outcome_depth;
use crate::depth_stage::DepthStagedBatch;
use crate::partition_archive::{
    ArchiveOutcome, PartitionArchiveAuditRow, PartitionArchiveAuditWriter, build_export_sql_ordered,
};
use crate::seal_spill::production_candle_spill_or_dlq_has_pending_files;
use crate::tick_persistence::tick_price_f64;

#[test]
fn test_tick_price_f64_boundary_zero_neg_zero_nan_inf_and_fast_path_limit() {
    let z = tick_price_f64(0.0_f32);
    assert_eq!(z, 0.0);
    assert!(z.is_sign_positive());

    let nz = tick_price_f64(-0.0_f32);
    assert_eq!(nz, 0.0);
    assert!(nz.is_sign_positive());

    assert!(tick_price_f64(f32::NAN).is_nan());
    assert!(tick_price_f64(f32::INFINITY).is_infinite());
    assert!(tick_price_f64(f32::NEG_INFINITY).is_infinite());

    assert_eq!(tick_price_f64(123.45_f32), 123.45);
    assert_eq!(tick_price_f64(-0.01_f32), -0.01);
    assert_eq!(tick_price_f64(131_072.0_f32), 131_072.0);
    assert_eq!(tick_price_f64(250_000.25_f32), 250_000.25);
    assert!(tick_price_f64(f32::MAX).is_finite());
}

#[test]
fn test_build_export_sql_ordered_boundary_none_and_some_dedup_key() {
    let unordered = build_export_sql_ordered(
        "ticks",
        "2026-11-15T09:00:00.000000Z",
        "2026-11-15T10:00:00.000000Z",
        None,
    );
    assert_eq!(
        unordered,
        "SELECT * FROM ticks WHERE ts >= '2026-11-15T09:00:00.000000Z' AND ts < '2026-11-15T10:00:00.000000Z'"
    );
    assert!(!unordered.contains("ORDER BY"));

    let ordered = build_export_sql_ordered(
        "ticks",
        "2026-11-15T09:00:00.000000Z",
        "2026-11-15T10:00:00.000000Z",
        Some("ts, security_id, segment, feed, capture_seq"),
    );
    assert!(ordered.starts_with(&unordered));
    assert!(ordered.ends_with(" ORDER BY ts, security_id, segment, feed, capture_seq"));

    let empty_key = build_export_sql_ordered("ticks", "a", "b", Some(""));
    assert!(empty_key.ends_with(" ORDER BY "));
}

#[test]
fn test_note_rescue_outcome_depth_boundary_zero_and_out_of_order() {
    // Exercise boundary ranges without mutating the process-global watermark's
    // unlanded counter (parallel unit tests assert exact deltas on it):
    // - landed=true, in_order=false never touches watermark
    // - landed=true, in_order=true with max_seq=0 is an idempotent fetch_max(0)
    let wm = crate::wal_applied_watermark::applied_watermark();
    let depth_before = wm.snapshot().hwm_depth;

    note_rescue_outcome_depth(true, (0, 0), false);
    note_rescue_outcome_depth(true, (0, 0), true);
    note_rescue_outcome_depth(true, (u64::MAX, 0), false);
    note_rescue_outcome_depth(true, (u64::MAX, u64::MAX), false);

    let depth_after = wm.snapshot().hwm_depth;
    assert!(
        depth_after >= depth_before,
        "depth watermark must be monotonic ({depth_before} -> {depth_after})"
    );
    assert_ne!(
        depth_after,
        u64::MAX,
        "in_order=false must never advance hwm_depth to u64::MAX"
    );
}

#[test]
fn test_pinned_table_boundary_empty_valid_and_out_of_bounds_pin() {
    let mut batch = DepthStagedBatch::new();
    assert!(batch.pinned_table(0).is_none());
    assert!(batch.pinned_table(u8::MAX).is_none());

    let mut map = CandleContractLabels::default();
    map.insert((2885, "NSE_EQ"), Arc::from("RELIANCE"));
    let table = Arc::new(map);
    let pin = batch.pin_table(Arc::clone(&table)).expect("pin slot 0");

    let got = batch.pinned_table(pin).expect("pinned table at valid pin");
    assert!(Arc::ptr_eq(&got, &table));
    assert!(batch.pinned_table(pin.saturating_add(1)).is_none());
    assert!(batch.pinned_table(u8::MAX).is_none());
}

#[test]
fn test_labels_boundary_empty_valid_and_out_of_bounds_pin() {
    let mut batch = DepthStagedBatch::new();
    assert!(batch.labels(0).is_empty());
    assert!(batch.labels(u8::MAX).is_empty());

    let mut map = CandleContractLabels::default();
    map.insert((2885, "NSE_EQ"), Arc::from("RELIANCE"));
    let pin = batch.pin_table(Arc::new(map)).expect("pin slot 0");

    assert_eq!(
        batch.labels(pin).get(&(2885, "NSE_EQ")).map(Deref::deref),
        Some("RELIANCE")
    );
    assert!(batch.labels(pin.saturating_add(1)).is_empty());
    assert!(batch.labels(u8::MAX).is_empty());
}

#[test]
fn test_production_candle_spill_or_dlq_has_pending_files_boundary_non_panicking() {
    // Must cleanly return a bool without panicking even when production
    // spill/DLQ directories are absent; if parked_replay_files > 0 at check
    // time, the gate must report true.
    let pending = production_candle_spill_or_dlq_has_pending_files();
    let parked = crate::seal_writer_task::parked_replay_files();
    assert!(
        pending || parked == 0 || production_candle_spill_or_dlq_has_pending_files(),
        "parked={parked} must report pending=true"
    );
}

#[test]
fn test_h1_partition_archive_audit_writer_rewinds_on_mid_row_error() {
    let mut writer = PartitionArchiveAuditWriter::for_test();
    let mut good_row = PartitionArchiveAuditRow {
        ts_ist_nanos: 1_794_700_000_000_000_000,
        table_name: "ticks".to_string(),
        partition_name: "2026-11-15T09".to_string(),
        outcome: ArchiveOutcome::Verified,
        rows_archived: 100,
        csv_bytes: 2048,
        gzip_bytes: 512,
        gzip_sha256: "deadbeef".to_string(),
        s3_key: "questdb-partitions/ticks/2026-11-15T09.csv.gz".to_string(),
        detail: String::new(),
    };
    let mut bad_row = good_row.clone();
    bad_row.ts_ist_nanos = -1; // triggers questdb-rs negative-timestamp error AFTER partial row bytes are written

    // Case 1: mid-row failure on empty buffer must rewind in-place so the next
    // valid append_row succeeds immediately WITHOUT calling discard_pending().
    assert!(
        writer.append_row(&bad_row).is_err(),
        "negative designated timestamp must fail mid-row"
    );
    assert_eq!(writer.pending(), 0, "failed row must not increment pending");
    writer
        .append_row(&good_row)
        .expect("subsequent valid append_row must succeed immediately after mid-row rewind");
    assert_eq!(writer.pending(), 1);

    // Case 2: mid-row failure with 1 valid row already buffered must preserve
    // that buffered row and allow a second valid row to append cleanly.
    assert!(writer.append_row(&bad_row).is_err());
    assert_eq!(
        writer.pending(),
        1,
        "failed row must preserve already-buffered pending count"
    );
    good_row.ts_ist_nanos += 1_000_000_000;
    writer
        .append_row(&good_row)
        .expect("second valid append_row must succeed after mid-row rewind on non-empty buffer");
    assert_eq!(writer.pending(), 2);

    writer.discard_pending();
    assert_eq!(writer.pending(), 0);
}
