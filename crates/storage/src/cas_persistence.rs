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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};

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
static CAS_COHORT_UNIVERSE_LEN: AtomicU64 = AtomicU64::new(0);
static CAS_COHORT_FNO_COUNT: AtomicU64 = AtomicU64::new(0);
static CAS_COHORT_TRUNCATED_COUNT: AtomicU64 = AtomicU64::new(0);
static CAS_SESSION_DAY_IST: AtomicU32 = AtomicU32::new(0);
static CAS_BREAKER_804_DAY_IST: AtomicU32 = AtomicU32::new(0);
static CAS_LAST_AUDIT_DAY_IST: AtomicU32 = AtomicU32::new(0);
static CAS_LAST_AUDIT_VERDICT_CODE: AtomicU8 = AtomicU8::new(0);
static CAS_STOCK_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_INDEX_ID_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_INDEX_NAME_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_ATO_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_STAGED: AtomicU64 = AtomicU64::new(0);
/// CAS rows staged while a WAL segment is refolded (2026-12-24). Kept apart
/// from the live count, because the saved, spilled and deferred counts below
/// take both kinds.
static CAS_ROWS_REPLAY_STAGED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_ENCODED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_SPILLED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_WAL_DEFERRED: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_NON_FINITE: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_SID_WIDTH: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_NON_POSITIVE_TS: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_DROPPED_INVALID_WIRE: AtomicU64 = AtomicU64::new(0);
static CAS_ROWS_ENCODE_FAILED: AtomicU64 = AtomicU64::new(0);
static CAS_NON_FINITE_AUX_FIELDS: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_RESCUED: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_REPLAYED: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_ON_DISK_FILES: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_ON_DISK_BYTES: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_CORRUPT_FILES: AtomicU64 = AtomicU64::new(0);
static CAS_DLQ_CORRUPT_BYTES: AtomicU64 = AtomicU64::new(0);
static CAS_HELD_SPILL_FILES: AtomicU64 = AtomicU64::new(0);
static CAS_HELD_SPILL_BYTES: AtomicU64 = AtomicU64::new(0);
static CAS_WINDOW_START_PACKETS: AtomicU64 = AtomicU64::new(0);
static CAS_LAST_PACKET_UTC_SECS: AtomicI64 = AtomicI64::new(0);
static CAS_LAST_SECURITY_ID: AtomicU64 = AtomicU64::new(0);
static CAS_LAST_IEP_PAISE: AtomicI64 = AtomicI64::new(0);

/// Capacity of the lock-free O(1) recent CAS snapshot ring buffer (power of two).
pub const CAS_RECENT_RING_LEN: usize = 64;
/// Capacity of the lock-free O(1) recent CAS drop anomaly ring buffer (power of two).
pub const CAS_RECENT_DROPS_RING_LEN: usize = 16;

#[cfg(not(feature = "loom"))]
mod ring_atomic {
    pub(super) use std::hint::spin_loop as spin_loop_hint;
    pub(super) use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering, fence};
}

#[cfg(feature = "loom")]
mod ring_atomic {
    pub(super) use loom::sync::atomic::{
        AtomicI64, AtomicU32, AtomicU64, Ordering, fence, spin_loop_hint,
    };
}

#[cfg(not(feature = "loom"))]
const SEQLOCK_READ_RETRIES: usize = 4;
#[cfg(feature = "loom")]
const SEQLOCK_READ_RETRIES: usize = 2;

#[inline]
const fn ring_slot_index<const N: usize>(ticket: u64) -> Option<usize> {
    if N == 0 {
        None
    } else if N.is_power_of_two() {
        Some((ticket as usize) & (N - 1))
    } else {
        Some((ticket as usize) % N)
    }
}

/// Multi-writer seqlock writer claim: atomically transitions `seq` from an even
/// published version to the next odd in-progress version (`even -> odd`),
/// serializing concurrent writers that map onto the same ring slot and emitting
/// the Boehm ARM64-safe `Release` fence before Relaxed payload stores.
#[inline]
fn seqlock_begin_write(seq: &ring_atomic::AtomicU64) -> u64 {
    let mut cur = seq.load(ring_atomic::Ordering::Acquire);
    loop {
        if (cur & 1) == 1 {
            ring_atomic::spin_loop_hint();
            cur = seq.load(ring_atomic::Ordering::Acquire);
            continue;
        }
        let odd = cur.wrapping_add(1);
        match seq.compare_exchange_weak(
            cur,
            odd,
            ring_atomic::Ordering::AcqRel,
            ring_atomic::Ordering::Acquire,
        ) {
            Ok(_) => {
                // Boehm seqlock write protocol (ARM64-safe): emit Release fence
                // so no subsequent Relaxed payload store hoists above `odd`.
                ring_atomic::fence(ring_atomic::Ordering::Release);
                return odd;
            }
            Err(observed) => {
                cur = observed;
            }
        }
    }
}

/// Publishes the completed payload with `Release` ordering and advances `seq`
/// from odd to the next non-zero even version. Wrapping `u64::MAX -> 0` maps to
/// `2` so the slot never aliases the `0` empty-slot sentinel and never wedges.
#[inline]
fn seqlock_end_write(seq: &ring_atomic::AtomicU64, odd: u64) {
    let next_even = match odd.wrapping_add(1) {
        0 => 2,
        next => next,
    };
    seq.store(next_even, ring_atomic::Ordering::Release);
}

struct CasRecentSlot {
    seq: ring_atomic::AtomicU64,
    entry_seq: ring_atomic::AtomicU64,
    /// `(has_market_orders << 16) | (kind_code << 8) | segment_code`
    meta: ring_atomic::AtomicU32,
    security_id: ring_atomic::AtomicU64,
    price_paise: ring_atomic::AtomicI64,
    reference_price_paise: ring_atomic::AtomicI64,
    buy_qty_at_iep: ring_atomic::AtomicI64,
    sell_qty_at_iep: ring_atomic::AtomicI64,
    imbalance_qty: ring_atomic::AtomicI64,
    ts_utc_secs: ring_atomic::AtomicI64,
    name_w0: ring_atomic::AtomicU64,
    name_w1: ring_atomic::AtomicU64,
    name_w2: ring_atomic::AtomicU64,
    name_w3: ring_atomic::AtomicU64,
}

impl CasRecentSlot {
    #[cfg(not(feature = "loom"))]
    const fn new() -> Self {
        Self {
            seq: ring_atomic::AtomicU64::new(0),
            entry_seq: ring_atomic::AtomicU64::new(0),
            meta: ring_atomic::AtomicU32::new(0),
            security_id: ring_atomic::AtomicU64::new(0),
            price_paise: ring_atomic::AtomicI64::new(0),
            reference_price_paise: ring_atomic::AtomicI64::new(0),
            buy_qty_at_iep: ring_atomic::AtomicI64::new(0),
            sell_qty_at_iep: ring_atomic::AtomicI64::new(0),
            imbalance_qty: ring_atomic::AtomicI64::new(0),
            ts_utc_secs: ring_atomic::AtomicI64::new(0),
            name_w0: ring_atomic::AtomicU64::new(0),
            name_w1: ring_atomic::AtomicU64::new(0),
            name_w2: ring_atomic::AtomicU64::new(0),
            name_w3: ring_atomic::AtomicU64::new(0),
        }
    }

    #[cfg(feature = "loom")]
    fn new() -> Self {
        Self {
            seq: ring_atomic::AtomicU64::new(0),
            entry_seq: ring_atomic::AtomicU64::new(0),
            meta: ring_atomic::AtomicU32::new(0),
            security_id: ring_atomic::AtomicU64::new(0),
            price_paise: ring_atomic::AtomicI64::new(0),
            reference_price_paise: ring_atomic::AtomicI64::new(0),
            buy_qty_at_iep: ring_atomic::AtomicI64::new(0),
            sell_qty_at_iep: ring_atomic::AtomicI64::new(0),
            imbalance_qty: ring_atomic::AtomicI64::new(0),
            ts_utc_secs: ring_atomic::AtomicI64::new(0),
            name_w0: ring_atomic::AtomicU64::new(0),
            name_w1: ring_atomic::AtomicU64::new(0),
            name_w2: ring_atomic::AtomicU64::new(0),
            name_w3: ring_atomic::AtomicU64::new(0),
        }
    }
}

struct CasDropSlot {
    seq: ring_atomic::AtomicU64,
    entry_seq: ring_atomic::AtomicU64,
    /// `(reason_code << 8) | segment_code`
    meta: ring_atomic::AtomicU32,
    security_id: ring_atomic::AtomicU64,
    ts_utc_secs: ring_atomic::AtomicI64,
}

impl CasDropSlot {
    #[cfg(not(feature = "loom"))]
    const fn new() -> Self {
        Self {
            seq: ring_atomic::AtomicU64::new(0),
            entry_seq: ring_atomic::AtomicU64::new(0),
            meta: ring_atomic::AtomicU32::new(0),
            security_id: ring_atomic::AtomicU64::new(0),
            ts_utc_secs: ring_atomic::AtomicI64::new(0),
        }
    }

