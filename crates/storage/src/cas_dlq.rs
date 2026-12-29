//! Tier-3 CAS Dead-Letter Queue (`data/dlq/cas/cas_v1-YYYY-MM-DD.ndjson`).
//!
//! Stores rescued CAS snapshot records as atomic `O_APPEND` full-fidelity NDJSON
//! lines in a dedicated `cas/` subdirectory under `data/dlq/` so
//! `seal_dlq::dlq_bytes_at` (which scans flat `data/dlq/*.ndjson`) never
//! double-counts or inflates `tv_seal_dlq_bytes`.
//!
//! ## Wave-21 + Wave-22 Durability & Chaos Guarantees
//! - **Zero-TOCTOU append-vs-unlink safety:** process-local `CAS_DLQ_IO_LOCK`
//!   serializes appends against atomic rotation into `data/dlq/cas/replaying/`,
//!   so concurrent Tier-3 rescues create a fresh daily file and can never be
//!   deleted or written to an unlinked inode during async HTTP replay.
//! - **Zero-wedge byte streaming:** streams via `BufRead::read_until(b'\n')`
//!   with a 64 KiB single-line ceiling (`MAX_CAS_DLQ_LINE_BYTES`); non-UTF-8
//!   corruption or truncated JSON lines are isolated and quarantined to
//!   non-overwriting `quarantine/<name>.corrupt.<nanos>` without ever stalling
//!   remaining valid rows or newer date files.
//! - **HTTP 4xx bisection vs 5xx retry:** distinguishes permanent payload
//!   refusals (`400`/`413`/`422`) from transient outages (`5xx`/transport) via
//!   `tick_spill_replay::is_permanent_refusal` + `isolate_refused_lines`,
//!   quarantining only rejected lines while resuming partial files via an O(1)
//!   per-file byte offset map (zero chunk #1 re-POST or counter inflation).
//! - **Exact conservation accounting:** replays record into `CAS_DLQ_REPLAYED`
//!   (`record_cas_dlq_rows_replayed`), never double-counting `CAS_ROWS_ENCODED`.
//! - **Hard disk ceilings:** 64 MiB total directory cap (covering active,
//!   `replaying/`, and `quarantine/`) + `SPILL_MIN_FREE_HEADROOM_BYTES` floor.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use metrics::Counter;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use tickvault_common::constants::{
    CAS_INDEX_NAME_LEN, IST_UTC_OFFSET_SECONDS_I64, MARKET_DEPTH_LEVELS,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::sanitize_ilp_symbol;
use tickvault_common::tick_types::MarketDepthLevel;

use crate::cas_persistence::{
    CasIndexRow, CasRowKind, CasStockRow, note_cas_dlq_rescued, record_cas_dlq_rows_replayed,
    set_cas_dlq_corrupt_stats, set_cas_dlq_disk_stats, set_cas_held_spill_stats,
    write_cas_index_row_ilp, write_cas_stock_row_ilp,
};
use crate::ilp_table_gate::GatedTable;
use crate::tick_ilp::OwnIlpBuffer;
use crate::tick_persistence::SPILL_MIN_FREE_HEADROOM_BYTES;
use crate::tick_spill_replay::{
    LineIsolation, QuarantineStreak, SpillSinkView, is_permanent_refusal, isolate_refused_lines,
    set_aside_rejected_lines,
};
use crate::tick_stage::{ExtraRow, StagedBatch};

/// Subdirectory under the base DLQ root (`data/dlq/cas/`).
pub const CAS_DLQ_SUBDIR: &str = "cas";

/// Staging subdirectory where rotated CAS DLQ files live during async replay.
pub const CAS_DLQ_REPLAYING_SUBDIR: &str = "replaying";

/// Quarantine subdirectory for corrupt NDJSON files and HTTP-4xx rejected lines.
pub const CAS_DLQ_QUARANTINE_SUBDIR: &str = "quarantine";

/// Local Prometheus counter for Tier-3 CAS DLQ writes (emitted here, never in `tick_persistence.rs`).
pub const CAS_DLQ_RESCUED_METRIC: &str = "tv_cas_dlq_rescued_total";

/// Local Prometheus counter for Tier-3 CAS DLQ replay open/seek failures.
pub const CAS_DLQ_REPLAY_OPEN_SEEK_FAILED_METRIC: &str = "tv_cas_dlq_replay_open_seek_failed_total";

/// Hard total byte ceiling on `data/dlq/cas/` (64 MiB across active + replaying + quarantine).
pub const CAS_DLQ_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Bounded directory entry scan budget for O(1) worst-case DLQ/spill inspection.
const MAX_CAS_DLQ_DIR_ENTRIES: usize = 2_048;

/// Maximum single NDJSON line byte length accepted during streaming replay (prevents OOM on
/// corrupted zero-newline binary blobs). A maximal CAS stock NDJSON record is `< 2 KiB`.
const MAX_CAS_DLQ_LINE_BYTES: usize = 64 * 1024;

/// Streaming HTTP `/write` chunk target during Tier-3 CAS DLQ replay (O(1) RAM).
const CAS_DLQ_REPLAY_CHUNK_BYTES: usize = 256 * 1024;

/// Per-POST HTTP timeout in seconds for Tier-3 CAS DLQ replay.
const CAS_DLQ_REPLAY_HTTP_TIMEOUT_SECS: u64 = 10;

/// Per-POST HTTP timeout for Tier-3 CAS DLQ replay.
const CAS_DLQ_REPLAY_HTTP_TIMEOUT: StdDuration =
    StdDuration::from_secs(CAS_DLQ_REPLAY_HTTP_TIMEOUT_SECS);

static C_CAS_DLQ_RESCUED: OnceLock<Counter> = OnceLock::new();
static C_CAS_DLQ_REPLAY_OPEN_SEEK_FAILED: OnceLock<Counter> = OnceLock::new();

/// Serializes active-file appends against replay rotation into `replaying/`.
static CAS_DLQ_IO_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Monotonic sequence guaranteeing collision-free rotated & quarantined filenames.
static CAS_DLQ_ROTATE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Hard cap on entries in [`CAS_DLQ_RESUME_STATE`] so unusual churn never leaks RAM.
const MAX_CAS_DLQ_RESUME_ENTRIES: usize = 256;

/// Clean `wal_suspension_watcher` probes required after EOF HTTP 204 before a
/// `replaying/` CAS DLQ file may be unlinked (matches `SPILL_EMPTY_CONFIRM_PROBES`).
const CAS_DLQ_CONFIRM_PROBES: u64 = 2;

/// Per-file in-process replay progress, persisted across transient chunk
/// failures and DA-13b durability confirmation polls.
#[derive(Debug, Clone, Copy, Default)]
struct CasDlqResumeState {
    offset: u64,
    had_malformed: bool,
    acked_eof: bool,
    /// When `Some(status)`, earlier chunks of this file were accepted before a
    /// later chunk returned `WholeFileRefused(status)`. Quarantine waits for
    /// DA-13b durability confirmation so an intervening WAL suspension rewinds
    /// to byte 0 instead of permanently losing the accepted chunks (Reviewer 2 HIGH #6).
    refused_status: Option<u16>,
    first_episode: u64,
    /// Monotonic second (`wal_applied_watermark::mono_nanos() / 1_000_000_000`)
    /// at last ACK so `WATERMARK_DURABILITY_LAG_SECS` is immune to NTP jumps.
    mono_secs: u64,
    last_ack_probes: u64,
    pending_stock: u64,
    pending_idx_id: u64,
    pending_idx_name: u64,
}

impl CasDlqResumeState {
    /// DA-13b confirmation verdict: `Ok(true)` when the EOF acks are confirmed
    /// durable, `Ok(false)` when still waiting for probes/lag, `Err(())` when
    /// a suspicion episode began before confirmation (caller MUST rewind to 0).
    fn confirm_status(&self, view: &SpillSinkView) -> Result<bool, ()> {
        if view.suspect {
            return Err(());
        }
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let needed_probes = self.last_ack_probes.saturating_add(CAS_DLQ_CONFIRM_PROBES);
        let needed_mono_secs = self.mono_secs.saturating_add(lag);
        if view.suspect_episodes != self.first_episode {
            let settled_before_episode = view.suspect_episodes
                == self.first_episode.saturating_add(1)
                && view.episode_start.is_some_and(|start| {
                    start.episode == view.suspect_episodes
                        && start.clean_probes >= needed_probes
                        && start.mono_secs >= needed_mono_secs
                });
            return if settled_before_episode {
                Ok(true)
            } else {
                Err(())
            };
        }
        Ok(view.clean_probes >= needed_probes && view.mono_secs >= needed_mono_secs)
    }
}

/// Captures a fresh `SpillSinkView` from the live watermark when `view.live` is
/// true (so probes/episodes during a long replay round are observed accurately
/// before and after every HTTP POST), or clones the deterministic test view.
fn fresh_sink_view(view: &SpillSinkView) -> SpillSinkView {
    if view.live {
        SpillSinkView::current()
    } else {
        *view
    }
}

/// Bounded FIFO store for per-file CAS DLQ replay resume state (Wave-30 F10):
/// eliminates lock-held `stat()` (`p.exists()`) syscalls and `O(M * L)` linear
/// scans during replay pruning and bounded-capacity eviction.
#[derive(Default)]
struct CasDlqResumeStore {
    map: HashMap<PathBuf, (u64, CasDlqResumeState)>,
    order: VecDeque<(u64, PathBuf)>,
    next_gen: u64,
}

impl CasDlqResumeStore {
    fn get(&self, path: &Path) -> CasDlqResumeState {
        self.map
            .get(path)
            .map(|(_, state)| *state)
            .unwrap_or_default()
    }

    fn set(&mut self, path: &Path, state: CasDlqResumeState) {
        if let Some((_, existing)) = self.map.get_mut(path) {
            *existing = state;
            return;
        }
        // O(1) amortized FIFO eviction without calling `stat()` under lock.
        while self.map.len() >= MAX_CAS_DLQ_RESUME_ENTRIES {
            let Some((queued_gen, oldest)) = self.order.pop_front() else {
                if let Some(evict) = self.map.keys().next().cloned() {
                    self.map.remove(&evict);
                } else {
                    break;
                }
                continue;
            };
            if self.map.get(&oldest).is_some_and(|(g, _)| *g == queued_gen) {
                self.map.remove(&oldest);
            }
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let entry_gen = self.next_gen;
        let owned = path.to_path_buf();
        self.order.push_back((entry_gen, owned.clone()));
        self.map.insert(owned, (entry_gen, state));
    }

    fn remove(&mut self, path: &Path) {
        if self.map.remove(path).is_some()
            && self.order.len() > MAX_CAS_DLQ_RESUME_ENTRIES.saturating_mul(2)
        {
            self.order
                .retain(|(queued_gen, p)| self.map.get(p).is_some_and(|(g, _)| *g == *queued_gen));
        }
    }

    fn is_full_for(&self, path: &Path) -> bool {
        self.map.len() >= MAX_CAS_DLQ_RESUME_ENTRIES && !self.map.contains_key(path)
    }

    fn retain_live(&mut self, live: &HashSet<&Path>) {
        if self.map.is_empty() {
            return;
        }
        self.map.retain(|p, _| live.contains(p.as_path()));
        self.order
            .retain(|(queued_gen, p)| self.map.get(p).is_some_and(|(g, _)| *g == *queued_gen));
    }

    fn clear_stopped_refused(&mut self, prev_streak: QuarantineStreak) {
        if self.map.is_empty() {
            return;
        }
        self.map.retain(|_, (_, state)| {
            !state
                .refused_status
                .is_some_and(|st| prev_streak.stopped_for(st))
        });
        self.order
            .retain(|(queued_gen, p)| self.map.get(p).is_some_and(|(g, _)| *g == *queued_gen));
    }
}

/// Bounded in-process replay state per `replaying/` file so transient HTTP 500s
/// never re-POST chunk #1, never lose `had_malformed` across rounds, and wait
/// for DA-13b confirmation before unlinking.
static CAS_DLQ_RESUME_STATE: LazyLock<Mutex<CasDlqResumeStore>> =
    LazyLock::new(|| Mutex::new(CasDlqResumeStore::default()));

/// Persistent consecutive permanent-refusal streak across replay rounds so a
/// broken `cas_snapshots` schema stops at 3 files total instead of 3 per round.
static CAS_DLQ_QUARANTINE_STREAK: LazyLock<Mutex<QuarantineStreak>> =
    LazyLock::new(|| Mutex::new(QuarantineStreak::default()));

/// Prewarms the Tier-3 CAS DLQ Prometheus counter handle before live traffic so
/// the first rescue write never allocates or locks the metrics registry.
pub fn prewarm_cas_dlq_counters() {
    C_CAS_DLQ_RESCUED
        .get_or_init(|| metrics::counter!(CAS_DLQ_RESCUED_METRIC))
        .increment(0);
    C_CAS_DLQ_REPLAY_OPEN_SEEK_FAILED
        .get_or_init(|| metrics::counter!(CAS_DLQ_REPLAY_OPEN_SEEK_FAILED_METRIC))
        .increment(0);
}

fn cas_dlq_resume_state(path: &Path) -> CasDlqResumeState {
    CAS_DLQ_RESUME_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path)
}

fn cas_dlq_resume_is_full_for(path: &Path) -> bool {
    CAS_DLQ_RESUME_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_full_for(path)
}

fn set_cas_dlq_resume_state(path: &Path, state: CasDlqResumeState) {
    CAS_DLQ_RESUME_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set(path, state);
}

fn rewind_cas_dlq_resume_state(path: &Path, had_malformed: bool, view: SpillSinkView) {
    set_cas_dlq_resume_state(
        path,
        CasDlqResumeState {
            offset: 0,
            had_malformed,
            acked_eof: false,
            refused_status: None,
            first_episode: view.suspect_episodes,
            mono_secs: view.mono_secs,
            last_ack_probes: view.clean_probes,
            pending_stock: 0,
            pending_idx_id: 0,
            pending_idx_name: 0,
        },
    );
}

