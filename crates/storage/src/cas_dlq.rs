//! Tier-3 CAS Dead-Letter Queue (`data/dlq/cas/cas_v1-YYYY-MM-DD.ndjson`).
//!
//! Stores rescued CAS snapshot records as atomic `O_APPEND` full-fidelity NDJSON
//! lines in a dedicated `cas/` subdirectory under `data/dlq/` so
//! `seal_dlq::dlq_bytes_at` (which scans flat `data/dlq/*.ndjson`) never
//! double-counts or inflates `tv_seal_dlq_bytes`, while
//! `rm -rf /opt/tickvault/data/dlq` still covers it.
//!
//! Wave-21 additions:
//! - Hard disk safety guards (`SPILL_MIN_FREE_HEADROOM_BYTES` `statvfs` floor +
//!   `CAS_DLQ_MAX_BYTES = 64 MiB` cap) so Tier-3 CAS DLQ can never starve EBS or
//!   WAL-suspend QuestDB.
//! - Crash-safe torn-tail newline repair (`O(1)` 1-byte `pread` at EOF) +
//!   parent-dir `fsync` on new file creation + opt-in `sync_data()` (`false` on
//!   inline drain fallback, `true` off-drain).
//! - O(1)-RAM streaming replay (`replay_cas_dlq_dir`, 256 KiB ILP chunks) wired
//!   into the existing `tick_spill_replay` loop (zero new threads, zero edits to
//!   `main.rs`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use metrics::Counter;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use tickvault_common::constants::{
    CAS_INDEX_NAME_LEN, IST_UTC_OFFSET_SECONDS_I64, MARKET_DEPTH_LEVELS,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::tick_types::MarketDepthLevel;

use crate::cas_persistence::{
    CasIndexRow, CasRowKind, CasStockRow, note_cas_dlq_rescued, record_cas_rows_landed,
    set_cas_dlq_disk_stats, set_cas_held_spill_stats, write_cas_index_row_ilp,
    write_cas_stock_row_ilp,
};
use crate::ilp_table_gate::{EnsuredTables, GatedTable};
use crate::tick_ilp::OwnIlpBuffer;
use crate::tick_persistence::SPILL_MIN_FREE_HEADROOM_BYTES;
use crate::tick_stage::{ExtraRow, StagedBatch};

/// Subdirectory under the base DLQ root (`data/dlq/cas/`).
pub const CAS_DLQ_SUBDIR: &str = "cas";

/// Local Prometheus counter for Tier-3 CAS DLQ writes (emitted here, never in `tick_persistence.rs`).
pub const CAS_DLQ_RESCUED_METRIC: &str = "tv_cas_dlq_rescued_total";

/// Hard total byte ceiling on `data/dlq/cas/` (64 MiB).
/// Even a full day of 100% CAS snapshots spilled to NDJSON is ~12–20 MiB;
/// capping at 64 MiB prevents any runaway loop from threatening EBS headroom.
pub const CAS_DLQ_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Bounded directory entry scan budget for O(1) worst-case DLQ/spill inspection.
const MAX_CAS_DLQ_DIR_ENTRIES: usize = 2_048;

/// Streaming HTTP `/write` chunk target during Tier-3 CAS DLQ replay (O(1) RAM).
const CAS_DLQ_REPLAY_CHUNK_BYTES: usize = 256 * 1024;

/// Per-POST HTTP timeout in seconds for Tier-3 CAS DLQ replay.
const CAS_DLQ_REPLAY_HTTP_TIMEOUT_SECS: u64 = 10;

/// Per-POST HTTP timeout for Tier-3 CAS DLQ replay.
const CAS_DLQ_REPLAY_HTTP_TIMEOUT: StdDuration =
    StdDuration::from_secs(CAS_DLQ_REPLAY_HTTP_TIMEOUT_SECS);

static C_CAS_DLQ_RESCUED: OnceLock<Counter> = OnceLock::new();

/// Prewarms the Tier-3 CAS DLQ Prometheus counter handle before live traffic so
/// the first rescue write never allocates or locks the metrics registry.
pub fn prewarm_cas_dlq_counters() {
    C_CAS_DLQ_RESCUED
        .get_or_init(|| metrics::counter!(CAS_DLQ_RESCUED_METRIC))
        .increment(0);
}

