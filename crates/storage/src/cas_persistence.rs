//! `cas_snapshots` — DhanHQ v2.6 Closing Auction Session (CAS) stock & index
//! snapshots (Wave-19B, SEBI CAS 2.0 effective 2026-12-07).
//!
//! ## Why this table exists
//!
//! During NSE's Closing Auction Session (`15:30–15:40 IST`), continuous cash
//! equities stop matching executed trades and stream Indicative Equilibrium
//! Price (`IEP`), crossed 5-level auction depth (with `-0.01` ATO market-order
//! sentinels), signed imbalance quantities, CAS reference prices, and
//! indicative index closes (Codes `9`, `10`, and swapped-header `11`).
//! Writing them into a dedicated `cas_snapshots` table keeps `ticks`,
//! `market_depth`, `candles_*`, `SpotPriceStore`, `PrevCloseStore`, and OMS
//! risk marks 100% isolated from non-executed indicative auction values.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS cas_snapshots (
//!     ts TIMESTAMP,
//!     received_at TIMESTAMP,
//!     feed SYMBOL,
//!     segment SYMBOL,
//!     kind SYMBOL,
//!     contract SYMBOL,
//!     security_id LONG,
//!     index_name SYMBOL,
//!     iep DOUBLE,
//!     buy_qty_at_iep LONG,
//!     sell_qty_at_iep LONG,
//!     imbalance_qty LONG,
//!     reference_price DOUBLE,
//!     indicative_close DOUBLE,
//!     has_market_orders BOOLEAN,
//!     bp1 DOUBLE,
//!     bq1 LONG,
//!     bo1 LONG,
//!     ap1 DOUBLE,
//!     aq1 LONG,
//!     ao1 LONG,
//!     bp2 DOUBLE,
//!     bq2 LONG,
//!     bo2 LONG,
//!     ap2 DOUBLE,
//!     aq2 LONG,
//!     ao2 LONG,
//!     bp3 DOUBLE,
//!     bq3 LONG,
//!     bo3 LONG,
//!     ap3 DOUBLE,
//!     aq3 LONG,
//!     ao3 LONG,
//!     bp4 DOUBLE,
//!     bq4 LONG,
//!     bo4 LONG,
//!     ap4 DOUBLE,
//!     aq4 LONG,
//!     ao4 LONG,
//!     bp5 DOUBLE,
//!     bq5 LONG,
//!     bo5 LONG,
//!     ap5 DOUBLE,
//!     aq5 LONG,
//!     ao5 LONG,
//!     capture_seq LONG
//! ) TIMESTAMP(ts) PARTITION BY DAY WAL
//! DEDUP UPSERT KEYS(ts, security_id, segment, kind, capture_seq, feed)
//! ```
//!
//! ## Path class & Complexity
//!
//! * Staging on the frame drain (`TickWriter::append_cas_*`): **O(1)**, zero
//!   heap allocation, stages a `Copy` side row (`ExtraRow::CasStock` or
//!   `ExtraRow::CasIndex`) into the pre-sized `StagedBatch` (keeping
//!   `size_of::<StagedRow>() == 96` bytes).
//! * ILP encoding on the writer/rescue thread (`append_cas_*_with_labels`):
//!   **O(1)** fixed scalar columns through `OwnIlpBuffer` (`< 1 µs` p99, zero
//!   allocations, maximal line `< 1_024` bytes).
//! * Live observability (`cas_live_snapshot()`): **O(1)** lock-free atomic
//!   loads (zero SQL queries, zero CloudWatch filters, zero EMF metrics).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

use anyhow::{Context, Result};
use metrics::Counter;
use serde::Serialize;
use tracing::error;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{
    CAS_INDEX_NAME_LEN, IST_UTC_OFFSET_NANOS, MARKET_DEPTH_LEVELS, QUESTDB_TABLE_CAS_SNAPSHOTS,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::{ilp_symbol_is_clean, sanitize_ilp_symbol};
use tickvault_common::segment::segment_code_to_str;
use tickvault_common::tick_types::MarketDepthLevel;

use crate::candle_contract_labels::CandleContractLabels;
use crate::tick_ilp::IlpLine;

/// QuestDB table name for CAS snapshots.
pub const CAS_SNAPSHOTS_TABLE: &str = QUESTDB_TABLE_CAS_SNAPSHOTS;

/// DEDUP UPSERT key (`ts` first; composite `(security_id, segment)` per I-P1-11;
/// `kind` + `capture_seq` + `feed` for idempotent WAL/spill replay).
pub const DEDUP_KEY_CAS_SNAPSHOTS: &str = "ts, security_id, segment, kind, capture_seq, feed";

/// Local Prometheus counter names (scraped free to `/tickvault/prod/metrics`;
/// emitted ONLY from this module / `cas_dlq.rs`, never inside `tick_persistence.rs`).
pub const CAS_PACKETS_METRIC: &str = "tv_cas_packets_total";
pub const CAS_ROWS_APPENDED_METRIC: &str = "tv_cas_rows_appended_total";
pub const CAS_ROWS_DROPPED_METRIC: &str = "tv_cas_rows_dropped_total";
pub const CAS_ROWS_SPILLED_METRIC: &str = "tv_cas_rows_spilled_total";
pub const CAS_NON_FINITE_AUX_METRIC: &str = "tv_cas_non_finite_aux_fields_total";

/// Timeout for the idempotent boot DDL requests.
const CAS_DDL_TIMEOUT_SECS: u64 = 10;

/// Maximum ILP-escaped byte width for the `contract` symbol on 42-column
/// `CasStockRow` lines so even worst-case `-f32::MAX` (23B × 12) + `i64::MIN`
/// stays strictly `<= MAX_ILP_LINE_BYTES` (1,024 B).
const CAS_CONTRACT_MAX_ESCAPED_BYTES: usize = 32;

/// Column name tuples for the 5-level CAS auction book (`bp1..5` .. `ao1..5`).
/// Compact names keep maximal ILP lines well below `MAX_ILP_LINE_BYTES` (1,024B).
const DEPTH_COL_NAMES: [(&str, &str, &str, &str, &str, &str); MARKET_DEPTH_LEVELS] = [
    ("bp1", "bq1", "bo1", "ap1", "aq1", "ao1"),
    ("bp2", "bq2", "bo2", "ap2", "aq2", "ao2"),
    ("bp3", "bq3", "bo3", "ap3", "aq3", "ao3"),
    ("bp4", "bq4", "bo4", "ap4", "aq4", "ao4"),
    ("bp5", "bq5", "bo5", "ap5", "aq5", "ao5"),
];

// ---------------------------------------------------------------------------
// Pre-resolved O(1) Prometheus counters (zero allocation on hot path)
// ---------------------------------------------------------------------------

static C_PKT_STOCK: OnceLock<Counter> = OnceLock::new();
static C_PKT_INDEX_ID: OnceLock<Counter> = OnceLock::new();
static C_PKT_INDEX_NAME: OnceLock<Counter> = OnceLock::new();
static C_ROW_STOCK: OnceLock<Counter> = OnceLock::new();
static C_ROW_INDEX_ID: OnceLock<Counter> = OnceLock::new();
static C_ROW_INDEX_NAME: OnceLock<Counter> = OnceLock::new();
static C_DROP_NON_FINITE: OnceLock<Counter> = OnceLock::new();
static C_DROP_SID_WIDTH: OnceLock<Counter> = OnceLock::new();
static C_DROP_NON_POSITIVE_TS: OnceLock<Counter> = OnceLock::new();
static C_DROP_INVALID_WIRE: OnceLock<Counter> = OnceLock::new();
static C_ROWS_SPILLED: OnceLock<Counter> = OnceLock::new();
static C_NON_FINITE_AUX: OnceLock<Counter> = OnceLock::new();

/// Pre-resolves every CAS counter handle at boot so hot-path increments never allocate.
pub fn prewarm_cas_counters() {
    C_PKT_STOCK
        .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "stock_cas"))
        .increment(0);
    C_PKT_INDEX_ID
        .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_id"))
        .increment(0);
    C_PKT_INDEX_NAME
        .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_name"))
        .increment(0);
    C_ROW_STOCK
        .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "stock_cas"))
        .increment(0);
    C_ROW_INDEX_ID
        .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "index_cas_id"))
        .increment(0);
    C_ROW_INDEX_NAME
        .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "index_cas_name"))
        .increment(0);
    C_DROP_NON_FINITE
        .get_or_init(|| metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "non_finite"))
        .increment(0);
    C_DROP_SID_WIDTH
        .get_or_init(|| metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "security_id_width"))
        .increment(0);
    C_DROP_NON_POSITIVE_TS
        .get_or_init(|| metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "non_positive_ts"))
        .increment(0);
    C_DROP_INVALID_WIRE
        .get_or_init(|| metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "invalid_wire"))
        .increment(0);
    C_ROWS_SPILLED
        .get_or_init(|| metrics::counter!(CAS_ROWS_SPILLED_METRIC))
        .increment(0);
    C_NON_FINITE_AUX
        .get_or_init(|| metrics::counter!(CAS_NON_FINITE_AUX_METRIC))
        .increment(0);
    crate::cas_dlq::prewarm_cas_dlq_counters();
}

