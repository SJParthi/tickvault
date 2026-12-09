//! Tier-3 CAS Dead-Letter Queue (`data/dlq/cas/cas_v1-YYYY-MM-DD.ndjson`).
//!
//! Stores rescued CAS snapshot records as atomic `O_APPEND` full-fidelity NDJSON
//! lines in a dedicated `cas/` subdirectory under `data/dlq/` so
//! `seal_dlq::dlq_bytes_at` (which scans flat `data/dlq/*.ndjson`) never
//! double-counts or inflates `tv_seal_dlq_bytes`, while
//! `rm -rf /opt/tickvault/data/dlq` still covers it.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Duration, Utc};
use metrics::Counter;
use serde::Serialize;
use tracing::error;

use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, MARKET_DEPTH_LEVELS};
use tickvault_common::error_code::ErrorCode;

use crate::cas_persistence::{CasIndexRow, CasStockRow, note_cas_dlq_rescued};
use crate::tick_stage::{ExtraRow, StagedBatch};

/// Subdirectory under the base DLQ root (`data/dlq/cas/`).
pub const CAS_DLQ_SUBDIR: &str = "cas";

/// Local Prometheus counter for Tier-3 CAS DLQ writes (emitted here, never in `tick_persistence.rs`).
pub const CAS_DLQ_RESCUED_METRIC: &str = "tv_cas_dlq_rescued_total";

static C_CAS_DLQ_RESCUED: OnceLock<Counter> = OnceLock::new();

#[derive(Serialize)]
struct CasDlqDepthLevel {
    bp: Option<f64>,
    bq: u32,
    bo: u16,
    ap: Option<f64>,
    aq: u32,
    ao: u16,
}

#[derive(Serialize)]
struct CasDlqRecord<'a> {
    v: u8,
    kind: &'static str,
    feed: &'a str,
    segment: &'static str,
    security_id: i64,
    ts_ist_nanos: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_at_ist_nanos: Option<i64>,
    capture_seq: i64,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    iep: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    buy_qty_at_iep: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sell_qty_at_iep: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imbalance_qty: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_market_orders: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<[CasDlqDepthLevel; MARKET_DEPTH_LEVELS]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    indicative_close: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index_name: Option<&'a str>,
}

/// Returns the daily CAS DLQ path `<dlq_root>/cas/cas_v1-YYYY-MM-DD.ndjson`.
#[must_use]
pub fn cas_dlq_path_for_date(dlq_root: &Path, ist_date: &str) -> PathBuf {
    dlq_root
        .join(CAS_DLQ_SUBDIR)
        // APPROVED: cold-path Tier-3 DLQ filename (never called on hot path)
        .join(format!("cas_v1-{ist_date}.ndjson"))
}

fn today_ist_date_str() -> String {
    let ist = Utc::now() + Duration::seconds(IST_UTC_OFFSET_SECONDS_I64);
    ist.format("%Y-%m-%d").to_string()
}

/// Derives `YYYY-MM-DD` from a row's IST-shifted nanosecond timestamp, falling
/// back to today's wall-clock IST date only when `ts_ist_nanos <= 0`.
fn ist_date_from_ts_nanos(ts_ist_nanos: i64) -> String {
    if ts_ist_nanos > 0 {
        return DateTime::from_timestamp_nanos(ts_ist_nanos)
            .format("%Y-%m-%d")
            .to_string();
    }
    today_ist_date_str()
}

/// Maps a tick spill directory (`<data>/spill/ticks`) to its sibling DLQ root
/// (`<data>/dlq`), falling back to `<spill_dir>/dlq` for shallow test dirs.
#[must_use]
pub(crate) fn dlq_root_from_spill_dir(spill_dir: &Path) -> PathBuf {
    if spill_dir.file_name().and_then(|s| s.to_str()) == Some("ticks")
        && let Some(spill_parent) = spill_dir.parent()
        && spill_parent.file_name().and_then(|s| s.to_str()) == Some("spill")
        && let Some(data_root) = spill_parent.parent()
    {
        return data_root.join("dlq");
    }
    spill_dir.join("dlq")
}