#[derive(Serialize, Deserialize)]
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

#[derive(Deserialize)]
struct CasDlqRecordOwned {
    v: u8,
    kind: String,
    feed: String,
    segment: String,
    security_id: i64,
    ts_ist_nanos: i64,
    #[serde(default)]
    received_at_ist_nanos: Option<i64>,
    capture_seq: i64,
    #[serde(default)]
    iep: Option<f64>,
    #[serde(default)]
    buy_qty_at_iep: Option<i64>,
    #[serde(default)]
    sell_qty_at_iep: Option<i64>,
    #[serde(default)]
    imbalance_qty: Option<i64>,
    #[serde(default)]
    reference_price: Option<f64>,
    #[serde(default)]
    has_market_orders: Option<bool>,
    #[serde(default)]
    depth: Option<[CasDlqDepthLevel; MARKET_DEPTH_LEVELS]>,
    #[serde(default)]
    indicative_close: Option<f64>,
    #[serde(default)]
    index_name: Option<String>,
}

enum DecodedDlqRow {
    Stock(CasStockRow),
    Index(CasIndexRow),
}

fn static_cas_segment(seg: &str) -> Option<&'static str> {
    match seg {
        "IDX_I" => Some("IDX_I"),
        "NSE_EQ" => Some("NSE_EQ"),
        "BSE_EQ" => Some("BSE_EQ"),
        _ => None,
    }
}

#[allow(clippy::cast_possible_truncation)] // APPROVED: DLQ f64 prices came from f32 wire fields
fn opt_f64_to_f32(v: Option<f64>) -> f32 {
    match v {
        Some(x) if x.is_finite() => x as f32,
        _ => f32::NAN,
    }
}