    #[cfg(feature = "loom")]
    fn new() -> Self {
        Self {
            seq: ring_atomic::AtomicU64::new(0),
            entry_seq: ring_atomic::AtomicU64::new(0),
            meta: ring_atomic::AtomicU32::new(0),
            security_id: ring_atomic::AtomicU64::new(0),
            ts_utc_secs: ring_atomic::AtomicI64::new(0),
        }
    }
}

/// Multi-writer, tear-free, wraparound-safe seqlock ring for recent CAS
/// snapshots (`CAS_RECENT_RING` in production; parameterized by `N` so Loom and
/// stress tests can force deterministic slot collisions with `N = 1`).
pub struct CasRecentSeqlockRing<const N: usize> {
    cursor: ring_atomic::AtomicU64,
    slots: [CasRecentSlot; N],
}

impl<const N: usize> Default for CasRecentSeqlockRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> CasRecentSeqlockRing<N> {
    #[cfg(not(feature = "loom"))]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cursor: ring_atomic::AtomicU64::new(0),
            slots: [const { CasRecentSlot::new() }; N],
        }
    }

    #[cfg(feature = "loom")]
    #[must_use]
    pub fn new() -> Self {
        Self {
            cursor: ring_atomic::AtomicU64::new(0),
            slots: std::array::from_fn(|_| CasRecentSlot::new()),
        }
    }

    /// Writes one snapshot into the next ring slot under per-slot CAS seqlock
    /// mutual exclusion so concurrent writers wrapping onto the same slot can
    /// never interleave payload stores.
    #[inline]
    #[allow(clippy::too_many_arguments)] // APPROVED: fixed POD hot-path ring writer (0 alloc, 0 locks)
    pub fn push_snapshot(
        &self,
        kind_code: u8,
        segment_code: u8,
        security_id: u64,
        price_paise: i64,
        reference_price_paise: i64,
        buy_qty_at_iep: i64,
        sell_qty_at_iep: i64,
        imbalance_qty: i64,
        has_market_orders: bool,
        ts_utc_secs: i64,
        index_name: &[u8; CAS_INDEX_NAME_LEN],
        index_name_len: u8,
    ) {
        let ticket = self.cursor.fetch_add(1, ring_atomic::Ordering::Relaxed);
        let Some(idx) = ring_slot_index::<N>(ticket) else {
            return;
        };
        if let Some(slot) = self.slots.get(idx) {
            let odd = seqlock_begin_write(&slot.seq);
            let meta = (u32::from(has_market_orders) << 16)
                | (u32::from(kind_code) << 8)
                | u32::from(segment_code);
            let words = pack_index_name_words(index_name, index_name_len);
            slot.entry_seq
                .store(ticket.wrapping_add(1), ring_atomic::Ordering::Relaxed);
            slot.meta.store(meta, ring_atomic::Ordering::Relaxed);
            slot.security_id
                .store(security_id, ring_atomic::Ordering::Relaxed);
            slot.price_paise
                .store(price_paise, ring_atomic::Ordering::Relaxed);
            slot.reference_price_paise
                .store(reference_price_paise, ring_atomic::Ordering::Relaxed);
            slot.buy_qty_at_iep
                .store(buy_qty_at_iep, ring_atomic::Ordering::Relaxed);
            slot.sell_qty_at_iep
                .store(sell_qty_at_iep, ring_atomic::Ordering::Relaxed);
            slot.imbalance_qty
                .store(imbalance_qty, ring_atomic::Ordering::Relaxed);
            slot.ts_utc_secs
                .store(ts_utc_secs, ring_atomic::Ordering::Relaxed);
            slot.name_w0.store(words[0], ring_atomic::Ordering::Relaxed);
            slot.name_w1.store(words[1], ring_atomic::Ordering::Relaxed);
            slot.name_w2.store(words[2], ring_atomic::Ordering::Relaxed);
            slot.name_w3.store(words[3], ring_atomic::Ordering::Relaxed);
            seqlock_end_write(&slot.seq, odd);
        }
    }

    /// Reads up to `limit` newest tear-free snapshots from this ring.
    #[must_use]
    pub fn read_snapshots(
        &self,
        filter_security_id: Option<u64>,
        filter_kind: Option<&str>,
        limit: usize,
    ) -> Vec<CasRecentEntry> {
        let cap = limit.min(N);
        if cap == 0 {
            return Vec::new();
        }
        let labels = crate::candle_contract_labels::candle_contract_labels();
        let mut entries = Vec::with_capacity(N);
        for slot in &self.slots {
            for _ in 0..SEQLOCK_READ_RETRIES {
                let s1 = slot.seq.load(ring_atomic::Ordering::Acquire);
                if s1 == 0 {
                    break;
                }
                if (s1 & 1) == 1 {
                    ring_atomic::spin_loop_hint();
                    continue;
                }
                let entry_seq = slot.entry_seq.load(ring_atomic::Ordering::Relaxed);
                let meta = slot.meta.load(ring_atomic::Ordering::Relaxed);
                let security_id = slot.security_id.load(ring_atomic::Ordering::Relaxed);
                let price_paise = slot.price_paise.load(ring_atomic::Ordering::Relaxed);
                let reference_price_paise = slot
                    .reference_price_paise
                    .load(ring_atomic::Ordering::Relaxed);
                let buy_qty_at_iep = slot.buy_qty_at_iep.load(ring_atomic::Ordering::Relaxed);
                let sell_qty_at_iep = slot.sell_qty_at_iep.load(ring_atomic::Ordering::Relaxed);
                let imbalance_qty = slot.imbalance_qty.load(ring_atomic::Ordering::Relaxed);
                let ts_utc_secs = slot.ts_utc_secs.load(ring_atomic::Ordering::Relaxed);
                let words = [
                    slot.name_w0.load(ring_atomic::Ordering::Relaxed),
                    slot.name_w1.load(ring_atomic::Ordering::Relaxed),
                    slot.name_w2.load(ring_atomic::Ordering::Relaxed),
                    slot.name_w3.load(ring_atomic::Ordering::Relaxed),
                ];
                // Boehm seqlock read protocol (ARM64-safe): Acquire fence prevents
                // preceding Relaxed payload loads from sinking past `s2`.
                ring_atomic::fence(ring_atomic::Ordering::Acquire);
                let s2 = slot.seq.load(ring_atomic::Ordering::Relaxed);
                if s1 == s2 {
                    let seg_code = (meta & 0xFF) as u8;
                    let kind_code = ((meta >> 8) & 0xFF) as u8;
                    let has_market_orders = ((meta >> 16) & 1) != 0;
                    let kind = match kind_code {
                        1 => CasRowKind::StockCas.as_str(),
                        2 => CasRowKind::IndexCasId.as_str(),
                        3 => CasRowKind::IndexCasName.as_str(),
                        _ => "unknown",
                    };
                    if filter_security_id.is_some_and(|want| want != security_id) {
                        break;
                    }
                    if filter_kind.is_some_and(|want| want != kind) {
                        break;
                    }
                    let segment = segment_code_to_str(seg_code);
                    let contract = i64::try_from(security_id)
                        .ok()
                        .and_then(|sid| labels.get(&(sid, segment)))
                        .map(|s| s.as_ref().to_owned());
                    entries.push(CasRecentEntry {
                        seq: entry_seq,
                        kind,
                        segment,
                        security_id,
                        contract,
                        price_paise,
                        reference_price_paise,
                        buy_qty_at_iep,
                        sell_qty_at_iep,
                        imbalance_qty,
                        has_market_orders,
                        ts_utc_secs,
                        index_name: unpack_index_name_words(words),
                    });
                    break;
                }
            }
        }
        entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.seq));
        entries.truncate(cap);
        entries
    }

    /// Reads the raw seqlock sequence of `slot_idx` (even when idle, `0` when
    /// untouched). Used to verify wraparound and lock-release invariants.
    #[must_use]
    pub fn slot_seq(&self, slot_idx: usize) -> Option<u64> {
        self.slots
            .get(slot_idx)
            .map(|slot| slot.seq.load(ring_atomic::Ordering::Acquire))
    }

    /// Seeds a slot sequence (clamped to even) and ring cursor before spawning
    /// threads so wraparound tests can exercise the `u64::MAX - 1 -> u64::MAX -> 2`
    /// boundary deterministically.
    pub fn seed_wrap_state(&self, slot_idx: usize, even_seq: u64, cursor: u64) {
        self.cursor.store(cursor, ring_atomic::Ordering::Relaxed);
        if let Some(slot) = self.slots.get(slot_idx) {
            slot.seq
                .store(even_seq & !1, ring_atomic::Ordering::Release);
        }
    }
}