// ---------------------------------------------------------------------------
// Lock-free O(1) CasConservationLedger + CasLiveSnapshot
// ---------------------------------------------------------------------------

static CAS_FEED_ENABLED: AtomicBool = AtomicBool::new(false);
static CAS_WINDOW_ACTIVE: AtomicBool = AtomicBool::new(false);
static CAS_OVERLAY_SUBSCRIBED: AtomicU64 = AtomicU64::new(0);
static CAS_SESSION_DAY_IST: AtomicU32 = AtomicU32::new(0);
static CAS_BREAKER_804_DAY_IST: AtomicU32 = AtomicU32::new(0);
static CAS_STOCK_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_INDEX_ID_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_INDEX_NAME_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_ATO_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_STAGED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_ENCODED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_SPILLED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_WAL_DEFERRED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_NON_FINITE: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_SID_WIDTH: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_NON_POSITIVE_TS: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_INVALID_WIRE: AtomicU64 = AtomicU64::new(0);
static CAS_NON_FINITE_AUX_FIELDS: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_RESCUED: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_ON_DISK_FILES: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_ON_DISK_BYTES: AtomicU64 = AtomicU64::new(0);
static CAS_HELD_SPILL_FILES: AtomicU64 = AtomicU64::new(0);
static CAS_HELD_SPILL_BYTES: AtomicU64 = AtomicU64::new(0);
static CAS_WINDOW_START_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_LAST_PACKET_UTC_SECS: AtomicI64 = AtomicI64::new(0);
static CAS_LAST_SECURITY_ID: AtomicU64 = AtomicU64::new(0);
static CAS_LAST_IEP_PAISE: AtomicI64 = AtomicI64::new(0);

/// Point-in-time O(1) snapshot of the CAS capture lane, read by `/dashboard`
/// (`speed_health.rs`) and `GET /api/debug/cas` with zero SQL queries and
/// zero locks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CasLiveSnapshot {
    pub enabled: bool,
    pub window_active: bool,
    pub overlay_subscribed: u64,
    pub session_day_ist: u32,
    pub breaker_804_day_ist: u32,
    pub stock_packets: u64,
    pub index_id_packets: u64,
    pub index_name_packets: u64,
    pub ato_market_order_packets: u64,
    pub rows_staged: u64,
    pub rows_encoded: u64,
    pub rows_spilled: u64,
    pub rows_wal_deferred: u64,
    pub rows_dropped_non_finite: u64,
    pub rows_dropped_sid_width: u64,
    pub rows_dropped_non_positive_ts: u64,
    pub rows_dropped_invalid_wire: u64,
    pub non_finite_aux_fields: u64,
    pub dlq_rescued: u64,
    pub dlq_on_disk_files: u64,
    pub dlq_on_disk_bytes: u64,
    pub held_spill_files: u64,
    pub held_spill_bytes: u64,
    pub window_start_packets: u64,
    pub last_packet_utc_secs: i64,
    pub last_security_id: u64,
    pub last_iep_paise: i64,
}

impl CasLiveSnapshot {
    /// Total CAS packets observed across Codes 9, 10, and 11.
    #[must_use]
    pub const fn total_packets(self) -> u64 {
        self.stock_packets
            .saturating_add(self.index_id_packets)
            .saturating_add(self.index_name_packets)
    }

    /// Total malformed CAS rows dropped before staging across all drop reasons.
    #[must_use]
    pub const fn total_rows_dropped(self) -> u64 {
        self.rows_dropped_non_finite
            .saturating_add(self.rows_dropped_sid_width)
            .saturating_add(self.rows_dropped_non_positive_ts)
            .saturating_add(self.rows_dropped_invalid_wire)
    }

    /// Total CAS rows accounted for across Tier-1 QuestDB, Tier-2 spill,
    /// TVW4 WAL deferral, and Tier-3 DLQ.
    #[must_use]
    pub const fn total_accounted_rows(self) -> u64 {
        self.rows_encoded
            .saturating_add(self.rows_spilled)
            .saturating_add(self.rows_wal_deferred)
            .saturating_add(self.dlq_rescued)
    }
}

/// Reads the live CAS capture telemetry in O(1) with zero heap allocations.
#[must_use]
pub fn cas_live_snapshot() -> CasLiveSnapshot {
    CasLiveSnapshot {
        enabled: CAS_FEED_ENABLED.load(Ordering::Acquire),
        window_active: CAS_WINDOW_ACTIVE.load(Ordering::Acquire),
        overlay_subscribed: CAS_OVERLAY_SUBSCRIBED.load(Ordering::Acquire),
        session_day_ist: CAS_SESSION_DAY_IST.load(Ordering::Acquire),
        breaker_804_day_ist: CAS_BREAKER_804_DAY_IST.load(Ordering::Acquire),
        stock_packets: CAS_STOCK_PACKETS.load(Ordering::Relaxed),
        index_id_packets: CAS_INDEX_ID_PACKETS.load(Ordering::Relaxed),
        index_name_packets: CAS_INDEX_NAME_PACKETS.load(Ordering::Relaxed),
        ato_market_order_packets: CAS_ATO_PACKETS.load(Ordering::Relaxed),
        rows_staged: CAS_ROWS_STAGED.load(Ordering::Relaxed),
        rows_encoded: CAS_ROWS_ENCODED.load(Ordering::Relaxed),
        rows_spilled: CAS_ROWS_SPILLED.load(Ordering::Relaxed),
        rows_wal_deferred: CAS_ROWS_WAL_DEFERRED.load(Ordering::Relaxed),
        rows_dropped_non_finite: CAS_ROWS_DROPPED_NON_FINITE.load(Ordering::Relaxed),
        rows_dropped_sid_width: CAS_ROWS_DROPPED_SID_WIDTH.load(Ordering::Relaxed),
        rows_dropped_non_positive_ts: CAS_ROWS_DROPPED_NON_POSITIVE_TS.load(Ordering::Relaxed),
        rows_dropped_invalid_wire: CAS_ROWS_DROPPED_INVALID_WIRE.load(Ordering::Relaxed),
        non_finite_aux_fields: CAS_NON_FINITE_AUX_FIELDS.load(Ordering::Relaxed),
        dlq_rescued: CAS_DLQ_RESCUED.load(Ordering::Relaxed),
        dlq_on_disk_files: CAS_DLQ_ON_DISK_FILES.load(Ordering::Relaxed),
        dlq_on_disk_bytes: CAS_DLQ_ON_DISK_BYTES.load(Ordering::Relaxed),
        held_spill_files: CAS_HELD_SPILL_FILES.load(Ordering::Relaxed),
        held_spill_bytes: CAS_HELD_SPILL_BYTES.load(Ordering::Relaxed),
        window_start_packets: CAS_WINDOW_START_PACKETS.load(Ordering::Acquire),
        last_packet_utc_secs: CAS_LAST_PACKET_UTC_SECS.load(Ordering::Relaxed),
        last_security_id: CAS_LAST_SECURITY_ID.load(Ordering::Relaxed),
        last_iep_paise: CAS_LAST_IEP_PAISE.load(Ordering::Relaxed),
    }
}