impl CasDlqRecordOwned {
    /// Reconstructs a validated row for pure ILP replay WITHOUT touching live
    /// packet or staged counters (prevents double-counting during replay).
    fn into_row(self) -> Option<(String, DecodedDlqRow)> {
        if self.v != 1 || self.ts_ist_nanos <= 0 || self.feed.is_empty() {
            return None;
        }
        let segment = static_cas_segment(&self.segment)?;
        match self.kind.as_str() {
            "stock_cas" => {
                let iep_f64 = self.iep?;
                if !iep_f64.is_finite() || self.security_id <= 0 {
                    return None;
                }
                #[allow(clippy::cast_possible_truncation)] // APPROVED: original wire field is f32
                let iep = iep_f64 as f32;
                if iep < 0.0 && (iep - (-0.01_f32)).abs() >= 1e-6_f32 {
                    return None;
                }
                let mut depth = [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS];
                if let Some(levels) = self.depth {
                    for (dst, src) in depth.iter_mut().zip(levels) {
                        dst.bid_price = match src.bp {
                            Some(p) if p.is_finite() => {
                                #[allow(clippy::cast_possible_truncation)] // APPROVED: wire f32
                                {
                                    p as f32
                                }
                            }
                            _ => 0.0,
                        };
                        dst.bid_quantity = src.bq;
                        dst.bid_orders = src.bo;
                        dst.ask_price = match src.ap {
                            Some(p) if p.is_finite() => {
                                #[allow(clippy::cast_possible_truncation)] // APPROVED: wire f32
                                {
                                    p as f32
                                }
                            }
                            _ => 0.0,
                        };
                        dst.ask_quantity = src.aq;
                        dst.ask_orders = src.ao;
                    }
                }
                let row = CasStockRow {
                    security_id: self.security_id,
                    segment,
                    ts_ist_nanos: self.ts_ist_nanos,
                    received_at_ist_nanos: self.received_at_ist_nanos,
                    capture_seq: self.capture_seq,
                    iep,
                    buy_qty_at_iep: self.buy_qty_at_iep.unwrap_or(0).max(0),
                    sell_qty_at_iep: self.sell_qty_at_iep.unwrap_or(0).max(0),
                    imbalance_qty: self.imbalance_qty.unwrap_or(0),
                    reference_price: opt_f64_to_f32(self.reference_price),
                    has_market_orders: self.has_market_orders.unwrap_or(false),
                    depth,
                };
                Some((self.feed, DecodedDlqRow::Stock(row)))
            }
            "index_cas_id" => {
                let indicative_close = self.indicative_close?;
                if !indicative_close.is_finite() || self.security_id <= 0 {
                    return None;
                }
                let row = CasIndexRow {
                    kind: CasRowKind::IndexCasId,
                    security_id: self.security_id,
                    segment,
                    ts_ist_nanos: self.ts_ist_nanos,
                    received_at_ist_nanos: self.received_at_ist_nanos,
                    capture_seq: self.capture_seq,
                    indicative_close,
                    index_name: [0u8; CAS_INDEX_NAME_LEN],
                    index_name_len: 0,
                };
                Some((self.feed, DecodedDlqRow::Index(row)))
            }
            "index_cas_name" => {
                let indicative_close = self.indicative_close?;
                if !indicative_close.is_finite() {
                    return None;
                }
                let mut name_buf = [0u8; CAS_INDEX_NAME_LEN];
                let mut len = 0usize;
                if let Some(name) = self.index_name {
                    for b in name.bytes().take(CAS_INDEX_NAME_LEN) {
                        if let Some(slot) = name_buf.get_mut(len) {
                            *slot = if b.is_ascii_graphic() || b == b' ' {
                                if b == b',' || b == b'=' { b'?' } else { b }
                            } else {
                                b'?'
                            };
                            len += 1;
                        }
                    }
                }
                let row = CasIndexRow {
                    kind: CasRowKind::IndexCasName,
                    security_id: 0,
                    segment,
                    ts_ist_nanos: self.ts_ist_nanos,
                    received_at_ist_nanos: self.received_at_ist_nanos,
                    capture_seq: self.capture_seq,
                    indicative_close,
                    index_name: name_buf,
                    index_name_len: u8::try_from(len).unwrap_or(CAS_INDEX_NAME_LEN as u8),
                };
                Some((self.feed, DecodedDlqRow::Index(row)))
            }
            _ => None,
        }
    }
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

/// Scans `dir` for matching `prefix`..`suffix` files (bounded at
/// [`MAX_CAS_DLQ_DIR_ENTRIES`] for O(1) worst-case runtime) returning
/// `(file_count, total_bytes, sorted_paths)`.
fn scan_dir_matching(dir: &Path, prefix: &str, suffix: &str) -> (u64, u64, Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0, Vec::new());
    };
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut paths = Vec::new();
    for entry in rd.take(MAX_CAS_DLQ_DIR_ENTRIES).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(prefix) || !name_str.ends_with(suffix) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(meta.len());
            paths.push(entry.path());
        }
    }
    paths.sort();
    (files, bytes, paths)
}

/// Refreshes on-disk Tier-3 CAS DLQ (`data/dlq/cas/cas_v1-*.ndjson`) and
/// Tier-2 held CAS spill (`data/spill/ticks/held-cas_snapshots-*.ilp`)
/// gauges in O(1) bounded directory entries so `/dashboard` and
/// `GET /api/debug/cas` remain accurate even after a process restart.
pub(crate) fn refresh_cas_disk_backlogs(spill_dir: &Path) {
    let cas_dlq_dir = dlq_root_from_spill_dir(spill_dir).join(CAS_DLQ_SUBDIR);
    let (dlq_files, dlq_bytes, _) = scan_dir_matching(&cas_dlq_dir, "cas_v1-", ".ndjson");
    set_cas_dlq_disk_stats(dlq_files, dlq_bytes);

    let (held_files, held_bytes, _) = scan_dir_matching(spill_dir, "held-cas_snapshots-", ".ilp");
    set_cas_held_spill_stats(held_files, held_bytes);
}

fn file_ends_mid_line(file: &fs::File) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let len = meta.len();
    if len == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let mut last = [0u8; 1];
        if file.read_exact_at(&mut last, len - 1).is_ok() {
            return last[0] != b'\n';
        }
    }
    false
}