fn forget_cas_dlq_resume_offset(path: &Path) {
    CAS_DLQ_RESUME_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

fn prune_stale_cas_dlq_resume_entries(live_paths: &[PathBuf]) {
    let live: HashSet<&Path> = live_paths.iter().map(PathBuf::as_path).collect();
    CAS_DLQ_RESUME_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain_live(&live);
}

fn cas_dlq_record_quarantine_streak(status: u16) -> (bool, u32) {
    let mut guard = CAS_DLQ_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stopped = guard.record(status);
    (stopped, guard.count())
}

fn cas_dlq_reset_quarantine_streak() {
    let prev = {
        let mut guard = CAS_DLQ_QUARANTINE_STREAK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = *guard;
        guard.reset();
        prev
    };
    if prev.count() >= crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP {
        CAS_DLQ_RESUME_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_stopped_refused(prev);
    }
}

fn cas_dlq_quarantine_streak_stopped_for(status: u16) -> bool {
    CAS_DLQ_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .stopped_for(status)
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(test, derive(Clone))]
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
#[cfg_attr(test, derive(Clone, Serialize))]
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
    ///
    /// Preserves NULL-not-0 on absent/non-finite depth prices (`f32::NAN`,
    /// omitted by `write_cas_stock_row_ilp`) and sanitizes Code 11 `index_name`
    /// identically to live Tier-1 ILP via `sanitize_ilp_symbol`.
    fn into_row(self) -> Option<(String, DecodedDlqRow)> {
        let utc_ts = self
            .ts_ist_nanos
            .saturating_sub(tickvault_common::constants::IST_UTC_OFFSET_NANOS);
        if self.v != 1
            || crate::ws_frame_spill::plausible_receipt_nanos(utc_ts) == 0
            || self.received_at_ist_nanos.is_some_and(|v| {
                crate::ws_frame_spill::plausible_receipt_nanos(
                    v.saturating_sub(tickvault_common::constants::IST_UTC_OFFSET_NANOS),
                ) == 0
            })
            || sanitize_ilp_symbol(&self.feed).trim().is_empty()
        {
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
                if !iep.is_finite() || (iep < 0.0 && (iep - (-0.01_f32)).abs() >= 1e-6_f32) {
                    return None;
                }
                let mut depth = [MarketDepthLevel {
                    bid_price: f32::NAN,
                    ask_price: f32::NAN,
                    ..MarketDepthLevel::default()
                }; MARKET_DEPTH_LEVELS];
                if let Some(levels) = self.depth {
                    for (dst, src) in depth.iter_mut().zip(levels) {
                        dst.bid_price = opt_f64_to_f32(src.bp);
                        dst.bid_quantity = src.bq;
                        dst.bid_orders = src.bo;
                        dst.ask_price = opt_f64_to_f32(src.ap);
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
                    let clean = sanitize_ilp_symbol(&name);
                    let mut end = clean.len().min(CAS_INDEX_NAME_LEN);
                    while end > 0 && !clean.is_char_boundary(end) {
                        end -= 1;
                    }
                    let slice = &clean.as_bytes()[..end];
                    name_buf[..slice.len()].copy_from_slice(slice);
                    len = slice.len();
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

/// Path-free bounded directory scan returning `(file_count, total_bytes)` with
/// zero `Vec<PathBuf>` allocations or sorting (O(1) bounded memory).
fn scan_dir_stats(dir: &Path, min_len: u64, predicate: impl Fn(&str) -> bool) -> (u64, u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut scanned = 0usize;
    for entry in rd.flatten() {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_CAS_DLQ_DIR_ENTRIES {
            warn!(
                dir = %dir.display(),
                limit = MAX_CAS_DLQ_DIR_ENTRIES,
                "CAS DLQ/spill directory scan hit entry cap"
            );
            break;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !predicate(name_str) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.len() >= min_len
        {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(meta.len());
        }
    }
    (files, bytes)
}

/// Scans `dir` for files matching `predicate`, bounded at [`MAX_CAS_DLQ_DIR_ENTRIES`]
/// total entries (logging loudly if the cap is ever hit), returning
/// `(file_count, total_bytes, sorted_paths)`.
fn scan_dir_predicate(dir: &Path, predicate: impl Fn(&str) -> bool) -> (u64, u64, Vec<PathBuf>) {
    scan_dir_predicate_with_min_len(dir, 0, predicate)
}

fn scan_dir_predicate_with_min_len(
    dir: &Path,
    min_len: u64,
    predicate: impl Fn(&str) -> bool,
) -> (u64, u64, Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0, Vec::new());
    };
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut paths = Vec::new();
    let mut scanned = 0usize;
    for entry in rd.flatten() {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_CAS_DLQ_DIR_ENTRIES {
            warn!(
                dir = %dir.display(),
                limit = MAX_CAS_DLQ_DIR_ENTRIES,
                "CAS DLQ/spill directory scan hit entry cap"
            );
            break;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !predicate(name_str) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.len() >= min_len
        {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(meta.len());
            paths.push(entry.path());
        }
    }
    paths.sort();
    (files, bytes, paths)
}

fn is_active_cas_dlq_name(name: &str) -> bool {
    name.starts_with("cas_v1-") && name.ends_with(".ndjson")
}

fn is_corrupt_or_quarantined_cas_name(name: &str) -> bool {
    name.contains(".corrupt")
        || name.contains(".refused.")
        || name.ends_with(".rejected-lines")
        || name.ends_with(".below-floor-lines")
        || name.ends_with(".ilp")
}

/// Counts non-empty pending Tier-3 CAS DLQ files across active `data/dlq/cas/`
/// and `data/dlq/cas/replaying/` so `drain_hold::measure_day_work` never
/// releases the evening box stop before Tier-3 CAS DLQ drains (and 0-byte files
/// never stall evening stop for an hour). O(1) bounded.
#[must_use]
pub fn pending_cas_dlq_files(spill_dir: &Path) -> usize {
    let cas_dlq_dir = dlq_root_from_spill_dir(spill_dir).join(CAS_DLQ_SUBDIR);
    let (active_files, _) = scan_dir_stats(&cas_dlq_dir, 1, is_active_cas_dlq_name);
    let (replaying_files, _) = scan_dir_stats(
        &cas_dlq_dir.join(CAS_DLQ_REPLAYING_SUBDIR),
        1,
        is_active_cas_dlq_name,
    );
    usize::try_from(active_files.saturating_add(replaying_files)).unwrap_or(usize::MAX)
}

/// Refreshes on-disk Tier-3 CAS DLQ (`data/dlq/cas/` + `replaying/`),
/// quarantined corrupt/refused/rejected/below-floor files (including
/// `ticks/quarantine/held-cas_snapshots-*`), and non-empty Tier-2 held CAS spill
/// (`data/spill/ticks/held-cas_snapshots-*.ilp`) gauges in O(1) bounded entries
/// so `/dashboard` and `GET /api/debug/cas` remain accurate even after restart
/// without false Amber on 0-byte drained files.
pub(crate) fn refresh_cas_disk_backlogs(spill_dir: &Path) {
    let cas_dlq_dir = dlq_root_from_spill_dir(spill_dir).join(CAS_DLQ_SUBDIR);
    let (active_files, active_bytes) = scan_dir_stats(&cas_dlq_dir, 1, is_active_cas_dlq_name);
    let (replaying_files, replaying_bytes) = scan_dir_stats(
        &cas_dlq_dir.join(CAS_DLQ_REPLAYING_SUBDIR),
        1,
        is_active_cas_dlq_name,
    );
    set_cas_dlq_disk_stats(
        active_files.saturating_add(replaying_files),
        active_bytes.saturating_add(replaying_bytes),
    );

    let (top_corrupt_files, top_corrupt_bytes) =
        scan_dir_stats(&cas_dlq_dir, 0, |n| n.contains(".corrupt"));
    let (q_files, q_bytes) = scan_dir_stats(
        &cas_dlq_dir.join(CAS_DLQ_QUARANTINE_SUBDIR),
        0,
        is_corrupt_or_quarantined_cas_name,
    );
    let (held_q_files, held_q_bytes) =
        scan_dir_stats(&spill_dir.join(CAS_DLQ_QUARANTINE_SUBDIR), 0, |name| {
            name.starts_with("held-cas_snapshots-")
        });
    set_cas_dlq_corrupt_stats(
        top_corrupt_files
            .saturating_add(q_files)
            .saturating_add(held_q_files),
        top_corrupt_bytes
            .saturating_add(q_bytes)
            .saturating_add(held_q_bytes),
    );

    // Skip 0-byte already-drained closed files waiting to age out so `/dashboard`
    // does not stay Amber after clean replay.
    let (held_files, held_bytes) = scan_dir_stats(spill_dir, 1, |name| {
        name.starts_with("held-cas_snapshots-") && name.ends_with(".ilp")
    });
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

/// Single-pass stats for a CAS DLQ directory: returns `(total_all_bytes,
/// active_nonempty_files, active_nonempty_bytes)` with zero `Vec<PathBuf>` allocs.
fn scan_cas_dlq_dir_combined(dir: &Path) -> (u64, u64, u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0, 0);
    };
    let mut total_bytes = 0u64;
    let mut active_files = 0u64;
    let mut active_bytes = 0u64;
    let mut scanned = 0usize;
    for entry in rd.flatten() {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_CAS_DLQ_DIR_ENTRIES {
            warn!(
                dir = %dir.display(),
                limit = MAX_CAS_DLQ_DIR_ENTRIES,
                "CAS DLQ/spill directory scan hit entry cap"
            );
            break;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        if len >= 1
            && entry
                .file_name()
                .to_str()
                .is_some_and(is_active_cas_dlq_name)
        {
            active_files = active_files.saturating_add(1);
            active_bytes = active_bytes.saturating_add(len);
        }
    }
    (total_bytes, active_files, active_bytes)
}

/// Cache TTL for CAS DLQ usage scans when under the 64 MiB ceiling.
const CAS_DLQ_USAGE_CACHE_TTL_SECS: u64 = 5;
/// Shorter cache TTL once at/near the ceiling so manual space recovery is noticed promptly.
const CAS_DLQ_CEILING_CACHE_TTL_SECS: u64 = 1;
const CAS_DLQ_USAGE_CACHE_TTL: std::time::Duration =
    std::time::Duration::from_secs(CAS_DLQ_USAGE_CACHE_TTL_SECS);
const CAS_DLQ_CEILING_CACHE_TTL: std::time::Duration =
    std::time::Duration::from_secs(CAS_DLQ_CEILING_CACHE_TTL_SECS);
/// Maximum distinct CAS DLQ root directories tracked in memory (bounds test tempdirs).
const CAS_DLQ_USAGE_CACHE_MAX_DIRS: usize = 32;

#[derive(Debug, Clone, Copy)]
struct CasDlqUsageSnapshot {
    total_bytes: u64,
    cur_files: u64,
    cur_active_bytes: u64,
    replaying_files: u64,
    replaying_bytes: u64,
    refreshed_at: std::time::Instant,
    fps: [Option<(std::time::SystemTime, u64)>; 3],
}

#[derive(Default)]
struct CasDlqUsageCacheState {
    epoch: u64,
    entries: std::collections::HashMap<PathBuf, CasDlqUsageSnapshot>,
}

static CAS_DLQ_USAGE_CACHE: LazyLock<Mutex<CasDlqUsageCacheState>> =
    LazyLock::new(|| Mutex::new(CasDlqUsageCacheState::default()));

fn cas_dir_fingerprint(dir: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = fs::symlink_metadata(dir).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn cas_tree_fingerprints(dir: &Path) -> [Option<(std::time::SystemTime, u64)>; 3] {
    [
        cas_dir_fingerprint(dir),
        cas_dir_fingerprint(&dir.join(CAS_DLQ_REPLAYING_SUBDIR)),
        cas_dir_fingerprint(&dir.join(CAS_DLQ_QUARANTINE_SUBDIR)),
    ]
}

fn scan_cas_dlq_usage_uncached(dir: &Path) -> CasDlqUsageSnapshot {
    let now = std::time::Instant::now();
    let (active_tree_bytes, cur_files, cur_active_bytes) = scan_cas_dlq_dir_combined(dir);
    let (replaying_tree_bytes, replaying_files, replaying_bytes) =
        scan_cas_dlq_dir_combined(&dir.join(CAS_DLQ_REPLAYING_SUBDIR));
    let (_, quarantine_bytes) = scan_dir_stats(&dir.join(CAS_DLQ_QUARANTINE_SUBDIR), 0, |_| true);
    let total_bytes = active_tree_bytes
        .saturating_add(replaying_tree_bytes)
        .saturating_add(quarantine_bytes);
    CasDlqUsageSnapshot {
        total_bytes,
        cur_files,
        cur_active_bytes,
        replaying_files,
        replaying_bytes,
        refreshed_at: now,
        fps: cas_tree_fingerprints(dir),
    }
}

fn cas_dlq_usage_rescan_if_unmodified(dir: &Path, epoch_before: u64) -> CasDlqUsageSnapshot {
    let fresh = scan_cas_dlq_usage_uncached(dir);
    let mut cache = CAS_DLQ_USAGE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.epoch == epoch_before {
        if cache.entries.len() >= CAS_DLQ_USAGE_CACHE_MAX_DIRS && !cache.entries.contains_key(dir) {
            cache.entries.clear();
            cache.epoch = cache.epoch.wrapping_add(1);
        }
        cache.entries.insert(dir.to_path_buf(), fresh);
    }
    fresh
}

/// Returns O(1) amortized CAS DLQ usage for `dir`, scanning the filesystem
/// OUTSIDE `CAS_DLQ_IO_LOCK` only on cache miss, TTL expiry (5s under ceiling,
/// 1s at ceiling), or directory `(mtime, len)` fingerprint change.
fn cas_dlq_usage_outside_lock(
    dir: &Path,
    payload_len: u64,
    max_dir_bytes: u64,
) -> CasDlqUsageSnapshot {
    let now = std::time::Instant::now();
    let cur_fps = cas_tree_fingerprints(dir);
    let epoch_before = {
        let cache = CAS_DLQ_USAGE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snap) = cache.entries.get(dir)
            && snap.fps == cur_fps
        {
            let under_ceiling = snap.total_bytes.saturating_add(payload_len) <= max_dir_bytes;
            let ttl = if under_ceiling {
                CAS_DLQ_USAGE_CACHE_TTL
            } else {
                CAS_DLQ_CEILING_CACHE_TTL
            };
            if now.saturating_duration_since(snap.refreshed_at) < ttl {
                return *snap;
            }
        }
        cache.epoch
    };
    // Slow path: scan directories OUTSIDE both `CAS_DLQ_USAGE_CACHE` and `CAS_DLQ_IO_LOCK`.
    cas_dlq_usage_rescan_if_unmodified(dir, epoch_before)
}

enum CasDlqAppendCacheUpdate {
    Updated(CasDlqUsageSnapshot),
    Missed { epoch_after_bump: u64 },
}

fn cas_dlq_usage_record_append_locked(
    dir: &Path,
    existed: bool,
    added_bytes: u64,
) -> CasDlqAppendCacheUpdate {
    let fps = cas_tree_fingerprints(dir);
    let mut cache = CAS_DLQ_USAGE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.epoch = cache.epoch.wrapping_add(1);
    if cache
        .entries
        .get(dir)
        .is_some_and(|entry| entry.fps[1] != fps[1] || entry.fps[2] != fps[2])
    {
        cache.entries.remove(dir);
        return CasDlqAppendCacheUpdate::Missed {
            epoch_after_bump: cache.epoch,
        };
    }
    if let Some(entry) = cache.entries.get_mut(dir) {
        entry.total_bytes = entry.total_bytes.saturating_add(added_bytes);
        entry.cur_active_bytes = entry.cur_active_bytes.saturating_add(added_bytes);
        entry.cur_files = if existed {
            entry.cur_files.max(1)
        } else {
            entry.cur_files.saturating_add(1)
        };
        entry.fps = fps;
        CasDlqAppendCacheUpdate::Updated(*entry)
    } else {
        CasDlqAppendCacheUpdate::Missed {
            epoch_after_bump: cache.epoch,
        }
    }
}

fn invalidate_cas_dlq_usage_cache(dir: &Path) {
    let mut cache = CAS_DLQ_USAGE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.entries.remove(dir);
    cache.epoch = cache.epoch.wrapping_add(1);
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

    // Run `statvfs` outside `CAS_DLQ_IO_LOCK` so a slow filesystem check never
    // serializes concurrent DLQ appends or replay rotation.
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

    // Amortized O(1) usage check OUTSIDE `CAS_DLQ_IO_LOCK`: avoids up to 6,144
    // `stat(2)` syscalls per append while serializing writers.
    let outside_usage = cas_dlq_usage_outside_lock(&dir, payload_len, max_dir_bytes);
    if outside_usage.total_bytes.saturating_add(payload_len) > max_dir_bytes {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_cap_exceeded",
            reason = "dir_byte_cap",
            current_bytes = outside_usage.total_bytes,
            max_dir_bytes,
            payload_bytes = payload_len,
            "CAS-CAPTURE-01: refusing Tier-3 CAS DLQ write — 64 MiB CAS DLQ ceiling reached"
        );
        return Err(std::io::Error::other(
            "cas dlq refused: directory byte ceiling reached",
        ));
    }

    let lookup_cached = |target: &Path| {
        let cache = CAS_DLQ_USAGE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (cache.entries.get(target).copied(), cache.epoch)
    };
    let mut io_guard = CAS_DLQ_IO_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // O(1) in-memory re-check under `CAS_DLQ_IO_LOCK` when cached; if the entry
    // was invalidated or evicted since the pre-lock check, drop `CAS_DLQ_IO_LOCK`,
    // rescan off-lock, and re-acquire once so directory rescans never run under
    // `CAS_DLQ_IO_LOCK`.
    let usage = match lookup_cached(&dir) {
        (Some(latest), _) => latest,
        (None, epoch_before) => {
            drop(io_guard);
            let rescanned = cas_dlq_usage_rescan_if_unmodified(&dir, epoch_before);
            io_guard = CAS_DLQ_IO_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match lookup_cached(&dir) {
                (Some(latest), _) => latest,
                (None, _) => rescanned,
            }
        }
    };
    if usage.total_bytes.saturating_add(payload_len) > max_dir_bytes {
        drop(io_guard);
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_cap_exceeded",
            reason = "dir_byte_cap",
            current_bytes = usage.total_bytes,
            max_dir_bytes,
            payload_bytes = payload_len,
            "CAS-CAPTURE-01: refusing Tier-3 CAS DLQ write — 64 MiB CAS DLQ ceiling reached"
        );
        return Err(std::io::Error::other(
            "cas dlq refused: directory byte ceiling reached",
        ));
    }

    let path = cas_dlq_path_for_date(dlq_root, ist_date);
    let existed = fs::symlink_metadata(&path).is_ok();
    let mut open_opts = OpenOptions::new();
    open_opts.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = open_opts.open(&path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cas dlq path {} is not a regular file", path.display()),
        ));
    }
    let pre_len = meta.len();
    // Crash-safe torn-tail repair: if a prior crash left a partial NDJSON line
    // without a trailing '\n', isolate it with one newline so the new record
    // starts cleanly on its own line.
    let repair_bytes = if file_ends_mid_line(&file) {
        if let Err(err) = file.write_all(b"\n") {
            if file.set_len(pre_len).is_err() || !existed {
                invalidate_cas_dlq_usage_cache(&dir);
            }
            return Err(err);
        }
        1_u64
    } else {
        0_u64
    };
    if let Err(err) = file.write_all(payload) {
        if file.set_len(pre_len).is_err() || !existed {
            invalidate_cas_dlq_usage_cache(&dir);
        }
        return Err(err);
    }
    // Wave 44 M1: record the appended bytes in the usage cache while still
    // holding `CAS_DLQ_IO_LOCK` (preserving `CAS_DLQ_IO_LOCK -> CAS_DLQ_USAGE_CACHE`
    // order so concurrent writers immediately see the updated byte ceiling),
    // then drop `io_guard` BEFORE `file.sync_data()` / `sync_directory(&dir)` so
    // frame drain's inline `spill_on_drain` never blocks behind disk fsync.
    let cache_update =
        cas_dlq_usage_record_append_locked(&dir, existed, repair_bytes.saturating_add(payload_len));
    drop(io_guard);
    if sync {
        let sync_res = file.sync_data().and_then(|()| {
            if !existed {
                match crate::seal_spill::sync_directory(&dir) {
                    Ok(()) => Ok(()),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
                        ) =>
                    {
                        tracing::debug!(
                            dir = %dir.display(),
                            ?err,
                            "cas dlq parent directory sync unsupported"
                        );
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            } else {
                Ok(())
            }
        });
        if let Err(err) = sync_res {
            // Never truncate or unlink after dropping `CAS_DLQ_IO_LOCK`:
            // another writer or replay rotation may already have appended to or
            // moved this daily file. The NDJSON record written under lock is
            // newline-terminated; invalidate the usage cache so disk accounting
            // re-scans accurately.
            invalidate_cas_dlq_usage_cache(&dir);
            return Err(err);
        }
    }
    let updated = match cache_update {
        CasDlqAppendCacheUpdate::Updated(snap) => snap,
        CasDlqAppendCacheUpdate::Missed { epoch_after_bump } => {
            cas_dlq_usage_rescan_if_unmodified(&dir, epoch_after_bump)
        }
    };
    set_cas_dlq_disk_stats(
        updated.cur_files.saturating_add(updated.replaying_files),
        updated
            .cur_active_bytes
            .saturating_add(updated.replaying_bytes),
    );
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

/// Atomically rotates active `cas_v1-*.ndjson` files into `replaying/` under
/// `CAS_DLQ_IO_LOCK` so concurrent rescues open a fresh daily file and can
/// never race replay unlinking. Runs directory scans, `create_dir_all`,
/// post-rename `sync_data`, and directory syncs outside `CAS_DLQ_IO_LOCK`.
fn rotate_active_cas_dlq_to_replaying(cas_dlq_dir: &Path) -> Vec<PathBuf> {
    let replaying_dir = cas_dlq_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
    // Wave 44 M1: scan active directory and ensure `replaying/` exists BEFORE
    // acquiring `CAS_DLQ_IO_LOCK`.
    let (_, _, active_paths) = scan_dir_predicate(cas_dlq_dir, is_active_cas_dlq_name);
    let rotated_dsts = if !active_paths.is_empty() && fs::create_dir_all(&replaying_dir).is_ok() {
        let now_nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0).max(0);
        let mut rotated_dsts: Vec<PathBuf> = Vec::with_capacity(active_paths.len());
        let _io_guard = CAS_DLQ_IO_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for src in active_paths {
            let Some(stem) = src.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let seq = CAS_DLQ_ROTATE_SEQ.fetch_add(1, Ordering::Relaxed);
            // APPROVED: cold-path atomic rename target inside replaying/
            let dst = replaying_dir.join(format!("{stem}-{now_nanos}-{seq}.ndjson"));
            match crate::seal_spill::rename_noreplace(&src, &dst) {
                Ok(()) => rotated_dsts.push(dst),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        ?err,
                        src = %src.display(),
                        dst = %dst.display(),
                        "CAS-CAPTURE-01: failed rotating active Tier-3 CAS DLQ file into replaying/"
                    );
                }
            }
        }
        if !rotated_dsts.is_empty() {
            // Invalidate while still holding `CAS_DLQ_IO_LOCK` (preserving
            // `CAS_DLQ_IO_LOCK -> CAS_DLQ_USAGE_CACHE` order) so no concurrent
            // writer can observe stale active-file counts between rename and
            // cache invalidation.
            invalidate_cas_dlq_usage_cache(cas_dlq_dir);
        }
        rotated_dsts
    } else {
        Vec::new()
    };
    if !rotated_dsts.is_empty() {
        for dst in &rotated_dsts {
            if let Err(err) = open_regular_cas_dlq_read(dst).and_then(|f| f.sync_data()) {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_failed",
                    ?err,
                    dst = %dst.display(),
                    "CAS-CAPTURE-01: failed syncing rotated Tier-3 CAS DLQ file in replaying/"
                );
            }
        }
        if let Err(err) = crate::seal_spill::sync_directory(&replaying_dir) {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                ?err,
                dir = %replaying_dir.display(),
                "CAS-CAPTURE-01: failed syncing replaying/ directory after CAS DLQ rotation"
            );
        }
        if let Err(err) = crate::seal_spill::sync_directory(cas_dlq_dir) {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                ?err,
                dir = %cas_dlq_dir.display(),
                "CAS-CAPTURE-01: failed syncing active CAS DLQ directory after rotation"
            );
        }
    }
    let (_, _, replaying_paths) = scan_dir_predicate(&replaying_dir, is_active_cas_dlq_name);
    replaying_paths
}