/// Records whether `[dhan_universe] cas_feed_enabled` is enabled at boot. O(1).
pub fn set_cas_snapshot_enabled(enabled: bool) {
    CAS_FEED_ENABLED.store(enabled, Ordering::Release);
}

/// Updates the active CAS overlay window state from the scheduler. O(1).
///
/// On a `false -> true` activation transition, snapshots the current lifetime
/// packet count into `CAS_WINDOW_START_PACKETS` so `/dashboard` measures only
/// packets received in the active window (never prior-day or WAL-refold totals).
pub fn set_cas_window_state(active: bool, overlay_subscribed: u64, session_day_ist: u32) {
    let was_active = CAS_WINDOW_ACTIVE.swap(active, Ordering::AcqRel);
    if active && !was_active {
        let base = CAS_STOCK_PACKETS
            .load(Ordering::Relaxed)
            .saturating_add(CAS_INDEX_ID_PACKETS.load(Ordering::Relaxed))
            .saturating_add(CAS_INDEX_NAME_PACKETS.load(Ordering::Relaxed));
        CAS_WINDOW_START_PACKETS.store(base, Ordering::Release);
    }
    CAS_OVERLAY_SUBSCRIBED.store(overlay_subscribed, Ordering::Release);
    if session_day_ist != 0 {
        CAS_SESSION_DAY_IST.store(session_day_ist, Ordering::Release);
    }
}

/// Mirrors the Socket-0 804 safety breaker day into the live snapshot. O(1).
pub fn record_cas_breaker_804_day(session_day_ist: u32) {
    if session_day_ist != 0 {
        CAS_BREAKER_804_DAY_IST.store(session_day_ist, Ordering::Release);
    }
}

/// Records CAS rows that landed in QuestDB (Tier-1 ILP ACK). O(1), zero allocation.
pub fn record_cas_rows_landed(stock: u64, index_id: u64, index_name: u64) {
    if stock > 0 {
        C_ROW_STOCK
            .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "stock_cas"))
            .increment(stock);
    }
    if index_id > 0 {
        C_ROW_INDEX_ID
            .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "index_cas_id"))
            .increment(index_id);
    }
    if index_name > 0 {
        C_ROW_INDEX_NAME
            .get_or_init(|| metrics::counter!(CAS_ROWS_APPENDED_METRIC, "kind" => "index_cas_name"))
            .increment(index_name);
    }
    let total = stock.saturating_add(index_id).saturating_add(index_name);
    if total > 0 {
        CAS_ROWS_ENCODED.fetch_add(total, Ordering::Relaxed);
    }
}

/// Increments the Tier-2 spill-rescued CAS row counter. O(1).
pub fn note_cas_rows_spilled(count: u64) {
    if count > 0 {
        C_ROWS_SPILLED
            .get_or_init(|| metrics::counter!(CAS_ROWS_SPILLED_METRIC))
            .increment(count);
        CAS_ROWS_SPILLED.fetch_add(count, Ordering::Relaxed);
    }
}

/// Increments the WAL-deferred CAS row counter when `discard_pending` defers a
/// saturated batch to TVW4 WAL replay. O(1).
pub fn note_cas_rows_wal_deferred(count: u64) {
    if count > 0 {
        CAS_ROWS_WAL_DEFERRED.fetch_add(count, Ordering::Relaxed);
    }
}

/// Increments the Tier-3 CAS DLQ rescued row counter. O(1).
pub fn note_cas_dlq_rescued(count: u64) {
    CAS_DLQ_RESCUED.fetch_add(count, Ordering::Relaxed);
}

/// Publishes the latest cold-scan on-disk Tier-3 CAS DLQ file/byte counts. O(1).
pub fn set_cas_dlq_disk_stats(files: u64, bytes: u64) {
    CAS_DLQ_ON_DISK_FILES.store(files, Ordering::Relaxed);
    CAS_DLQ_ON_DISK_BYTES.store(bytes, Ordering::Relaxed);
}

/// Publishes the latest cold-scan on-disk `held-cas_snapshots-*.ilp` file/byte counts. O(1).
pub fn set_cas_held_spill_stats(files: u64, bytes: u64) {
    CAS_HELD_SPILL_FILES.store(files, Ordering::Relaxed);
    CAS_HELD_SPILL_BYTES.store(bytes, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Row types (Copy, zero heap, fixed stack layout)
// ---------------------------------------------------------------------------

/// Discriminant for `cas_snapshots.kind` SYMBOL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasRowKind {
    /// Code 9 (128B stock CAS packet).
    StockCas,
    /// Code 10 (12B live indicative index value packet).
    IndexCasId,
    /// Code 11 (33B swapped-header indicative index name packet).
    IndexCasName,
}

impl CasRowKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StockCas => "stock_cas",
            Self::IndexCasId => "index_cas_id",
            Self::IndexCasName => "index_cas_name",
        }
    }
}

/// One Code 9 stock CAS row staged in `ExtraRow::CasStock`. `Copy`, zero heap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CasStockRow {
    pub security_id: i64,
    pub segment: &'static str,
    /// Designated timestamp in IST nanoseconds (from receipt instant).
    pub ts_ist_nanos: i64,
    /// Receipt instant in IST nanoseconds (`None` when WAL stamp missing).
    pub received_at_ist_nanos: Option<i64>,
    pub capture_seq: i64,
    pub iep: f32,
    pub buy_qty_at_iep: i64,
    pub sell_qty_at_iep: i64,
    pub imbalance_qty: i64,
    pub reference_price: f32,
    pub has_market_orders: bool,
    pub depth: [MarketDepthLevel; MARKET_DEPTH_LEVELS],
}

/// One Code 10 or Code 11 indicative index row staged in `ExtraRow::CasIndex`. `Copy`, zero heap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CasIndexRow {
    pub kind: CasRowKind,
    /// Security id for Code 10 (`ById`), `0` for Code 11 (`ByName`).
    pub security_id: i64,
    pub segment: &'static str,
    pub ts_ist_nanos: i64,
    pub received_at_ist_nanos: Option<i64>,
    pub capture_seq: i64,
    pub indicative_close: f64,
    /// Fixed printable-ASCII stack buffer for Code 11 index name (zero-padded).
    pub index_name: [u8; CAS_INDEX_NAME_LEN],
    pub index_name_len: u8,
}

impl CasIndexRow {
    #[must_use]
    #[inline]
    pub fn index_name_str(&self) -> &str {
        let len = usize::from(self.index_name_len).min(CAS_INDEX_NAME_LEN);
        self.index_name
            .get(..len)
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or("")
    }
}

/// Clean `f32 -> f64` 2-dp widening (STORAGE-GAP-02) with `-0.0 -> +0.0`
/// normalization and `-0.01` ATO sentinel preservation. Returns `None` on
/// non-finite values (`NaN` / `±Inf`) so QuestDB never rejects a whole batch.
#[must_use]
#[inline]
pub fn cas_f32_price(v: f32) -> Option<f64> {
    if !v.is_finite() {
        return None;
    }
    if v == 0.0 {
        return Some(0.0);
    }
    let widened = crate::tick_persistence::tick_price_f64(v);
    Some(if widened == 0.0 { 0.0 } else { widened })
}

