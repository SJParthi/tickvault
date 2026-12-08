//! Tier-3 CAS Dead-Letter Queue (`data/dlq/cas/cas_v1-YYYY-MM-DD.ndjson`).
//!
//! Stores rescued CAS snapshot records as atomic `O_APPEND` NDJSON lines in a
//! dedicated `cas/` subdirectory under `data/dlq/` so `seal_dlq::dlq_bytes_at`
//! (which scans flat `data/dlq/*.ndjson`) never double-counts or inflates
//! `tv_seal_dlq_bytes`, while `rm -rf /opt/tickvault/data/dlq` still covers it.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{Duration, Utc};
use metrics::Counter;
use serde::Serialize;
use tracing::error;

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;

use crate::cas_persistence::{CasIndexRow, CasStockRow, note_cas_dlq_rescued};

/// Subdirectory under the base DLQ root (`data/dlq/cas/`).
pub const CAS_DLQ_SUBDIR: &str = "cas";

/// Local Prometheus counter for Tier-3 CAS DLQ writes (emitted here, never in `tick_persistence.rs`).
pub const CAS_DLQ_RESCUED_METRIC: &str = "tv_cas_dlq_rescued_total";

static C_CAS_DLQ_RESCUED: OnceLock<Counter> = OnceLock::new();

#[derive(Serialize)]
struct CasDlqRecord<'a> {
    v: u8,
    kind: &'static str,
    feed: &'a str,
    segment: &'static str,
    security_id: i64,
    ts_ist_nanos: i64,
    capture_seq: i64,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    iep: Option<f32>,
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
        .join(format!("cas_v1-{ist_date}.ndjson"))
}

fn today_ist_date_str() -> String {
    let ist = Utc::now() + Duration::seconds(IST_UTC_OFFSET_SECONDS_I64);
    ist.format("%Y-%m-%d").to_string()
}

fn append_ndjson_line(dlq_root: &Path, line: &str) -> std::io::Result<PathBuf> {
    let dir = dlq_root.join(CAS_DLQ_SUBDIR);
    fs::create_dir_all(&dir)?;
    let path = cas_dlq_path_for_date(dlq_root, &today_ist_date_str());
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_data()?;
    Ok(path)
}

/// Rescues a [`CasStockRow`] to the Tier-3 CAS NDJSON DLQ (`data/dlq/cas/`).
/// Cold path only (invoked when Tier-1 ILP and Tier-2 spill fail).
pub fn rescue_cas_stock_to_dlq(
    dlq_root: &Path,
    feed: &str,
    row: &CasStockRow,
    reason: &str,
) -> std::io::Result<PathBuf> {
    let rec = CasDlqRecord {
        v: 1,
        kind: "stock_cas",
        feed,
        segment: row.segment,
        security_id: row.security_id,
        ts_ist_nanos: row.ts_ist_nanos,
        capture_seq: row.capture_seq,
        reason,
        iep: Some(row.iep),
        indicative_close: None,
        index_name: None,
    };
    let line = serde_json::to_string(&rec).map_err(std::io::Error::other)?;
    let res = append_ndjson_line(dlq_root, &line);
    if res.is_ok() {
        C_CAS_DLQ_RESCUED
            .get_or_init(|| metrics::counter!(CAS_DLQ_RESCUED_METRIC))
            .increment(1);
        note_cas_dlq_rescued(1);
    } else if let Err(ref err) = res {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_write_failed",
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
    let name = row.index_name_str();
    let rec = CasDlqRecord {
        v: 1,
        kind: row.kind.as_str(),
        feed,
        segment: row.segment,
        security_id: row.security_id,
        ts_ist_nanos: row.ts_ist_nanos,
        capture_seq: row.capture_seq,
        reason,
        iep: None,
        indicative_close: Some(row.indicative_close),
        index_name: (!name.is_empty()).then_some(name),
    };
    let line = serde_json::to_string(&rec).map_err(std::io::Error::other)?;
    let res = append_ndjson_line(dlq_root, &line);
    if res.is_ok() {
        C_CAS_DLQ_RESCUED
            .get_or_init(|| metrics::counter!(CAS_DLQ_RESCUED_METRIC))
            .increment(1);
        note_cas_dlq_rescued(1);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::tick_types::MarketDepthLevel;

    #[test]
    fn test_cas_dlq_path_for_date_rescue_cas_stock_to_dlq_and_rescue_cas_index_to_dlq() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("create temp dir");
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
            false,
            [MarketDepthLevel::default(); 5],
        )
        .expect("stock");
        let path =
            rescue_cas_stock_to_dlq(&tmp_dir, "dhan", &stock, "spill_failed").expect("write");
        assert!(path.starts_with(tmp_dir.join(CAS_DLQ_SUBDIR)));
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"kind\":\"stock_cas\""));
        assert!(text.contains("\"security_id\":1333"));
        // Verify seal_dlq::dlq_bytes_at (flat root scan) sees 0 bytes!
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);

        let idx =
            CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 8, 25_349.65).expect("idx");
        let path2 = rescue_cas_index_to_dlq(&tmp_dir, "dhan", &idx, "spill_failed").expect("idx");
        assert_eq!(path, path2);
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