/// Hard byte cap on a single CAS DLQ file opened for replay so a corrupt
/// multi-GiB sparse file cannot keep replay spinning indefinitely.
const CAS_DLQ_REPLAY_MAX_FILE_BYTES: u64 = CAS_DLQ_MAX_BYTES * 2;

/// Opens a regular CAS DLQ file read-only with `O_NOFOLLOW | O_NONBLOCK`,
/// rejecting symlinks, FIFOs, directories, and files above the replay byte cap.
fn open_regular_cas_dlq_read(path: &Path) -> std::io::Result<fs::File> {
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = open_opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to open non-regular cas dlq file: {}",
                path.display()
            ),
        ));
    }
    if meta.len() > CAS_DLQ_REPLAY_MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "cas dlq file {} size {} exceeds replay cap {}",
                path.display(),
                meta.len(),
                CAS_DLQ_REPLAY_MAX_FILE_BYTES
            ),
        ));
    }
    Ok(file)
}

fn quarantine_cas_dlq_file(cas_dlq_dir: &Path, path: &Path, tag: &str) -> std::io::Result<()> {
    let q_dir = cas_dlq_dir.join(CAS_DLQ_QUARANTINE_SUBDIR);
    fs::create_dir_all(&q_dir)?;
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cas_v1-unknown.ndjson");
    let now_nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0).max(0);
    let seq = CAS_DLQ_ROTATE_SEQ.fetch_add(1, Ordering::Relaxed);
    // APPROVED: cold-path non-overwriting quarantine filename
    let dst = q_dir.join(format!("{base}.{tag}.{now_nanos}.{seq}"));
    if let Err(err) = crate::seal_spill::rename_noreplace(path, &dst) {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_dlq_replay_failed",
            ?err,
            path = %path.display(),
            quarantine_path = %dst.display(),
            "CAS-CAPTURE-01: failed quarantining Tier-3 CAS DLQ file"
        );
        return Err(err);
    }
    invalidate_cas_dlq_usage_cache(cas_dlq_dir);
    crate::seal_spill::sync_directory(&q_dir)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        crate::seal_spill::sync_directory(parent)?;
    }
    forget_cas_dlq_resume_offset(path);
    Ok(())
}

/// Appends a batch of pre-reset (`ts_ist_nanos < market_data_floor`) NDJSON
/// lines into `data/dlq/cas/quarantine/<name>.below-floor-lines` with a single
/// `sync_data` + `sync_directory` per flushed batch/file so a fresh-start wipe
/// is never resurrected by Tier-3 CAS DLQ replay while still retaining
/// forensics without per-line fsync overhead.
fn append_below_floor_cas_dlq_block(
    cas_dlq_dir: &Path,
    path: &Path,
    payload: &[u8],
) -> std::io::Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    let q_dir = cas_dlq_dir.join(CAS_DLQ_QUARANTINE_SUBDIR);
    fs::create_dir_all(&q_dir)?;
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cas_v1-unknown.ndjson");
    let dst = q_dir.join(format!("{base}.below-floor-lines"));
    let existed = fs::symlink_metadata(&dst).is_ok();
    let mut open_opts = OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = open_opts.open(&dst)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "below-floor cas dlq path {} is not a regular file",
                dst.display()
            ),
        ));
    }
    let pre_len = meta.len();
    let write_and_sync = (|| -> std::io::Result<()> {
        file.write_all(payload)?;
        file.sync_data()?;
        crate::seal_spill::sync_directory(&q_dir)?;
        Ok(())
    })();
    if let Err(err) = write_and_sync {
        if let Err(t_err) = file.set_len(pre_len) {
            tracing::debug!(path = %dst.display(), ?t_err, "below-floor cas dlq rollback set_len failed");
        }
        if !existed && pre_len == 0 {
            drop(file);
            if let Err(rm_err) = fs::remove_file(&dst) {
                tracing::debug!(path = %dst.display(), ?rm_err, "below-floor cas dlq rollback remove_file failed");
            }
        }
        invalidate_cas_dlq_usage_cache(cas_dlq_dir);
        return Err(err);
    }
    invalidate_cas_dlq_usage_cache(cas_dlq_dir);
    Ok(())
}

fn flush_below_floor_cas_dlq_buf(
    cas_dlq_dir: &Path,
    path: &Path,
    below_floor_buf: &mut Vec<u8>,
) -> bool {
    if below_floor_buf.is_empty() {
        return true;
    }
    match append_below_floor_cas_dlq_block(cas_dlq_dir, path, below_floor_buf) {
        Ok(()) => {
            below_floor_buf.clear();
            true
        }
        Err(err) => {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                ?err,
                path = %path.display(),
                "CAS-CAPTURE-01: failed setting aside below-floor Tier-3 CAS DLQ lines"
            );
            false
        }
    }
}

/// Reads one newline-delimited byte slice up to [`MAX_CAS_DLQ_LINE_BYTES`].
/// If a corrupted line exceeds the cap, drains through the next `'\n'` (or EOF)
/// and returns `Ok((bytes_consumed, true))` so the caller counts it malformed
/// without ever allocating unbounded RAM.
fn read_bounded_byte_line(
    reader: &mut BufReader<fs::File>,
    out: &mut Vec<u8>,
) -> std::io::Result<(usize, bool)> {
    out.clear();
    let mut consumed = 0usize;
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok((consumed, oversized));
        }
        let nl_pos = buf.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(buf.len(), |i| i + 1);
        if !oversized {
            if out.len().saturating_add(take) <= MAX_CAS_DLQ_LINE_BYTES {
                out.extend_from_slice(&buf[..take]);
            } else {
                oversized = true;
                out.clear();
            }
        }
        reader.consume(take);
        consumed = consumed.saturating_add(take);
        if nl_pos.is_some() {
            return Ok((consumed, oversized));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CasPostOutcome {
    Accepted,
    PermanentRefusal(u16),
    Transient,
}

async fn post_cas_ilp_chunk(
    url: &str,
    client: &reqwest::Client,
    payload: &[u8],
    path: &Path,
) -> CasPostOutcome {
    if payload.is_empty() {
        return CasPostOutcome::Accepted;
    }
    match client
        .post(url)
        .timeout(CAS_DLQ_REPLAY_HTTP_TIMEOUT)
        .body(payload.to_vec())
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => CasPostOutcome::Accepted,
        Ok(resp) => {
            let status = resp.status().as_u16();
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_failed",
                status,
                permanent = is_permanent_refusal(status),
                path = %path.display(),
                bytes = payload.len(),
                "CAS-CAPTURE-01: QuestDB rejected Tier-3 CAS DLQ replay chunk"
            );
            if is_permanent_refusal(status) {
                CasPostOutcome::PermanentRefusal(status)
            } else {
                CasPostOutcome::Transient
            }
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
            CasPostOutcome::Transient
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkFlushStatus {
    /// Chunk accepted (or permanent poison lines isolated into quarantine).
    Advanced {
        landed_stock: u64,
        landed_idx_id: u64,
        landed_idx_name: u64,
    },
    /// Whole file was permanently refused with HTTP status (quarantine file + record streak).
    WholeFileRefused(u16),
    /// Transient transport/5xx error — stop round and keep file at current resume offset.
    TransientFailure,
}

/// Inspects one CAS ILP line's measurement+tag prefix (before the first space)
/// for its `kind=` symbol tag (`stock_cas`, `index_cas_id`, `index_cas_name`).
/// O(line_header_len), zero allocation.
fn classify_cas_ilp_line_kind(line: &[u8]) -> Option<CasRowKind> {
    let header = match line.iter().position(|&b| b == b' ') {
        Some(pos) => &line[..pos],
        None => line,
    };
    // O(1) EXEMPT: fixed small ILP symbol tag set per rejected line, cold path
    for tag in header.split(|&b| b == b',').skip(1) {
        if let Some(val) = tag.strip_prefix(b"kind=") {
            return match val {
                b"stock_cas" => Some(CasRowKind::StockCas),
                b"index_cas_id" => Some(CasRowKind::IndexCasId),
                b"index_cas_name" => Some(CasRowKind::IndexCasName),
                _ => None,
            };
        }
    }
    None
}

#[allow(clippy::too_many_arguments)] // APPROVED: cold-path DLQ chunk flusher
async fn flush_cas_dlq_chunk(
    cas_dlq_dir: &Path,
    path: &Path,
    url: &str,
    client: &reqwest::Client,
    chunk: &[u8],
    chunk_stock: u64,
    chunk_idx_id: u64,
    chunk_idx_name: u64,
    others_accepted: bool,
) -> ChunkFlushStatus {
    if chunk.is_empty() {
        return ChunkFlushStatus::Advanced {
            landed_stock: 0,
            landed_idx_id: 0,
            landed_idx_name: 0,
        };
    }
    match post_cas_ilp_chunk(url, client, chunk, path).await {
        CasPostOutcome::Accepted => ChunkFlushStatus::Advanced {
            landed_stock: chunk_stock,
            landed_idx_id: chunk_idx_id,
            landed_idx_name: chunk_idx_name,
        },
        CasPostOutcome::Transient => ChunkFlushStatus::TransientFailure,
        CasPostOutcome::PermanentRefusal(status) => {
            let bytes_buf = bytes::Bytes::copy_from_slice(chunk);
            match isolate_refused_lines(client, url, &bytes_buf, others_accepted).await {
                LineIsolation::Isolated(rejected) => {
                    if let Err(err) = set_aside_rejected_lines(cas_dlq_dir, path, chunk, &rejected)
                    {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_dlq_replay_failed",
                            status,
                            ?err,
                            path = %path.display(),
                            "CAS-CAPTURE-01: failed writing rejected CAS DLQ lines to quarantine; retrying later"
                        );
                        return ChunkFlushStatus::TransientFailure;
                    }
                    invalidate_cas_dlq_usage_cache(cas_dlq_dir);
                    let rejected_count = rejected.len() as u64;
                    let mut rej_stock = 0u64;
                    let mut rej_idx_id = 0u64;
                    let mut rej_idx_name = 0u64;
                    let mut rej_unknown = 0u64;
                    // O(1) EXEMPT: bounded by isolated rejected lines in one chunk, cold path
                    for range in &rejected {
                        let slice = chunk.get(range.clone()).unwrap_or(&[]);
                        match classify_cas_ilp_line_kind(slice) {
                            Some(CasRowKind::StockCas) => {
                                rej_stock = rej_stock.saturating_add(1);
                            }
                            Some(CasRowKind::IndexCasId) => {
                                rej_idx_id = rej_idx_id.saturating_add(1);
                            }
                            Some(CasRowKind::IndexCasName) => {
                                rej_idx_name = rej_idx_name.saturating_add(1);
                            }
                            None => {
                                rej_unknown = rej_unknown.saturating_add(1);
                            }
                        }
                    }
                    let mut landed_stock = chunk_stock.saturating_sub(rej_stock);
                    let mut landed_idx_id = chunk_idx_id.saturating_sub(rej_idx_id);
                    let mut landed_idx_name = chunk_idx_name.saturating_sub(rej_idx_name);
                    let mut rem = rej_unknown;
                    for bucket in [&mut landed_stock, &mut landed_idx_id, &mut landed_idx_name] {
                        let take = (*bucket).min(rem);
                        *bucket -= take;
                        rem -= take;
                    }
                    let landed = landed_stock
                        .saturating_add(landed_idx_id)
                        .saturating_add(landed_idx_name);
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_lines_rejected",
                        status,
                        rejected_lines = rejected_count,
                        landed_rows = landed,
                        path = %path.display(),
                        "CAS-CAPTURE-01: isolated permanently refused Tier-3 CAS DLQ lines into quarantine and continued"
                    );
                    ChunkFlushStatus::Advanced {
                        landed_stock,
                        landed_idx_id,
                        landed_idx_name,
                    }
                }
                LineIsolation::WholeFile => ChunkFlushStatus::WholeFileRefused(status),
                LineIsolation::Transient => ChunkFlushStatus::TransientFailure,
            }
        }
    }
}