/// Multi-writer, tear-free, wraparound-safe seqlock ring for recent CAS drop
/// anomalies (`CAS_DROPS_RING` in production; parameterized by `N` for Loom and
/// stress tests).
pub struct CasDropSeqlockRing<const N: usize> {
    cursor: ring_atomic::AtomicU64,
    slots: [CasDropSlot; N],
}

impl<const N: usize> Default for CasDropSeqlockRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> CasDropSeqlockRing<N> {
    #[cfg(not(feature = "loom"))]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cursor: ring_atomic::AtomicU64::new(0),
            slots: [const { CasDropSlot::new() }; N],
        }
    }

    #[cfg(feature = "loom")]
    #[must_use]
    pub fn new() -> Self {
        Self {
            cursor: ring_atomic::AtomicU64::new(0),
            slots: std::array::from_fn(|_| CasDropSlot::new()),
        }
    }

    /// Writes one drop record into the next ring slot under per-slot CAS
    /// seqlock mutual exclusion.
    pub fn push_drop(&self, reason_code: u8, segment_code: u8, security_id: u64, ts_utc_secs: i64) {
        let ticket = self.cursor.fetch_add(1, ring_atomic::Ordering::Relaxed);
        let Some(idx) = ring_slot_index::<N>(ticket) else {
            return;
        };
        if let Some(slot) = self.slots.get(idx) {
            let odd = seqlock_begin_write(&slot.seq);
            let meta = (u32::from(reason_code) << 8) | u32::from(segment_code);
            slot.entry_seq
                .store(ticket.wrapping_add(1), ring_atomic::Ordering::Relaxed);
            slot.meta.store(meta, ring_atomic::Ordering::Relaxed);
            slot.security_id
                .store(security_id, ring_atomic::Ordering::Relaxed);
            slot.ts_utc_secs
                .store(ts_utc_secs, ring_atomic::Ordering::Relaxed);
            seqlock_end_write(&slot.seq, odd);
        }
    }

    /// Reads up to `limit` newest tear-free drop anomalies from this ring.
    #[must_use]
    pub fn read_drops(
        &self,
        filter_security_id: Option<u64>,
        limit: usize,
    ) -> Vec<CasRecentDropEntry> {
        let cap = limit.min(N);
        if cap == 0 {
            return Vec::new();
        }
        let mut entries = Vec::with_capacity(N);
        for slot in &self.slots {
            for _ in 0..SEQLOCK_READ_RETRIES {
                let s1 = slot.seq.load(ring_atomic::Ordering::Acquire);
                if s1 == 0 {
                    break;
                }
                if (s1 & 1) == 1 {
                    ring_atomic::spin_loop_hint();
                    continue;
                }
                let entry_seq = slot.entry_seq.load(ring_atomic::Ordering::Relaxed);
                let meta = slot.meta.load(ring_atomic::Ordering::Relaxed);
                let security_id = slot.security_id.load(ring_atomic::Ordering::Relaxed);
                let ts_utc_secs = slot.ts_utc_secs.load(ring_atomic::Ordering::Relaxed);
                ring_atomic::fence(ring_atomic::Ordering::Acquire);
                let s2 = slot.seq.load(ring_atomic::Ordering::Relaxed);
                if s1 == s2 {
                    if filter_security_id.is_some_and(|want| want != security_id) {
                        break;
                    }
                    let seg_code = (meta & 0xFF) as u8;
                    let reason_code = ((meta >> 8) & 0xFF) as u8;
                    let reason = match reason_code {
                        1 => "non_finite",
                        2 => "security_id_width",
                        3 => "non_positive_ts",
                        4 => "invalid_wire",
                        _ => "unknown",
                    };
                    entries.push(CasRecentDropEntry {
                        seq: entry_seq,
                        reason,
                        segment: segment_code_to_str(seg_code),
                        security_id,
                        ts_utc_secs,
                    });
                    break;
                }
            }
        }
        entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.seq));
        entries.truncate(cap);
        entries
    }

    /// Reads the raw seqlock sequence of `slot_idx`.
    #[must_use]
    pub fn slot_seq(&self, slot_idx: usize) -> Option<u64> {
        self.slots
            .get(slot_idx)
            .map(|slot| slot.seq.load(ring_atomic::Ordering::Acquire))
    }

    /// Seeds a slot sequence (clamped to even) and ring cursor before spawning
    /// threads so wraparound tests can exercise `u64::MAX - 1 -> u64::MAX -> 2`.
    pub fn seed_wrap_state(&self, slot_idx: usize, even_seq: u64, cursor: u64) {
        self.cursor.store(cursor, ring_atomic::Ordering::Relaxed);
        if let Some(slot) = self.slots.get(slot_idx) {
            slot.seq
                .store(even_seq & !1, ring_atomic::Ordering::Release);
        }
    }
}

#[cfg(not(feature = "loom"))]
static CAS_RECENT_RING: CasRecentSeqlockRing<CAS_RECENT_RING_LEN> = CasRecentSeqlockRing::new();
#[cfg(not(feature = "loom"))]
static CAS_DROPS_RING: CasDropSeqlockRing<CAS_RECENT_DROPS_RING_LEN> = CasDropSeqlockRing::new();

#[cfg(feature = "loom")]
static CAS_RECENT_RING: OnceLock<CasRecentSeqlockRing<CAS_RECENT_RING_LEN>> = OnceLock::new();
#[cfg(feature = "loom")]
static CAS_DROPS_RING: OnceLock<CasDropSeqlockRing<CAS_RECENT_DROPS_RING_LEN>> = OnceLock::new();

#[inline]
fn cas_recent_ring() -> &'static CasRecentSeqlockRing<CAS_RECENT_RING_LEN> {
    #[cfg(not(feature = "loom"))]
    {
        &CAS_RECENT_RING
    }
    #[cfg(feature = "loom")]
    {
        CAS_RECENT_RING.get_or_init(CasRecentSeqlockRing::new)
    }
}

#[inline]
fn cas_drops_ring() -> &'static CasDropSeqlockRing<CAS_RECENT_DROPS_RING_LEN> {
    #[cfg(not(feature = "loom"))]
    {
        &CAS_DROPS_RING
    }
    #[cfg(feature = "loom")]
    {
        CAS_DROPS_RING.get_or_init(CasDropSeqlockRing::new)
    }
}

/// One recent CAS snapshot decoded from the O(1) lock-free ring (for `GET /api/debug/cas`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CasRecentEntry {
    pub seq: u64,
    pub kind: &'static str,
    pub segment: &'static str,
    pub security_id: u64,
    pub contract: Option<String>,
    pub price_paise: i64,
    pub reference_price_paise: i64,
    pub buy_qty_at_iep: i64,
    pub sell_qty_at_iep: i64,
    pub imbalance_qty: i64,
    pub has_market_orders: bool,
    pub ts_utc_secs: i64,
    pub index_name: String,
}

/// One recent CAS drop anomaly decoded from the O(1) lock-free ring (for `GET /api/debug/cas`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CasRecentDropEntry {
    pub seq: u64,
    pub reason: &'static str,
    pub segment: &'static str,
    pub security_id: u64,
    pub ts_utc_secs: i64,
}

#[inline]
const fn pack_index_name_words(name: &[u8; CAS_INDEX_NAME_LEN], len: u8) -> [u64; 4] {
    let mut raw = [0u8; 32];
    let mut i = 0usize;
    let copy_len = if (len as usize) < CAS_INDEX_NAME_LEN {
        len as usize
    } else {
        CAS_INDEX_NAME_LEN
    };
    while i < copy_len {
        raw[i] = name[i];
        i += 1;
    }
    raw[31] = copy_len as u8;
    [
        u64::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
        ]),
        u64::from_le_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]),
        u64::from_le_bytes([
            raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
        ]),
        u64::from_le_bytes([
            raw[24], raw[25], raw[26], raw[27], raw[28], raw[29], raw[30], raw[31],
        ]),
    ]
}

fn unpack_index_name_words(words: [u64; 4]) -> String {
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&words[0].to_le_bytes());
    raw[8..16].copy_from_slice(&words[1].to_le_bytes());
    raw[16..24].copy_from_slice(&words[2].to_le_bytes());
    raw[24..32].copy_from_slice(&words[3].to_le_bytes());
    let len = usize::from(raw[31]).min(CAS_INDEX_NAME_LEN);
    String::from_utf8_lossy(&raw[..len]).into_owned()
}

#[inline]
#[allow(clippy::too_many_arguments)] // APPROVED: fixed POD hot-path ring writer (0 alloc, 0 locks)
fn push_recent_cas_snapshot(
    kind_code: u8,
    segment_code: u8,
    security_id: u64,
    price_paise: i64,
    reference_price_paise: i64,
    buy_qty_at_iep: i64,
    sell_qty_at_iep: i64,
    imbalance_qty: i64,
    has_market_orders: bool,
    ts_utc_secs: i64,
    index_name: &[u8; CAS_INDEX_NAME_LEN],
    index_name_len: u8,
) {
    cas_recent_ring().push_snapshot(
        kind_code,
        segment_code,
        security_id,
        price_paise,
        reference_price_paise,
        buy_qty_at_iep,
        sell_qty_at_iep,
        imbalance_qty,
        has_market_orders,
        ts_utc_secs,
        index_name,
        index_name_len,
    );
}