/// Guards an `f64` value against non-finite values and normalizes `-0.0 -> +0.0`.
#[must_use]
#[inline]
pub fn cas_f64_price(v: f64) -> Option<f64> {
    if !v.is_finite() {
        return None;
    }
    Some(if v == 0.0 { 0.0 } else { v })
}

#[derive(Clone, Copy)]
enum CasDropReason {
    NonFinite,
    SecurityIdWidth,
    NonPositiveTs,
    InvalidWire,
}

#[inline]
const fn is_valid_cas_segment_code(code: u8) -> bool {
    // 0 = IDX_I, 1 = NSE_EQ, 4 = BSE_EQ
    matches!(code, 0 | 1 | 4)
}

#[inline]
fn is_ato_sentinel_price(price: f32) -> bool {
    price.is_finite() && price < 0.0 && (price - (-0.01_f32)).abs() < 1e-6_f32
}

/// Truncates `name` on a UTF-8 character boundary so its ILP-escaped length
/// (`' '` and `'\\'` cost 2 bytes in ILP symbol tags) never exceeds `max_escaped`.
/// O(1) — inspects at most `max_escaped` (32) bytes, zero heap allocations.
#[inline]
fn cap_contract_ilp_escaped_bytes(name: &str, max_escaped: usize) -> &str {
    let mut escaped = 0usize;
    let mut end = 0usize;
    for (idx, ch) in name.char_indices() {
        let ch_escaped = match ch {
            ' ' | '\\' => 2,
            _ => ch.len_utf8(),
        };
        if escaped.saturating_add(ch_escaped) > max_escaped {
            break;
        }
        escaped = escaped.saturating_add(ch_escaped);
        end = idx.saturating_add(ch.len_utf8());
    }
    name.get(..end).unwrap_or("")
}

/// Cold-path drop recorder for malformed CAS rows.
/// Co-locates `CAS_ROWS_DROPPED_METRIC` with a power-of-two throttled `error!`
/// (`CAS-CAPTURE-01`) so every drop reaches `errors.jsonl` & MCP `tail_errors`
/// without flooding or touching the hot path on valid rows.
#[cold]
fn record_cas_row_dropped(reason_kind: CasDropReason, security_id: u64, segment: &'static str) {
    let (reason, count) = match reason_kind {
        CasDropReason::NonFinite => {
            C_DROP_NON_FINITE
                .get_or_init(
                    || metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "non_finite"),
                )
                .increment(1);
            let dropped = CAS_ROWS_DROPPED_NON_FINITE
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            ("non_finite", dropped)
        }
        CasDropReason::SecurityIdWidth => {
            C_DROP_SID_WIDTH
                .get_or_init(
                    || metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "security_id_width"),
                )
                .increment(1);
            let dropped = CAS_ROWS_DROPPED_SID_WIDTH
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            ("security_id_width", dropped)
        }
        CasDropReason::NonPositiveTs => {
            C_DROP_NON_POSITIVE_TS
                .get_or_init(
                    || metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "non_positive_ts"),
                )
                .increment(1);
            let dropped = CAS_ROWS_DROPPED_NON_POSITIVE_TS
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            ("non_positive_ts", dropped)
        }
        CasDropReason::InvalidWire => {
            C_DROP_INVALID_WIRE
                .get_or_init(
                    || metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "invalid_wire"),
                )
                .increment(1);
            let dropped = CAS_ROWS_DROPPED_INVALID_WIRE
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            ("invalid_wire", dropped)
        }
    };
    if count.is_power_of_two() {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_row_dropped",
            reason,
            dropped_count = count,
            security_id,
            segment,
            "CAS-CAPTURE-01: dropped malformed CAS snapshot row before ILP staging"
        );
    }
}

#[cold]
fn record_non_finite_aux_fields(count: u64) {
    C_NON_FINITE_AUX
        .get_or_init(|| metrics::counter!(CAS_NON_FINITE_AUX_METRIC))
        .increment(count);
    CAS_NON_FINITE_AUX_FIELDS.fetch_add(count, Ordering::Relaxed);
}

impl CasStockRow {
    /// Builds a [`CasStockRow`] from decoded wire fields and records O(1)
    /// telemetry. Returns `None` (and counts) if the segment code is out of
    /// scope, `security_id` is `0` or exceeds `i64::MAX`, `iep` is non-finite
    /// or negative (excluding `-0.01` ATO sentinel), or `ts_ist_nanos <= 0`.
    #[must_use]
    // APPROVED: fixed wire field constructor for 128B Code 9 CAS stock packet
    #[allow(clippy::too_many_arguments)]
    pub fn from_wire(
        security_id: u64,
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        iep: f32,
        buy_qty_at_iep: i64,
        sell_qty_at_iep: i64,
        imbalance_qty: i64,
        reference_price: f32,
        has_market_orders: bool,
        depth: [MarketDepthLevel; MARKET_DEPTH_LEVELS],
    ) -> Option<Self> {
        C_PKT_STOCK
            .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "stock_cas"))
            .increment(1);
        CAS_STOCK_PACKETS.fetch_add(1, Ordering::Relaxed);
        if has_market_orders {
            CAS_ATO_PACKETS.fetch_add(1, Ordering::Relaxed);
        }
        let segment = segment_code_to_str(exchange_segment_code);
        let Ok(id) = i64::try_from(security_id) else {
            record_cas_row_dropped(CasDropReason::SecurityIdWidth, security_id, segment);
            return None;
        };
        if !is_valid_cas_segment_code(exchange_segment_code) || id == 0 {
            record_cas_row_dropped(CasDropReason::InvalidWire, security_id, segment);
            return None;
        }
        if !iep.is_finite() {
            record_cas_row_dropped(CasDropReason::NonFinite, security_id, segment);
            return None;
        }
        if iep < 0.0 && !is_ato_sentinel_price(iep) {
            record_cas_row_dropped(CasDropReason::InvalidWire, security_id, segment);
            return None;
        }
        let received_at_ist_nanos = (received_at_utc_nanos != 0)
            .then(|| received_at_utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            record_cas_row_dropped(CasDropReason::NonPositiveTs, security_id, segment);
            return None;
        }
        let mut non_finite_aux = u64::from(!reference_price.is_finite());
        for level in &depth {
            non_finite_aux += u64::from(!level.bid_price.is_finite());
            non_finite_aux += u64::from(!level.ask_price.is_finite());
        }
        if non_finite_aux > 0 {
            record_non_finite_aux_fields(non_finite_aux);
        }
        if received_at_utc_nanos > 0 {
            CAS_LAST_PACKET_UTC_SECS
                .store(received_at_utc_nanos / 1_000_000_000, Ordering::Relaxed);
        }
        CAS_LAST_SECURITY_ID.store(security_id, Ordering::Relaxed);
        if let Some(iep_f64) = cas_f32_price(iep) {
            // APPROVED: finite rounded rupee*100 paise value fits safely in i64
            #[allow(clippy::cast_possible_truncation)]
            let paise = (iep_f64 * 100.0).round() as i64;
            CAS_LAST_IEP_PAISE.store(paise, Ordering::Relaxed);
        }
        CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            security_id: id,
            segment,
            ts_ist_nanos,
            received_at_ist_nanos,
            capture_seq,
            iep,
            buy_qty_at_iep: buy_qty_at_iep.max(0),
            sell_qty_at_iep: sell_qty_at_iep.max(0),
            imbalance_qty,
            reference_price,
            has_market_orders,
            depth,
        })
    }
}