fn stock_record<'a>(feed: &'a str, row: &CasStockRow, reason: &'a str) -> CasDlqRecord<'a> {
    let depth = row.depth.map(|lvl| CasDlqDepthLevel {
        bp: crate::cas_persistence::cas_f32_price(lvl.bid_price),
        bq: lvl.bid_quantity,
        bo: lvl.bid_orders,
        ap: crate::cas_persistence::cas_f32_price(lvl.ask_price),
        aq: lvl.ask_quantity,
        ao: lvl.ask_orders,
    });
    CasDlqRecord {
        v: 1,
        kind: "stock_cas",
        feed,
        segment: row.segment,
        security_id: row.security_id,
        ts_ist_nanos: row.ts_ist_nanos,
        received_at_ist_nanos: row.received_at_ist_nanos,
        capture_seq: row.capture_seq,
        reason,
        iep: crate::cas_persistence::cas_f32_price(row.iep),
        buy_qty_at_iep: Some(row.buy_qty_at_iep),
        sell_qty_at_iep: Some(row.sell_qty_at_iep),
        imbalance_qty: Some(row.imbalance_qty),
        reference_price: crate::cas_persistence::cas_f32_price(row.reference_price),
        has_market_orders: Some(row.has_market_orders),
        depth: Some(depth),
        indicative_close: None,
        index_name: None,
    }
}

fn index_record<'a>(feed: &'a str, row: &'a CasIndexRow, reason: &'a str) -> CasDlqRecord<'a> {
    let name = row.index_name_str();
    CasDlqRecord {
        v: 1,
        kind: row.kind.as_str(),
        feed,
        segment: row.segment,
        security_id: row.security_id,
        ts_ist_nanos: row.ts_ist_nanos,
        received_at_ist_nanos: row.received_at_ist_nanos,
        capture_seq: row.capture_seq,
        reason,
        iep: None,
        buy_qty_at_iep: None,
        sell_qty_at_iep: None,
        imbalance_qty: None,
        reference_price: None,
        has_market_orders: None,
        depth: None,
        indicative_close: crate::cas_persistence::cas_f64_price(row.indicative_close),
        index_name: (!name.is_empty()).then_some(name),
    }
}

fn append_ndjson_block(
    dlq_root: &Path,
    ist_date: &str,
    payload: &[u8],
) -> std::io::Result<PathBuf> {
    let dir = dlq_root.join(CAS_DLQ_SUBDIR);
    fs::create_dir_all(&dir)?;
    let path = cas_dlq_path_for_date(dlq_root, ist_date);
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(payload)?;
    file.sync_data()?;
    Ok(path)
}

fn record_dlq_rescued(count: u64) {
    if count > 0 {
        C_CAS_DLQ_RESCUED
            .get_or_init(|| metrics::counter!(CAS_DLQ_RESCUED_METRIC))
            .increment(count);
        note_cas_dlq_rescued(count);
    }
}

/// Rescues a [`CasStockRow`] to the Tier-3 CAS NDJSON DLQ (`data/dlq/cas/`).
/// Cold path only (invoked when Tier-1 ILP and Tier-2 spill fail).
pub fn rescue_cas_stock_to_dlq(
    dlq_root: &Path,
    feed: &str,
    row: &CasStockRow,
    reason: &str,
) -> std::io::Result<PathBuf> {
    let rec = stock_record(feed, row, reason);
    let mut line = serde_json::to_string(&rec).map_err(std::io::Error::other)?;
    line.push('\n');
    let date = ist_date_from_ts_nanos(row.ts_ist_nanos);
    let res = append_ndjson_block(dlq_root, &date, line.as_bytes());
    if res.is_ok() {
        record_dlq_rescued(1);
    } else if let Err(ref err) = res {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_write_failed",
            kind = "stock_cas",
            ?err,
            "CAS-CAPTURE-01: failed writing rescued CAS stock row to Tier-3 DLQ"
        );
    }
    res
}

/// Rescues a [`CasIndexRow`] to the Tier-3 CAS NDJSON DLQ (`data/dlq/cas/`).
pub fn rescue_cas_index_to_dlq(
    dlq_root: &Path,
    feed: &str,
    row: &CasIndexRow,
    reason: &str,
) -> std::io::Result<PathBuf> {
    let rec = index_record(feed, row, reason);
    let mut line = serde_json::to_string(&rec).map_err(std::io::Error::other)?;
    line.push('\n');
    let date = ist_date_from_ts_nanos(row.ts_ist_nanos);
    let res = append_ndjson_block(dlq_root, &date, line.as_bytes());
    if res.is_ok() {
        record_dlq_rescued(1);
    } else if let Err(ref err) = res {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_write_failed",
            kind = row.kind.as_str(),
            ?err,
            "CAS-CAPTURE-01: failed writing rescued CAS index row to Tier-3 DLQ"
        );
    }
    res
}