#[cold]
fn push_recent_cas_drop(reason_code: u8, segment_code: u8, security_id: u64) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_i64, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    cas_drops_ring().push_drop(reason_code, segment_code, security_id, now_secs);
}

/// Cold-path O(1)-bounded (`<= 64` slots) tear-free snapshot inspector & filter
/// backing `GET /api/debug/cas?security_id=...&kind=...&limit=...`.
#[must_use]
pub fn cas_recent_snapshots(
    filter_security_id: Option<u64>,
    filter_kind: Option<&str>,
    limit: usize,
) -> Vec<CasRecentEntry> {
    cas_recent_ring().read_snapshots(filter_security_id, filter_kind, limit)
}

/// Cold-path O(1)-bounded (`<= 16` slots) tear-free recent drop inspector for `GET /api/debug/cas`.
#[must_use]
pub fn cas_recent_drops(filter_security_id: Option<u64>, limit: usize) -> Vec<CasRecentDropEntry> {
    cas_drops_ring().read_drops(filter_security_id, limit)
}

/// Point-in-time O(1) snapshot of the CAS capture lane, read by `/dashboard`
/// (`speed_health.rs`) and `GET /api/debug/cas` with zero SQL queries and
/// zero locks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CasLiveSnapshot {
    pub enabled: bool,
    pub window_active: bool,
    pub overlay_subscribed: u64,
    pub cohort_universe_len: u64,
    pub cohort_fno_count: u64,
    pub cohort_truncated_count: u64,
    pub session_day_ist: u32,
    pub breaker_804_day_ist: u32,
    pub last_audit_day_ist: u32,
    pub last_audit_verdict: &'static str,
    pub stock_packets: u64,
    pub index_id_packets: u64,
    pub index_name_packets: u64,
    pub ato_market_order_packets: u64,
    pub rows_staged: u64,
    /// Rows staged by a WAL refold after a restart (2026-12-24).
    pub rows_replay_staged: u64,
    pub rows_encoded: u64,
    pub rows_spilled: u64,
    pub rows_wal_deferred: u64,
    pub rows_dropped_non_finite: u64,
    pub rows_dropped_sid_width: u64,
    pub rows_dropped_non_positive_ts: u64,
    pub rows_dropped_invalid_wire: u64,
    pub rows_encode_failed: u64,
    pub non_finite_aux_fields: u64,
    pub dlq_rescued: u64,
    pub dlq_replayed: u64,
    pub dlq_on_disk_files: u64,
    pub dlq_on_disk_bytes: u64,
    pub dlq_corrupt_files: u64,
    pub dlq_corrupt_bytes: u64,
    pub held_spill_files: u64,
    pub held_spill_bytes: u64,
    pub window_start_packets: u64,
    pub last_packet_utc_secs: i64,
    pub last_security_id: u64,
    pub last_iep_paise: i64,
}

fn cas_audit_verdict_to_code(verdict: &str) -> u8 {
    match verdict {
        "" => 0,
        "ok" => 1,
        "aborted" => 2,
        "subscribe_failed" => 3,
        "zero_packets" => 4,
        "all_dropped" => 5,
        "mismatch" => 6,
        "db_missing" => 7,
        "db_unverified" => 8,
        "cohort_empty" => 9,
        "socket_closed" => 10,
        "socket_not_ready" => 11,
        "db_partial" => 13,
        "partial" => 14,
        _ => 12,
    }
}

const fn cas_audit_verdict_from_code(code: u8) -> &'static str {
    match code {
        0 => "",
        1 => "ok",
        2 => "aborted",
        3 => "subscribe_failed",
        4 => "zero_packets",
        5 => "all_dropped",
        6 => "mismatch",
        7 => "db_missing",
        8 => "db_unverified",
        9 => "cohort_empty",
        10 => "socket_closed",
        11 => "socket_not_ready",
        13 => "db_partial",
        14 => "partial",
        _ => "other",
    }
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
    ///
    /// Note: `dlq_replayed` is intentionally excluded because every replayed
    /// Tier-3 DLQ row was already counted in `dlq_rescued` when rescued.
    #[must_use]
    pub const fn total_accounted_rows(self) -> u64 {
        self.rows_encoded
            .saturating_add(self.rows_spilled)
            .saturating_add(self.rows_wal_deferred)
            .saturating_add(self.dlq_rescued)
    }

    /// Rows staged but not yet in any tier. Refolded rows count on both sides
    /// (2026-12-24): they used to count only as accounted, so after a restart
    /// that refolded N rows the next N live losses read as zero.
    #[must_use]
    pub const fn unsaved_rows(self) -> u64 {
        self.rows_staged
            .saturating_add(self.rows_replay_staged)
            .saturating_sub(self.total_accounted_rows())
    }
}