/// O(1)-RAM streaming replayer for Tier-3 CAS NDJSON DLQ files
/// (`data/dlq/cas/cas_v1-*.ndjson`).
///
/// Atomically rotates active files into `replaying/` under `CAS_DLQ_IO_LOCK`
/// before streaming, guards deletion on `view.ensured_tables` and `!view.suspect`,
/// streams raw bytes so invalid UTF-8 never wedges the directory, isolates HTTP
/// 400/413/422 poison lines into `quarantine/`, tracks per-file byte resume
/// offsets across transient failures, and records replayed rows into
/// `CAS_DLQ_REPLAYED` once on DA-13b confirmation without double-counting
/// `CAS_ROWS_ENCODED` or defeating `drain_hold`'s stall timer on suspicion loops.
pub(crate) async fn replay_cas_dlq_dir(
    spill_dir: &Path,
    url: &str,
    client: &reqwest::Client,
    view: &SpillSinkView,
) -> u64 {
    if !view.ensured_tables.contains(GatedTable::CasSnapshots) || view.suspect {
        refresh_cas_disk_backlogs(spill_dir);
        return 0;
    }
    let cas_dlq_dir = dlq_root_from_spill_dir(spill_dir).join(CAS_DLQ_SUBDIR);
    let paths = rotate_active_cas_dlq_to_replaying(&cas_dlq_dir);
    prune_stale_cas_dlq_resume_entries(&paths);
    if paths.is_empty() {
        refresh_cas_disk_backlogs(spill_dir);
        return 0;
    }

    let labels = std::sync::Arc::clone(&*crate::candle_contract_labels::candle_contract_labels());
    let mut chunk = OwnIlpBuffer::new();
    chunk.reserve(CAS_DLQ_REPLAY_CHUNK_BYTES.saturating_add(2_048));
    let mut raw_line: Vec<u8> = Vec::with_capacity(4_096);
    let mut below_floor_buf: Vec<u8> = Vec::new();
    let mut total_replayed = 0u64;
    let mut probed_past_head = false;
    let floor_ist_nanos = view
        .market_data_floor_unix_nanos
        .map(|f| f.saturating_add(IST_UTC_OFFSET_SECONDS_I64.saturating_mul(1_000_000_000)));

    for path in paths {
        below_floor_buf.clear();
        let mut prev_state = cas_dlq_resume_state(&path);

        // DA-13b confirmation check for a file whose final chunk already reached
        // EOF in an earlier round: NEVER re-POST unless a suspicion episode began
        // before 2 clean probes + WATERMARK_DURABILITY_LAG_SECS elapsed!
        if prev_state.acked_eof {
            let check_view = fresh_sink_view(view);
            match prev_state.confirm_status(&check_view) {
                Ok(true) => {
                    if let Some(status) = prev_state.refused_status {
                        // Wave-32 F13 + Hostile Review #2: when the refusal streak is
                        // already stopped and earlier chunks are DA-13b confirmed, clear
                        // the confirmed entry and fall through to re-POST `path` from byte 0
                        // (idempotent DEDUP UPSERT) as a live canary probe. While QuestDB
                        // still returns `status`, the downstream streak-stopped arm keeps
                        // `path` staged without quarantining and probes 1 file past head;
                        // once QuestDB recovers, 204 resets the streak and drains the backlog.
                        if cas_dlq_quarantine_streak_stopped_for(status) {
                            forget_cas_dlq_resume_offset(&path);
                            prev_state = CasDlqResumeState::default();
                        } else {
                            if quarantine_cas_dlq_file(&cas_dlq_dir, &path, "refused").is_err() {
                                break;
                            }
                            record_cas_dlq_rows_replayed(
                                prev_state.pending_stock,
                                prev_state.pending_idx_id,
                                prev_state.pending_idx_name,
                            );
                            let (stopped, files_in_a_row) =
                                cas_dlq_record_quarantine_streak(status);
                            if stopped {
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_dlq_replay_stopped",
                                    status,
                                    files_in_a_row,
                                    "CAS-CAPTURE-01: stopped Tier-3 CAS DLQ replay after consecutive permanent refusals"
                                );
                                break;
                            }
                            continue;
                        }
                    } else if prev_state.had_malformed {
                        if quarantine_cas_dlq_file(&cas_dlq_dir, &path, "corrupt").is_err() {
                            break;
                        }
                        record_cas_dlq_rows_replayed(
                            prev_state.pending_stock,
                            prev_state.pending_idx_id,
                            prev_state.pending_idx_name,
                        );
                        continue;
                    } else if let Err(err) = fs::remove_file(&path) {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_dlq_replay_failed",
                            ?err,
                            path = %path.display(),
                            "CAS-CAPTURE-01: confirmed Tier-3 CAS DLQ file could not be unlinked"
                        );
                        continue;
                    } else {
                        invalidate_cas_dlq_usage_cache(&cas_dlq_dir);
                        forget_cas_dlq_resume_offset(&path);
                        record_cas_dlq_rows_replayed(
                            prev_state.pending_stock,
                            prev_state.pending_idx_id,
                            prev_state.pending_idx_name,
                        );
                        info!(
                            path = %path.display(),
                            "confirmed and removed Tier-3 CAS DLQ file after DA-13b durability lag"
                        );
                        continue;
                    }
                }
                Ok(false) => {
                    // Still awaiting DA-13b probes/lag; keep file intact without re-POSTing.
                    continue;
                }
                Err(()) => {
                    // A suspicion episode started before confirmation — rewind to byte 0
                    // so DEDUP UPSERT cleanly replays any unapplied rows.
                    warn!(
                        path = %path.display(),
                        "QuestDB suspicion episode began before Tier-3 CAS DLQ acks were confirmed; rewinding file to byte 0"
                    );
                    prev_state = CasDlqResumeState::default();
                    set_cas_dlq_resume_state(&path, prev_state);
                }
            }
        } else if prev_state.offset > 0 {
            let check_view = fresh_sink_view(view);
            // Wave-24 (DA-13b): a multi-chunk file with unconfirmed partial-chunk progress
            // MUST ALSO rewind to byte 0 if a suspicion episode began before its earlier
            // chunk(s) settled durably in QuestDB!
            match prev_state.confirm_status(&check_view) {
                Err(()) => {
                    warn!(
                        path = %path.display(),
                        offset = prev_state.offset,
                        "QuestDB suspicion episode began before partial Tier-3 CAS DLQ chunk was confirmed; rewinding file to byte 0"
                    );
                    prev_state = CasDlqResumeState::default();
                    set_cas_dlq_resume_state(&path, prev_state);
                }
                Ok(true) => {
                    // Earlier chunk(s) already settled durably; persist the updated
                    // episode baseline so a later transient failure on Chunk #2 never
                    // spuriously rewinds already-confirmed Chunk #1.
                    prev_state.first_episode = check_view.suspect_episodes;
                    set_cas_dlq_resume_state(&path, prev_state);
                }
                Ok(false) => {}
            }
        }

        // Wave-32 F02: when the 256-entry resume map is full, skip untracked
        // files (`continue`, never `break`) so already-tracked files confirm
        // and drain instead of FIFO-evicting earlier `acked_eof` entries into
        // an infinite re-POST livelock (mirrors `audit_spill.rs`).
        if cas_dlq_resume_is_full_for(&path) {
            continue;
        }

        let start_view = fresh_sink_view(view);
        if start_view.suspect {
            break;
        }
        let mut file = match open_regular_cas_dlq_read(&path) {
            Ok(f) => f,
            Err(err) => {
                C_CAS_DLQ_REPLAY_OPEN_SEEK_FAILED
                    .get_or_init(|| metrics::counter!(CAS_DLQ_REPLAY_OPEN_SEEK_FAILED_METRIC))
                    .increment(1);
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_open_failed",
                    ?err,
                    path = %path.display(),
                    "CAS-CAPTURE-01: failed opening replaying Tier-3 CAS DLQ file; keeping resume state intact for retry"
                );
                continue;
            }
        };
        let file_len = file.metadata().map_or(0, |m| m.len());
        let start_offset = prev_state.offset.min(file_len);
        let has_prior_accepted = start_offset > 0
            && (prev_state.pending_stock > 0
                || prev_state.pending_idx_id > 0
                || prev_state.pending_idx_name > 0);
        let earliest_episode = if has_prior_accepted {
            prev_state.first_episode
        } else {
            start_view.suspect_episodes
        };
        if start_offset > 0
            && let Err(err) = file.seek(SeekFrom::Start(start_offset))
        {
            C_CAS_DLQ_REPLAY_OPEN_SEEK_FAILED
                .get_or_init(|| metrics::counter!(CAS_DLQ_REPLAY_OPEN_SEEK_FAILED_METRIC))
                .increment(1);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_dlq_replay_seek_failed",
                ?err,
                path = %path.display(),
                start_offset,
                "CAS-CAPTURE-01: failed seeking replaying Tier-3 CAS DLQ file; keeping resume state intact for retry"
            );
            continue;
        }
        let mut reader = BufReader::new(file);
        let mut cursor_offset = start_offset;
        let mut chunk_stock = 0u64;
        let mut chunk_idx_id = 0u64;
        let mut chunk_idx_name = 0u64;
        let mut pending_stock = if start_offset > 0 {
            prev_state.pending_stock
        } else {
            0
        };
        let mut pending_idx_id = if start_offset > 0 {
            prev_state.pending_idx_id
        } else {
            0
        };
        let mut pending_idx_name = if start_offset > 0 {
            prev_state.pending_idx_name
        } else {
            0
        };
        let mut file_replayed = 0u64;
        let mut malformed_lines = 0u64;
        let mut had_malformed = prev_state.had_malformed;
        let mut transient_failed = false;
        let mut suspect_aborted = false;
        let mut whole_file_refused: Option<u16> = None;
        chunk.clear();

        loop {
            let (consumed, oversized) = match read_bounded_byte_line(&mut reader, &mut raw_line) {
                Ok((0, _)) => break,
                Ok(pair) => pair,
                Err(err) => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        ?err,
                        path = %path.display(),
                        "CAS-CAPTURE-01: I/O read error while streaming Tier-3 CAS DLQ file"
                    );
                    transient_failed = true;
                    break;
                }
            };
            cursor_offset = cursor_offset.saturating_add(consumed as u64);

            if oversized {
                malformed_lines = malformed_lines.saturating_add(1);
                had_malformed = true;
                if malformed_lines.is_power_of_two() {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        reason = "oversized_line",
                        malformed_lines,
                        path = %path.display(),
                        "CAS-CAPTURE-01: skipping oversized Tier-3 CAS DLQ line (>64 KiB)"
                    );
                }
                continue;
            }
            let Ok(line_str) = std::str::from_utf8(&raw_line) else {
                malformed_lines = malformed_lines.saturating_add(1);
                had_malformed = true;
                if malformed_lines.is_power_of_two() {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_dlq_replay_failed",
                        reason = "invalid_utf8_line",
                        malformed_lines,
                        path = %path.display(),
                        "CAS-CAPTURE-01: skipping invalid UTF-8 Tier-3 CAS DLQ line during replay"
                    );
                }
                continue;
            };
            let trimmed = line_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = serde_json::from_str::<CasDlqRecordOwned>(trimmed)
                .ok()
                .and_then(CasDlqRecordOwned::into_row);
            let Some((feed, row)) = parsed else {
                malformed_lines = malformed_lines.saturating_add(1);
                had_malformed = true;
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

            // Wave-25 + Wave-45: enforce `market_data_floor_unix_nanos` so a
            // fresh-start wipe can never be undone by older Tier-3 CAS DLQ files.
            // When `below_floor_buf` hits 256 KiB (`CAS_DLQ_REPLAY_CHUNK_BYTES`),
            // advance `CasDlqResumeState.offset` atomically (flushing any pending
            // `chunk` first if non-empty) so a later transient error never replays
            // and re-appends the same 256 KiB into `.below-floor-lines`.
            let mut force_flush_for_below_floor = false;
            if let Some(floor) = floor_ist_nanos {
                let row_ts = match &row {
                    DecodedDlqRow::Stock(s) => s.ts_ist_nanos,
                    DecodedDlqRow::Index(ix) => ix.ts_ist_nanos,
                };
                if row_ts < floor {
                    below_floor_buf.extend_from_slice(&raw_line);
                    if !raw_line.ends_with(b"\n") {
                        below_floor_buf.push(b'\n');
                    }
                    if below_floor_buf.len() >= CAS_DLQ_REPLAY_CHUNK_BYTES {
                        if chunk.as_bytes().is_empty() {
                            if !flush_below_floor_cas_dlq_buf(
                                &cas_dlq_dir,
                                &path,
                                &mut below_floor_buf,
                            ) {
                                transient_failed = true;
                                break;
                            }
                            let post = fresh_sink_view(view);
                            set_cas_dlq_resume_state(
                                &path,
                                CasDlqResumeState {
                                    offset: cursor_offset,
                                    had_malformed,
                                    acked_eof: false,
                                    refused_status: None,
                                    first_episode: earliest_episode,
                                    mono_secs: post.mono_secs,
                                    last_ack_probes: post.clean_probes,
                                    pending_stock,
                                    pending_idx_id,
                                    pending_idx_name,
                                },
                            );
                            continue;
                        }
                        force_flush_for_below_floor = true;
                    } else {
                        continue;
                    }
                }
            }

            if !force_flush_for_below_floor {
                // Wave-25: bracket every row encode with `set_marker` / `rewind_to_marker`
                // so a single unencodable record never leaves `OwnIlpBuffer` in a non-Idle
                // state and poisons every remaining valid row in the file.
                if chunk.set_marker().is_err() {
                    chunk.clear();
                }
                let encoded = match &row {
                    DecodedDlqRow::Stock(s) => {
                        let ok = write_cas_stock_row_ilp(&mut chunk, &feed, s, &labels).is_ok();
                        if ok {
                            chunk.clear_marker();
                            chunk_stock = chunk_stock.saturating_add(1);
                        } else if chunk.rewind_to_marker().is_err() {
                            chunk.clear();
                        }
                        ok
                    }
                    DecodedDlqRow::Index(ix) => {
                        let ok = write_cas_index_row_ilp(&mut chunk, &feed, ix, &labels).is_ok();
                        if ok {
                            chunk.clear_marker();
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
                        } else if chunk.rewind_to_marker().is_err() {
                            chunk.clear();
                        }
                        ok
                    }
                };
                if !encoded {
                    malformed_lines = malformed_lines.saturating_add(1);
                    had_malformed = true;
                    continue;
                }
            }

            if chunk.as_bytes().len() >= CAS_DLQ_REPLAY_CHUNK_BYTES
                || (force_flush_for_below_floor && !chunk.as_bytes().is_empty())
            {
                let pre = fresh_sink_view(view);
                if pre.suspect || pre.suspect_episodes != earliest_episode {
                    warn!(
                        path = %path.display(),
                        rows = file_replayed,
                        "QuestDB became suspect before intermediate Tier-3 CAS DLQ chunk; rewinding file to byte 0"
                    );
                    rewind_cas_dlq_resume_state(&path, had_malformed, pre);
                    suspect_aborted = true;
                    break;
                }
                let any_accepted = pending_stock > 0
                    || pending_idx_id > 0
                    || pending_idx_name > 0
                    || file_replayed > 0;
                match flush_cas_dlq_chunk(
                    &cas_dlq_dir,
                    &path,
                    url,
                    client,
                    chunk.as_bytes(),
                    chunk_stock,
                    chunk_idx_id,
                    chunk_idx_name,
                    any_accepted,
                )
                .await
                {
                    ChunkFlushStatus::Advanced {
                        landed_stock,
                        landed_idx_id,
                        landed_idx_name,
                    } => {
                        let rows_landed = landed_stock
                            .saturating_add(landed_idx_id)
                            .saturating_add(landed_idx_name);
                        file_replayed = file_replayed.saturating_add(rows_landed);
                        pending_stock = pending_stock.saturating_add(landed_stock);
                        pending_idx_id = pending_idx_id.saturating_add(landed_idx_id);
                        pending_idx_name = pending_idx_name.saturating_add(landed_idx_name);
                        let post = fresh_sink_view(view);
                        if post.suspect || post.suspect_episodes != earliest_episode {
                            warn!(
                                path = %path.display(),
                                rows = file_replayed,
                                "QuestDB became suspect during intermediate Tier-3 CAS DLQ chunk; rewinding file to byte 0 and stopping round"
                            );
                            rewind_cas_dlq_resume_state(&path, had_malformed, post);
                            suspect_aborted = true;
                            break;
                        }
                        if rows_landed > 0 {
                            cas_dlq_reset_quarantine_streak();
                        }
                        if !flush_below_floor_cas_dlq_buf(&cas_dlq_dir, &path, &mut below_floor_buf)
                        {
                            transient_failed = true;
                            break;
                        }
                        set_cas_dlq_resume_state(
                            &path,
                            CasDlqResumeState {
                                offset: cursor_offset,
                                had_malformed,
                                acked_eof: false,
                                refused_status: None,
                                first_episode: earliest_episode,
                                mono_secs: post.mono_secs,
                                last_ack_probes: post.clean_probes,
                                pending_stock,
                                pending_idx_id,
                                pending_idx_name,
                            },
                        );
                        chunk.clear();
                        chunk_stock = 0;
                        chunk_idx_id = 0;
                        chunk_idx_name = 0;
                    }
                    ChunkFlushStatus::WholeFileRefused(status) => {
                        whole_file_refused = Some(status);
                        break;
                    }
                    ChunkFlushStatus::TransientFailure => {
                        transient_failed = true;
                        break;
                    }
                }
            }
        }

        if suspect_aborted {
            total_replayed = total_replayed.saturating_add(file_replayed);
            break;
        }

        if transient_failed {
            if pending_stock > 0 || pending_idx_id > 0 || pending_idx_name > 0 || file_replayed > 0
            {
                let post = fresh_sink_view(view);
                if post.suspect || post.suspect_episodes != earliest_episode {
                    warn!(
                        path = %path.display(),
                        rows = file_replayed,
                        "QuestDB became suspect during partial Tier-3 CAS DLQ replay; rewinding file to byte 0"
                    );
                    rewind_cas_dlq_resume_state(&path, had_malformed, post);
                }
            }
            total_replayed = total_replayed.saturating_add(file_replayed);
            break;
        }

        if whole_file_refused.is_none() && !chunk.as_bytes().is_empty() {
            let pre = fresh_sink_view(view);
            if pre.suspect || pre.suspect_episodes != earliest_episode {
                warn!(
                    path = %path.display(),
                    rows = file_replayed,
                    "QuestDB became suspect before final Tier-3 CAS DLQ chunk; rewinding file to byte 0"
                );
                rewind_cas_dlq_resume_state(&path, had_malformed, pre);
                total_replayed = total_replayed.saturating_add(file_replayed);
                break;
            }
            let any_accepted = pending_stock > 0
                || pending_idx_id > 0
                || pending_idx_name > 0
                || file_replayed > 0;
            match flush_cas_dlq_chunk(
                &cas_dlq_dir,
                &path,
                url,
                client,
                chunk.as_bytes(),
                chunk_stock,
                chunk_idx_id,
                chunk_idx_name,
                any_accepted,
            )
            .await
            {
                ChunkFlushStatus::Advanced {
                    landed_stock,
                    landed_idx_id,
                    landed_idx_name,
                } => {
                    let rows_landed = landed_stock
                        .saturating_add(landed_idx_id)
                        .saturating_add(landed_idx_name);
                    file_replayed = file_replayed.saturating_add(rows_landed);
                    pending_stock = pending_stock.saturating_add(landed_stock);
                    pending_idx_id = pending_idx_id.saturating_add(landed_idx_id);
                    pending_idx_name = pending_idx_name.saturating_add(landed_idx_name);
                    let post = fresh_sink_view(view);
                    if post.suspect || post.suspect_episodes != earliest_episode {
                        warn!(
                            path = %path.display(),
                            rows = file_replayed,
                            "QuestDB became suspect during final Tier-3 CAS DLQ chunk; rewinding file to byte 0 and stopping round"
                        );
                        rewind_cas_dlq_resume_state(&path, had_malformed, post);
                        total_replayed = total_replayed.saturating_add(file_replayed);
                        break;
                    }
                    if rows_landed > 0 {
                        cas_dlq_reset_quarantine_streak();
                    }
                    if !flush_below_floor_cas_dlq_buf(&cas_dlq_dir, &path, &mut below_floor_buf) {
                        total_replayed = total_replayed.saturating_add(file_replayed);
                        break;
                    }
                    set_cas_dlq_resume_state(
                        &path,
                        CasDlqResumeState {
                            offset: cursor_offset,
                            had_malformed,
                            acked_eof: false,
                            refused_status: None,
                            first_episode: earliest_episode,
                            mono_secs: post.mono_secs,
                            last_ack_probes: post.clean_probes,
                            pending_stock,
                            pending_idx_id,
                            pending_idx_name,
                        },
                    );
                    chunk.clear();
                }
                ChunkFlushStatus::WholeFileRefused(status) => {
                    whole_file_refused = Some(status);
                }
                ChunkFlushStatus::TransientFailure => {
                    if pending_stock > 0
                        || pending_idx_id > 0
                        || pending_idx_name > 0
                        || file_replayed > 0
                    {
                        let post = fresh_sink_view(view);
                        if post.suspect || post.suspect_episodes != earliest_episode {
                            warn!(
                                path = %path.display(),
                                rows = file_replayed,
                                "QuestDB became suspect during final-chunk Tier-3 CAS DLQ failure; rewinding file to byte 0"
                            );
                            rewind_cas_dlq_resume_state(&path, had_malformed, post);
                        }
                    }
                    total_replayed = total_replayed.saturating_add(file_replayed);
                    break;
                }
            }
        }

        total_replayed = total_replayed.saturating_add(file_replayed);

        // 2026-12-24 audit: a file the stopped refusal streak keeps staged
        // stays where it is with its offset unmoved, so these lines are still
        // in it and are read again next round. Appended here, the same lines
        // grew `<name>.below-floor-lines`, and with it the directory cap,
        // every round.
        if whole_file_refused.is_some_and(cas_dlq_quarantine_streak_stopped_for) {
            below_floor_buf.clear();
        } else if !flush_below_floor_cas_dlq_buf(&cas_dlq_dir, &path, &mut below_floor_buf) {
            break;
        }

        let any_accepted =
            pending_stock > 0 || pending_idx_id > 0 || pending_idx_name > 0 || file_replayed > 0;

        if let Some(status) = whole_file_refused {
            // Wave-25: status-aware streak check + one-file lookahead probe
            // (`probed_past_head`, matching `audit_spill.rs`) so 4 consecutive
            // poison files never permanently wedge valid CAS files behind them.
            if cas_dlq_quarantine_streak_stopped_for(status) {
                if any_accepted {
                    let post = fresh_sink_view(view);
                    if post.suspect || post.suspect_episodes != earliest_episode {
                        rewind_cas_dlq_resume_state(&path, had_malformed, post);
                    }
                }
                if !probed_past_head {
                    probed_past_head = true;
                    warn!(
                        status,
                        path = %path.display(),
                        "Tier-3 CAS DLQ canary still refused; probing one file past head before pausing replay"
                    );
                    continue;
                }
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_stopped",
                    status,
                    path = %path.display(),
                    "CAS-CAPTURE-01: Tier-3 CAS DLQ canary still refused; leaving remaining files intact"
                );
                break;
            }
            // Wave-28 (DB-H3 + Reviewer 2 HIGH #6): when earlier chunks of this
            // file were accepted before a later chunk returned refusal, defer
            // quarantine until DA-13b confirmation (2 clean probes +
            // WATERMARK_DURABILITY_LAG_SECS with zero intervening episodes) so
            // a silent mid-round WAL suspension rewinds to byte 0 instead of
            // losing the accepted chunks.
            if any_accepted {
                let post = fresh_sink_view(view);
                if post.suspect || post.suspect_episodes != earliest_episode {
                    warn!(
                        status,
                        path = %path.display(),
                        rows = file_replayed,
                        "QuestDB turned suspect before CAS DLQ refusal on partially-accepted file; rewinding to byte 0 instead of quarantining"
                    );
                    rewind_cas_dlq_resume_state(&path, had_malformed, post);
                    break;
                }
                set_cas_dlq_resume_state(
                    &path,
                    CasDlqResumeState {
                        offset: cursor_offset,
                        had_malformed,
                        acked_eof: true,
                        refused_status: Some(status),
                        first_episode: earliest_episode,
                        mono_secs: post.mono_secs,
                        last_ack_probes: post.clean_probes,
                        pending_stock,
                        pending_idx_id,
                        pending_idx_name,
                    },
                );
                info!(
                    status,
                    rows = file_replayed,
                    path = %path.display(),
                    "Tier-3 CAS DLQ file partially accepted before refusal; deferring quarantine until DA-13b confirmation"
                );
                continue;
            }
            if quarantine_cas_dlq_file(&cas_dlq_dir, &path, "refused").is_err() {
                break;
            }
            let (stopped, files_in_a_row) = cas_dlq_record_quarantine_streak(status);
            if stopped {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_stopped",
                    status,
                    files_in_a_row,
                    "CAS-CAPTURE-01: stopped Tier-3 CAS DLQ replay after consecutive permanent refusals"
                );
                break;
            }
            continue;
        }

        // If the file contained zero valid rows (empty, below-floor, or all-malformed),
        // finalize immediately without waiting on QuestDB WAL durability.
        if !any_accepted {
            if had_malformed {
                if quarantine_cas_dlq_file(&cas_dlq_dir, &path, "corrupt").is_err() {
                    break;
                }
            } else if let Err(err) = fs::remove_file(&path) {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_dlq_replay_failed",
                    ?err,
                    path = %path.display(),
                    "CAS-CAPTURE-01: empty Tier-3 CAS DLQ file could not be unlinked"
                );
            } else {
                invalidate_cas_dlq_usage_cache(&cas_dlq_dir);
                forget_cas_dlq_resume_offset(&path);
            }
            continue;
        }

        // Stamp EOF acks for DA-13b durability confirmation (2 clean watcher probes
        // + WATERMARK_DURABILITY_LAG_SECS with zero intervening suspicion episodes)
        // before unlinking or quarantining. Using live watermark values when
        // `view.live == true` prevents a long replay round's own probes from
        // counting as post-ack confirmation.
        let post = fresh_sink_view(view);

        if post.suspect || post.suspect_episodes != earliest_episode {
            warn!(
                path = %path.display(),
                rows = file_replayed,
                "QuestDB became suspect during Tier-3 CAS DLQ replay; rewinding file to byte 0"
            );
            rewind_cas_dlq_resume_state(&path, had_malformed, post);
            break;
        }

        if file_replayed > 0 {
            cas_dlq_reset_quarantine_streak();
        }

        set_cas_dlq_resume_state(
            &path,
            CasDlqResumeState {
                offset: cursor_offset,
                had_malformed,
                acked_eof: true,
                refused_status: None,
                first_episode: earliest_episode,
                mono_secs: post.mono_secs,
                last_ack_probes: post.clean_probes,
                pending_stock,
                pending_idx_id,
                pending_idx_name,
            },
        );
        info!(
            rows = file_replayed,
            had_malformed,
            path = %path.display(),
            "replayed Tier-3 CAS DLQ file to EOF; awaiting DA-13b confirmation before removal"
        );
    }

    refresh_cas_disk_backlogs(spill_dir);
    total_replayed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ilp_table_gate::EnsuredTables;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_view(ensured: EnsuredTables, suspect: bool) -> SpillSinkView {
        SpillSinkView {
            ensured_tables: ensured,
            suspect,
            live: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_796_900_000,
            mono_secs: 1_000,
            market_data_floor_unix_nanos: None,
        }
    }

    fn confirmed_view(base: SpillSinkView) -> SpillSinkView {
        SpillSinkView {
            clean_probes: base.clean_probes + CAS_DLQ_CONFIRM_PROBES,
            now_unix_secs: base.now_unix_secs
                + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS
                + 1,
            mono_secs: base.mono_secs
                + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS
                + 1,
            ..base
        }
    }

    #[test]
    fn test_prewarm_cas_dlq_counters_cas_dlq_path_for_date_dlq_root_from_spill_dir_rescue_cas_stock_to_dlq_rescue_cas_index_to_dlq_rescue_staged_cas_to_dlq_pending_cas_dlq_files_and_refresh_cas_disk_backlogs()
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
        // Non-finite depth price must round-trip as NULL (NaN -> omitted in ILP), never 0.0!
        depth[1] = MarketDepthLevel {
            bid_quantity: 50,
            ask_quantity: 60,
            bid_orders: 1,
            ask_orders: 2,
            bid_price: f32::NAN,
            ask_price: f32::INFINITY,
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
        assert!(text.contains("\"bp\":-0.01"));
        assert!(text.contains("\"bp\":null"));

        // Verify NULL-not-0 round-trip on depth[1] AND sanitize_ilp_symbol parity on Code 11.
        let decoded_stock = serde_json::from_str::<CasDlqRecordOwned>(text.trim())
            .expect("parse")
            .into_row()
            .expect("into_row");
        match decoded_stock.1 {
            DecodedDlqRow::Stock(s) => {
                assert!(s.depth[1].bid_price.is_nan(), "None bp must map to NaN");
                assert!(s.depth[1].ask_price.is_nan(), "None ap must map to NaN");
            }
            DecodedDlqRow::Index(_) => panic!("expected stock"),
        }
        let punct_json = r#"{"v":1,"kind":"index_cas_name","feed":"dhan","segment":"IDX_I","security_id":0,"ts_ist_nanos":1795467600000000000,"capture_seq":9,"indicative_close":25000.0,"index_name":",=="}"#;
        let decoded_idx = serde_json::from_str::<CasDlqRecordOwned>(punct_json)
            .expect("parse idx")
            .into_row()
            .expect("into_row idx");
        match decoded_idx.1 {
            DecodedDlqRow::Index(ix) => {
                assert_eq!(ix.index_name_str(), "");
            }
            DecodedDlqRow::Stock(_) => panic!("expected index"),
        }

        // Multi-byte UTF-8 index_name > CAS_INDEX_NAME_LEN must truncate on a char boundary.
        let utf8_json = r#"{"v":1,"kind":"index_cas_name","feed":"dhan","segment":"IDX_I","security_id":0,"ts_ist_nanos":1795467600000000000,"capture_seq":10,"indicative_close":25000.0,"index_name":"ABCDEFGHIJKLMNOPQRST₹₹₹"}"#;
        let decoded_utf8 = serde_json::from_str::<CasDlqRecordOwned>(utf8_json)
            .expect("parse utf8")
            .into_row()
            .expect("into_row utf8");
        match decoded_utf8.1 {
            DecodedDlqRow::Index(ix) => {
                assert_eq!(ix.index_name_str(), "ABCDEFGHIJKLMNOPQRST");
            }
            DecodedDlqRow::Stock(_) => panic!("expected index"),
        }

        // Verify seal_dlq::dlq_bytes_at (flat root scan) sees 0 bytes!
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);

        let idx =
            CasIndexRow::from_by_id(13, 0, 1_795_447_800_000_000_000, 8, 25_349.65).expect("idx");
        let path2 = rescue_cas_index_to_dlq(&tmp_dir, "dhan", &idx, "spill_failed").expect("idx");
        assert_eq!(path, path2);
        assert_eq!(crate::seal_dlq::dlq_bytes_at(&tmp_dir), 0);

        // Batch rescue from a StagedBatch writes both stock + index rows cleanly.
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
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

        // Non-empty held-cas_snapshots-*.ilp counts, 0-byte drained file does NOT count,
        // and `.refused.` quarantine file IS counted in `dlq_corrupt_files`.
        fs::write(
            spill_ticks.join("held-cas_snapshots-1-1.ilp"),
            b"cas_snapshots,segment=NSE_EQ security_id=1i 1\n",
        )
        .expect("held spill");
        fs::write(spill_ticks.join("held-cas_snapshots-1-0.ilp"), b"").expect("drained 0-byte");
        let q_dir = tmp_dir
            .join("dlq")
            .join(CAS_DLQ_SUBDIR)
            .join(CAS_DLQ_QUARANTINE_SUBDIR);
        fs::create_dir_all(&q_dir).expect("quarantine dir");
        fs::write(q_dir.join("cas_v1-2026-12-10.ndjson.refused.1.1"), b"{}\n").expect("refused");
        refresh_cas_disk_backlogs(&spill_ticks);
        let snap = crate::cas_persistence::cas_live_snapshot();
        assert!(snap.dlq_on_disk_files >= 1);
        assert!(snap.dlq_on_disk_bytes > 0);
        assert_eq!(snap.held_spill_files, 1);
        assert!(snap.held_spill_bytes > 0);
        assert!(snap.dlq_corrupt_files >= 1);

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
                let mut buf = vec![0u8; 8192];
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
    async fn test_replay_cas_dlq_dir_pending_cas_dlq_files_and_refresh_cas_disk_backlogs_hardening()
    {
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-replay-w23-{}-{}",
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
        refresh_cas_disk_backlogs(&spill_ticks);
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test http client");
        let url_500 = spawn_mock_write_server("HTTP/1.1 500 Internal Server Error").await;
        let url_400 = spawn_mock_write_server("HTTP/1.1 400 Bad Request").await;
        let url_204 = spawn_mock_write_server("HTTP/1.1 204 No Content").await;
        let base_view = test_view(EnsuredTables::ALL, false);

        // 1) Un-ensured CasSnapshots gate OR suspect view holds file untouched.
        assert_eq!(
            replay_cas_dlq_dir(
                &spill_ticks,
                &url_204,
                &client,
                &test_view(EnsuredTables::NONE, false)
            )
            .await,
            0
        );
        assert_eq!(
            replay_cas_dlq_dir(
                &spill_ticks,
                &url_204,
                &client,
                &test_view(EnsuredTables::ALL, true)
            )
            .await,
            0
        );
        assert!(dlq_file.exists());

        // 2) HTTP 500 rotates into replaying/ and keeps file intact (zero data loss).
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_500, &client, &base_view).await,
            0
        );
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

        // 3) HTTP 204 replays all 3 rows, increments dlq_replayed (NOT rows_encoded!),
        //    and RETAINS the replaying/ file until DA-13b confirmation (2 probes + 60s lag)!
        let encoded_before = crate::cas_persistence::cas_live_snapshot().rows_encoded;
        let replayed_before = crate::cas_persistence::cas_live_snapshot().dlq_replayed;
        let replayed = replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &base_view).await;
        assert_eq!(replayed, 3);
        assert_eq!(
            pending_cas_dlq_files(&spill_ticks),
            1,
            "DA-13b: file must remain in replaying/ until 2 clean probes + 60s durability lag pass"
        );
        // Immediate re-poll before confirmation MUST NOT re-POST (0 extra rows).
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &base_view).await,
            0
        );
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

        // A suspicion episode BEFORE confirmation MUST rewind to byte 0 and re-POST cleanly!
        let ep_view = SpillSinkView {
            suspect_episodes: 1,
            ..base_view
        };
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &ep_view).await,
            3
        );
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

        // Once 2 clean probes + WATERMARK_DURABILITY_LAG_SECS pass, file unlinks cleanly
        // and records dlq_replayed EXACTLY ONCE (zero double-counting on rewind!).
        let confirmed = confirmed_view(ep_view);
        assert_eq!(
            replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &confirmed).await,
            0
        );
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 0);
        let snap_after = crate::cas_persistence::cas_live_snapshot();
        assert_eq!(snap_after.rows_encoded, encoded_before);
        assert!(snap_after.dlq_replayed >= replayed_before + 3);

        // 4) Non-UTF-8 byte corruption before a valid line must NOT wedge replay:
        //    valid line still replays and file moves into quarantine/ after confirmation.
        let corrupt_file = cas_dlq_path_for_date(&tmp_dir.join("dlq"), "2026-12-09");
        let valid_json = serde_json::to_string(&stock_record("dhan", &stock, "utf8_test")).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0xFF, 0xFE, 0x80, b'\n']);
        raw.extend_from_slice(valid_json.as_bytes());
        raw.push(b'\n');
        fs::write(&corrupt_file, raw).expect("write corrupt");
        let replayed_utf8 = replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &base_view).await;
        assert_eq!(replayed_utf8, 1);
        let _ =
            replay_cas_dlq_dir(&spill_ticks, &url_204, &client, &confirmed_view(base_view)).await;
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 0);
        assert!(crate::cas_persistence::cas_live_snapshot().dlq_corrupt_files >= 1);

        // 5) Permanent HTTP 400 on a poison file quarantines it cleanly as `.refused.*`!
        let poison_file = cas_dlq_path_for_date(&tmp_dir.join("dlq"), "2026-12-08");
        fs::write(&poison_file, format!("{valid_json}\n")).expect("write poison");
        let _ = replay_cas_dlq_dir(&spill_ticks, &url_400, &client, &base_view).await;
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 0);
        assert!(crate::cas_persistence::cas_live_snapshot().dlq_corrupt_files >= 2);
        cas_dlq_reset_quarantine_streak();

        // 6) Wave-24 DA-13b multi-chunk (>256 KiB) suspicion rewind proof:
        //    Chunk #1 returns HTTP 204, Chunk #2 returns HTTP 500, then a QuestDB
        //    suspicion episode occurs (`suspect_episodes: 0 -> 1`). Round 2 MUST
        //    rewind to byte 0 and replay ALL rows (zero silent loss of Chunk #1).
        let multi_file = cas_dlq_path_for_date(&tmp_dir.join("dlq"), "2026-12-07");
        let total_rows: u64 = 1_400; // > 256 KiB encoded ILP (>= 2 chunks)
        let mut multi_body = String::with_capacity(600_000);
        for seq in 0..total_rows {
            let mut s = stock;
            s.capture_seq = 10_000 + i64::try_from(seq).unwrap_or(0);
            let line = serde_json::to_string(&stock_record("dhan", &s, "multi_chunk")).unwrap();
            multi_body.push_str(&line);
            multi_body.push('\n');
        }
        fs::write(&multi_file, multi_body).expect("write multi-chunk dlq");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let seq_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..8usize {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4_096];
                let mut read_total = 0usize;
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                        .await
                        .unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    if header_end.is_none() {
                        let s = String::from_utf8_lossy(&buf[..n]);
                        if let Some(pos) = s.find("\r\n\r\n") {
                            header_end = Some(pos + 4);
                            for line in s[..pos].lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            read_total = n.saturating_sub(pos + 4);
                        }
                    } else {
                        read_total = read_total.saturating_add(n);
                    }
                    if header_end.is_some() && read_total >= content_len {
                        break;
                    }
                }
                // First POST succeeds (204), second POST fails transiently (500),
                // subsequent recovery POSTs succeed (204).
                let resp = if idx == 1 {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, resp.as_bytes()).await;
            }
        });
        let seq_url = format!("http://{seq_addr}/write?precision=n");
        // Round 1: Chunk #1 lands (< total_rows), Chunk #2 fails 500 -> file stays in replaying/!
        let partial = replay_cas_dlq_dir(&spill_ticks, &seq_url, &client, &base_view).await;
        assert!(
            partial > 0 && partial < total_rows,
            "expected multi-chunk partial replay, got {partial} of {total_rows}"
        );
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);
        // Suspicion episode increments 0 -> 1 before Chunk #1 settled -> Round 2 MUST rewind
        // to byte 0 and replay ALL `total_rows`!
        let ep1_view = SpillSinkView {
            suspect_episodes: 1,
            ..base_view
        };
        let recovered = replay_cas_dlq_dir(&spill_ticks, &seq_url, &client, &ep1_view).await;
        assert_eq!(
            recovered, total_rows,
            "DA-13b: partial-chunk suspicion episode MUST rewind to byte 0 and replay all rows"
        );
        // Confirm and unlink cleanly after DA-13b durability lag.
        let _ =
            replay_cas_dlq_dir(&spill_ticks, &seq_url, &client, &confirmed_view(ep1_view)).await;
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 0);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    static CAS_DLQ_STREAK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn test_wave25_cas_dlq_into_row_guards_floor_quarantine_and_probed_past_head() {
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();
        // 1) `into_row` rejects negative/out-of-band ts/received_at, empty-after-sanitize feed,
        //    and f64->f32 IEP overflow; absent depth uses NaN (NULL, never 0.0).
        let base_stock = CasDlqRecordOwned {
            v: 1,
            kind: "stock_cas".to_string(),
            feed: "dhan".to_string(),
            segment: "NSE_EQ".to_string(),
            security_id: 1333,
            ts_ist_nanos: 1_796_897_400_000_000_000,
            received_at_ist_nanos: Some(1_796_897_400_000_000_000),
            capture_seq: 1,
            iep: Some(1500.0),
            buy_qty_at_iep: Some(10),
            sell_qty_at_iep: Some(10),
            imbalance_qty: Some(0),
            reference_price: Some(1495.0),
            has_market_orders: Some(false),
            depth: None,
            indicative_close: None,
            index_name: None,
        };
        let (_, row_ok) = base_stock.clone().into_row().expect("valid stock row");
        if let DecodedDlqRow::Stock(row) = row_ok {
            assert!(
                row.depth[0].bid_price.is_nan(),
                "absent depth must be NaN, not 0.0"
            );
            assert!(
                row.depth[0].ask_price.is_nan(),
                "absent depth must be NaN, not 0.0"
            );
        } else {
            panic!("expected Stock variant");
        }
        let mut neg_ts = base_stock.clone();
        neg_ts.received_at_ist_nanos = Some(-1);
        assert!(neg_ts.into_row().is_none(), "negative received_at rejected");

        let mut old_1970_ts = base_stock.clone();
        old_1970_ts.ts_ist_nanos = 1_000_000_000;
        assert!(
            old_1970_ts.into_row().is_none(),
            "1970 out-of-band ts_ist_nanos rejected"
        );

        let mut future_2262_ts = base_stock.clone();
        future_2262_ts.ts_ist_nanos = 3_000_000_000_000_000_000;
        assert!(
            future_2262_ts.into_row().is_none(),
            "far-future out-of-band ts_ist_nanos rejected"
        );

        let mut blank_feed = base_stock.clone();
        blank_feed.feed = " ,=\n".to_string();
        assert!(
            blank_feed.into_row().is_none(),
            "empty-after-sanitize feed rejected"
        );

        let mut overflow_iep = base_stock.clone();
        overflow_iep.iep = Some(1e300_f64);
        assert!(
            overflow_iep.into_row().is_none(),
            "f64->f32 IEP overflow rejected"
        );

        // 2) 0-byte active NDJSON files do not hold evening stop OR trigger false Amber in refresh_cas_disk_backlogs.
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-wave25-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let cas_dir = tmp_dir.join("dlq").join(CAS_DLQ_SUBDIR);
        fs::create_dir_all(&spill_ticks).unwrap();
        fs::create_dir_all(&cas_dir).unwrap();
        fs::write(cas_dir.join("cas_v1-2026-12-10.ndjson"), b"").unwrap();
        assert_eq!(pending_cas_dlq_files(&spill_ticks), 0);
        refresh_cas_disk_backlogs(&spill_ticks);
        assert_eq!(
            crate::cas_persistence::cas_live_snapshot().dlq_on_disk_files,
            0,
            "0-byte active NDJSON must not inflate dlq_on_disk_files"
        );
        let _ = fs::remove_file(cas_dir.join("cas_v1-2026-12-10.ndjson"));

        // 3) Rows below `market_data_floor_unix_nanos` are quarantined to `.below-floor-lines`,
        //    counted by `refresh_cas_disk_backlogs`, and NEVER posted to QuestDB.
        let old_ts_ist_nanos = 1_700_000_000_000_000_000_i64;
        let mut old_rec = base_stock.clone();
        old_rec.ts_ist_nanos = old_ts_ist_nanos;
        old_rec.received_at_ist_nanos = Some(old_ts_ist_nanos);
        let line = format!("{}\n", serde_json::to_string(&old_rec).unwrap());
        fs::write(cas_dir.join("cas_v1-2024-01-01.ndjson"), line.as_bytes()).unwrap();
        let floor_view = SpillSinkView {
            suspect: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_800_000_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: Some(1_790_000_000_000_000_000),
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let replayed = replay_cas_dlq_dir(
            &spill_ticks,
            "http://127.0.0.1:1/write?precision=n",
            &client,
            &floor_view,
        )
        .await;
        assert_eq!(replayed, 0, "below-floor row must never be posted");
        let q_dir = cas_dir.join(CAS_DLQ_QUARANTINE_SUBDIR);
        let has_below_floor = fs::read_dir(&q_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.ends_with(".below-floor-lines"))
            });
        assert!(
            has_below_floor,
            "below-floor row must be quarantined to .below-floor-lines"
        );
        assert!(
            crate::cas_persistence::cas_live_snapshot().dlq_corrupt_files >= 1,
            ".below-floor-lines quarantine file must surface in dlq_corrupt_files"
        );

        // 4) Probed-past-head lookahead: 4 permanently refused files followed by 1 good file
        //    must still drain the good file on the next round instead of wedging forever.
        cas_dlq_reset_quarantine_streak();
        let mut bad_rec = base_stock.clone();
        bad_rec.security_id = 999_999;
        let bad_line = format!("{}\n", serde_json::to_string(&bad_rec).unwrap());
        let good_line = format!("{}\n", serde_json::to_string(&base_stock).unwrap());
        let replaying_dir = cas_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&replaying_dir).unwrap();
        for i in 1..=4u32 {
            fs::write(
                replaying_dir.join(format!("cas_v1-2026-12-10-00{i}.ndjson")),
                bad_line.as_bytes(),
            )
            .unwrap();
        }
        fs::write(
            replaying_dir.join("cas_v1-2026-12-10-005.ndjson"),
            good_line.as_bytes(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..32usize {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8_192];
                let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                    .await
                    .unwrap_or(0);
                let body = String::from_utf8_lossy(&buf[..n]);
                let resp = if body.contains("security_id=999999i") {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, resp.as_bytes()).await;
            }
        });
        let url = format!("http://{addr}/write?precision=n");
        let base_view = SpillSinkView {
            market_data_floor_unix_nanos: None,
            ..floor_view
        };
        // Round 1 quarantines 3 bad files and stops on streak.
        let r1 = replay_cas_dlq_dir(&spill_ticks, &url, &client, &base_view).await;
        assert_eq!(r1, 0);
        // Round 2 hits the 4th bad file (streak stopped), probes past head, and drains the good file!
        let r2 = replay_cas_dlq_dir(&spill_ticks, &url, &client, &base_view).await;
        assert_eq!(
            r2, 1,
            "probed_past_head must drain the good file behind the refused head"
        );
        cas_dlq_reset_quarantine_streak();

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_wave28_cas_dlq_partial_refusal_da13b_confirm_and_resume_helpers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;

        // 1) Unit-test CasDlqResumeState::confirm_status (suspect, settled-before-episode,
        //    unsettled-before-episode), fresh_sink_view(live=true), and bounded resume map eviction.
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let state = CasDlqResumeState {
            offset: 128,
            had_malformed: false,
            acked_eof: true,
            refused_status: Some(400),
            first_episode: 2,
            mono_secs: 1_000,
            last_ack_probes: 10,
            pending_stock: 5,
            pending_idx_id: 0,
            pending_idx_name: 0,
        };
        let suspect_view = SpillSinkView {
            suspect: true,
            clean_probes: 20,
            suspect_episodes: 2,
            episode_start: None,
            now_unix_secs: 2_000,
            mono_secs: 2_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        assert_eq!(state.confirm_status(&suspect_view), Err(()));

        let settled_view = SpillSinkView {
            suspect: false,
            clean_probes: 20,
            suspect_episodes: 3,
            episode_start: Some(crate::tick_spill_replay::EpisodeStart {
                episode: 3,
                clean_probes: 10 + CAS_DLQ_CONFIRM_PROBES,
                unix_secs: 1_000 + lag,
                mono_secs: 1_000 + lag,
            }),
            now_unix_secs: 1_000 + lag + 10,
            mono_secs: 1_000 + lag + 10,
            ..suspect_view
        };
        assert_eq!(state.confirm_status(&settled_view), Ok(true));

        let unsettled_view = SpillSinkView {
            episode_start: Some(crate::tick_spill_replay::EpisodeStart {
                episode: 3,
                clean_probes: 10,
                unix_secs: 1_000,
                mono_secs: 1_000,
            }),
            ..settled_view
        };
        assert_eq!(state.confirm_status(&unsettled_view), Err(()));

        // Forward NTP wall jump without monotonic lag must NOT confirm;
        // backward NTP wall jump with monotonic lag MUST confirm.
        let ntp_fwd = SpillSinkView {
            suspect_episodes: 2,
            episode_start: None,
            now_unix_secs: 9_999_999,
            mono_secs: 1_000 + lag - 1,
            ..settled_view
        };
        assert_eq!(state.confirm_status(&ntp_fwd), Ok(false));
        let ntp_back = SpillSinkView {
            suspect_episodes: 2,
            episode_start: None,
            now_unix_secs: 0,
            mono_secs: 1_000 + lag,
            ..settled_view
        };
        assert_eq!(state.confirm_status(&ntp_back), Ok(true));

        let live_view = SpillSinkView::current();
        let _ = fresh_sink_view(&live_view);

        // Exercise MAX_CAS_DLQ_RESUME_ENTRIES eviction + stale-entry pruning.
        let synthetic_paths: Vec<PathBuf> = (0..=MAX_CAS_DLQ_RESUME_ENTRIES)
            .map(|i| PathBuf::from(format!("/nonexistent/tv-w28-cas-resume-{i}.ndjson")))
            .collect();
        for p in &synthetic_paths {
            set_cas_dlq_resume_state(p, state);
        }
        prune_stale_cas_dlq_resume_entries(&[]);

        // 2) End-to-end 2-chunk CAS DLQ file (> 256 KiB): Chunk 1 returns 204,
        //    Chunk 2 returns 400 -> deferred quarantine until DA-13b confirmation,
        //    then confirmed round moves file to quarantine/ and credits Chunk 1 rows.
        cas_dlq_reset_quarantine_streak();
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-wave28-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let cas_dir = tmp_dir.join("dlq").join(CAS_DLQ_SUBDIR);
        let replaying_dir = cas_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&spill_ticks).unwrap();
        fs::create_dir_all(&replaying_dir).unwrap();

        let good_rec = CasDlqRecordOwned {
            v: 1,
            kind: "stock_cas".to_string(),
            feed: "dhan".to_string(),
            segment: "NSE_EQ".to_string(),
            security_id: 1333,
            ts_ist_nanos: 1_796_897_400_000_000_000,
            received_at_ist_nanos: Some(1_796_897_400_000_000_000),
            capture_seq: 1,
            iep: Some(1500.0),
            buy_qty_at_iep: Some(10),
            sell_qty_at_iep: Some(10),
            imbalance_qty: Some(0),
            reference_price: Some(1495.0),
            has_market_orders: Some(false),
            depth: None,
            indicative_close: None,
            index_name: None,
        };
        let mut bad_rec = good_rec.clone();
        bad_rec.security_id = 888_888;
        let good_line = format!("{}\n", serde_json::to_string(&good_rec).unwrap());
        let bad_line = format!("{}\n", serde_json::to_string(&bad_rec).unwrap());

        let mut file_bytes = Vec::with_capacity(500_000);
        // Each stock_cas ILP line is ~220 bytes; 1,400 lines exceeds 256 KiB Chunk 1,
        // and 70 bad lines (> REPLAY_MAX_REJECTED_LINES_PER_CHUNK=64) in Chunk 2 trigger WholeFileRefused(400).
        for _ in 0..1_400usize {
            file_bytes.extend_from_slice(good_line.as_bytes());
        }
        for _ in 0..70usize {
            file_bytes.extend_from_slice(bad_line.as_bytes());
        }
        let target_file = replaying_dir.join("cas_v1-2026-12-14-partial.ndjson");
        fs::write(&target_file, &file_bytes).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 32_768];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&req[..pos]);
                            for line in hdr.lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && req.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let body = header_end.map_or(&[][..], |e| &req[e..]);
                    let has_bad = body.windows(19).any(|w| w == b"security_id=888888i");
                    let resp = if has_bad {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let url = format!("http://{addr}/write?precision=n");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let v0 = SpillSinkView {
            suspect: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_800_000_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };

        // Round 1: Chunk 1 lands (204), Chunk 2 refused (400) -> file stays in replaying/ awaiting DA-13b!
        let r1 = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v0).await;
        assert!(r1 >= 1_000, "Chunk 1 rows must be counted as replayed");
        assert!(
            target_file.exists(),
            "partially-accepted refused CAS DLQ file must stay staged until DA-13b confirmation"
        );
        let st = cas_dlq_resume_state(&target_file);
        assert!(st.acked_eof);
        assert_eq!(st.refused_status, Some(400));

        // Round 2 (confirmed): DA-13b probes + lag elapsed -> file moves to quarantine/.
        let v_confirmed = SpillSinkView {
            clean_probes: v0.clean_probes + CAS_DLQ_CONFIRM_PROBES,
            now_unix_secs: v0.now_unix_secs + lag,
            mono_secs: v0.mono_secs + lag,
            ..v0
        };
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v_confirmed).await;
        assert!(
            !target_file.exists(),
            "confirmed partial-refusal CAS DLQ file must move to quarantine/"
        );
        let q_dir = cas_dir.join(CAS_DLQ_QUARANTINE_SUBDIR);
        let quarantined = fs::read_dir(&q_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.contains("partial") && n.contains("refused"))
            });
        assert!(quarantined, "refused CAS DLQ file must land in quarantine/");

        srv.abort();
        cas_dlq_reset_quarantine_streak();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// Wave-30 F10: `CasDlqResumeStore` evicts oldest entries in FIFO order
    /// at `MAX_CAS_DLQ_RESUME_ENTRIES` without calling `stat()`, and
    /// `retain_live` retains strictly the provided live paths (even when an
    /// evicted path still exists on disk).
    #[test]
    fn test_wave30_cas_dlq_resume_store_fifo_eviction_and_hashset_prune() {
        let mut store = CasDlqResumeStore::default();
        let mk_state = |offset: u64| CasDlqResumeState {
            offset,
            ..CasDlqResumeState::default()
        };
        for i in 0..(MAX_CAS_DLQ_RESUME_ENTRIES + 5) {
            let p = PathBuf::from(format!("/nonexistent/fifo-{i}.ndjson"));
            store.set(&p, mk_state(i as u64 + 1));
        }
        assert_eq!(store.map.len(), MAX_CAS_DLQ_RESUME_ENTRIES);
        for evicted in 0..5 {
            let p = PathBuf::from(format!("/nonexistent/fifo-{evicted}.ndjson"));
            assert_eq!(
                store.get(&p).offset,
                0,
                "oldest entry {evicted} must have been evicted in FIFO order"
            );
        }
        let head_path = PathBuf::from("/nonexistent/fifo-5.ndjson");
        let kept_path = PathBuf::from("/nonexistent/fifo-10.ndjson");
        assert_eq!(store.get(&head_path).offset, 6);
        assert_eq!(store.get(&kept_path).offset, 11);

        // Updating an existing entry does not evict anything.
        store.set(&kept_path, mk_state(999));
        assert_eq!(store.map.len(), MAX_CAS_DLQ_RESUME_ENTRIES);
        assert_eq!(store.get(&kept_path).offset, 999);

        // Inserting a brand-new entry into a full store evicts the FIFO head
        // (fifo-5.ndjson), and `retain_live` prunes even an existing on-disk
        // path ("/") when it is absent from `live`.
        let existing_path = PathBuf::from("/");
        store.set(&existing_path, mk_state(42));
        assert_eq!(
            store.get(&head_path).offset,
            0,
            "inserting into full store must evict FIFO head"
        );
        assert_eq!(store.get(&existing_path).offset, 42);
        let mut live = HashSet::new();
        live.insert(kept_path.as_path());
        store.retain_live(&live);
        assert_eq!(store.map.len(), 1);
        assert_eq!(store.get(&kept_path).offset, 999);
        assert_eq!(
            store.get(&existing_path).offset,
            0,
            "retain_live must rely strictly on live HashSet, not stat()/exists()"
        );
    }

    /// Wave-30 hostile review fix: stale FIFO tombstones in `order` must never
    /// evict a freshly re-inserted live path sharing the same `PathBuf`.
    #[test]
    fn test_wave30_cas_dlq_resume_store_stale_tombstone_never_evicts_reinserted_path() {
        let mut store = CasDlqResumeStore::default();
        let mk_state = |offset: u64| CasDlqResumeState {
            offset,
            ..CasDlqResumeState::default()
        };
        let p = PathBuf::from("/nonexistent/reused-p.ndjson");

        // set(P) -> remove(P) leaves a stale generation-1 tombstone at queue head.
        store.set(&p, mk_state(100));
        store.remove(&p);

        // Fill 255 distinct paths Q_1..=Q_255.
        for i in 1..MAX_CAS_DLQ_RESUME_ENTRIES {
            let q = PathBuf::from(format!("/nonexistent/q-{i}.ndjson"));
            store.set(&q, mk_state(i as u64));
        }
        assert_eq!(store.map.len(), MAX_CAS_DLQ_RESUME_ENTRIES - 1);

        // Re-insert P (fills slot 256 with a newer generation) then insert Q_256.
        store.set(&p, mk_state(777));
        assert_eq!(store.map.len(), MAX_CAS_DLQ_RESUME_ENTRIES);

        let q_last = PathBuf::from(format!(
            "/nonexistent/q-{MAX_CAS_DLQ_RESUME_ENTRIES}.ndjson"
        ));
        store.set(&q_last, mk_state(MAX_CAS_DLQ_RESUME_ENTRIES as u64));

        assert_eq!(store.map.len(), MAX_CAS_DLQ_RESUME_ENTRIES);
        assert_eq!(
            store.get(&p).offset,
            777,
            "re-inserted live path P must survive eviction of its stale tombstone"
        );
        let q_1 = PathBuf::from("/nonexistent/q-1.ndjson");
        let q_2 = PathBuf::from("/nonexistent/q-2.ndjson");
        assert_eq!(
            store.get(&q_1).offset,
            0,
            "oldest live path Q_1 must be evicted when Q_256 arrives"
        );
        assert_eq!(store.get(&q_2).offset, 2, "Q_2 must remain intact");
        assert_eq!(
            store.get(&q_last).offset,
            MAX_CAS_DLQ_RESUME_ENTRIES as u64,
            "newly inserted Q_256 must be tracked"
        );
    }

    #[test]
    fn test_rewind_cas_dlq_resume_state_and_below_floor_flush_batching() {
        let dir =
            std::env::temp_dir().join(format!("tv-cas-dlq-rewind-flush-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("cas-dlq-rewind.ndjson");
        set_cas_dlq_resume_state(
            &path,
            CasDlqResumeState {
                offset: 512,
                had_malformed: true,
                acked_eof: true,
                refused_status: Some(400),
                first_episode: 1,
                mono_secs: 50,
                last_ack_probes: 3,
                pending_stock: 10,
                pending_idx_id: 2,
                pending_idx_name: 1,
            },
        );
        let view = SpillSinkView {
            suspect: true,
            clean_probes: 9,
            suspect_episodes: 4,
            episode_start: None,
            now_unix_secs: 0,
            mono_secs: 999,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        rewind_cas_dlq_resume_state(&path, true, view);
        let rewound = cas_dlq_resume_state(&path);
        assert_eq!(rewound.offset, 0);
        assert!(rewound.had_malformed);
        assert!(!rewound.acked_eof);
        assert_eq!(rewound.refused_status, None);
        assert_eq!(rewound.first_episode, 4);
        assert_eq!(rewound.mono_secs, 999);
        assert_eq!(rewound.last_ack_probes, 9);
        assert_eq!(rewound.pending_stock, 0);
        assert_eq!(rewound.pending_idx_id, 0);
        assert_eq!(rewound.pending_idx_name, 0);
        forget_cas_dlq_resume_offset(&path);

        let mut buf = Vec::new();
        assert!(flush_below_floor_cas_dlq_buf(&dir, &path, &mut buf));
        buf.extend_from_slice(b"{\"line\":1}\n{\"line\":2}\n");
        assert!(flush_below_floor_cas_dlq_buf(&dir, &path, &mut buf));
        assert!(buf.is_empty(), "successful flush clears below-floor buffer");
        let qpath = dir
            .join(CAS_DLQ_QUARANTINE_SUBDIR)
            .join("cas-dlq-rewind.ndjson.below-floor-lines");
        let persisted = fs::read_to_string(&qpath).expect("below-floor quarantine file written");
        assert_eq!(persisted, "{\"line\":1}\n{\"line\":2}\n");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Wave-32 F02: with >256 (270) CAS DLQ files staged at once, the 256-entry
    /// resume map gate (`cas_dlq_resume_is_full_for`) skips untracked files
    /// instead of FIFO-evicting earlier `acked_eof` entries into an infinite
    /// re-POST livelock, and drains all 270 files cleanly in 2 confirmation
    /// waves with zero duplicate POSTs.
    #[tokio::test]
    async fn test_wave32_f02_over_256_cas_dlq_files_never_livelock_and_drain_cleanly() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();
        CAS_DLQ_RESUME_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .clear();
        CAS_DLQ_RESUME_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .order
            .clear();

        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-w32-f02-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let replaying_dir = dlq_root_from_spill_dir(&spill_ticks)
            .join(CAS_DLQ_SUBDIR)
            .join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&spill_ticks).expect("spill ticks");
        fs::create_dir_all(&replaying_dir).expect("replaying dir");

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
        let mut seed_batch = StagedBatch::new();
        seed_batch.push_extra(ExtraRow::CasStock(stock), 0);
        assert_eq!(
            rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &seed_batch, "wave32_f02_seed", true),
            1
        );
        let seed_file = cas_dlq_path_for_date(
            &tmp_dir.join("dlq"),
            &ist_date_from_ts_nanos(stock.ts_ist_nanos),
        );
        let line = fs::read(&seed_file).expect("read seeded ndjson");
        fs::remove_file(&seed_file).expect("remove seed file");

        let total_files = MAX_CAS_DLQ_RESUME_ENTRIES + 14; // 270 files
        for i in 0..total_files {
            let p = replaying_dir.join(format!("cas_v1-20261219-{i:04}.ndjson"));
            fs::write(&p, &line).expect("seed cas dlq file");
        }

        let posts = Arc::new(AtomicUsize::new(0));
        let posts_srv = Arc::clone(&posts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let posts_srv = Arc::clone(&posts_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    posts_srv.fetch_add(1, Ordering::Relaxed);
                    let resp =
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        let url = format!("http://{addr}/write");
        let client = crate::http_client::build_probe_client(10).expect("client");
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;

        // Round 1: posts at most 256 files and skips files 257..270 without FIFO-evicting.
        let v1 = test_view(EnsuredTables::ALL, false);
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v1).await;
        assert_eq!(
            posts.load(Ordering::Relaxed),
            MAX_CAS_DLQ_RESUME_ENTRIES,
            "F02: must cap tracked in-flight files at 256 and skip untracked files"
        );

        // Round 2 (before confirmation): ZERO new POSTs — no livelock or eviction!
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v1).await;
        assert_eq!(
            posts.load(Ordering::Relaxed),
            MAX_CAS_DLQ_RESUME_ENTRIES,
            "F02: unconfirmed wave must produce zero re-POSTs (no FIFO eviction livelock)"
        );

        // Round 3 (confirmed wave 1): first 256 unlink, freeing slots for the remaining 14!
        let v2 = SpillSinkView {
            clean_probes: v1.clean_probes + CAS_DLQ_CONFIRM_PROBES,
            mono_secs: v1.mono_secs + lag,
            ..v1
        };
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v2).await;
        assert_eq!(
            posts.load(Ordering::Relaxed),
            total_files,
            "remaining 14 files must be POSTed once first 256 confirm and free slots"
        );

        // Round 4 (confirmed wave 2): remaining 14 confirm and unlink!
        let v3 = SpillSinkView {
            clean_probes: v2.clean_probes + CAS_DLQ_CONFIRM_PROBES,
            mono_secs: v2.mono_secs + lag,
            ..v2
        };
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &v3).await;
        assert_eq!(
            posts.load(Ordering::Relaxed),
            total_files,
            "zero duplicate POSTs across all 270 files"
        );
        let remaining = fs::read_dir(&replaying_dir)
            .expect("read replaying")
            .flatten()
            .count();
        assert_eq!(remaining, 0, "all 270 CAS DLQ files must be drained");

        srv.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// Wave-32 F13: in the confirmed `refused_status` arm, files beyond the
    /// 3-file consecutive refusal streak cap must NOT be quarantined.
    #[tokio::test]
    async fn test_wave32_f13_confirmed_refused_status_honors_quarantine_streak_stop() {
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();

        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-w32-f13-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let cas_dir = dlq_root_from_spill_dir(&spill_ticks).join(CAS_DLQ_SUBDIR);
        let replaying_dir = cas_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&spill_ticks).expect("spill ticks");
        fs::create_dir_all(&replaying_dir).expect("replaying dir");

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
        let mut seed_batch = StagedBatch::new();
        seed_batch.push_extra(ExtraRow::CasStock(stock), 0);
        assert_eq!(
            rescue_staged_cas_to_dlq(&spill_ticks, "dhan", &seed_batch, "wave32_f13_seed", true),
            1
        );
        let seed_file = cas_dlq_path_for_date(
            &tmp_dir.join("dlq"),
            &ist_date_from_ts_nanos(stock.ts_ist_nanos),
        );
        let valid_line = fs::read(&seed_file).expect("read seeded ndjson");
        fs::remove_file(&seed_file).expect("remove seed file");

        let v0 = test_view(EnsuredTables::ALL, false);
        let mut seeded = Vec::new();
        for i in 0..5usize {
            let p = replaying_dir.join(format!("cas_v1-20261219-{i:04}.ndjson"));
            fs::write(&p, &valid_line).expect("seed");
            set_cas_dlq_resume_state(
                &p,
                CasDlqResumeState {
                    offset: valid_line.len() as u64,
                    had_malformed: false,
                    acked_eof: true,
                    refused_status: Some(400),
                    first_episode: v0.suspect_episodes,
                    mono_secs: v0.mono_secs,
                    last_ack_probes: v0.clean_probes,
                    pending_stock: 1,
                    pending_idx_id: 0,
                    pending_idx_name: 0,
                },
            );
            seeded.push(p);
        }

        let url = spawn_mock_write_server("HTTP/1.1 400 Bad Request").await;
        let client = crate::http_client::build_probe_client(10).expect("client");
        let confirmed = SpillSinkView {
            clean_probes: v0.clean_probes + CAS_DLQ_CONFIRM_PROBES,
            mono_secs: v0.mono_secs + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
            ..v0
        };

        // Round 1: first 3 files confirm and quarantine, tripping the 3-file streak cap.
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &confirmed).await;
        assert!(cas_dlq_quarantine_streak_stopped_for(400));
        assert!(
            seeded[3].exists(),
            "file #4 must stay staged after streak cap"
        );
        assert!(
            seeded[4].exists(),
            "file #5 must stay staged after streak cap"
        );

        // Round 2: F13 check MUST prevent files #4 and #5 from quarantining while 400 persists!
        let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &confirmed).await;
        assert!(
            seeded[3].exists(),
            "F13: file #4 must NOT be quarantined when streak is already stopped"
        );
        assert!(
            seeded[4].exists(),
            "F13: file #5 must NOT be quarantined when streak is already stopped"
        );

        // Round 3 (Wave-32 Hostile Review #2): once QuestDB recovers (204),
        // the canary re-POST succeeds, resets the refusal streak, clears stale
        // `refused_status` on file #5, and replays BOTH files #4 and #5!
        let ok_url = spawn_mock_write_server("HTTP/1.1 204 No Content").await;
        let replayed = replay_cas_dlq_dir(&spill_ticks, &ok_url, &client, &confirmed).await;
        assert_eq!(
            replayed, 2,
            "recovered server must replay BOTH staged CAS DLQ files (#4 and #5)"
        );
        assert!(
            !cas_dlq_quarantine_streak_stopped_for(400),
            "recovery 204 must reset CAS DLQ quarantine streak"
        );
        assert!(
            seeded[3].exists() && seeded[4].exists(),
            "files #4 and #5 await DA-13b confirmation rather than being quarantined"
        );

        for p in &seeded {
            forget_cas_dlq_resume_offset(p);
        }
        cas_dlq_reset_quarantine_streak();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// Regression (2026-12-24 audit, id 12): a file kept staged by the stopped
    /// refusal streak does not append its below-floor lines again each round.
    #[tokio::test]
    async fn test_streak_stopped_file_never_regrows_its_below_floor_lines() {
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-below-floor-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let cas_dir = dlq_root_from_spill_dir(&spill_ticks).join(CAS_DLQ_SUBDIR);
        let replaying_dir = cas_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&spill_ticks).expect("spill ticks");
        fs::create_dir_all(&replaying_dir).expect("replaying dir");

        // One row below the floor and one above it.
        let floor_unix_nanos = 1_790_000_000_000_000_000_i64;
        let mut stock = CasStockRow::from_wire(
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
        let mut lines = Vec::new();
        for ts_ist_nanos in [1_700_000_000_000_000_000_i64, stock.ts_ist_nanos] {
            stock.ts_ist_nanos = ts_ist_nanos;
            let record = stock_record("dhan", &stock, "below_floor_test");
            lines.extend_from_slice(&serde_json::to_vec(&record).expect("json"));
            lines.push(b'\n');
        }
        let path = replaying_dir.join("cas_v1-20261219-0000.ndjson");
        fs::write(&path, &lines).expect("seed");

        while !cas_dlq_quarantine_streak_stopped_for(400) {
            let _ = cas_dlq_record_quarantine_streak(400);
        }
        let url = spawn_mock_write_server("HTTP/1.1 400 Bad Request").await;
        let client = crate::http_client::build_probe_client(10).expect("client");
        let view = SpillSinkView {
            market_data_floor_unix_nanos: Some(floor_unix_nanos),
            ..test_view(EnsuredTables::ALL, false)
        };
        for _ in 0..3 {
            let _ = replay_cas_dlq_dir(&spill_ticks, &url, &client, &view).await;
            assert!(path.exists(), "kept staged while the refusal streak lasts");
            assert_eq!(fs::read(&path).expect("read"), lines, "nothing removed");
        }
        let (below_floor_files, _) =
            scan_dir_stats(&cas_dir.join(CAS_DLQ_QUARANTINE_SUBDIR), 0, |name| {
                name.ends_with(".below-floor-lines")
            });
        assert_eq!(below_floor_files, 0, "the kept file still holds the line");

        forget_cas_dlq_resume_offset(&path);
        cas_dlq_reset_quarantine_streak();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_wave33_m3_classify_and_flush_cas_dlq_chunk_mixed_kinds_subtracts_exact_rejected_kind()
     {
        assert_eq!(
            classify_cas_ilp_line_kind(b"cas_snapshots,feed=dhan,kind=stock_cas iep=1.0 1\n"),
            Some(CasRowKind::StockCas)
        );
        assert_eq!(
            classify_cas_ilp_line_kind(b"cas_snapshots,kind=index_cas_id,segment=IDX_I v=1.0 1\n"),
            Some(CasRowKind::IndexCasId)
        );
        assert_eq!(
            classify_cas_ilp_line_kind(b"cas_snapshots,feed=dhan,kind=index_cas_name v=2.0 1\n"),
            Some(CasRowKind::IndexCasName)
        );
        assert_eq!(
            classify_cas_ilp_line_kind(b"cas_snapshots,feed=dhan,kind=other v=1.0 1\n"),
            None
        );
        assert_eq!(classify_cas_ilp_line_kind(b"no_space_line"), None);

        // Mock QuestDB server that rejects ONLY any body containing `security_id=222i`
        // (the `index_cas_id` row) and accepts everything else with 204.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let resp = if req.contains("security_id=222i") {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"
                    } else {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        let url = format!("http://{addr}/write");
        let client = crate::http_client::build_probe_client(10).expect("client");

        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-m3-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("mkdir");
        let fake_path = tmp_dir.join("cas_v1-2026-12-19.ndjson");

        let chunk = concat!(
            "cas_snapshots,feed=dhan,segment=NSE_EQ,kind=stock_cas security_id=111i 1\n",
            "cas_snapshots,feed=dhan,segment=IDX_I,kind=index_cas_id security_id=222i 2\n",
            "cas_snapshots,feed=dhan,segment=IDX_I,kind=index_cas_name security_id=0i 3\n",
        );
        let status = flush_cas_dlq_chunk(
            &tmp_dir,
            &fake_path,
            &url,
            &client,
            chunk.as_bytes(),
            1,
            1,
            1,
            true,
        )
        .await;
        srv.abort();
        match status {
            ChunkFlushStatus::Advanced {
                landed_stock,
                landed_idx_id,
                landed_idx_name,
            } => {
                assert_eq!(landed_stock, 1, "stock_cas row landed intact");
                assert_eq!(
                    landed_idx_id, 0,
                    "M3: isolated index_cas_id row must be subtracted from landed_idx_id, NOT stock"
                );
                assert_eq!(landed_idx_name, 1, "index_cas_name row landed intact");
            }
            other => panic!("expected ChunkFlushStatus::Advanced, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_wave45_cas_dlq_below_floor_256k_no_retry_amplification_and_nofollow() {
        let _streak_guard = CAS_DLQ_STREAK_TEST_LOCK.lock().await;
        cas_dlq_reset_quarantine_streak();

        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-cas-dlq-w45-bf256k-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let spill_ticks = tmp_dir.join("spill").join("ticks");
        let cas_dir = dlq_root_from_spill_dir(&spill_ticks).join(CAS_DLQ_SUBDIR);
        let replaying_dir = cas_dir.join(CAS_DLQ_REPLAYING_SUBDIR);
        fs::create_dir_all(&spill_ticks).expect("spill ticks");
        fs::create_dir_all(&replaying_dir).expect("replaying dir");

        let floor_unix_nanos = 1_790_000_000_000_000_000_i64;
        let mut stock = CasStockRow::from_wire(
            1333,
            1,
            1_700_000_000_000_000_000,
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
        let below_line = {
            let record = stock_record("dhan", &stock, "wave45_bf_256k");
            let mut v = serde_json::to_vec(&record).expect("json");
            v.push(b'\n');
            v
        };
        stock.ts_ist_nanos = 1_795_447_800_000_000_000;
        let above_line = {
            let record = stock_record("dhan", &stock, "wave45_bf_256k");
            let mut v = serde_json::to_vec(&record).expect("json");
            v.push(b'\n');
            v
        };

        // Build > 256 KiB of below-floor rows followed by one above-floor row
        // whose POST hits 503 transient failure.
        let mut payload = Vec::new();
        while payload.len() < CAS_DLQ_REPLAY_CHUNK_BYTES + 4096 {
            payload.extend_from_slice(&below_line);
        }
        payload.extend_from_slice(&above_line);

        let path = replaying_dir.join("cas_v1-20261219-bf256k.ndjson");
        fs::write(&path, &payload).expect("seed");

        let url_503 = spawn_mock_write_server("HTTP/1.1 503 Service Unavailable").await;
        let client = crate::http_client::build_probe_client(10).expect("client");
        let view = SpillSinkView {
            market_data_floor_unix_nanos: Some(floor_unix_nanos),
            ..test_view(EnsuredTables::ALL, false)
        };

        let _ = replay_cas_dlq_dir(&spill_ticks, &url_503, &client, &view).await;
        let bf_path = cas_dir
            .join(CAS_DLQ_QUARANTINE_SUBDIR)
            .join("cas_v1-20261219-bf256k.ndjson.below-floor-lines");
        let len_after_round_1 = fs::metadata(&bf_path)
            .expect("first 256 KiB below-floor block persisted")
            .len();
        assert!(
            len_after_round_1 >= CAS_DLQ_REPLAY_CHUNK_BYTES as u64,
            "first round must flush >= 256 KiB below-floor block (got {len_after_round_1})"
        );

        // Round 2 hits 503 again on the trailing above-floor row: resume offset
        // must prevent re-appending the already-flushed 256 KiB below-floor block!
        let _ = replay_cas_dlq_dir(&spill_ticks, &url_503, &client, &view).await;
        let len_after_round_2 = fs::metadata(&bf_path)
            .expect("below-floor file still exists")
            .len();
        assert_eq!(
            len_after_round_2, len_after_round_1,
            "Wave 45: retry round must NOT amplify .below-floor-lines"
        );

        #[cfg(unix)]
        {
            let target = tmp_dir.join("secret.txt");
            fs::write(&target, b"do not follow").expect("write target");
            let sym = tmp_dir.join("dlq_sym.ndjson");
            std::os::unix::fs::symlink(&target, &sym).expect("symlink");
            assert!(
                open_regular_cas_dlq_read(&sym).is_err(),
                "O_NOFOLLOW must reject symlink CAS DLQ files"
            );

            let fifo = tmp_dir.join("dlq_fifo.ndjson");
            crate::test_fifo::create_fifo(&fifo).expect("create fifo");
            assert!(
                open_regular_cas_dlq_read(&fifo).is_err(),
                "O_NONBLOCK + is_file must reject FIFO CAS DLQ files without hanging"
            );
        }

        forget_cas_dlq_resume_offset(&path);
        cas_dlq_reset_quarantine_streak();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_wave50_cas_dlq_clear_stopped_refused_sparse_oversize_and_below_floor_fifo() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "tv-w50-cas-dlq-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("mkdir tmp");

        // 1. `CasDlqResumeStore::clear_stopped_refused`: empty store no-op, then
        //    removes entries whose `refused_status` tripped the streak while keeping others.
        let mut streak = QuarantineStreak::default();
        assert!(!streak.record(400));
        assert!(!streak.record(400));
        assert!(streak.record(400));
        assert!(streak.stopped_for(400));

        let mut store = CasDlqResumeStore::default();
        store.clear_stopped_refused(streak);
        let p_stopped = tmp_dir.join("stopped_400.ndjson");
        let p_other = tmp_dir.join("other_422.ndjson");
        let p_clean = tmp_dir.join("clean.ndjson");
        store.set(
            &p_stopped,
            CasDlqResumeState {
                offset: 128,
                refused_status: Some(400),
                ..CasDlqResumeState::default()
            },
        );
        store.set(
            &p_other,
            CasDlqResumeState {
                offset: 64,
                refused_status: Some(422),
                ..CasDlqResumeState::default()
            },
        );
        store.set(
            &p_clean,
            CasDlqResumeState {
                offset: 32,
                refused_status: None,
                ..CasDlqResumeState::default()
            },
        );
        store.clear_stopped_refused(streak);
        assert_eq!(store.get(&p_stopped).offset, 0);
        assert_eq!(store.get(&p_other).offset, 64);
        assert_eq!(store.get(&p_clean).offset, 32);

        // 2. `open_regular_cas_dlq_read`: sparse oversize (`MAX + 1`) rejected with InvalidData,
        //    and Unix FIFO rejected with InvalidInput.
        let oversize = tmp_dir.join("sparse_oversize.ndjson");
        let f = fs::File::create(&oversize).expect("create sparse file");
        f.set_len(CAS_DLQ_REPLAY_MAX_FILE_BYTES + 1)
            .expect("extend sparse file past cap");
        drop(f);
        let err = open_regular_cas_dlq_read(&oversize)
            .expect_err("sparse file past CAS_DLQ_REPLAY_MAX_FILE_BYTES must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        #[cfg(unix)]
        {
            let fifo = tmp_dir.join("open_read_fifo.ndjson");
            crate::test_fifo::create_fifo(&fifo).expect("create fifo");
            let err = open_regular_cas_dlq_read(&fifo)
                .expect_err("FIFO must fail open_regular_cas_dlq_read");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }

        // 3. `append_below_floor_cas_dlq_block` empty payload and `flush_below_floor_cas_dlq_buf`
        //    empty + Unix FIFO failure path.
        let cas_dir = tmp_dir.join("cas_dlq");
        let src_path = cas_dir.join("replaying/cas_v1-wave50.ndjson");
        assert!(append_below_floor_cas_dlq_block(&cas_dir, &src_path, b"").is_ok());

        let mut empty_buf = Vec::new();
        assert!(flush_below_floor_cas_dlq_buf(
            &cas_dir,
            &src_path,
            &mut empty_buf
        ));

        #[cfg(unix)]
        {
            let q_dir = cas_dir.join(CAS_DLQ_QUARANTINE_SUBDIR);
            fs::create_dir_all(&q_dir).expect("mkdir quarantine");
            let fifo_dst = q_dir.join("cas_v1-wave50.ndjson.below-floor-lines");
            crate::test_fifo::create_fifo(&fifo_dst).expect("create below-floor fifo");
            let _fifo_reader = {
                use std::os::unix::fs::OpenOptionsExt as _;
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_dst)
                    .expect("open nonblocking reader on below-floor fifo")
            };
            let mut non_empty = b"{\"line\":1}\n".to_vec();
            assert!(
                !flush_below_floor_cas_dlq_buf(&cas_dir, &src_path, &mut non_empty),
                "flush_below_floor_cas_dlq_buf must fail closed against FIFO target"
            );
            assert!(
                !non_empty.is_empty(),
                "failed below-floor flush must not clear buffered lines"
            );
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