impl CasIndexRow {
    /// Builds a Code 10 (`ById`) row from decoded wire fields.
    #[must_use]
    pub fn from_by_id(
        security_id: u64,
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        indicative_value: f32,
    ) -> Option<Self> {
        C_PKT_INDEX_ID
            .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_id"))
            .increment(1);
        CAS_INDEX_ID_PACKETS.fetch_add(1, Ordering::Relaxed);
        let segment = segment_code_to_str(exchange_segment_code);
        let Ok(id) = i64::try_from(security_id) else {
            record_cas_row_dropped(CasDropReason::SecurityIdWidth, security_id, segment);
            return None;
        };
        if !is_valid_cas_segment_code(exchange_segment_code) || id == 0 {
            record_cas_row_dropped(CasDropReason::InvalidWire, security_id, segment);
            return None;
        }
        let Some(indicative_close) = cas_f32_price(indicative_value) else {
            record_cas_row_dropped(CasDropReason::NonFinite, security_id, segment);
            return None;
        };
        let received_at_ist_nanos = (received_at_utc_nanos != 0)
            .then(|| received_at_utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            record_cas_row_dropped(CasDropReason::NonPositiveTs, security_id, segment);
            return None;
        }
        if received_at_utc_nanos > 0 {
            CAS_LAST_PACKET_UTC_SECS
                .store(received_at_utc_nanos / 1_000_000_000, Ordering::Relaxed);
        }
        CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            kind: CasRowKind::IndexCasId,
            security_id: id,
            segment,
            ts_ist_nanos,
            received_at_ist_nanos,
            capture_seq,
            indicative_close,
            index_name: [0u8; CAS_INDEX_NAME_LEN],
            index_name_len: 0,
        })
    }

    /// Builds a Code 11 (`ByName`, swapped header) row from decoded wire fields.
    #[must_use]
    pub fn from_by_name(
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        index_name: [u8; CAS_INDEX_NAME_LEN],
        index_name_len: u8,
        indicative_close_raw: f64,
    ) -> Option<Self> {
        C_PKT_INDEX_NAME
            .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_name"))
            .increment(1);
        CAS_INDEX_NAME_PACKETS.fetch_add(1, Ordering::Relaxed);
        let segment = segment_code_to_str(exchange_segment_code);
        if !is_valid_cas_segment_code(exchange_segment_code) {
            record_cas_row_dropped(CasDropReason::InvalidWire, 0, segment);
            return None;
        }
        let Some(indicative_close) = cas_f64_price(indicative_close_raw) else {
            record_cas_row_dropped(CasDropReason::NonFinite, 0, segment);
            return None;
        };
        let received_at_ist_nanos = (received_at_utc_nanos != 0)
            .then(|| received_at_utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            record_cas_row_dropped(CasDropReason::NonPositiveTs, 0, segment);
            return None;
        }
        if received_at_utc_nanos > 0 {
            CAS_LAST_PACKET_UTC_SECS
                .store(received_at_utc_nanos / 1_000_000_000, Ordering::Relaxed);
        }
        CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            kind: CasRowKind::IndexCasName,
            security_id: 0,
            segment,
            ts_ist_nanos,
            received_at_ist_nanos,
            capture_seq,
            indicative_close,
            index_name,
            index_name_len,
        })
    }
}

// ---------------------------------------------------------------------------
// Generic ILP v1 encoders (byte-identical across Library Buffer & OwnIlpBuffer)
// ---------------------------------------------------------------------------

/// Pure ILP formatter for one Code 9 `CasStockRow` (zero counter side effects;
/// safe for `StagedBatch::encode_readonly` and retry re-encodes). O(1), 0 B alloc.
pub(crate) fn write_cas_stock_row_ilp<B: IlpLine>(
    buffer: &mut B,
    feed: &str,
    row: &CasStockRow,
    labels: &CandleContractLabels,
) -> Result<()> {
    buffer.table(CAS_SNAPSHOTS_TABLE).context("table")?;
    buffer.symbol("segment", row.segment).context("segment")?;
    if ilp_symbol_is_clean(feed) {
        buffer.symbol("feed", feed).context("feed")?;
    } else {
        buffer
            .symbol("feed", sanitize_ilp_symbol(feed).as_ref())
            .context("feed")?;
    }
    buffer
        .symbol("kind", CasRowKind::StockCas.as_str())
        .context("kind")?;
    if let Some(name) = labels.get(&(row.security_id, row.segment)) {
        // CandleContractLabels are pre-sanitized at publish time; cap ILP-escaped
        // byte width at 32B in O(1) so even synthetic -f32::MAX (23B * 12) plus
        // space/backslash-filled labels keep maximal 42-col lines <= 1,024 B.
        let capped = cap_contract_ilp_escaped_bytes(name, CAS_CONTRACT_MAX_ESCAPED_BYTES);
        if !capped.is_empty() {
            buffer.symbol("contract", capped).context("contract")?;
        }
    }

    buffer
        .column_i64("security_id", row.security_id)
        .context("security_id")?;
    if let Some(v) = cas_f32_price(row.iep) {
        buffer.column_f64("iep", v).context("iep")?;
    }
    buffer
        .column_i64("buy_qty_at_iep", row.buy_qty_at_iep)
        .context("buy_qty_at_iep")?;
    buffer
        .column_i64("sell_qty_at_iep", row.sell_qty_at_iep)
        .context("sell_qty_at_iep")?;
    buffer
        .column_i64("imbalance_qty", row.imbalance_qty)
        .context("imbalance_qty")?;
    if let Some(v) = cas_f32_price(row.reference_price) {
        buffer
            .column_f64("reference_price", v)
            .context("reference_price")?;
    }
    buffer
        .column_bool("has_market_orders", row.has_market_orders)
        .context("has_market_orders")?;

    for (level, &(bp, bq, bo, ap, aq, ao)) in row.depth.iter().zip(&DEPTH_COL_NAMES) {
        let bid_finite = level.bid_price.is_finite();
        if level.bid_quantity != 0
            || level.bid_orders != 0
            || (bid_finite && level.bid_price != 0.0)
        {
            if let Some(v) = cas_f32_price(level.bid_price) {
                buffer.column_f64(bp, v).context(bp)?;
            }
            buffer
                .column_i64(bq, i64::from(level.bid_quantity))
                .context(bq)?;
            buffer
                .column_i64(bo, i64::from(level.bid_orders))
                .context(bo)?;
        }
        let ask_finite = level.ask_price.is_finite();
        if level.ask_quantity != 0
            || level.ask_orders != 0
            || (ask_finite && level.ask_price != 0.0)
        {
            if let Some(v) = cas_f32_price(level.ask_price) {
                buffer.column_f64(ap, v).context(ap)?;
            }
            buffer
                .column_i64(aq, i64::from(level.ask_quantity))
                .context(aq)?;
            buffer
                .column_i64(ao, i64::from(level.ask_orders))
                .context(ao)?;
        }
    }

    if let Some(v) = row.received_at_ist_nanos {
        buffer
            .column_ts_nanos("received_at", v)
            .context("received_at")?;
    }
    buffer
        .column_i64("capture_seq", row.capture_seq)
        .context("capture_seq")?;
    buffer
        .at_nanos(row.ts_ist_nanos)
        .context("designated timestamp")?;
    Ok(())
}

/// Appends one Code 9 `CasStockRow` to any [`IlpLine`] buffer and records landed telemetry.
///
/// O(1), zero heap allocations when `buffer` has capacity.
pub fn append_cas_stock_row_with_labels<B: IlpLine>(
    buffer: &mut B,
    feed: &str,
    row: &CasStockRow,
    labels: &CandleContractLabels,
) -> Result<()> {
    write_cas_stock_row_ilp(buffer, feed, row, labels)?;
    record_cas_rows_landed(1, 0, 0);
    Ok(())
}