/// Reads the live CAS capture telemetry in O(1) with zero heap allocations.
#[must_use]
pub fn cas_live_snapshot() -> CasLiveSnapshot {
    // Load `window_active` Acquire FIRST so metadata stored Release before it is visible.
    let window_active = CAS_WINDOW_ACTIVE.load(Ordering::Acquire);
    let last_audit_day_ist = CAS_LAST_AUDIT_DAY_IST.load(Ordering::Acquire);
    let last_audit_verdict =
        cas_audit_verdict_from_code(CAS_LAST_AUDIT_VERDICT_CODE.load(Ordering::Acquire));
    CasLiveSnapshot {
        enabled: CAS_FEED_ENABLED.load(Ordering::Acquire),
        window_active,
        overlay_subscribed: CAS_OVERLAY_SUBSCRIBED.load(Ordering::Acquire),
        cohort_universe_len: CAS_COHORT_UNIVERSE_LEN.load(Ordering::Acquire),
        cohort_fno_count: CAS_COHORT_FNO_COUNT.load(Ordering::Acquire),
        cohort_truncated_count: CAS_COHORT_TRUNCATED_COUNT.load(Ordering::Acquire),
        session_day_ist: CAS_SESSION_DAY_IST.load(Ordering::Acquire),
        breaker_804_day_ist: CAS_BREAKER_804_DAY_IST.load(Ordering::Acquire),
        last_audit_day_ist,
        last_audit_verdict,
        stock_packets: CAS_STOCK_PACKETS.load(Ordering::Relaxed),
        index_id_packets: CAS_INDEX_ID_PACKETS.load(Ordering::Relaxed),
        index_name_packets: CAS_INDEX_NAME_PACKETS.load(Ordering::Relaxed),
        ato_market_order_packets: CAS_ATO_PACKETS.load(Ordering::Relaxed),
        rows_staged: CAS_ROWS_STAGED.load(Ordering::Relaxed),
        rows_replay_staged: CAS_ROWS_REPLAY_STAGED.load(Ordering::Relaxed),
        rows_encoded: CAS_ROWS_ENCODED.load(Ordering::Relaxed),
        rows_spilled: CAS_ROWS_SPILLED.load(Ordering::Relaxed),
        rows_wal_deferred: CAS_ROWS_WAL_DEFERRED.load(Ordering::Relaxed),
        rows_dropped_non_finite: CAS_ROWS_DROPPED_NON_FINITE.load(Ordering::Relaxed),
        rows_dropped_sid_width: CAS_ROWS_DROPPED_SID_WIDTH.load(Ordering::Relaxed),
        rows_dropped_non_positive_ts: CAS_ROWS_DROPPED_NON_POSITIVE_TS.load(Ordering::Relaxed),
        rows_dropped_invalid_wire: CAS_ROWS_DROPPED_INVALID_WIRE.load(Ordering::Relaxed),
        rows_encode_failed: CAS_ROWS_ENCODE_FAILED.load(Ordering::Relaxed),
        non_finite_aux_fields: CAS_NON_FINITE_AUX_FIELDS.load(Ordering::Relaxed),
        dlq_rescued: CAS_DLQ_RESCUED.load(Ordering::Relaxed),
        dlq_replayed: CAS_DLQ_REPLAYED.load(Ordering::Relaxed),
        dlq_on_disk_files: CAS_DLQ_ON_DISK_FILES.load(Ordering::Relaxed),
        dlq_on_disk_bytes: CAS_DLQ_ON_DISK_BYTES.load(Ordering::Relaxed),
        dlq_corrupt_files: CAS_DLQ_CORRUPT_FILES.load(Ordering::Relaxed),
        dlq_corrupt_bytes: CAS_DLQ_CORRUPT_BYTES.load(Ordering::Relaxed),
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

/// Publishes the latest dynamic CAS cohort readiness counts. O(1).
pub fn set_cas_cohort_stats(universe_len: u64, fno_count: u64, truncated_count: u64) {
    CAS_COHORT_UNIVERSE_LEN.store(universe_len, Ordering::Release);
    CAS_COHORT_FNO_COUNT.store(fno_count, Ordering::Release);
    CAS_COHORT_TRUNCATED_COUNT.store(truncated_count, Ordering::Release);
}

/// Updates the active CAS overlay window state from the scheduler with an
/// explicit pre-subscribe `window_start_packets` baseline so packets arriving
/// between batch #1 and ack are never swallowed into the baseline.
///
/// Publishes all metadata atomics BEFORE setting `CAS_WINDOW_ACTIVE = true`
/// with Release ordering so concurrent `/dashboard` readers never observe
/// `window_active == true` paired with stale Day-1 metadata. O(1).
pub fn set_cas_window_state_with_base(
    active: bool,
    overlay_subscribed: u64,
    session_day_ist: u32,
    window_start_packets: Option<u64>,
) {
    if active {
        let was_active = CAS_WINDOW_ACTIVE.load(Ordering::Acquire);
        if let Some(base) = window_start_packets {
            CAS_WINDOW_START_PACKETS.store(base, Ordering::Release);
        } else if !was_active {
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
        CAS_WINDOW_ACTIVE.store(true, Ordering::Release);
    } else {
        CAS_WINDOW_ACTIVE.store(false, Ordering::Release);
        CAS_OVERLAY_SUBSCRIBED.store(overlay_subscribed, Ordering::Release);
        if session_day_ist != 0 {
            CAS_SESSION_DAY_IST.store(session_day_ist, Ordering::Release);
        }
    }
}

/// Updates the active CAS overlay window state from the scheduler. O(1).
pub fn set_cas_window_state(active: bool, overlay_subscribed: u64, session_day_ist: u32) {
    set_cas_window_state_with_base(active, overlay_subscribed, session_day_ist, None);
}

/// Mirrors the Socket-0 804 safety breaker day into the live snapshot. O(1).
pub fn record_cas_breaker_804_day(session_day_ist: u32) {
    if session_day_ist != 0 {
        CAS_BREAKER_804_DAY_IST.store(session_day_ist, Ordering::Release);
    }
}

/// Publishes the latest persisted daily `cas_session_audit` verdict into the
/// lock-free snapshot so `/dashboard` and `/api/debug/cas` surface non-`ok`
/// outcomes (`db_missing`, `db_partial`, `partial`, `zero_packets`, `subscribe_failed`, `cohort_empty`,
/// `socket_closed`, `socket_not_ready`) as Amber instead of standby Grey. O(1).
pub fn record_cas_last_audit_verdict(session_day_ist: u32, verdict: &str) {
    if session_day_ist != 0 {
        CAS_LAST_AUDIT_VERDICT_CODE.store(cas_audit_verdict_to_code(verdict), Ordering::Release);
        CAS_LAST_AUDIT_DAY_IST.store(session_day_ist, Ordering::Release);
    }
}

fn increment_cas_appended_metrics(stock: u64, index_id: u64, index_name: u64) {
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
}

/// Records CAS rows that landed in QuestDB directly (Tier-1 ILP ACK). O(1), zero allocation.
pub fn record_cas_rows_landed(stock: u64, index_id: u64, index_name: u64) {
    increment_cas_appended_metrics(stock, index_id, index_name);
    let total = stock.saturating_add(index_id).saturating_add(index_name);
    if total > 0 {
        CAS_ROWS_ENCODED.fetch_add(total, Ordering::Relaxed);
    }
}

/// Records Tier-3 CAS DLQ rows replayed into QuestDB.
///
/// Increments `CAS_DLQ_REPLAYED` (NOT `CAS_ROWS_ENCODED`) so
/// `CasLiveSnapshot::total_accounted_rows()` never double-counts rescued rows
/// that were already accounted in `dlq_rescued`. O(1).
pub fn record_cas_dlq_rows_replayed(stock: u64, index_id: u64, index_name: u64) {
    increment_cas_appended_metrics(stock, index_id, index_name);
    let total = stock.saturating_add(index_id).saturating_add(index_name);
    if total > 0 {
        CAS_DLQ_REPLAYED.fetch_add(total, Ordering::Relaxed);
    }
}

/// Records one CAS row refused by the ILP encoder and returns the new process-wide count. O(1).
#[must_use]
pub fn note_cas_encode_failure() -> u64 {
    CAS_ROWS_ENCODE_FAILED
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1)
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

/// Publishes the latest cold-scan quarantined Tier-3 CAS DLQ `.corrupt` / rejected counts. O(1).
pub fn set_cas_dlq_corrupt_stats(files: u64, bytes: u64) {
    CAS_DLQ_CORRUPT_FILES.store(files, Ordering::Relaxed);
    CAS_DLQ_CORRUPT_BYTES.store(bytes, Ordering::Relaxed);
}

/// Publishes the latest cold-scan on-disk `held-cas_snapshots-*.ilp` file/byte counts. O(1).
pub fn set_cas_held_spill_stats(files: u64, bytes: u64) {
    CAS_HELD_SPILL_FILES.store(files, Ordering::Relaxed);
    CAS_HELD_SPILL_BYTES.store(bytes, Ordering::Relaxed);
}

/// O(1) incremental bump when `TickWriterSink::set_aside_rows` appends bytes to
/// `held-cas_snapshots-*.ilp`, avoiding a 6-directory walk on the writer thread.
/// Reconciled to exact disk counts by the periodic spill replay loop.
pub fn note_cas_held_spill_added(bytes: u64) {
    if bytes > 0 {
        CAS_HELD_SPILL_BYTES.fetch_add(bytes, Ordering::Relaxed);
        let _ = CAS_HELD_SPILL_FILES.fetch_max(1, Ordering::Relaxed);
    }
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
fn record_cas_row_dropped(
    reason_kind: CasDropReason,
    security_id: u64,
    exchange_segment_code: u8,
    segment: &'static str,
) {
    let (reason, reason_code, count) = match reason_kind {
        CasDropReason::NonFinite => {
            C_DROP_NON_FINITE
                .get_or_init(
                    || metrics::counter!(CAS_ROWS_DROPPED_METRIC, "reason" => "non_finite"),
                )
                .increment(1);
            let dropped = CAS_ROWS_DROPPED_NON_FINITE
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            ("non_finite", 1_u8, dropped)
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
            ("security_id_width", 2_u8, dropped)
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
            ("non_positive_ts", 3_u8, dropped)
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
            ("invalid_wire", 4_u8, dropped)
        }
    };
    push_recent_cas_drop(reason_code, exchange_segment_code, security_id);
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
    /// Builds a [`CasStockRow`] from decoded live wire fields and records O(1)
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
        Self::from_wire_inner(
            security_id,
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            iep,
            buy_qty_at_iep,
            sell_qty_at_iep,
            imbalance_qty,
            reference_price,
            has_market_orders,
            depth,
            false,
        )
    }

    /// Replay-only variant for TVW4 WAL refold: validates and builds the row
    /// identically to [`Self::from_wire`] without incrementing live CAS packet
    /// counters or overwriting `CAS_LAST_PACKET_UTC_SECS` / `CAS_RECENT_RING`.
    #[must_use]
    // APPROVED: fixed wire field constructor for 128B Code 9 CAS stock packet
    #[allow(clippy::too_many_arguments)]
    pub fn from_wire_replay(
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
        Self::from_wire_inner(
            security_id,
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            iep,
            buy_qty_at_iep,
            sell_qty_at_iep,
            imbalance_qty,
            reference_price,
            has_market_orders,
            depth,
            true,
        )
    }

    // APPROVED: internal shared wire constructor for 128B Code 9 CAS stock packet
    #[allow(clippy::too_many_arguments)]
    fn from_wire_inner(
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
        is_replay: bool,
    ) -> Option<Self> {
        if !is_replay {
            C_PKT_STOCK
                .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "stock_cas"))
                .increment(1);
            CAS_STOCK_PACKETS.fetch_add(1, Ordering::Relaxed);
            if has_market_orders {
                CAS_ATO_PACKETS.fetch_add(1, Ordering::Relaxed);
            }
        }
        let segment = segment_code_to_str(exchange_segment_code);
        let Ok(id) = i64::try_from(security_id) else {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::SecurityIdWidth,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        };
        if !is_valid_cas_segment_code(exchange_segment_code) || id == 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::InvalidWire,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        if !iep.is_finite() {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonFinite,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        if iep < 0.0 && !is_ato_sentinel_price(iep) {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::InvalidWire,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let valid_receipt_utc =
            crate::ws_frame_spill::plausible_receipt_nanos(received_at_utc_nanos);
        if received_at_utc_nanos != 0 && valid_receipt_utc == 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let received_at_ist_nanos = (valid_receipt_utc != 0)
            .then(|| valid_receipt_utc.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        if !is_replay {
            let mut non_finite_aux = u64::from(!reference_price.is_finite());
            for level in &depth {
                non_finite_aux += u64::from(!level.bid_price.is_finite());
                non_finite_aux += u64::from(!level.ask_price.is_finite());
            }
            if non_finite_aux > 0 {
                record_non_finite_aux_fields(non_finite_aux);
            }
            let ts_utc_secs = if received_at_utc_nanos > 0 {
                let s = received_at_utc_nanos / 1_000_000_000;
                CAS_LAST_PACKET_UTC_SECS.fetch_max(s, Ordering::Relaxed);
                s
            } else {
                0
            };
            CAS_LAST_SECURITY_ID.store(security_id, Ordering::Relaxed);
            let mut paise = 0_i64;
            if let Some(iep_f64) = cas_f32_price(iep) {
                // APPROVED: finite rounded rupee*100 paise value fits safely in i64
                #[allow(clippy::cast_possible_truncation)]
                let p = (iep_f64 * 100.0).round() as i64;
                paise = p;
                CAS_LAST_IEP_PAISE.store(p, Ordering::Relaxed);
            }
            let ref_paise = cas_f32_price(reference_price).map_or(0_i64, |r| {
                // APPROVED: finite rounded rupee*100 paise value fits safely in i64
                #[allow(clippy::cast_possible_truncation)]
                let p = (r * 100.0).round() as i64;
                p
            });
            push_recent_cas_snapshot(
                1,
                exchange_segment_code,
                security_id,
                paise,
                ref_paise,
                buy_qty_at_iep.max(0),
                sell_qty_at_iep.max(0),
                imbalance_qty,
                has_market_orders,
                ts_utc_secs,
                &[0u8; CAS_INDEX_NAME_LEN],
                0,
            );
            CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        } else {
            CAS_ROWS_REPLAY_STAGED.fetch_add(1, Ordering::Relaxed);
        }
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
    /// Builds a Code 10 (`ById`) row from decoded live wire fields.
    #[must_use]
    pub fn from_by_id(
        security_id: u64,
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        indicative_value: f32,
    ) -> Option<Self> {
        Self::from_by_id_inner(
            security_id,
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            indicative_value,
            false,
        )
    }

    /// Replay-only Code 10 (`ById`) constructor for TVW4 WAL refold.
    #[must_use]
    pub fn from_by_id_replay(
        security_id: u64,
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        indicative_value: f32,
    ) -> Option<Self> {
        Self::from_by_id_inner(
            security_id,
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            indicative_value,
            true,
        )
    }

    fn from_by_id_inner(
        security_id: u64,
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        indicative_value: f32,
        is_replay: bool,
    ) -> Option<Self> {
        if !is_replay {
            C_PKT_INDEX_ID
                .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_id"))
                .increment(1);
            CAS_INDEX_ID_PACKETS.fetch_add(1, Ordering::Relaxed);
        }
        let segment = segment_code_to_str(exchange_segment_code);
        let Ok(id) = i64::try_from(security_id) else {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::SecurityIdWidth,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        };
        if !is_valid_cas_segment_code(exchange_segment_code) || id == 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::InvalidWire,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let Some(indicative_close) = cas_f32_price(indicative_value) else {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonFinite,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        };
        let valid_receipt_utc =
            crate::ws_frame_spill::plausible_receipt_nanos(received_at_utc_nanos);
        if received_at_utc_nanos != 0 && valid_receipt_utc == 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let received_at_ist_nanos = (valid_receipt_utc != 0)
            .then(|| valid_receipt_utc.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    security_id,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        if !is_replay {
            let ts_utc_secs = if received_at_utc_nanos > 0 {
                let s = received_at_utc_nanos / 1_000_000_000;
                CAS_LAST_PACKET_UTC_SECS.fetch_max(s, Ordering::Relaxed);
                s
            } else {
                0
            };
            #[allow(clippy::cast_possible_truncation)] // APPROVED: finite rupee*100 paise
            let paise = (indicative_close * 100.0).round() as i64; // APPROVED: RAM snapshot only
            push_recent_cas_snapshot(
                2,
                exchange_segment_code,
                security_id,
                paise,
                0,
                0,
                0,
                0,
                false,
                ts_utc_secs,
                &[0u8; CAS_INDEX_NAME_LEN],
                0,
            );
            CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        } else {
            CAS_ROWS_REPLAY_STAGED.fetch_add(1, Ordering::Relaxed);
        }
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

    /// Builds a Code 11 (`ByName`, swapped header) row from decoded live wire fields.
    #[must_use]
    pub fn from_by_name(
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        index_name: [u8; CAS_INDEX_NAME_LEN],
        index_name_len: u8,
        indicative_close_raw: f64,
    ) -> Option<Self> {
        Self::from_by_name_inner(
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            index_name,
            index_name_len,
            indicative_close_raw,
            false,
        )
    }

    /// Replay-only Code 11 (`ByName`) constructor for TVW4 WAL refold.
    #[must_use]
    pub fn from_by_name_replay(
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        index_name: [u8; CAS_INDEX_NAME_LEN],
        index_name_len: u8,
        indicative_close_raw: f64,
    ) -> Option<Self> {
        Self::from_by_name_inner(
            exchange_segment_code,
            received_at_utc_nanos,
            capture_seq,
            index_name,
            index_name_len,
            indicative_close_raw,
            true,
        )
    }

    fn from_by_name_inner(
        exchange_segment_code: u8,
        received_at_utc_nanos: i64,
        capture_seq: i64,
        index_name: [u8; CAS_INDEX_NAME_LEN],
        index_name_len: u8,
        indicative_close_raw: f64,
        is_replay: bool,
    ) -> Option<Self> {
        if !is_replay {
            C_PKT_INDEX_NAME
                .get_or_init(|| metrics::counter!(CAS_PACKETS_METRIC, "kind" => "index_cas_name"))
                .increment(1);
            CAS_INDEX_NAME_PACKETS.fetch_add(1, Ordering::Relaxed);
        }
        let segment = segment_code_to_str(exchange_segment_code);
        if !is_valid_cas_segment_code(exchange_segment_code) {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::InvalidWire,
                    0,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let Some(indicative_close) = cas_f64_price(indicative_close_raw) else {
            if !is_replay {
                record_cas_row_dropped(CasDropReason::NonFinite, 0, exchange_segment_code, segment);
            }
            return None;
        };
        let valid_receipt_utc =
            crate::ws_frame_spill::plausible_receipt_nanos(received_at_utc_nanos);
        if received_at_utc_nanos != 0 && valid_receipt_utc == 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    0,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        let received_at_ist_nanos = (valid_receipt_utc != 0)
            .then(|| valid_receipt_utc.saturating_add(IST_UTC_OFFSET_NANOS));
        let ts_ist_nanos = received_at_ist_nanos
            .unwrap_or_else(|| capture_seq.saturating_add(IST_UTC_OFFSET_NANOS));
        if ts_ist_nanos <= 0 {
            if !is_replay {
                record_cas_row_dropped(
                    CasDropReason::NonPositiveTs,
                    0,
                    exchange_segment_code,
                    segment,
                );
            }
            return None;
        }
        if !is_replay {
            let ts_utc_secs = if received_at_utc_nanos > 0 {
                let s = received_at_utc_nanos / 1_000_000_000;
                CAS_LAST_PACKET_UTC_SECS.fetch_max(s, Ordering::Relaxed);
                s
            } else {
                0
            };
            #[allow(clippy::cast_possible_truncation)] // APPROVED: finite rupee*100 paise
            let paise = (indicative_close * 100.0).round() as i64; // APPROVED: RAM snapshot only
            push_recent_cas_snapshot(
                3,
                exchange_segment_code,
                0,
                paise,
                0,
                0,
                0,
                0,
                false,
                ts_utc_secs,
                &index_name,
                index_name_len,
            );
            CAS_ROWS_STAGED.fetch_add(1, Ordering::Relaxed);
        } else {
            CAS_ROWS_REPLAY_STAGED.fetch_add(1, Ordering::Relaxed);
        }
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
        .no_proxy()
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
            Ok(resp) => {
                let status = resp.status();
                match resp.text().await {
                    Ok(body) => {
                        let error_envelope = status.is_success()
                            && crate::depth_persistence::questdb_http_200_error_envelope(&body)
                                .is_some();
                        if !status.is_success() || error_envelope {
                            let snippet = body.get(..body.floor_char_boundary(200)).unwrap_or("");
                            error!(
                                code = ErrorCode::CasCapture01Anomaly.code_str(),
                                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                stage = "cas_ensure_ddl",
                                %status,
                                error_envelope,
                                ddl = ddl.as_str(),
                                body = %snippet,
                                "CAS-CAPTURE-01: cas_snapshots DDL returned non-2xx or error envelope"
                            );
                            every_statement_accepted = false;
                            key_statements_accepted &=
                                !crate::ilp_table_gate::ddl_is_key_bearing(ddl);
                            key_refused_by_server |= crate::ilp_table_gate::ddl_is_key_bearing(ddl);
                        }
                    }
                    Err(err) => {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_ensure_ddl",
                            %status,
                            ?err,
                            ddl = ddl.as_str(),
                            "CAS-CAPTURE-01: cas_snapshots DDL response body unreadable; failing closed"
                        );
                        every_statement_accepted = false;
                        key_statements_accepted = false;
                        break;
                    }
                }
            }
            Err(err) => {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_ensure_ddl",
                    ?err,
                    ddl = ddl.as_str(),
                    "CAS-CAPTURE-01: cas_snapshots DDL request failed; short-circuiting remaining statements"
                );
                every_statement_accepted = false;
                key_statements_accepted = false;
                break;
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
                1_795_447_800_000_000_000,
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
        // Wave-26: out-of-band non-zero receipts (both negative in (-19_800s, 0) and
        // far-future year-2262) must be rejected before creating 1970/2262 partitions.
        for bad_receipt in [-1_000_i64, 1_000_i64, 3_000_000_000_000_000_000_i64] {
            assert!(
                CasStockRow::from_wire(
                    1333,
                    1,
                    bad_receipt,
                    1,
                    817.80,
                    1,
                    1,
                    0,
                    817.60,
                    false,
                    [MarketDepthLevel::default(); 5]
                )
                .is_none(),
                "stock must reject out-of-band receipt {bad_receipt}"
            );
            assert!(
                CasIndexRow::from_by_id(13, 0, bad_receipt, 1, 25_000.0).is_none(),
                "index by_id must reject out-of-band receipt {bad_receipt}"
            );
            assert!(
                CasIndexRow::from_by_name(0, bad_receipt, 1, [0; 21], 0, 25_000.0).is_none(),
                "index by_name must reject out-of-band receipt {bad_receipt}"
            );
        }
    }

    static CAS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_prewarm_cas_counters_cas_live_snapshot_set_cas_snapshot_enabled_set_cas_window_state_record_cas_breaker_804_day_record_cas_rows_landed_note_cas_rows_spilled_note_cas_rows_wal_deferred_note_cas_dlq_rescued_set_cas_dlq_disk_stats_set_cas_held_spill_stats_note_cas_held_spill_added_and_record_cas_last_audit_verdict()
     {
        let _guard = CAS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        note_cas_held_spill_added(512);
        for verdict in [
            "",
            "ok",
            "aborted",
            "subscribe_failed",
            "zero_packets",
            "all_dropped",
            "mismatch",
            "db_missing",
            "db_unverified",
            "cohort_empty",
            "socket_closed",
            "socket_not_ready",
            "db_partial",
            "partial",
            "custom_unknown",
        ] {
            record_cas_last_audit_verdict(20_261_208, verdict);
            let s = cas_live_snapshot();
            assert_eq!(s.last_audit_day_ist, 20_261_208);
            let expected = if verdict == "custom_unknown" {
                "other"
            } else {
                verdict
            };
            assert_eq!(s.last_audit_verdict, expected);
        }
        record_cas_last_audit_verdict(20_261_208, "ok");
        let after = cas_live_snapshot();
        assert!(after.enabled);
        assert!(after.window_active);
        assert_eq!(after.overlay_subscribed, 215);
        assert_eq!(after.session_day_ist, 20_261_208);
        assert_eq!(after.breaker_804_day_ist, 20_261_208);
        assert_eq!(after.last_audit_day_ist, 20_261_208);
        assert_eq!(after.last_audit_verdict, "ok");
        assert!(after.rows_encoded >= before.rows_encoded + 6);
        assert!(after.rows_spilled >= before.rows_spilled + 4);
        assert!(after.rows_wal_deferred >= before.rows_wal_deferred + 5);
        assert!(after.dlq_rescued >= before.dlq_rescued + 2);
        assert!(after.total_accounted_rows() >= before.total_accounted_rows() + 17);
        assert_eq!(after.dlq_on_disk_files, 3);
        assert_eq!(after.dlq_on_disk_bytes, 4096);
        assert_eq!(after.held_spill_files, 2);
        assert_eq!(after.held_spill_bytes, 2560);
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
        let _guard = CAS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

    #[test]
    fn test_set_cas_cohort_stats_set_cas_dlq_corrupt_stats_record_cas_dlq_rows_replayed_and_note_cas_encode_failure()
     {
        let _guard = CAS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_cas_cohort_stats(869, 224, 469);
        set_cas_dlq_corrupt_stats(3, 1_536);
        let before = cas_live_snapshot();
        assert_eq!(before.cohort_universe_len, 869);
        assert_eq!(before.cohort_fno_count, 224);
        assert_eq!(before.cohort_truncated_count, 469);
        assert_eq!(before.dlq_corrupt_files, 3);
        assert_eq!(before.dlq_corrupt_bytes, 1_536);

        record_cas_dlq_rows_replayed(5, 1, 1);
        let f1 = note_cas_encode_failure();
        let f2 = note_cas_encode_failure();
        assert!(f2 > f1);
        let after = cas_live_snapshot();
        assert!(after.dlq_replayed >= before.dlq_replayed + 7);
        assert_eq!(
            after.rows_encoded, before.rows_encoded,
            "record_cas_dlq_rows_replayed must not inflate rows_encoded"
        );
        assert!(after.rows_encode_failed >= before.rows_encode_failed + 2);
        let synthetic = CasLiveSnapshot {
            rows_encoded: 10,
            rows_spilled: 2,
            rows_wal_deferred: 1,
            dlq_rescued: 4,
            dlq_replayed: 4,
            ..CasLiveSnapshot::default()
        };
        assert_eq!(
            synthetic.total_accounted_rows(),
            17,
            "dlq_replayed is a subset of dlq_rescued and must not double-count"
        );
    }

    #[test]
    fn test_set_cas_window_state_with_base_cas_recent_snapshots_cas_recent_drops_and_replay_constructors()
     {
        let _guard = CAS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Window state with explicit base publishes metadata cleanly.
        set_cas_window_state_with_base(true, 400, 20_261_210, Some(123));
        let win = cas_live_snapshot();
        assert!(win.window_active);
        assert_eq!(win.overlay_subscribed, 400);
        assert_eq!(win.session_day_ist, 20_261_210);
        assert_eq!(win.window_start_packets, 123);
        set_cas_window_state_with_base(false, 0, 20_261_210, None);

        // Live constructors populate O(1) recent snapshot & drop rings.
        let live_ts_ns = 1_796_897_400_000_000_000_i64;
        let _ = CasStockRow::from_wire(
            2885,
            1,
            live_ts_ns,
            11,
            2_945.50,
            500,
            300,
            200,
            2_940.0,
            true,
            [MarketDepthLevel::default(); 5],
        )
        .expect("live stock");
        let _ = CasIndexRow::from_by_id(13, 0, live_ts_ns + 1_000_000_000, 12, 24_500.25)
            .expect("live index id");
        let mut idx_name = [0u8; CAS_INDEX_NAME_LEN];
        idx_name[..8].copy_from_slice(b"NIFTY 50");
        let _ = CasIndexRow::from_by_name(0, live_ts_ns + 2_000_000_000, 13, idx_name, 8, 24_501.0)
            .expect("live index name");
        assert!(
            CasStockRow::from_wire(
                2885,
                1,
                live_ts_ns,
                14,
                f32::NAN,
                0,
                0,
                0,
                0.0,
                false,
                [MarketDepthLevel::default(); 5],
            )
            .is_none()
        );

        let snaps = cas_recent_snapshots(None, None, 16);
        assert!(
            snaps.iter().any(|s| s.security_id == 2885
                && s.kind == "stock_cas"
                && s.reference_price_paise == 294_000
                && s.buy_qty_at_iep == 500
                && s.sell_qty_at_iep == 300),
            "recent snapshots ring must contain live stock row with reference_price & IEP qtys"
        );
        let filtered = cas_recent_snapshots(Some(2885), Some("stock_cas"), 8);
        assert!(!filtered.is_empty());
        assert!(
            filtered
                .iter()
                .all(|s| s.security_id == 2885 && s.kind == "stock_cas")
        );
        let drops = cas_recent_drops(None, 8);
        assert!(
            drops
                .iter()
                .any(|d| d.security_id == 2885 && d.reason == "non_finite"),
            "recent drops ring must contain live non_finite drop"
        );
        let drops_filtered = cas_recent_drops(Some(2885), 8);
        assert!(!drops_filtered.is_empty());
        assert!(drops_filtered.iter().all(|d| d.security_id == 2885));
    }

    /// Regression (2026-12-24): refolded rows count as saved, so they must
    /// count as staged too, or they hide as many later live losses.
    #[test]
    fn test_regression_unsaved_rows_is_not_hidden_by_refolded_rows() {
        let refolded = CasLiveSnapshot {
            rows_replay_staged: 20_000,
            rows_encoded: 20_000,
            ..CasLiveSnapshot::default()
        };
        assert_eq!(refolded.unsaved_rows(), 0);
        let live_loss = CasLiveSnapshot {
            rows_staged: 100,
            rows_encoded: 20_060,
            ..refolded
        };
        assert_eq!(live_loss.unsaved_rows(), 40, "the 40 lost live rows show");
        let ahead = CasLiveSnapshot {
            rows_encoded: 5,
            ..CasLiveSnapshot::default()
        };
        assert_eq!(ahead.unsaved_rows(), 0, "never wraps");
    }

    #[test]
    fn test_from_wire_replay_from_by_id_replay_and_from_by_name_replay_isolate_live_counters() {
        let _guard = CAS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut idx_name = [0u8; CAS_INDEX_NAME_LEN];
        idx_name[..8].copy_from_slice(b"NIFTY 50");
        let before_replay = cas_live_snapshot();
        let old_ts_ns = 1_700_000_000_000_000_000_i64;
        assert!(
            CasStockRow::from_wire_replay(
                1333,
                1,
                old_ts_ns,
                21,
                1_650.0,
                10,
                10,
                0,
                1_648.0,
                false,
                [MarketDepthLevel::default(); 5],
            )
            .is_some()
        );
        assert!(CasIndexRow::from_by_id_replay(13, 0, old_ts_ns, 22, 24_000.0).is_some());
        assert!(
            CasIndexRow::from_by_name_replay(0, old_ts_ns, 23, idx_name, 8, 24_000.0).is_some()
        );
        let after_replay = cas_live_snapshot();
        assert_eq!(after_replay.stock_packets, before_replay.stock_packets);
        assert_eq!(
            after_replay.index_id_packets,
            before_replay.index_id_packets
        );
        assert_eq!(
            after_replay.index_name_packets,
            before_replay.index_name_packets
        );
        assert_eq!(after_replay.rows_staged, before_replay.rows_staged);
        assert_eq!(
            after_replay.rows_replay_staged,
            before_replay.rows_replay_staged + 3,
            "refolded rows are counted on their own"
        );
        assert_eq!(
            after_replay.last_packet_utc_secs, before_replay.last_packet_utc_secs,
            "WAL refold must never regress CAS_LAST_PACKET_UTC_SECS"
        );
    }

    #[cfg(not(feature = "loom"))]
    #[test]
    fn test_slot_seq_boundary_out_of_range_and_zero() {
        const N: usize = 4;

        // Zero-capacity rings: every index (including 0 and usize::MAX) returns None.
        let empty_recent: CasRecentSeqlockRing<0> = CasRecentSeqlockRing::new();
        assert_eq!(empty_recent.slot_seq(0), None);
        assert_eq!(empty_recent.slot_seq(usize::MAX), None);
        let empty_drops: CasDropSeqlockRing<0> = CasDropSeqlockRing::new();
        assert_eq!(empty_drops.slot_seq(0), None);
        assert_eq!(empty_drops.slot_seq(usize::MAX), None);

        // Fixed-capacity CasRecentSeqlockRing: 0, N - 1 valid; N and usize::MAX None.
        let recent: CasRecentSeqlockRing<N> = CasRecentSeqlockRing::new();
        assert_eq!(recent.slot_seq(0), Some(0));
        assert_eq!(recent.slot_seq(N - 1), Some(0));
        assert_eq!(recent.slot_seq(N), None);
        assert_eq!(recent.slot_seq(usize::MAX), None);
        let name = [0u8; CAS_INDEX_NAME_LEN];
        recent.push_snapshot(
            1,
            1,
            2885,
            10_000,
            9_900,
            100,
            50,
            50,
            false,
            1_796_897_400,
            &name,
            0,
        );
        assert_eq!(recent.slot_seq(0), Some(2));
        assert_eq!(recent.slot_seq(N - 1), Some(0));
        assert_eq!(recent.slot_seq(N), None);
        assert_eq!(recent.slot_seq(usize::MAX), None);

        // Fixed-capacity CasDropSeqlockRing: 0, N - 1 valid; N and usize::MAX None.
        let drops: CasDropSeqlockRing<N> = CasDropSeqlockRing::new();
        assert_eq!(drops.slot_seq(0), Some(0));
        assert_eq!(drops.slot_seq(N - 1), Some(0));
        assert_eq!(drops.slot_seq(N), None);
        assert_eq!(drops.slot_seq(usize::MAX), None);
        drops.push_drop(1, 1, 2885, 1_796_897_400);
        assert_eq!(drops.slot_seq(0), Some(2));
        assert_eq!(drops.slot_seq(N - 1), Some(0));
        assert_eq!(drops.slot_seq(N), None);
        assert_eq!(drops.slot_seq(usize::MAX), None);
    }

    #[cfg(not(feature = "loom"))]
    #[test]
    fn test_seed_wrap_state_boundary_max_and_wrap() {
        const N: usize = 4;
        let name = [0u8; CAS_INDEX_NAME_LEN];

        // CasRecentSeqlockRing: out-of-range slot_idx, even_seq = 0 / u64::MAX - 1 / odd clamp,
        // and cursor = u64::MAX wrapping to 0 without aliasing empty-slot sentinel 0.
        let recent: CasRecentSeqlockRing<N> = CasRecentSeqlockRing::new();
        recent.seed_wrap_state(N, 10, 0);
        recent.seed_wrap_state(usize::MAX, u64::MAX - 1, u64::MAX);
        assert_eq!(recent.slot_seq(0), Some(0));
        assert_eq!(recent.slot_seq(N - 1), Some(0));

        recent.seed_wrap_state(0, 0, 0);
        assert_eq!(recent.slot_seq(0), Some(0));
        // Odd input (`u64::MAX`) clamps to `u64::MAX - 1`; cursor `u64::MAX` maps to slot `N - 1`.
        recent.seed_wrap_state(N - 1, u64::MAX, u64::MAX);
        assert_eq!(recent.slot_seq(N - 1), Some(u64::MAX - 1));
        recent.push_snapshot(
            1,
            1,
            100,
            1_000,
            990,
            10,
            5,
            5,
            true,
            1_796_897_400,
            &name,
            0,
        );
        assert_eq!(
            recent.slot_seq(N - 1),
            Some(2),
            "u64::MAX - 1 -> u64::MAX -> 2 must skip empty-slot sentinel 0"
        );
        // Cursor wrapped from u64::MAX -> 0, so next write lands in slot 0.
        recent.push_snapshot(
            1,
            1,
            200,
            2_000,
            1_990,
            20,
            10,
            10,
            false,
            1_796_897_401,
            &name,
            0,
        );
        assert_eq!(recent.slot_seq(0), Some(2));
        let snaps = recent.read_snapshots(None, None, N);
        assert_eq!(snaps.len(), 2);

        recent.seed_wrap_state(0, u64::MAX - 1, 0);
        assert_eq!(recent.slot_seq(0), Some(u64::MAX - 1));
        recent.push_snapshot(
            1,
            1,
            300,
            3_000,
            2_990,
            30,
            15,
            15,
            false,
            1_796_897_402,
            &name,
            0,
        );
        assert_eq!(recent.slot_seq(0), Some(2));

        // CasDropSeqlockRing: identical boundary coverage on slot_idx, even_seq, and cursor wrap.
        let drops: CasDropSeqlockRing<N> = CasDropSeqlockRing::new();
        drops.seed_wrap_state(N, 10, 0);
        drops.seed_wrap_state(usize::MAX, u64::MAX - 1, u64::MAX);
        assert_eq!(drops.slot_seq(0), Some(0));
        assert_eq!(drops.slot_seq(N - 1), Some(0));

        drops.seed_wrap_state(0, 0, 0);
        assert_eq!(drops.slot_seq(0), Some(0));
        drops.seed_wrap_state(N - 1, u64::MAX, u64::MAX);
        assert_eq!(drops.slot_seq(N - 1), Some(u64::MAX - 1));
        drops.push_drop(1, 1, 100, 1_796_897_400);
        assert_eq!(
            drops.slot_seq(N - 1),
            Some(2),
            "drop ring u64::MAX - 1 -> u64::MAX -> 2 must skip empty-slot sentinel 0"
        );
        drops.push_drop(2, 1, 200, 1_796_897_401);
        assert_eq!(drops.slot_seq(0), Some(2));
        let got_drops = drops.read_drops(None, N);
        assert_eq!(got_drops.len(), 2);

        drops.seed_wrap_state(0, u64::MAX - 1, 0);
        assert_eq!(drops.slot_seq(0), Some(u64::MAX - 1));
        drops.push_drop(3, 1, 300, 1_796_897_402);
        assert_eq!(drops.slot_seq(0), Some(2));
    }
}