fn append_ndjson_block_with_limits(
    dlq_root: &Path,
    ist_date: &str,
    payload: &[u8],
    sync: bool,
    max_dir_bytes: u64,
    min_free_bytes: u64,
) -> std::io::Result<PathBuf> {
    let dir = dlq_root.join(CAS_DLQ_SUBDIR);
    fs::create_dir_all(&dir)?;
    let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);

    if min_free_bytes > 0
        && let Some(free) = crate::tick_persistence::spill_free_bytes(&dir)
        && free < min_free_bytes.saturating_add(payload_len)
    {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_cap_exceeded",
            reason = "free_space_floor",
            free_bytes = free,
            min_free_bytes,
            payload_bytes = payload_len,
            "CAS-CAPTURE-01: refusing Tier-3 CAS DLQ write — filesystem free headroom below floor"
        );
        return Err(std::io::Error::other(
            "cas dlq refused: free space headroom below floor",
        ));
    }

    let (cur_files, cur_bytes, _) = scan_dir_matching(&dir, "cas_v1-", ".ndjson");
    if cur_bytes.saturating_add(payload_len) > max_dir_bytes {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_cap_exceeded",
            reason = "dir_byte_cap",
            current_bytes = cur_bytes,
            max_dir_bytes,
            payload_bytes = payload_len,
            "CAS-CAPTURE-01: refusing Tier-3 CAS DLQ write — 64 MiB CAS DLQ ceiling reached"
        );
        return Err(std::io::Error::other(
            "cas dlq refused: directory byte ceiling reached",
        ));
    }

    let path = cas_dlq_path_for_date(dlq_root, ist_date);
    let existed = path.exists();
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    // Crash-safe torn-tail repair: if a prior crash left a partial NDJSON line
    // without a trailing '\n', isolate it with one newline so the new record
    // starts cleanly on its own line.
    if file_ends_mid_line(&file) {
        file.write_all(b"\n")?;
    }
    file.write_all(payload)?;
    if sync {
        file.sync_data()?;
        if !existed {
            crate::seal_spill::sync_directory(&dir)?;
        }
    }
    let next_files = if existed {
        cur_files.max(1)
    } else {
        cur_files.saturating_add(1)
    };
    set_cas_dlq_disk_stats(next_files, cur_bytes.saturating_add(payload_len));
    Ok(path)
}

fn append_ndjson_block(
    dlq_root: &Path,
    ist_date: &str,
    payload: &[u8],
    sync: bool,
) -> std::io::Result<PathBuf> {
    append_ndjson_block_with_limits(
        dlq_root,
        ist_date,
        payload,
        sync,
        CAS_DLQ_MAX_BYTES,
        SPILL_MIN_FREE_HEADROOM_BYTES,
    )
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
    let res = append_ndjson_block(dlq_root, &date, line.as_bytes(), true);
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
    let res = append_ndjson_block(dlq_root, &date, line.as_bytes(), true);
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
/// Opens each IST date file once per failed batch. Callers on the drain task
/// pass `sync = false` to avoid blocking the hot socket loop on `fdatasync`;
/// off-drain rescue/writer threads pass `sync = true`.
pub(crate) fn rescue_staged_cas_to_dlq(
    spill_dir: &Path,
    feed: &str,
    staged: &StagedBatch,
    reason: &str,
    sync: bool,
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
        match append_ndjson_block(&dlq_root, &date, &payload, sync) {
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

async fn post_cas_ilp_chunk(
    url: &str,
    client: &reqwest::Client,
    payload: &[u8],
    path: &Path,
) -> bool {
    if payload.is_empty() {
        return true;
    }
    match client
        .post(url)
        .timeout(CAS_DLQ_REPLAY_HTTP_TIMEOUT)
        .body(payload.to_vec())
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => true,
        Ok(resp) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                status = resp.status().as_u16(),
                path = %path.display(),
                bytes = payload.len(),
                "CAS-CAPTURE-01: QuestDB rejected Tier-3 CAS DLQ replay chunk; retaining file"
            );
            false
        }
        Err(err) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                ?err,
                path = %path.display(),
                bytes = payload.len(),
                "CAS-CAPTURE-01: transport error replaying Tier-3 CAS DLQ chunk; retaining file"
            );
            false
        }
    }
}