/// Pure ILP formatter for one Code 10 or Code 11 `CasIndexRow` (zero counter
/// side effects; safe for `StagedBatch::encode_readonly` and retry re-encodes).
pub(crate) fn write_cas_index_row_ilp<B: IlpLine>(
    buffer: &mut B,
    feed: &str,
    row: &CasIndexRow,
    labels: &CandleContractLabels,
) -> Result<()> {
    buffer.table(CAS_SNAPSHOTS_TABLE).context("table")?;
    buffer.symbol("segment", row.segment).context("segment")?;
    if ilp_symbol_is_clean(feed) {
        buffer.symbol("feed", feed).context("feed")?;
    } else {
        buffer
            .symbol("feed", sanitize_ilp_symbol(feed).as_ref())
            .context("feed")?;
    }
    buffer.symbol("kind", row.kind.as_str()).context("kind")?;
    if row.security_id != 0
        && let Some(name) = labels.get(&(row.security_id, row.segment))
    {
        buffer.symbol("contract", name).context("contract")?;
    }
    let idx_name = row.index_name_str();
    if !idx_name.is_empty() {
        let clean = sanitize_ilp_symbol(idx_name);
        if !clean.is_empty() {
            buffer
                .symbol("index_name", clean.as_ref())
                .context("index_name")?;
        }
    }

    buffer
        .column_i64("security_id", row.security_id)
        .context("security_id")?;
    if let Some(v) = cas_f64_price(row.indicative_close) {
        buffer
            .column_f64("indicative_close", v)
            .context("indicative_close")?;
    }
    if let Some(v) = row.received_at_ist_nanos {
        buffer
            .column_ts_nanos("received_at", v)
            .context("received_at")?;
    }
    buffer
        .column_i64("capture_seq", row.capture_seq)
        .context("capture_seq")?;
    buffer
        .at_nanos(row.ts_ist_nanos)
        .context("designated timestamp")?;
    Ok(())
}