/// Cold-path batch Tier-3 rescue for all staged `cas_snapshots` rows in a
/// failed `StagedBatch` when BOTH Tier-1 ILP and Tier-2 tick spill failed.
///
/// Fast-paths in O(1) (`return 0`) when the batch contains no CAS rows.
/// Opens each IST date file once per failed batch with a single `sync_data()`.
pub(crate) fn rescue_staged_cas_to_dlq(
    spill_dir: &Path,
    feed: &str,
    staged: &StagedBatch,
    reason: &str,
) -> usize {
    if !staged.has_cas_rows() {
        return 0;
    }
    // O(1) EXEMPT: cold path only after BOTH QuestDB ILP and Tier-2 spill failed.
    let dlq_root = dlq_root_from_spill_dir(spill_dir);
    let mut by_date: BTreeMap<String, (Vec<u8>, usize)> = BTreeMap::new();
    for extra in staged.extra_rows() {
        let (date, json_res) = match extra {
            ExtraRow::CasStock(row) => (
                ist_date_from_ts_nanos(row.ts_ist_nanos),
                serde_json::to_string(&stock_record(feed, row, reason)),
            ),
            ExtraRow::CasIndex(row) => (
                ist_date_from_ts_nanos(row.ts_ist_nanos),
                serde_json::to_string(&index_record(feed, row, reason)),
            ),
            _ => continue,
        };
        match json_res {
            Ok(line) => {
                let entry = by_date.entry(date).or_default();
                entry.0.extend_from_slice(line.as_bytes());
                entry.0.push(b'\n');
                entry.1 = entry.1.saturating_add(1);
            }
            Err(err) => {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_write_failed",
                    ?err,
                    "CAS-CAPTURE-01: failed serializing CAS row for Tier-3 DLQ"
                );
            }
        }
    }
    let mut rescued = 0usize;
    for (date, (payload, count)) in by_date {
        match append_ndjson_block(&dlq_root, &date, &payload) {
            Ok(_) => {
                record_dlq_rescued(count as u64);
                rescued = rescued.saturating_add(count);
            }
            Err(err) => {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_write_failed",
                    date = date.as_str(),
                    rows = count,
                    ?err,
                    "CAS-CAPTURE-01: failed writing rescued CAS batch to Tier-3 DLQ"
                );
            }
        }
    }
    rescued
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::tick_types::MarketDepthLevel;

    #[test]
    fn test_cas_dlq_path_for_date_dlq_root_from_spill_dir_rescue_cas_stock_to_dlq_rescue_cas_index_to_dlq_and_rescue_staged_cas_to_dlq()
     {
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let mut depth = [MarketDepthLevel::default(); 5];
        depth[0] = MarketDepthLevel {
            bid_quantity: 1_500,
            ask_quantity: 2_000,
            bid_orders: 12,
            ask_orders: 18,
            bid_price: -0.01,
            ask_price: 817.90,
        };
        let stock = CasStockRow::from_wire(
            1333,
            1,
            1_795_447_800_000_000_000,
            7,
            817.80,
            100,
            200,
            -100,
            817.60,
            true,
            depth,
        )
        .expect("stock");
        let path =
            rescue_cas_stock_to_dlq(&tmp_dir, "dhan", &stock, "spill_failed").expect("write");
        assert!(path.starts_with(tmp_dir.join(CAS_DLQ_SUBDIR)));
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"kind\":\"stock_cas\""));
        assert!(text.contains("\"security_id\":1333"));
        assert!(text.contains("\"imbalance_qty\":-100"));
        assert!(text.contains("\"reference_price\":817.6"));
        assert!(text.contains("\"has_market_orders\":true"));
        assert!(text.contains("\"bp\":-0.01"));
        // Verify seal_dlq::dlq_bytes_at (flat root scan) sees 0 bytes!
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);

        let idx =
            CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 8, 25_349.65).expect("idx");
        let path2 = rescue_cas_index_to_dlq(&tmp_dir, "dhan", &idx, "spill_failed").expect("idx");
        assert_eq!(path, path2);
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);

        // Batch rescue from a StagedBatch writes both stock + index rows in one sync.
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let mut batch = StagedBatch::new();
        assert_eq!(
            rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &batch, "test"),
            0
        );
        batch.push_extra(ExtraRow::CasStock(stock), 0);
        batch.push_extra(ExtraRow::CasIndex(idx), 0);
        let rescued = rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &batch, "spill_failed");
        assert_eq!(rescued, 2);
        let dlq_file = cas_dlq_path_for_date(
            &tmp_dir.join("dlq"),
            &ist_date_from_ts_nanos(stock.ts_ist_nanos),
        );
        let batch_text = fs::read_to_string(&dlq_file).expect("batch dlq read");
        assert_eq!(batch_text.lines().count(), 2);

        // Error path on non-directory dlq_root fails cleanly without panic.
        let blocker = tmp_dir.join("not_a_dir");
        fs::write(&blocker, b"x").expect("blocker");
        assert!(rescue_cas_index_to_dlq(&blocker, "dhan", &idx, "err").is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