/// O(1)-RAM streaming replayer for Tier-3 CAS NDJSON DLQ files
/// (`data/dlq/cas/cas_v1-*.ndjson`).
///
/// Called from the existing tick spill replay loop when `cas_snapshots` is
/// keyed (`ensured.contains(GatedTable::CasSnapshots)`). Encodes rows via pure
/// ILP encoders in <= 256 KiB chunks so memory stays bounded regardless of file
/// size, posts idempotently to QuestDB `/write` (deduped on
/// `(ts, segment, kind, security_id, capture_seq)`), and deletes a file ONLY
/// after every chunk receives HTTP 2xx.
pub(crate) async fn replay_cas_dlq_dir(
    spill_dir: &Path,
    url: &str,
    client: &reqwest::Client,
    ensured: EnsuredTables,
) -> u64 {
    if !ensured.contains(GatedTable::CasSnapshots) {
        refresh_cas_disk_backlogs(spill_dir);
        return 0;
    }
    let cas_dlq_dir = dlq_root_from_spill_dir(spill_dir).join(CAS_DLQ_SUBDIR);
    let (_, _, paths) = scan_dir_matching(&cas_dlq_dir, "cas_v1-", ".ndjson");
    if paths.is_empty() {
        refresh_cas_disk_backlogs(spill_dir);
        return 0;
    }

    let labels = std::sync::Arc::clone(&*crate::candle_contract_labels::candle_contract_labels());
    let mut chunk = OwnIlpBuffer::new();
    chunk.reserve(CAS_DLQ_REPLAY_CHUNK_BYTES.saturating_add(2_048));
    let mut total_replayed = 0u64;

    for path in paths {
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut chunk_stock = 0u64;
        let mut chunk_idx_id = 0u64;
        let mut chunk_idx_name = 0u64;
        let mut file_replayed = 0u64;
        let mut malformed_lines = 0u64;
        let mut post_failed = false;
        chunk.clear();

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        ?err,
                        path = %path.display(),
                        "CAS-CAPTURE-01: read error while streaming Tier-3 CAS DLQ file"
                    );
                    post_failed = true;
                    break;
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = serde_json::from_str::<CasDlqRecordOwned>(trimmed)
                .ok()
                .and_then(CasDlqRecordOwned::into_row);
            let Some((feed, row)) = parsed else {
                malformed_lines = malformed_lines.saturating_add(1);
                if malformed_lines.is_power_of_two() {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        reason = "malformed_ndjson_line",
                        malformed_lines,
                        path = %path.display(),
                        "CAS-CAPTURE-01: skipping malformed Tier-3 CAS DLQ NDJSON line during replay"
                    );
                }
                continue;
            };

            let encoded = match &row {
                DecodedDlqRow::Stock(s) => {
                    let ok = write_cas_stock_row_ilp(&mut chunk, &feed, s, &labels).is_ok();
                    if ok {
                        chunk_stock = chunk_stock.saturating_add(1);
                    }
                    ok
                }
                DecodedDlqRow::Index(ix) => {
                    let ok = write_cas_index_row_ilp(&mut chunk, &feed, ix, &labels).is_ok();
                    if ok {
                        match ix.kind {
                            CasRowKind::IndexCasId => {
                                chunk_idx_id = chunk_idx_id.saturating_add(1);
                            }
                            CasRowKind::IndexCasName => {
                                chunk_idx_name = chunk_idx_name.saturating_add(1);
                            }
                            CasRowKind::StockCas => {
                                chunk_stock = chunk_stock.saturating_add(1);
                            }
                        }
                    }
                    ok
                }
            };
            if !encoded {
                malformed_lines = malformed_lines.saturating_add(1);
                continue;
            }

            if chunk.as_bytes().len() >= CAS_DLQ_REPLAY_CHUNK_BYTES {
                if !post_cas_ilp_chunk(url, client, chunk.as_bytes(), &path).await {
                    post_failed = true;
                    break;
                }
                let batch_rows = chunk_stock
                    .saturating_add(chunk_idx_id)
                    .saturating_add(chunk_idx_name);
                record_cas_rows_landed(chunk_stock, chunk_idx_id, chunk_idx_name);
                file_replayed = file_replayed.saturating_add(batch_rows);
                chunk.clear();
                chunk_stock = 0;
                chunk_idx_id = 0;
                chunk_idx_name = 0;
            }
        }

        if post_failed {
            // Preserve ordering and keep this file intact for the next round.
            break;
        }
        if !chunk.as_bytes().is_empty() {
            if !post_cas_ilp_chunk(url, client, chunk.as_bytes(), &path).await {
                break;
            }
            let batch_rows = chunk_stock
                .saturating_add(chunk_idx_id)
                .saturating_add(chunk_idx_name);
            record_cas_rows_landed(chunk_stock, chunk_idx_id, chunk_idx_name);
            file_replayed = file_replayed.saturating_add(batch_rows);
            chunk.clear();
        }

        total_replayed = total_replayed.saturating_add(file_replayed);
        if malformed_lines == 0 {
            if let Err(err) = fs::remove_file(&path) {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_failed",
                    ?err,
                    path = %path.display(),
                    "CAS-CAPTURE-01: replayed Tier-3 CAS DLQ file but failed to unlink it"
                );
            } else if file_replayed > 0 {
                info!(
                    rows = file_replayed,
                    path = %path.display(),
                    "replayed and removed Tier-3 CAS DLQ file into cas_snapshots"
                );
            }
        } else {
            // Quarantine aside so valid rows aren't replayed in an infinite loop
            // while preserving forensic evidence of the malformed line(s).
            let mut corrupt_os = path.as_os_str().to_os_string();
            corrupt_os.push(".corrupt");
            let corrupt_path = PathBuf::from(corrupt_os);
            if let Err(err) = fs::rename(&path, &corrupt_path) {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_failed",
                    ?err,
                    path = %path.display(),
                    corrupt_path = %corrupt_path.display(),
                    "CAS-CAPTURE-01: failed quarantining Tier-3 CAS DLQ file with malformed line(s)"
                );
            }
        }
    }

    refresh_cas_disk_backlogs(spill_dir);
    total_replayed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn test_prewarm_cas_dlq_counters_cas_dlq_path_for_date_dlq_root_from_spill_dir_rescue_cas_stock_to_dlq_rescue_cas_index_to_dlq_rescue_staged_cas_to_dlq_and_refresh_cas_disk_backlogs()
     {
        prewarm_cas_dlq_counters();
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

        // Batch rescue from a StagedBatch writes both stock + index rows cleanly
        // with both sync=false (drain) and sync=true (off-drain).
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        fs::create_dir_all(&spill_ticks).expect("spill ticks");
        let mut batch = StagedBatch::new();
        assert_eq!(
            rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &batch, "test", false),
            0
        );
        batch.push_extra(ExtraRow::CasStock(stock), 0);
        batch.push_extra(ExtraRow::CasIndex(idx), 0);
        let rescued = rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &batch, "spill_failed", false);
        assert_eq!(rescued, 2);
        let dlq_file = cas_dlq_path_for_date(
            &tmp_dir.join("dlq"),
            &ist_date_from_ts_nanos(stock.ts_ist_nanos),
        );
        let batch_text = fs::read_to_string(&dlq_file).expect("batch dlq read");
        assert_eq!(batch_text.lines().count(), 2);

        // Create a synthetic held-cas_snapshots file and verify backlog gauge refresh.
        fs::write(
            spill_ticks.join("held-cas_snapshots-1-1.ilp"),
            b"cas_snapshots,segment=NSE_EQ security_id=1i 1\n",
        )
        .expect("held spill");
        refresh_cas_disk_backlogs(&spill_ticks);
        let snap = crate::cas_persistence::cas_live_snapshot();
        assert!(snap.dlq_on_disk_files >= 1);
        assert!(snap.dlq_on_disk_bytes > 0);
        assert!(snap.held_spill_files >= 1);
        assert!(snap.held_spill_bytes > 0);

        // Torn-tail newline repair + 64 MiB cap refusal + free-space floor refusal.
        let repair_dir = tmp_dir.join("repair");
        let repair_file = cas_dlq_path_for_date(&repair_dir, "2026-12-10");
        fs::create_dir_all(repair_dir.join(CAS_DLQ_SUBDIR)).expect("repair dir");
        fs::write(&repair_file, b"{\"torn\":true").expect("torn write");
        append_ndjson_block_with_limits(&repair_dir, "2026-12-10", b"{\"ok\":1}\n", true, 4096, 0)
            .expect("repair append");
        let repaired = fs::read_to_string(&repair_file).expect("repaired");
        assert_eq!(repaired, "{\"torn\":true\n{\"ok\":1}\n");

        // Cap refusal when payload exceeds max_dir_bytes.
        assert!(
            append_ndjson_block_with_limits(&repair_dir, "2026-12-10", b"12345\n", true, 24, 0)
                .is_err()
        );
        // Free-space floor refusal when min_free_bytes is u64::MAX / 2.
        assert!(
            append_ndjson_block_with_limits(
                &repair_dir,
                "2026-12-10",
                b"12345\n",
                true,
                CAS_DLQ_MAX_BYTES,
                u64::MAX / 2,
            )
            .is_err()
        );

        // Error path on non-directory dlq_root fails cleanly without panic.
        let blocker = tmp_dir.join("not_a_dir");
        fs::write(&blocker, b"x").expect("blocker");
        assert!(rescue_cas_index_to_dlq(&blocker, "dhan", &idx, "err").is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    async fn spawn_mock_write_server(status_line: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp =
                    format!("{status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{addr}/write")
    }

    #[tokio::test]
    async fn test_replay_cas_dlq_dir_streams_and_respects_gate_and_http_errors() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-replay-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        fs::create_dir_all(&spill_ticks).expect("spill ticks");

        let stock = CasStockRow::from_wire(
            1333,
            1,
            1_795_447_800_000_000_000,
            101,
            817.80,
            100,
            200,
            -100,
            817.60,
            true,
            [MarketDepthLevel::default(); 5],
        )
        .expect("stock");
        let idx_id =
            CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 102, 25_349.65).expect("id");
        let mut nm = [0u8; CAS_INDEX_NAME_LEN];
        nm[..8].copy_from_slice(b"NIFTY 50");
        let idx_nm = CasIndexRow::from_by_name(0, 1_795_447_800_000_000_000, 103, nm, 8, 25_350.0)
            .expect("name");

        let mut batch = StagedBatch::new();
        batch.push_extra(ExtraRow::CasStock(stock), 0);
        batch.push_extra(ExtraRow::CasIndex(idx_id), 0);
        batch.push_extra(ExtraRow::CasIndex(idx_nm), 0);
        assert_eq!(
            rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &batch, "test_replay", true),
            3
        );
        let dlq_file = cas_dlq_path_for_date(
            &tmp_dir.join("dlq"),
            &ist_date_from_ts_nanos(stock.ts_ist_nanos),
        );
        assert!(dlq_file.exists());

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test http client");
        let url_500 = spawn_mock_write_server("HTTP/1.1 500 Internal Server Error").await;
        let url_204 = spawn_mock_write_server("HTTP/1.1 204 No Content").await;

        // 1) Un-ensured CasSnapshots gate holds the file untouched.
        let unensured = EnsuredTables::NONE;
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_204, &client, unensured).await,
            0
        );
        assert!(dlq_file.exists());

        // 2) HTTP 500 keeps the file intact for the next round (zero data loss).
        let ensured = EnsuredTables::ALL;
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_500, &client, ensured).await,
            0
        );
        assert!(dlq_file.exists());

        // 3) HTTP 204 replays all 3 rows, unlinks the file, and zeroes on-disk backlog.
        let replayed = replay_cas_dlq_dir(&spill_ticks, &url_204, &client, ensured).await;
        assert_eq!(replayed, 3);
        assert!(!dlq_file.exists());
        assert_eq!(
            crate::cas_persistence::cas_live_snapshot().dlq_on_disk_files,
            0
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