/// Appends one Code 10 or Code 11 `CasIndexRow` to any [`IlpLine`] buffer and records landed telemetry.
///
/// O(1), zero heap allocations when `buffer` has capacity.
pub fn append_cas_index_row_with_labels<B: IlpLine>(
    buffer: &mut B,
    feed: &str,
    row: &CasIndexRow,
    labels: &CandleContractLabels,
) -> Result<()> {
    write_cas_index_row_ilp(buffer, feed, row, labels)?;
    match row.kind {
        CasRowKind::IndexCasId => record_cas_rows_landed(0, 1, 0),
        CasRowKind::IndexCasName => record_cas_rows_landed(0, 0, 1),
        CasRowKind::StockCas => record_cas_rows_landed(1, 0, 0),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DDL (CREATE TABLE + per-column ADD COLUMN IF NOT EXISTS + DEDUP ENABLE)
// ---------------------------------------------------------------------------

/// Idempotent `CREATE TABLE IF NOT EXISTS cas_snapshots` DDL. Pure.
#[must_use]
pub fn cas_snapshots_create_ddl() -> String {
    // APPROVED: boot-time DDL statement built once per ensure
    format!(
        "CREATE TABLE IF NOT EXISTS {CAS_SNAPSHOTS_TABLE} (\
            ts TIMESTAMP, \
            received_at TIMESTAMP, \
            feed SYMBOL, \
            segment SYMBOL, \
            kind SYMBOL, \
            contract SYMBOL, \
            security_id LONG, \
            index_name SYMBOL, \
            iep DOUBLE, \
            buy_qty_at_iep LONG, \
            sell_qty_at_iep LONG, \
            imbalance_qty LONG, \
            reference_price DOUBLE, \
            indicative_close DOUBLE, \
            has_market_orders BOOLEAN, \
            bp1 DOUBLE, bq1 LONG, bo1 LONG, ap1 DOUBLE, aq1 LONG, ao1 LONG, \
            bp2 DOUBLE, bq2 LONG, bo2 LONG, ap2 DOUBLE, aq2 LONG, ao2 LONG, \
            bp3 DOUBLE, bq3 LONG, bo3 LONG, ap3 DOUBLE, aq3 LONG, ao3 LONG, \
            bp4 DOUBLE, bq4 LONG, bo4 LONG, ap4 DOUBLE, aq4 LONG, ao4 LONG, \
            bp5 DOUBLE, bq5 LONG, bo5 LONG, ap5 DOUBLE, aq5 LONG, ao5 LONG, \
            capture_seq LONG\
        ) TIMESTAMP(ts) PARTITION BY DAY WAL \
        DEDUP UPSERT KEYS({DEDUP_KEY_CAS_SNAPSHOTS})"
    )
}

/// Every non-designated column with its QuestDB type, for per-column self-heal.
const CAS_SNAPSHOTS_COLUMNS: &[(&str, &str)] = &[
    ("received_at", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("segment", "SYMBOL"),
    ("kind", "SYMBOL"),
    ("contract", "SYMBOL"),
    ("security_id", "LONG"),
    ("index_name", "SYMBOL"),
    ("iep", "DOUBLE"),
    ("buy_qty_at_iep", "LONG"),
    ("sell_qty_at_iep", "LONG"),
    ("imbalance_qty", "LONG"),
    ("reference_price", "DOUBLE"),
    ("indicative_close", "DOUBLE"),
    ("has_market_orders", "BOOLEAN"),
    ("bp1", "DOUBLE"),
    ("bq1", "LONG"),
    ("bo1", "LONG"),
    ("ap1", "DOUBLE"),
    ("aq1", "LONG"),
    ("ao1", "LONG"),
    ("bp2", "DOUBLE"),
    ("bq2", "LONG"),
    ("bo2", "LONG"),
    ("ap2", "DOUBLE"),
    ("aq2", "LONG"),
    ("ao2", "LONG"),
    ("bp3", "DOUBLE"),
    ("bq3", "LONG"),
    ("bo3", "LONG"),
    ("ap3", "DOUBLE"),
    ("aq3", "LONG"),
    ("ao3", "LONG"),
    ("bp4", "DOUBLE"),
    ("bq4", "LONG"),
    ("bo4", "LONG"),
    ("ap4", "DOUBLE"),
    ("aq4", "LONG"),
    ("ao4", "LONG"),
    ("bp5", "DOUBLE"),
    ("bq5", "LONG"),
    ("bo5", "LONG"),
    ("ap5", "DOUBLE"),
    ("aq5", "LONG"),
    ("ao5", "LONG"),
    ("capture_seq", "LONG"),
];

/// Ordered statements [`ensure_cas_snapshots_table`] issues:
/// `CREATE TABLE IF NOT EXISTS` -> per-column `ADD COLUMN IF NOT EXISTS` -> `DEDUP ENABLE`.
#[must_use]
pub fn cas_snapshots_ensure_statements() -> Vec<String> {
    let mut out = vec![cas_snapshots_create_ddl()]; // APPROVED: boot DDL list
    for (col, ty) in CAS_SNAPSHOTS_COLUMNS {
        // APPROVED: per-column boot schema self-heal
        out.push(format!(
            "ALTER TABLE {CAS_SNAPSHOTS_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty}"
        ));
    }
    // APPROVED: boot DEDUP ENABLE idempotency statement
    out.push(format!(
        "ALTER TABLE {CAS_SNAPSHOTS_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_CAS_SNAPSHOTS})"
    ));
    out
}

/// Idempotently self-heals `cas_snapshots` (`CREATE -> ADD COLUMN -> DEDUP ENABLE`)
/// and opens [`crate::ilp_table_gate::GatedTable::CasSnapshots`] only on success.
// TEST-EXEMPT: live-QuestDB DDL runner; statement list and unreachable arm are unit-tested below.
#[must_use = "a false verdict means the DEDUP key may be missing; retry it"]
pub async fn ensure_cas_snapshots_table(questdb_config: &QuestDbConfig) -> bool {
    // APPROVED: QuestDB base URL, once per ensure at boot
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(CAS_DDL_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_ensure_client_build",
                ?err,
                "CAS-CAPTURE-01: cas_snapshots table not ensured — HTTP client build failed"
            );
            return false;
        }
    };

    let mut every_statement_accepted = true;
    let mut key_statements_accepted = true;
    let mut key_refused_by_server = false;
    for ddl in &cas_snapshots_ensure_statements() {
        match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_ensure_ddl",
                    %status,
                    ddl = ddl.as_str(),
                    body = %body.chars().take(200).collect::<String>(),
                    "CAS-CAPTURE-01: cas_snapshots DDL returned non-2xx"
                );
                every_statement_accepted = false;
                key_statements_accepted &= !crate::ilp_table_gate::ddl_is_key_bearing(ddl);
                key_refused_by_server |= crate::ilp_table_gate::ddl_is_key_bearing(ddl);
            }
            Err(err) => {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_ensure_ddl",
                    ?err,
                    ddl = ddl.as_str(),
                    "CAS-CAPTURE-01: cas_snapshots DDL request failed"
                );
                every_statement_accepted = false;
                key_statements_accepted &= !crate::ilp_table_gate::ddl_is_key_bearing(ddl);
            }
        }
    }

    if key_statements_accepted {
        crate::ilp_table_gate::mark_table_keyed(crate::ilp_table_gate::GatedTable::CasSnapshots);
    } else if key_refused_by_server {
        crate::ilp_table_gate::diagnose_refused_key(
            questdb_config,
            crate::ilp_table_gate::GatedTable::CasSnapshots,
        )
        .await;
    }
    if every_statement_accepted {
        crate::ilp_table_gate::mark_table_ensured(crate::ilp_table_gate::GatedTable::CasSnapshots);
    }

    every_statement_accepted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tick_ilp::{OwnIlpBuffer, TickIlpEncoder, TickRowBuffer};
    use questdb::ingress::{Buffer, ProtocolVersion};
    use std::sync::Arc;

    fn sample_stock_row() -> CasStockRow {
        let mut depth = [MarketDepthLevel::default(); 5];
        depth[0] = MarketDepthLevel {
            bid_quantity: 100_000,
            ask_quantity: 95_000,
            bid_orders: 42,
            ask_orders: 38,
            bid_price: 842.10,
            ask_price: 793.10,
        };
        depth[4] = MarketDepthLevel {
            bid_quantity: 1_802_786,
            ask_quantity: 2_318_926,
            bid_orders: 696,
            ask_orders: 203,
            bid_price: -0.01,
            ask_price: -0.01,
        };
        CasStockRow::from_wire(
            1333,
            1,
            1_795_447_800_000_000_000,
            42,
            817.80,
            5_137_854,
            3_872_091,
            53_857,
            817.60,
            true,
            depth,
        )
        .expect("valid stock row")
    }

    #[test]
    fn test_append_cas_stock_row_with_labels_and_append_cas_index_row_with_labels_and_index_name_str()
     {
        let mut labels = CandleContractLabels::default();
        labels.insert((1333, "NSE_EQ"), Arc::from("HDFCBANK"));
        labels.insert((13, "IDX_I"), Arc::from("NIFTY 50"));

        let stock = sample_stock_row();
        let idx_id = CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 43, 25_349.65)
            .expect("valid index id");
        assert_eq!(idx_id.index_name_str(), "");
        let mut name_buf = [0u8; CAS_INDEX_NAME_LEN];
        name_buf[..8].copy_from_slice(b"NIFTY 50");
        let idx_name =
            CasIndexRow::from_by_name(0, 1_795_447_800_000_000_000, 44, name_buf, 8, 25_349.65)
                .expect("valid index name");
        assert_eq!(idx_name.index_name_str(), "NIFTY 50");

        let mut lib_buf = Buffer::new(ProtocolVersion::V1);
        let mut own_buf = OwnIlpBuffer::new();
        append_cas_stock_row_with_labels(&mut lib_buf, "dhan", &stock, &labels).expect("lib");
        append_cas_stock_row_with_labels(&mut own_buf, "dhan", &stock, &labels).expect("own");
        append_cas_index_row_with_labels(&mut lib_buf, "dhan", &idx_id, &labels).expect("lib");
        append_cas_index_row_with_labels(&mut own_buf, "dhan", &idx_id, &labels).expect("own");
        append_cas_index_row_with_labels(&mut lib_buf, "dhan", &idx_name, &labels).expect("lib");
        append_cas_index_row_with_labels(&mut own_buf, "dhan", &idx_name, &labels).expect("own");

        assert_eq!(
            own_buf.as_bytes(),
            lib_buf.as_bytes(),
            "OwnIlpBuffer must be byte-identical to questdb-rs Buffer for all 3 CAS shapes"
        );
        let text = std::str::from_utf8(own_buf.as_bytes()).expect("utf8");
        assert!(text.contains("has_market_orders=t"));
        assert!(text.contains("bp5=-0.01,bq5=1802786i"));
        assert!(text.contains("kind=index_cas_name"));
        assert!(text.contains("index_name=NIFTY\\ 50"));
    }

    #[test]
    fn maximal_cas_stock_ilp_line_stays_under_max_ilp_line_bytes() {
        let mut labels = CandleContractLabels::default();
        // Hostile 64-char space+backslash label: every char expands 2x in ILP symbol escaping!
        labels.insert((i64::MIN, "NSE_COMMODITY"), Arc::from(" \\".repeat(32)));
        let depth = [MarketDepthLevel {
            bid_quantity: u32::MAX,
            ask_quantity: u32::MAX,
            bid_orders: u16::MAX,
            ask_orders: u16::MAX,
            bid_price: -f32::MAX,
            ask_price: -f32::MAX,
        }; 5];
        let row = CasStockRow {
            security_id: i64::MIN,
            segment: "NSE_COMMODITY",
            ts_ist_nanos: i64::MAX,
            received_at_ist_nanos: Some(i64::MAX),
            capture_seq: i64::MIN,
            iep: -f32::MAX,
            buy_qty_at_iep: i64::MIN,
            sell_qty_at_iep: i64::MIN,
            imbalance_qty: i64::MIN,
            reference_price: -f32::MAX,
            has_market_orders: true,
            depth,
        };
        for encoder in [TickIlpEncoder::Library, TickIlpEncoder::Own] {
            let mut buf = TickRowBuffer::new(encoder);
            write_cas_stock_row_ilp(&mut buf, "truedata", &row, &labels).expect("encode");
            assert!(
                buf.len() <= crate::tick_stage::MAX_ILP_LINE_BYTES,
                "{encoder:?} maximal CAS stock ILP line {} bytes must stay <= MAX_ILP_LINE_BYTES ({})",
                buf.len(),
                crate::tick_stage::MAX_ILP_LINE_BYTES
            );
        }
    }

    #[test]
    fn test_cas_f32_price_cas_f64_price_from_by_id_and_from_by_name() {
        assert_eq!(cas_f32_price(f32::NAN), None);
        assert_eq!(cas_f32_price(f32::INFINITY), None);
        assert_eq!(
            cas_f32_price(-0.0_f32).map(f64::to_bits),
            Some(0.0_f64.to_bits())
        );
        assert_eq!(cas_f32_price(-0.01_f32), Some(-0.01));
        assert_eq!(cas_f64_price(f64::NAN), None);
        assert_eq!(
            cas_f64_price(-0.0_f64).map(f64::to_bits),
            Some(0.0_f64.to_bits())
        );
        assert!(CasIndexRow::from_by_id(13, 0, 1_000, 1, f32::NAN).is_none());
        assert!(CasIndexRow::from_by_name(0, 1_000, 2, [0; 21], 0, f64::INFINITY).is_none());
        // Out-of-scope segment codes, security_id == 0, and negative non-ATO IEP drop cleanly.
        assert!(CasIndexRow::from_by_id(0, 0, 1_000, 1, 25_000.0).is_none());
        assert!(CasIndexRow::from_by_id(13, 2, 1_000, 1, 25_000.0).is_none());
        assert!(CasIndexRow::from_by_name(99, 1_000, 2, [0; 21], 0, 25_000.0).is_none());
        assert!(
            CasStockRow::from_wire(
                0,
                1,
                1_000,
                1,
                817.80,
                1,
                1,
                0,
                817.60,
                false,
                [MarketDepthLevel::default(); 5]
            )
            .is_none()
        );
        assert!(
            CasStockRow::from_wire(
                1333,
                2,
                1_000,
                1,
                817.80,
                1,
                1,
                0,
                817.60,
                false,
                [MarketDepthLevel::default(); 5]
            )
            .is_none()
        );
        assert!(
            CasStockRow::from_wire(
                1333,
                1,
                1_000,
                1,
                -50.0,
                1,
                1,
                0,
                817.60,
                false,
                [MarketDepthLevel::default(); 5]
            )
            .is_none()
        );
        // -0.01 ATO sentinel on IEP is valid!
        assert!(
            CasStockRow::from_wire(
                1333,
                1,
                1_000,
                1,
                -0.01,
                1,
                1,
                0,
                817.60,
                true,
                [MarketDepthLevel::default(); 5]
            )
            .is_some()
        );
    }

    #[test]
    fn test_prewarm_cas_counters_cas_live_snapshot_set_cas_snapshot_enabled_set_cas_window_state_record_cas_breaker_804_day_record_cas_rows_landed_note_cas_rows_spilled_note_cas_rows_wal_deferred_note_cas_dlq_rescued_set_cas_dlq_disk_stats_and_set_cas_held_spill_stats()
     {
        prewarm_cas_counters();
        let before = cas_live_snapshot();
        set_cas_snapshot_enabled(true);
        set_cas_window_state(false, 0, 20_261_208);
        set_cas_window_state(true, 215, 20_261_208);
        record_cas_breaker_804_day(20_261_208);
        record_cas_rows_landed(1, 2, 3);
        note_cas_rows_spilled(4);
        note_cas_rows_wal_deferred(5);
        note_cas_dlq_rescued(2);
        set_cas_dlq_disk_stats(3, 4096);
        set_cas_held_spill_stats(2, 2048);
        let after = cas_live_snapshot();
        assert!(after.enabled);
        assert!(after.window_active);
        assert_eq!(after.overlay_subscribed, 215);
        assert_eq!(after.session_day_ist, 20_261_208);
        assert_eq!(after.breaker_804_day_ist, 20_261_208);
        assert!(after.rows_encoded >= before.rows_encoded + 6);
        assert!(after.rows_spilled >= before.rows_spilled + 4);
        assert!(after.rows_wal_deferred >= before.rows_wal_deferred + 5);
        assert!(after.dlq_rescued >= before.dlq_rescued + 2);
        assert!(after.total_accounted_rows() >= before.total_accounted_rows() + 17);
        assert_eq!(after.dlq_on_disk_files, 3);
        assert_eq!(after.dlq_on_disk_bytes, 4096);
        assert_eq!(after.held_spill_files, 2);
        assert_eq!(after.held_spill_bytes, 2048);
        assert_eq!(
            after.total_rows_dropped(),
            after.rows_dropped_non_finite
                + after.rows_dropped_sid_width
                + after.rows_dropped_non_positive_ts
                + after.rows_dropped_invalid_wire
        );
        set_cas_dlq_disk_stats(before.dlq_on_disk_files, before.dlq_on_disk_bytes);
        set_cas_held_spill_stats(before.held_spill_files, before.held_spill_bytes);
        set_cas_window_state(
            before.window_active,
            before.overlay_subscribed,
            before.session_day_ist,
        );
        set_cas_snapshot_enabled(before.enabled);
    }

    #[test]
    fn test_write_cas_stock_row_ilp_and_write_cas_index_row_ilp_wave20_edge_cases() {
        // Negative clock skew causing ts_ist_nanos <= 0 must drop cleanly before staging.
        let deep_neg = -(IST_UTC_OFFSET_NANOS + 10);
        assert!(
            CasStockRow::from_wire(
                1333,
                1,
                deep_neg,
                1,
                817.80,
                1,
                1,
                0,
                817.60,
                false,
                [MarketDepthLevel::default(); 5],
            )
            .is_none()
        );
        assert!(CasIndexRow::from_by_id(13, 0, deep_neg, 1, 25_000.0).is_none());
        assert!(CasIndexRow::from_by_name(0, deep_neg, 1, [0; 21], 0, 25_000.0).is_none());

        // Empty depth slot with NaN price must NOT emit spurious bq1=0i / aq1=0i columns
        // and must increment non_finite_aux_fields ONCE in from_wire (never during encode).
        let aux_before = cas_live_snapshot().non_finite_aux_fields;
        let mut depth = [MarketDepthLevel::default(); 5];
        depth[0] = MarketDepthLevel {
            bid_quantity: 0,
            ask_quantity: 0,
            bid_orders: 0,
            ask_orders: 0,
            bid_price: f32::NAN,
            ask_price: f32::INFINITY,
        };
        let stock = CasStockRow::from_wire(
            1333,
            1,
            1_795_447_800_000_000_000,
            99,
            817.80,
            10,
            20,
            -10,
            f32::NAN,
            false,
            depth,
        )
        .expect("stock");
        let aux_after_wire = cas_live_snapshot().non_finite_aux_fields;
        assert!(
            aux_after_wire >= aux_before + 3,
            "from_wire must count ref_price + bid_price + ask_price non-finite aux fields"
        );
        let labels = CandleContractLabels::default();
        let mut buf = OwnIlpBuffer::new();
        write_cas_stock_row_ilp(&mut buf, "dhan", &stock, &labels).expect("encode");
        assert_eq!(
            cas_live_snapshot().non_finite_aux_fields,
            aux_after_wire,
            "pure write_cas_stock_row_ilp must not mutate non_finite_aux_fields"
        );
        let text = std::str::from_utf8(buf.as_bytes()).expect("utf8");
        assert!(
            !text.contains("bq1="),
            "NaN empty bid slot must be skipped: {text}"
        );
        assert!(
            !text.contains("aq1="),
            "Inf empty ask slot must be skipped: {text}"
        );
        assert!(
            !text.contains("reference_price="),
            "NaN ref price omitted: {text}"
        );

        // Punctuation-only Code 11 name (",==") sanitizes to "" and must NOT emit `,index_name=`.
        let mut punct = [0u8; CAS_INDEX_NAME_LEN];
        punct[..3].copy_from_slice(b",==");
        let idx = CasIndexRow::from_by_name(0, 1_795_447_800_000_000_000, 100, punct, 3, 25_000.0)
            .expect("idx");
        let mut ibuf = OwnIlpBuffer::new();
        write_cas_index_row_ilp(&mut ibuf, "dhan", &idx, &labels).expect("encode");
        let itext = std::str::from_utf8(ibuf.as_bytes()).expect("utf8");
        assert!(
            !itext.contains("index_name="),
            "empty-after-sanitization index_name must be omitted: {itext}"
        );
    }

    #[test]
    fn test_cas_snapshots_create_ddl_and_cas_snapshots_ensure_statements() {
        let create = cas_snapshots_create_ddl();
        assert!(create.contains("CREATE TABLE IF NOT EXISTS cas_snapshots"));
        let stmts = cas_snapshots_ensure_statements();
        assert_eq!(stmts.len(), 1 + CAS_SNAPSHOTS_COLUMNS.len() + 1);
        assert_eq!(stmts[0], create);
        assert!(stmts[0].contains("PARTITION BY DAY WAL"));
        assert!(stmts[0].contains(DEDUP_KEY_CAS_SNAPSHOTS));
        assert!(stmts.last().unwrap().contains("DEDUP ENABLE UPSERT KEYS"));
    }

    #[tokio::test]
    async fn ensure_cas_snapshots_table_returns_false_when_questdb_unreachable() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1, // unreachable
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert!(!ensure_cas_snapshots_table(&cfg).await);
    }
}
