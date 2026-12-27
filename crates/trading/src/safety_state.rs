//! Crash-safe daily persistence for [`RiskEngine`], [`OrderBudget`], and active
//! [`ManagedOrder`]s.
//!
//! # Why this exists
//! Previously, `RiskEngine` (daily P&L, open positions, daily-loss halt latch),
//! `OrderBudget` (SEBI/broker 250/min, 1,000/hr, 7,000/day counters), and open
//! `ManagedOrder`s lived solely in RAM. A crash, OOM kill, `panic = "abort"`,
//! or mid-day deploy silently wiped the daily-loss halt latch, positions, and
//! daily order budget.
//!
//! # Integrity, durability, and latency contract
//! - **Format:** `TVSAFETY1 <64-lower-hex-sha256>\n<compact JSON>\n`
//! - **Size cap:** [`MAX_STATE_FILE_BYTES`] (16 MiB) enforced before allocating.
//! - **Symlink guard:** `symlink_metadata` refuses symlinks and non-regular files.
//! - **Atomic write:** `<file>.<pid>.<seq>.tmp` (`0o600` on Unix) -> `write_all`
//!   -> `sync_all` -> epoch-fenced `rename` -> parent directory `sync_all`.
//! - **Fail-closed on corruption:** A corrupted, truncated, tampered, or
//!   schema-mismatched file returns [`SafetyLoadOutcome::Corrupt`]. The caller
//!   halts BOTH [`RiskEngine`] (`RiskBreach::CorruptSafetyState`, never cleared
//!   by `reset_daily`) and [`OrderManagementSystem`] (`"CORRUPT_STATE"` +
//!   exhausted daily `OrderBudget`) and does NOT spawn a writer so the corrupt
//!   file is preserved intact for forensic inspection.
//! - **O(1) hot path / zero Tokio-worker disk I/O:** [`SafetyStateWriter`] runs
//!   a single dedicated OS thread (`tv-safety-state`) fed by a 1-slot coalescing
//!   `Condvar` hand-off (`publish` overwrites the pending slot in O(1) and never
//!   touches disk on the calling thread), retains failed checkpoints across
//!   transient ENOSPC/I/O errors for retry with backoff, and fences renames on a
//!   process-wide monotonic writer epoch so a detached thread from a respawned
//!   runtime can never clobber a newer writer's checkpoint.

// O(1) EXEMPT: begin — cold-path boot load (spawn_blocking) and dedicated tv-safety-state OS thread (never runs on tick/order hot path)

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::{error, info, warn};

use crate::oms::rate_limiter::OrderBudgetSnapshot;
use crate::oms::types::ManagedOrder;
use crate::risk::engine::RiskAlertSink;
use crate::risk::types::{PositionInfo, RiskBreach};

/// Default on-disk checkpoint path (sibling to `data/state/evening-drain.state`).
pub const DEFAULT_SAFETY_STATE_PATH: &str = "data/state/trading-safety.state.json";

/// Wire framing magic prefix followed by 64 lowercase SHA-256 hex chars and `\n`.
const MAGIC_PREFIX: &str = "TVSAFETY1 ";
/// Current schema version.
pub const SAFETY_STATE_SCHEMA_VERSION: u32 = 1;
/// Hard ceiling on file size read from / written to disk (16 MiB DoS cap,
/// sized to hold full 25K active orders + 25K positions + aliases).
const MAX_STATE_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Bounded flush wait on graceful shutdown (`Drop`), in milliseconds.
const DROP_FLUSH_TIMEOUT_MS: u64 = 500;
/// Bounded wait when flushing the last snapshot on graceful shutdown (`Drop`).
const DROP_FLUSH_TIMEOUT: Duration = Duration::from_millis(DROP_FLUSH_TIMEOUT_MS);
/// First retry delay after a checkpoint write error, in seconds. It doubles
/// after every further failure, up to [`WRITE_RETRY_MAX_FACTOR`] times this.
const WRITE_RETRY_INTERVAL_SECS: u64 = 5;
/// First retry delay after a checkpoint write error.
const WRITE_RETRY_INTERVAL: Duration = Duration::from_secs(WRITE_RETRY_INTERVAL_SECS);
/// Longest retry delay, as a multiple of the first one (60 s in production).
const WRITE_RETRY_MAX_FACTOR: u32 = 12;

/// How long writes must have worked before a new failure is a new event with
/// its own Critical message (noise lock §2.26 row 5). A disk hovering at full
/// fails, works and fails again within seconds.
const ALERT_REARM_AFTER: Duration = Duration::from_secs(5 * 60);

/// Monotonic sequence suffix for collision-free atomic temp file names.
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
/// Per-canonical-path writer epoch + serialization lock fencing detached
/// shutdown threads from clobbering a freshly respawned writer's newer
/// checkpoint for the same file (whether addressed via relative path, `.`/`..`,
/// or a symlinked parent directory).
static PATH_WRITER_EPOCHS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<PathBuf, Arc<Mutex<u64>>>>,
> = std::sync::OnceLock::new();

/// Resolves a stable canonical epoch-map key for `path` even when the target
/// file (or intermediate parent directories) do not exist yet, so relative
/// paths, `.`/`..` segments, and symlinked parent directories map to the exact
/// same epoch lock.
///
/// Only parent/ancestor directories are canonicalized — never the final file
/// component itself — so target-file symlink refusal in `symlink_metadata` is
/// preserved intact.
fn canonical_epoch_key(path: &Path) -> PathBuf {
    let normalized = if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    };
    if let (Some(parent), Some(file_name)) = (normalized.parent(), normalized.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            return canon_parent.join(file_name);
        }
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        tail.push(file_name.to_os_string());
        let mut cursor = parent;
        let mut reached_relative_root = false;
        loop {
            if let Ok(canon) = fs::canonicalize(cursor) {
                let mut out = canon;
                for comp in tail.into_iter().rev() {
                    out.push(comp);
                }
                return out;
            }
            match cursor.file_name() {
                Some(name) => {
                    tail.push(name.to_os_string());
                    match cursor.parent() {
                        Some(p) if !p.as_os_str().is_empty() => cursor = p,
                        _ => {
                            reached_relative_root = true;
                            break;
                        }
                    }
                }
                None => break,
            }
        }
        if normalized.is_relative()
            && let Ok(canon_cwd) = fs::canonicalize(".")
        {
            if reached_relative_root {
                let mut out = canon_cwd;
                for comp in tail.into_iter().rev() {
                    out.push(comp);
                }
                return out;
            }
            return canon_cwd.join(&normalized);
        }
    }
    normalized
}

fn path_epoch_lock(path: &Path) -> Arc<Mutex<u64>> {
    let key = canonical_epoch_key(path);
    let map = PATH_WRITER_EPOCHS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = match map.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(0))))
}

fn next_path_writer_epoch(path: &Path) -> u64 {
    let lock = path_epoch_lock(path);
    let mut guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard = guard.wrapping_add(1);
    *guard
}

// ---------------------------------------------------------------------------
// Serializable snapshots
// ---------------------------------------------------------------------------

/// Serializable position entry for composite `(security_id, exchange_segment)` key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionSnapshotEntry {
    pub security_id: u64,
    pub exchange_segment: ExchangeSegment,
    pub info: PositionInfo,
    /// The last market price seen for an open position, so a restart does
    /// not count its loss as zero. `None` for a flat or never priced row, and
    /// for a file an earlier build wrote.
    #[serde(default)]
    pub mark_price: Option<f64>,
}

/// Serializable checkpoint of [`crate::risk::engine::RiskEngine`] daily state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskSafetySnapshot {
    pub total_realized_pnl: f64,
    pub halted: bool,
    pub halt_reason: Option<RiskBreach>,
    pub positions: Vec<PositionSnapshotEntry>,
    /// Today's charge books; empty in a file written before they existed.
    #[serde(default)]
    pub charges: crate::charges::ledger::ChargeSnapshot,
}

/// Serializable checkpoint of an active OMS halt latch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmsHaltSnapshot {
    pub cause: String,
    pub detail: String,
    pub at_epoch_us: i64,
}

/// Serializable checkpoint of [`crate::oms::engine::OrderManagementSystem`] safety state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OmsSafetySnapshot {
    pub order_budget: OrderBudgetSnapshot,
    pub paper_order_counter: u64,
    pub halt: Option<OmsHaltSnapshot>,
    pub active_orders: Vec<ManagedOrder>,
    /// Active broker `order_no` -> canonical `order_id` aliases so post-crash
    /// updates carrying a broker-reassigned `order_no` still resolve cleanly.
    #[serde(default)]
    pub order_no_aliases: Vec<(String, String)>,
    /// Correlation IDs shared across multiple sliced orders so even if all but
    /// one slice finished terminal before a restart, late broker WS frames for a
    /// finished slice never alias onto the remaining active slice.
    #[serde(default)]
    pub multi_slice_correlations: Vec<String>,
    /// Sparse booked-fill baselines `(order_id, booked_qty, booked_avg_price)`
    /// for active orders carrying an unbooked sub-lot remainder across restarts
    /// so post-restart VWAP slice pricing stays exact. Backward-compatible.
    #[serde(default)]
    pub booked_baselines: Vec<(String, i64, f64)>,
}

/// Complete crash-safe trading safety checkpoint written atomically to disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradingSafetyState {
    pub schema_version: u32,
    pub ist_day_ordinal: i64,
    pub reset_epoch: i64,
    pub saved_at_epoch_secs: u64,
    pub risk: RiskSafetySnapshot,
    pub oms: OmsSafetySnapshot,
}

/// Outcome of loading [`TradingSafetyState`] at boot.
#[derive(Debug, Clone, PartialEq)]
pub enum SafetyLoadOutcome {
    /// No checkpoint file exists yet (clean first boot or fresh directory).
    Absent,
    /// Valid SHA-256 verified checkpoint loaded from disk.
    Loaded(Box<TradingSafetyState>),
    /// File exists but failed symlink, size, SHA-256, JSON, or schema checks.
    /// Caller MUST fail closed (halt both RiskEngine and OMS) and preserve file.
    Corrupt { reason: String },
}

/// Internal classification of an atomic checkpoint write failure.
#[derive(Debug, PartialEq, Eq)]
enum WriteError {
    /// A newer [`SafetyStateWriter`] epoch superseded this detached thread
    /// before `fs::rename`; temp file was removed and the old writer must exit.
    Superseded,
    /// Encoding, symlink, size, I/O, fsync, or rename failure (retried on ENOSPC).
    Failed(String),
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    )
))]
const UNIX_O_NOFOLLOW: i32 = 0x8000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0x20000;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NOFOLLOW: i32 = 0x100;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0;

#[cfg(target_os = "linux")]
const UNIX_O_NONBLOCK: i32 = 0x800;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NONBLOCK: i32 = 0x4;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0;

// ---------------------------------------------------------------------------
// Pure SHA-256 framing
// ---------------------------------------------------------------------------

fn sha256_hex(payload: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(payload);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

// TEST-EXEMPT: tested by test_wave42_restore_safety_state_evaluates_loss_halt_and_rejects_zero_avg_entry
pub(crate) fn validate_state_semantics(state: &TradingSafetyState) -> Result<(), String> {
    use crate::oms::engine::OrderManagementSystem;
    use crate::risk::engine::RiskEngine;
    use std::collections::{HashMap, HashSet};

    if state.schema_version != SAFETY_STATE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {} (expected {})",
            state.schema_version, SAFETY_STATE_SCHEMA_VERSION
        ));
    }
    if !state.risk.total_realized_pnl.is_finite() {
        return Err("non-finite risk.total_realized_pnl".to_owned());
    }
    // Mirror `RiskEngine::restore_safety_state`: when `on_fill` tripped
    // `PositionCapacityExhausted` on the (MAX+1)th distinct instrument, it kept
    // that real filled position in the book and halted with a non-resumable
    // breach (replacing any prior `ManualHalt`). Grant the 2x cap ONLY for
    // non-resumable halts so resuming `ManualHalt` can never produce an
    // unsaveable > MAX_TRACKED_POSITIONS book.
    let max_positions = if state
        .risk
        .halt_reason
        .is_some_and(|r| r != RiskBreach::ManualHalt)
    {
        RiskEngine::MAX_TRACKED_POSITIONS.saturating_mul(2)
    } else {
        RiskEngine::MAX_TRACKED_POSITIONS
    };
    if state.risk.positions.len() > max_positions {
        return Err("risk.positions exceeds MAX_TRACKED_POSITIONS".to_owned());
    }
    let mut seen_positions: HashSet<(u64, ExchangeSegment)> =
        HashSet::with_capacity(state.risk.positions.len());
    for entry in &state.risk.positions {
        if !seen_positions.insert((entry.security_id, entry.exchange_segment)) {
            return Err(format!(
                "duplicate position key ({}, {:?}) in risk.positions",
                entry.security_id, entry.exchange_segment
            ));
        }
        if !entry.info.avg_entry_price.is_finite()
            || !entry.info.realized_pnl.is_finite()
            || entry.info.avg_entry_price < 0.0
            || entry.info.avg_entry_price > RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
        {
            return Err(format!(
                "invalid position floats for security_id={}",
                entry.security_id
            ));
        }
        if entry.info.net_lots != 0 && entry.info.avg_entry_price <= 0.0 {
            return Err(format!(
                "non-flat position has non-positive avg_entry_price for security_id={}",
                entry.security_id
            ));
        }
        if let Some(mark) = entry.mark_price
            && (!mark.is_finite() || mark <= 0.0 || mark > RiskEngine::MAX_PLAUSIBLE_MARK_PRICE)
        {
            return Err(format!(
                "invalid non-finite, non-positive, or implausible mark_price for security_id={}",
                entry.security_id
            ));
        }
        if entry.info.net_lots != 0 && entry.info.lot_size == 0 {
            return Err(format!(
                "non-flat position has zero lot_size for security_id={}",
                entry.security_id
            ));
        }
    }
    let mut seen_charge_keys: HashSet<(u64, ExchangeSegment)> =
        HashSet::with_capacity(state.risk.charges.rows.len());
    for row in &state.risk.charges.rows {
        if !seen_charge_keys.insert((row.security_id, row.segment)) {
            return Err(format!(
                "duplicate charge snapshot row ({}, {:?})",
                row.security_id, row.segment
            ));
        }
        if !row.rates.is_sane() {
            return Err(format!(
                "invalid option rates in charge snapshot for security_id={}",
                row.security_id
            ));
        }
        if !row.totals.is_sane()
            || row.exit_paise < 0
            || (row.totals.buy_units == row.totals.sell_units && row.exit_paise != 0)
            || crate::charges::bill::day_bill(&row.rates, &row.totals).is_none()
        {
            return Err(format!(
                "invalid charge snapshot row for security_id={}",
                row.security_id
            ));
        }
    }
    if state.oms.paper_order_counter == u64::MAX {
        return Err("oms.paper_order_counter exhausted at u64::MAX".to_owned());
    }
    if state.oms.active_orders.len() > OrderManagementSystem::MAX_TRACKED_ORDERS {
        return Err("oms.active_orders exceeds MAX_TRACKED_ORDERS".to_owned());
    }
    if state.oms.order_no_aliases.len() > OrderManagementSystem::MAX_TRACKED_ORDER_ALIASES {
        return Err("oms.order_no_aliases exceeds MAX_TRACKED_ORDER_ALIASES".to_owned());
    }
    if state.oms.booked_baselines.len() > OrderManagementSystem::MAX_TRACKED_ORDERS {
        return Err("oms.booked_baselines exceeds MAX_TRACKED_ORDERS".to_owned());
    }
    let mut seen_orders: HashMap<&str, (i64, u32)> =
        HashMap::with_capacity(state.oms.active_orders.len());
    for order in &state.oms.active_orders {
        if order.order_id.is_empty() || order.is_terminal() {
            return Err("invalid or terminal order in oms.active_orders".to_owned());
        }
        if seen_orders
            .insert(order.order_id.as_str(), (order.traded_qty, order.lot_size))
            .is_some()
        {
            return Err(format!(
                "duplicate order_id {} in oms.active_orders",
                order.order_id
            ));
        }
        // Tolerate broker overfills (`traded_qty > quantity`) so an exchange
        // fill anomaly cannot permanently block checkpoint persistence; only
        // negative `traded_qty` is impossible.
        if order.lot_size == 0 || order.quantity <= 0 || order.traded_qty < 0 {
            return Err(format!(
                "invalid order quantity/lot_size for order_id={}",
                order.order_id
            ));
        }
        if !order.price.is_finite()
            || !order.trigger_price.is_finite()
            || !order.avg_traded_price.is_finite()
            || order.price < 0.0
            || order.trigger_price < 0.0
            || order.avg_traded_price < 0.0
        {
            return Err(format!(
                "invalid order floats for order_id={}",
                order.order_id
            ));
        }
    }
    let mut seen_aliases: HashSet<&str> = HashSet::with_capacity(state.oms.order_no_aliases.len());
    for (alias, canonical) in &state.oms.order_no_aliases {
        if alias.is_empty() || canonical.is_empty() {
            return Err("empty alias or canonical order_id in oms.order_no_aliases".to_owned());
        }
        if alias == canonical {
            return Err(format!("self-loop alias {alias} in oms.order_no_aliases"));
        }
        if !seen_aliases.insert(alias.as_str()) {
            return Err(format!("duplicate alias {alias} in oms.order_no_aliases"));
        }
        if seen_orders.contains_key(alias.as_str()) {
            return Err(format!(
                "alias {alias} collides with active order_id in oms.order_no_aliases"
            ));
        }
        if !seen_orders.contains_key(canonical.as_str()) {
            return Err(format!(
                "dangling alias {alias} -> {canonical} in oms.order_no_aliases"
            ));
        }
    }
    let mut seen_baselines: HashSet<&str> =
        HashSet::with_capacity(state.oms.booked_baselines.len());
    for (order_id, booked_qty, booked_avg) in &state.oms.booked_baselines {
        if order_id.is_empty() || !seen_baselines.insert(order_id.as_str()) {
            return Err("empty or duplicate order_id in oms.booked_baselines".to_owned());
        }
        let Some(&(traded_qty, lot_size)) = seen_orders.get(order_id.as_str()) else {
            return Err(format!(
                "dangling order_id {order_id} in oms.booked_baselines"
            ));
        };
        let lot = i64::from(lot_size.max(1));
        if traded_qty <= 0
            || traded_qty % lot == 0
            || *booked_qty != (traded_qty / lot).saturating_mul(lot)
            || !booked_avg.is_finite()
            || *booked_avg < 0.0
            || *booked_avg > RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
            || (*booked_qty > 0 && *booked_avg <= 0.0)
        {
            return Err(format!(
                "invalid booked baseline ({booked_qty}, {booked_avg}) for order_id={order_id}"
            ));
        }
    }
    if state.oms.multi_slice_correlations.len() > crate::oms::idempotency::MAX_TRACKED_CORRELATIONS
    {
        return Err("oms.multi_slice_correlations exceeds MAX_TRACKED_CORRELATIONS".to_owned());
    }
    for corr in &state.oms.multi_slice_correlations {
        if corr.is_empty()
            || corr.len() > tickvault_common::constants::DHAN_CORRELATION_ID_MAX_LENGTH
        {
            return Err(
                "empty or over-long correlation_id in oms.multi_slice_correlations".to_owned(),
            );
        }
    }
    Ok(())
}

/// Serializes `state` into the SHA-256 framed wire format:
/// `TVSAFETY1 <64-hex-sha256>\n<compact JSON>\n`.
///
/// # Errors
/// Returns an error if semantic validation fails or JSON encoding fails.
fn encode_framed_safety_state(state: &TradingSafetyState) -> Result<Vec<u8>, String> {
    validate_state_semantics(state)?;
    let json = serde_json::to_string(state).map_err(|e| format!("json encode failed: {e}"))?;
    let digest = sha256_hex(json.as_bytes());
    let mut bytes = Vec::with_capacity(MAGIC_PREFIX.len() + 64 + 1 + json.len() + 1);
    bytes.extend_from_slice(MAGIC_PREFIX.as_bytes());
    bytes.extend_from_slice(digest.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(json.as_bytes());
    bytes.push(b'\n');
    Ok(bytes)
}

/// Verifies framing, SHA-256 digest, JSON syntax, and finite-float/schema
/// invariants before returning the decoded [`TradingSafetyState`].
///
/// # Errors
/// Returns a descriptive reason string on any corruption or tampering.
fn decode_framed_safety_state(bytes: &[u8]) -> Result<TradingSafetyState, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("invalid utf-8: {e}"))?;
    let Some(newline_pos) = text.find('\n') else {
        return Err("missing header newline".to_owned());
    };
    let header = &text[..newline_pos];
    let rest = &text[newline_pos + 1..];
    let Some(expected_hex) = header.strip_prefix(MAGIC_PREFIX) else {
        return Err("missing or invalid TVSAFETY1 magic header".to_owned());
    };
    if expected_hex.len() != 64
        || !expected_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("malformed sha256 hex header".to_owned());
    }
    let Some(payload) = rest.strip_suffix('\n') else {
        return Err("missing trailing newline (truncated write)".to_owned());
    };
    if payload.contains('\n') {
        return Err("unexpected embedded newline in payload".to_owned());
    }
    let actual_hex = sha256_hex(payload.as_bytes());
    if actual_hex != expected_hex {
        return Err("sha256 digest mismatch (file corrupted or tampered)".to_owned());
    }
    let state: TradingSafetyState =
        serde_json::from_str(payload).map_err(|e| format!("json decode failed: {e}"))?;
    validate_state_semantics(&state)?;
    Ok(state)
}

// ---------------------------------------------------------------------------
// Atomic disk I/O (blocking — run at boot via spawn_blocking or on writer thread)
// ---------------------------------------------------------------------------

/// Loads and verifies a [`TradingSafetyState`] checkpoint from `path`.
///
/// Hardened against symlink/TOCTOU attacks via Unix `O_NOFOLLOW | O_NONBLOCK`
/// followed by FD `fstat` (`file.metadata()`) regular-file check and bounded
/// `.take(MAX_STATE_FILE_BYTES + 1)` read.
///
/// Never returns `Err`; classifies cleanly into `Absent`, `Loaded`, or `Corrupt`
/// so callers handle missing vs corrupted files deterministically.
#[must_use]
pub fn load_safety_state(path: &Path) -> SafetyLoadOutcome {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(UNIX_O_NOFOLLOW | UNIX_O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return SafetyLoadOutcome::Absent;
        }
        Err(err) => {
            return SafetyLoadOutcome::Corrupt {
                reason: format!("open failed (symlink/non-regular/io): {err}"),
            };
        }
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            return SafetyLoadOutcome::Corrupt {
                reason: format!("fstat failed: {err}"),
            };
        }
    };
    if !meta.file_type().is_file() {
        return SafetyLoadOutcome::Corrupt {
            reason: "safety state path is a symlink or non-regular file".to_owned(),
        };
    }
    if meta.len() > MAX_STATE_FILE_BYTES {
        return SafetyLoadOutcome::Corrupt {
            reason: format!(
                "safety state file exceeds {} byte cap ({} bytes)",
                MAX_STATE_FILE_BYTES,
                meta.len()
            ),
        };
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(4096));
    let mut limited = file.take(MAX_STATE_FILE_BYTES.saturating_add(1));
    if let Err(err) = limited.read_to_end(&mut buf) {
        return SafetyLoadOutcome::Corrupt {
            reason: format!("read failed: {err}"),
        };
    }
    if (buf.len() as u64) > MAX_STATE_FILE_BYTES {
        return SafetyLoadOutcome::Corrupt {
            reason: format!("safety state grew past {MAX_STATE_FILE_BYTES} byte cap during read"),
        };
    }
    match decode_framed_safety_state(&buf) {
        Ok(state) => SafetyLoadOutcome::Loaded(Box::new(state)),
        Err(reason) => SafetyLoadOutcome::Corrupt { reason },
    }
}

/// Writes `state` atomically to `path` using a sibling temp file (`0o600` on
/// Unix), `sync_all`, optional epoch-fenced atomic `rename`, and parent
/// directory `sync_all`.
fn write_safety_state_atomic_fenced(
    path: &Path,
    state: &TradingSafetyState,
    expected_epoch: Option<u64>,
) -> Result<(), WriteError> {
    let epoch_lock = path_epoch_lock(path);
    // Fast pre-check before serializing/writing a temp file: if a newer writer
    // has already been spawned for this canonical path, abort immediately.
    if let Some(epoch) = expected_epoch {
        let current = match epoch_lock.lock() {
            Ok(g) => *g,
            Err(poisoned) => *poisoned.into_inner(),
        };
        if current != epoch {
            return Err(WriteError::Superseded);
        }
    }

    let encoded = encode_framed_safety_state(state).map_err(WriteError::Failed)?;
    if (encoded.len() as u64) > MAX_STATE_FILE_BYTES {
        return Err(WriteError::Failed(format!(
            "encoded safety state ({} bytes) exceeds {} byte cap",
            encoded.len(),
            MAX_STATE_FILE_BYTES
        )));
    }
    // Refuse replacing a symlink target.
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(WriteError::Failed(
            "refusing to overwrite non-regular/symlink safety state path".to_owned(),
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| WriteError::Failed(format!("create_dir_all failed: {e}")))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| WriteError::Failed("safety state path has no valid file name".to_owned()))?;
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let mut open_opts = OpenOptions::new();
    open_opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.mode(0o600);
    }

    let mut tmp_file = open_opts
        .open(&tmp_path)
        .map_err(|e| WriteError::Failed(format!("create tmp file failed: {e}")))?;

    let write_res = tmp_file
        .write_all(&encoded)
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if let Err(err) = write_res {
        if let Err(rm_err) = fs::remove_file(&tmp_path) {
            // APPROVED: best-effort orphan tmp cleanup; primary write error is already returned to caller
            warn!(?rm_err, path = %tmp_path.display(), "safety state tmp cleanup failed");
        }
        return Err(WriteError::Failed(format!("tmp write/fsync failed: {err}")));
    }

    // TOCTOU-free critical section: hold the per-canonical-path epoch mutex
    // across BOTH the epoch verification AND `fs::rename` (as well as the
    // symlink guard). Because `next_path_writer_epoch` also acquires this exact
    // mutex before bumping the epoch, a detached/stale writer can NEVER pass
    // the epoch check and then rename over a newer writer's checkpoint.
    {
        let epoch_guard = match epoch_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(epoch) = expected_epoch
            && *epoch_guard != epoch
        {
            drop(epoch_guard);
            if let Err(rm_err) = fs::remove_file(&tmp_path) {
                // APPROVED: best-effort orphan tmp cleanup on superseded writer exit
                warn!(?rm_err, path = %tmp_path.display(), "superseded safety state tmp cleanup failed");
            }
            return Err(WriteError::Superseded);
        }
        if let Ok(meta) = fs::symlink_metadata(path)
            && !meta.file_type().is_file()
        {
            drop(epoch_guard);
            if let Err(rm_err) = fs::remove_file(&tmp_path) {
                // APPROVED: best-effort orphan tmp cleanup when target became symlink
                warn!(?rm_err, path = %tmp_path.display(), "safety state tmp cleanup after symlink check failed");
            }
            return Err(WriteError::Failed(
                "refusing to overwrite non-regular/symlink safety state path".to_owned(),
            ));
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            drop(epoch_guard);
            if let Err(rm_err) = fs::remove_file(&tmp_path) {
                // APPROVED: best-effort orphan tmp cleanup after rename failed; primary rename error is returned and escalated via coded error!
                warn!(?rm_err, path = %tmp_path.display(), "safety state tmp cleanup after rename err failed");
            }
            return Err(WriteError::Failed(format!("atomic rename failed: {err}")));
        }
    }

    // Best-effort parent directory fsync so the directory entry survives power loss.
    if let Ok(dir_file) = File::open(parent)
        && let Err(err) = dir_file.sync_all()
    {
        // APPROVED: best-effort directory metadata sync after file write+sync_all+atomic rename already succeeded
        warn!(?err, dir = %parent.display(), "safety state parent dir fsync failed");
    }

    Ok(())
}

#[cfg(test)]
fn write_safety_state_atomic(path: &Path, state: &TradingSafetyState) -> Result<(), String> {
    write_safety_state_atomic_fenced(path, state, None).map_err(|e| match e {
        WriteError::Superseded => "superseded".to_owned(),
        WriteError::Failed(msg) => msg,
    })
}

// ---------------------------------------------------------------------------
// Dedicated O(1) non-blocking coalescing background writer (`tv-safety-state`)
// ---------------------------------------------------------------------------

struct WriterSlot {
    latest: Option<TradingSafetyState>,
    in_flight: bool,
    has_pending_retry: bool,
    shutdown: bool,
    write_ok_count: u64,
    write_err_count: u64,
}

/// Non-blocking 1-slot coalescing persistence writer backed by a single OS thread
/// (`tv-safety-state`). Calling [`Self::publish`] never performs disk I/O on
/// the caller's thread (safe for Tokio workers and single-owner order loops).
pub struct SafetyStateWriter {
    shared: Arc<(Mutex<WriterSlot>, Condvar)>,
    write_failed_latch: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SafetyStateWriter {
    /// Spawns the dedicated `tv-safety-state` writer thread for `path` without
    /// an external alert sink (suitable for unit tests and standalone callers).
    ///
    /// # Errors
    /// Returns an error if OS thread spawning fails (caller must fail closed).
    pub fn spawn(path: PathBuf) -> Result<Self, String> {
        Self::spawn_with_alert_sink(path, None)
    }

    /// Spawns the dedicated `tv-safety-state` writer thread for `path` with an
    /// optional [`RiskAlertSink`] paged (edge-latched) if checkpoint writes fail.
    ///
    /// # Errors
    /// Returns an error if OS thread spawning fails (caller must fail closed).
    pub fn spawn_with_alert_sink(
        path: PathBuf,
        alert_sink: Option<Arc<dyn RiskAlertSink>>,
    ) -> Result<Self, String> {
        Self::spawn_inner(path, alert_sink, WRITE_RETRY_INTERVAL, ALERT_REARM_AFTER)
    }

    fn spawn_inner(
        path: PathBuf,
        alert_sink: Option<Arc<dyn RiskAlertSink>>,
        retry_interval: Duration,
        alert_rearm_after: Duration,
    ) -> Result<Self, String> {
        // Zero-baseline counter registration (first-sample delta discipline).
        metrics::counter!("tv_safety_state_writes_total", "outcome" => "ok").absolute(0);
        metrics::counter!("tv_safety_state_writes_total", "outcome" => "err").absolute(0);

        let epoch = next_path_writer_epoch(&path);
        let shared = Arc::new((
            Mutex::new(WriterSlot {
                latest: None,
                in_flight: false,
                has_pending_retry: false,
                shutdown: false,
                write_ok_count: 0,
                write_err_count: 0,
            }),
            Condvar::new(),
        ));
        let write_failed_latch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_shared = Arc::clone(&shared);
        let worker_latch = Arc::clone(&write_failed_latch);
        let handle = thread::Builder::new()
            .name("tv-safety-state".to_owned())
            .spawn(move || {
                writer_loop_with_retry(
                    &path,
                    &worker_shared,
                    &worker_latch,
                    epoch,
                    alert_sink.as_deref(),
                    retry_interval,
                    alert_rearm_after,
                );
            })
            .map_err(|e| format!("failed to spawn tv-safety-state thread: {e}"))?;
        Ok(Self {
            shared,
            write_failed_latch,
            thread: Some(handle),
        })
    }

    /// O(1) atomic flag: `true` from a failed runtime checkpoint write (e.g.
    /// ENOSPC / EIO) until the newest published snapshot is on disk again.
    /// Fail-closed: callers MUST halt new order placements while it is set, so
    /// unpersisted risk/OMS state cannot be reopened after a crash.
    #[must_use]
    pub fn has_write_failure(&self) -> bool {
        self.write_failed_latch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Publishes the latest safety snapshot for background atomic persistence.
    /// Strictly O(1) (overwrites any un-started pending slot); zero disk I/O.
    pub fn publish(&self, state: TradingSafetyState) {
        let (lock, cv) = &*self.shared;
        let mut slot = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.latest = Some(state);
        cv.notify_all();
    }

    /// Blocks up to `timeout` waiting for any pending or in-flight checkpoint
    /// write to reach disk. Call only off Tokio workers (or during shutdown).
    fn flush_blocking(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut slot = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        while slot.latest.is_some() || slot.in_flight || slot.has_pending_retry {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_res = cv.wait_timeout(slot, remaining);
            slot = match wait_res {
                Ok((g, _)) => g,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        true
    }
}

impl Drop for SafetyStateWriter {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            slot.shutdown = true;
            cv.notify_all();
        }
        let flushed = self.flush_blocking(DROP_FLUSH_TIMEOUT);
        if let Some(handle) = self.thread.take() {
            if flushed {
                if let Err(err) = handle.join() {
                    warn!(?err, "tv-safety-state writer thread panicked during join");
                }
            } else {
                // Do not block indefinitely if disk/fsync is wedged past
                // DROP_FLUSH_TIMEOUT; detach the OS thread cleanly (fenced by
                // WRITER_EPOCH so it cannot clobber a respawned writer).
                warn!(
                    timeout_ms = DROP_FLUSH_TIMEOUT_MS,
                    "tv-safety-state did not finish flushing within shutdown budget — detaching writer thread"
                );
            }
        }
    }
}

fn writer_loop_with_retry(
    path: &Path,
    shared: &Arc<(Mutex<WriterSlot>, Condvar)>,
    write_failed_latch: &Arc<std::sync::atomic::AtomicBool>,
    epoch: u64,
    alert_sink: Option<&dyn RiskAlertSink>,
    retry_interval: Duration,
    alert_rearm_after: Duration,
) {
    let (lock, cv) = &**shared;
    let mut pending_retry: Option<TradingSafetyState> = None;
    let mut alerted_degraded = false;
    // The first good write since the last failure.
    let mut good_since: Option<Instant> = None;
    let max_backoff = retry_interval.saturating_mul(WRITE_RETRY_MAX_FACTOR);
    let mut backoff = retry_interval;
    // While writes fail, no write starts before this instant, a newly
    // published snapshot included; shutdown tries once more at once.
    let mut retry_at: Option<Instant> = None;

    loop {
        let next_state = {
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            loop {
                let wait = retry_at
                    .map(|at| at.saturating_duration_since(Instant::now()))
                    .filter(|left| !left.is_zero() && !slot.shutdown);
                if let Some(left) = wait {
                    slot = match cv.wait_timeout(slot, left) {
                        Ok((g, _)) => g,
                        Err(poisoned) => poisoned.into_inner().0,
                    };
                    continue;
                }
                // The newest snapshot wins; the failed one is only a fallback.
                let failed = pending_retry.take();
                slot.has_pending_retry = false;
                if let Some(state) = slot.latest.take().or(failed) {
                    slot.in_flight = true;
                    break Some(state);
                }
                if slot.shutdown {
                    break None;
                }
                slot = match cv.wait(slot) {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };

        let Some(state) = next_state else {
            break;
        };

        let write_result = write_safety_state_atomic_fenced(path, &state, Some(epoch));
        let mut fire_alert = false;
        let should_exit = {
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let exit = match write_result {
                Ok(()) => {
                    good_since.get_or_insert_with(Instant::now);
                    backoff = retry_interval;
                    retry_at = None;
                    // Safe again only once nothing newer is waiting: `publish`
                    // stores its snapshot under this same lock.
                    if slot.latest.is_none() {
                        write_failed_latch.store(false, std::sync::atomic::Ordering::Release);
                    }
                    slot.write_ok_count = slot.write_ok_count.saturating_add(1);
                    metrics::counter!("tv_safety_state_writes_total", "outcome" => "ok")
                        .increment(1);
                    false
                }
                Err(WriteError::Superseded) => {
                    warn!(
                        path = %path.display(),
                        epoch,
                        "tv-safety-state writer superseded by newer writer epoch — exiting without overwrite"
                    );
                    true
                }
                Err(WriteError::Failed(reason)) => {
                    slot.write_err_count = slot.write_err_count.saturating_add(1);
                    write_failed_latch.store(true, std::sync::atomic::Ordering::Release);
                    metrics::counter!("tv_safety_state_writes_total", "outcome" => "err")
                        .increment(1);
                    retry_at = Some(Instant::now() + backoff);
                    backoff = backoff.saturating_mul(2).min(max_backoff);
                    error!(
                        code = ErrorCode::RiskGapPreTrade.code_str(),
                        path = %path.display(),
                        reason = %reason,
                        "RISK-GAP-01: trading safety state checkpoint write FAILED — trading stays \
                         halted and the snapshot is kept and retried with backoff until a write succeeds"
                    );
                    let new_event = good_since
                        .take()
                        .is_some_and(|since| since.elapsed() >= alert_rearm_after);
                    if new_event || !alerted_degraded {
                        alerted_degraded = true;
                        fire_alert = true;
                    }
                    // Retain the failed snapshot for retry unless shutting down or
                    // a newer snapshot has already been queued.
                    if !slot.shutdown && slot.latest.is_none() {
                        pending_retry = Some(state);
                        slot.has_pending_retry = true;
                    }
                    false
                }
            };
            if !(fire_alert && alert_sink.is_some()) {
                slot.in_flight = false;
                cv.notify_all();
            }
            exit
        };
        // Invoke external alert callback AFTER dropping `Mutex<WriterSlot>` so a
        // slow or re-entrant sink can never stall `publish()` or deadlock the slot,
        // while keeping `slot.in_flight = true` across the callback so `Drop`
        // honors `DROP_FLUSH_TIMEOUT` instead of blocking indefinitely in `join()`.
        if fire_alert && let Some(sink) = alert_sink {
            struct ClearInFlight<'a>(&'a Mutex<WriterSlot>, &'a Condvar);
            impl Drop for ClearInFlight<'_> {
                fn drop(&mut self) {
                    let mut slot = match self.0.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    slot.in_flight = false;
                    self.1.notify_all();
                }
            }
            let _clear_in_flight = ClearInFlight(lock, cv);
            sink.fire_risk_halt("SafetyStateWriteFailed");
        }
        if should_exit {
            break;
        }
    }
    info!(path = %path.display(), "tv-safety-state writer thread exited cleanly");
}

// O(1) EXEMPT: end

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oms::rate_limiter::TierWindowSnapshot;
    use tickvault_common::order_types::{
        OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
    };

    fn sample_state() -> TradingSafetyState {
        TradingSafetyState {
            schema_version: SAFETY_STATE_SCHEMA_VERSION,
            ist_day_ordinal: 20_800,
            reset_epoch: 20_799,
            saved_at_epoch_secs: 1_796_200_000,
            risk: RiskSafetySnapshot {
                total_realized_pnl: -12_500.5,
                halted: true,
                halt_reason: Some(RiskBreach::MaxDailyLossExceeded),
                positions: vec![PositionSnapshotEntry {
                    security_id: 49_081,
                    exchange_segment: ExchangeSegment::NseFno,
                    info: PositionInfo {
                        net_lots: -2,
                        avg_entry_price: 155.25,
                        realized_pnl: -12_500.5,
                        lot_size: 75,
                    },
                    mark_price: Some(161.5),
                }],
                charges: Default::default(),
            },
            oms: OmsSafetySnapshot {
                order_budget: OrderBudgetSnapshot {
                    minute: TierWindowSnapshot {
                        used: 7,
                        window_start_secs: 1_796_199_980,
                    },
                    hour: TierWindowSnapshot {
                        used: 42,
                        window_start_secs: 1_796_198_000,
                    },
                    day: TierWindowSnapshot {
                        used: 188,
                        window_start_secs: 1_796_150_400,
                    },
                },
                paper_order_counter: 19,
                halt: Some(OmsHaltSnapshot {
                    cause: "DH-902".to_owned(),
                    detail: "broker account inactive".to_owned(),
                    at_epoch_us: 1_796_200_000_000_000,
                }),
                active_orders: vec![ManagedOrder {
                    order_id: "PAPER-19".to_owned(),
                    correlation_id: "corr-19".to_owned(),
                    security_id: 49_081,
                    exchange_segment: ExchangeSegment::NseFno,
                    transaction_type: TransactionType::Buy,
                    order_type: OrderType::Limit,
                    product_type: ProductType::Intraday,
                    validity: OrderValidity::Day,
                    quantity: 75,
                    price: 140.0,
                    trigger_price: 0.0,
                    status: OrderStatus::Pending,
                    traded_qty: 0,
                    avg_traded_price: 0.0,
                    lot_size: 75,
                    created_at_us: 1_796_199_000_000_000,
                    updated_at_us: 1_796_199_000_000_000,
                    needs_reconciliation: false,
                    modification_count: 0,
                }],
                order_no_aliases: vec![("DHAN-ALIAS-19".to_owned(), "PAPER-19".to_owned())],
                multi_slice_correlations: vec!["corr-slice-shared".to_owned()],
                booked_baselines: Vec::new(),
            },
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tv-safety-state-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn test_framed_encode_decode_roundtrip_and_corruption_permutations() {
        let state = sample_state();
        let encoded = encode_framed_safety_state(&state).expect("encode valid state");
        let decoded = decode_framed_safety_state(&encoded).expect("decode valid state");
        assert_eq!(decoded, state);

        // 1. Single-bit flip in JSON body -> SHA-256 mismatch.
        let mut flipped = encoded.clone();
        let mid = flipped.len() - 10;
        flipped[mid] ^= 0x01;
        assert!(decode_framed_safety_state(&flipped).is_err());

        // 2. Truncated file (missing trailing newline) -> rejected.
        let truncated = &encoded[..encoded.len() - 1];
        assert!(decode_framed_safety_state(truncated).is_err());

        // 3. Wrong magic prefix -> rejected.
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(decode_framed_safety_state(&bad_magic).is_err());

        // 4. Unsupported schema version -> rejected at encode & decode.
        let mut bad_schema = state.clone();
        bad_schema.schema_version = 99;
        assert!(encode_framed_safety_state(&bad_schema).is_err());

        // 5. Non-finite float / negative price / zero lot_size / negative traded_qty -> rejected.
        let mut nan_state = state.clone();
        nan_state.risk.total_realized_pnl = f64::NAN;
        assert!(encode_framed_safety_state(&nan_state).is_err());

        let mut zero_lot = state.clone();
        zero_lot.risk.positions[0].info.lot_size = 0;
        assert!(encode_framed_safety_state(&zero_lot).is_err());

        let mut neg_traded = state.clone();
        neg_traded.oms.active_orders[0].traded_qty = -1;
        assert!(encode_framed_safety_state(&neg_traded).is_err());

        let mut empty_alias = state.clone();
        empty_alias
            .oms
            .order_no_aliases
            .push((String::new(), "PAPER-19".to_owned()));
        assert!(encode_framed_safety_state(&empty_alias).is_err());

        let mut empty_multi_corr = state.clone();
        empty_multi_corr
            .oms
            .multi_slice_correlations
            .push(String::new());
        assert!(encode_framed_safety_state(&empty_multi_corr).is_err());

        let mut overlong_multi_corr = state.clone();
        overlong_multi_corr
            .oms
            .multi_slice_correlations
            .push("x".repeat(tickvault_common::constants::DHAN_CORRELATION_ID_MAX_LENGTH + 1));
        assert!(encode_framed_safety_state(&overlong_multi_corr).is_err());

        // 6. Broker overfill (`traded_qty > quantity`) is tolerated so an
        // exchange anomaly cannot permanently poison checkpoints.
        let mut overfill = state.clone();
        overfill.oms.active_orders[0].traded_qty = 150;
        let overfill_bytes = encode_framed_safety_state(&overfill).expect("overfill encodes");
        assert_eq!(
            decode_framed_safety_state(&overfill_bytes).expect("overfill decodes"),
            overfill
        );

        let mut terminal_order = state;
        terminal_order.oms.active_orders[0].status = OrderStatus::Traded;
        assert!(encode_framed_safety_state(&terminal_order).is_err());
    }

    #[test]
    fn test_load_safety_state_absent_valid_corrupt_oversize_symlink() {
        let dir = temp_dir("io");
        let path = dir.join("nested/trading-safety.state.json");

        // Absent returns Absent cleanly.
        assert_eq!(load_safety_state(&path), SafetyLoadOutcome::Absent);

        // Atomic write creates parent dir and roundtrips cleanly.
        let state = sample_state();
        write_safety_state_atomic(&path, &state).expect("atomic write");
        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(state))
        );

        // Corrupt bytes -> Corrupt outcome (and leaves file untouched for forensics).
        fs::write(&path, b"corrupted-garbage").expect("write corrupt");
        assert!(matches!(
            load_safety_state(&path),
            SafetyLoadOutcome::Corrupt { .. }
        ));
        assert_eq!(fs::read(&path).expect("read corrupt"), b"corrupted-garbage");

        // Oversize (> 16 MiB) -> Corrupt outcome (sparse file avoids 16 MiB alloc in tests).
        assert_eq!(MAX_STATE_FILE_BYTES, 16 * 1024 * 1024);
        let oversize = File::create(&path).expect("create oversize");
        oversize
            .set_len(MAX_STATE_FILE_BYTES + 16)
            .expect("set oversize len");
        drop(oversize);
        assert!(matches!(
            load_safety_state(&path),
            SafetyLoadOutcome::Corrupt { .. }
        ));

        // Symlink refusal on both load and write.
        #[cfg(unix)]
        {
            let target = dir.join("real.txt");
            fs::write(&target, b"hello").expect("write target");
            let link = dir.join("symlink-state.json");
            std::os::unix::fs::symlink(&target, &link).expect("create symlink");
            assert!(matches!(
                load_safety_state(&link),
                SafetyLoadOutcome::Corrupt { .. }
            ));
            assert!(write_safety_state_atomic(&link, &sample_state()).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safety_state_writer_coalesces_and_flushes_on_drop() {
        let dir = temp_dir("writer");
        let path = dir.join("trading-safety.state.json");

        let writer = SafetyStateWriter::spawn(path.clone()).expect("spawn writer");
        let mut final_state = sample_state();
        for n in 1..=25_u64 {
            let mut s = sample_state();
            s.oms.paper_order_counter = n;
            s.oms.order_budget.day.used = n as u32;
            writer.publish(s.clone());
            final_state = s;
        }
        assert!(
            writer.flush_blocking(Duration::from_secs(2)),
            "writer must flush pending snapshot"
        );
        drop(writer);

        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(final_state))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    struct CountingAlertSink {
        fires: AtomicU64,
    }

    impl RiskAlertSink for CountingAlertSink {
        fn fire_risk_halt(&self, _reason: &'static str) {
            self.fires.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_safety_state_writer_retries_failed_snapshot_and_alerts_edge_latched() {
        let dir = temp_dir("retry");
        // Block parent directory creation by placing a regular file at `dir/blocked`.
        let blocker = dir.join("blocked");
        fs::write(&blocker, b"not-a-dir").expect("create blocker file");
        let path = blocker.join("trading-safety.state.json");

        let sink = Arc::new(CountingAlertSink {
            fires: AtomicU64::new(0),
        });
        let writer = SafetyStateWriter::spawn_inner(
            path.clone(),
            Some(sink.clone()),
            Duration::from_millis(20),
            ALERT_REARM_AFTER,
        )
        .expect("spawn retry writer");

        let halted_state = sample_state();
        writer.publish(halted_state.clone());

        // Wait until at least 2 write errors occur; edge-latched alert sink must fire ONCE.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let errs = writer.shared.0.lock().expect("lock slot").write_err_count;
            if errs >= 2 {
                break;
            }
            assert!(Instant::now() < deadline, "expected write error retries");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            sink.fires.load(Ordering::Relaxed),
            1,
            "write failure alert must be edge-latched across retries"
        );

        // Clear the transient disk failure without publishing any new state;
        // the retained snapshot must flush automatically on the next retry.
        fs::remove_file(&blocker).expect("remove blocker file");
        let recover_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let SafetyLoadOutcome::Loaded(loaded) = load_safety_state(&path) {
                assert_eq!(*loaded, halted_state);
                break;
            }
            assert!(
                Instant::now() < recover_deadline,
                "retained halted checkpoint must persist once disk recovers"
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression (24 Dec 2026 audit): one failed write sent two Critical
    /// messages (the writer's and the risk engine's), and the pair again each
    /// time a full disk worked for one write. Fail, work, fail through both:
    /// one message, and a second one only once writes had worked long enough.
    #[test]
    fn test_regression_a_failed_save_pages_once_and_rearms_after_good_saves() {
        struct Shared(Arc<CountingAlertSink>);
        impl RiskAlertSink for Shared {
            fn fire_risk_halt(&self, reason: &'static str) {
                self.0.fire_risk_halt(reason);
            }
        }
        assert_eq!(ALERT_REARM_AFTER, Duration::from_secs(300));
        for (tag, rearm_after, pages) in [
            ("page-once", ALERT_REARM_AFTER, 1),
            ("page-again", Duration::ZERO, 2),
        ] {
            let dir = temp_dir(tag);
            let blocker = dir.join("blocked");
            let path = blocker.join("trading-safety.state.json");
            let sink = Arc::new(CountingAlertSink {
                fires: AtomicU64::new(0),
            });
            let mut risk = crate::risk::engine::RiskEngine::new(2.0, 100, 1_000_000.0);
            risk.set_alert_sink(Box::new(Shared(Arc::clone(&sink))));
            let writer = SafetyStateWriter::spawn_inner(
                path,
                Some(sink.clone()),
                Duration::from_millis(20),
                rearm_after,
            )
            .expect("spawn writer");
            for round in 0..2 {
                for fails in [true, false] {
                    if fails {
                        let _ = fs::remove_dir_all(&blocker);
                        fs::write(&blocker, b"not-a-dir").expect("block the folder");
                        writer.publish(sample_state());
                    } else {
                        fs::remove_file(&blocker).expect("unblock the folder");
                    }
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while writer.has_write_failure() != fails {
                        assert!(Instant::now() < deadline, "round {round} fails={fails}");
                        thread::sleep(Duration::from_millis(2));
                    }
                    // As the order runtime does, each second.
                    if fails {
                        assert!(risk.halt_safety_state_write_failed());
                        assert!(risk.is_halted(), "it still halts");
                    } else {
                        assert!(risk.clear_safety_state_write_failed());
                    }
                }
            }
            drop(writer);
            assert_eq!(sink.fires.load(Ordering::Relaxed), pages, "{tag}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// 2026-12-24: one failed write used to set the failure flag for good, and
    /// every snapshot published meanwhile was written to the bad disk at once.
    #[test]
    fn test_regression_has_write_failure_clears_on_recovery_and_publish_waits_for_backoff() {
        let dir = temp_dir("recover");
        let blocker = dir.join("blocked");
        fs::write(&blocker, b"not-a-dir").expect("create blocker file");
        let path = blocker.join("trading-safety.state.json");
        let writer = SafetyStateWriter::spawn_inner(
            path.clone(),
            None,
            Duration::from_millis(400),
            ALERT_REARM_AFTER,
        )
        .expect("spawn writer");
        let mut state = sample_state();
        writer.publish(state.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !writer.has_write_failure() {
            assert!(Instant::now() < deadline, "the first write must fail");
            thread::sleep(Duration::from_millis(2));
        }

        // Fifty new snapshots inside the retry delay add no disk write.
        let start = Instant::now();
        for n in 0..50 {
            state.oms.paper_order_counter = 1_000 + n;
            writer.publish(state.clone());
            thread::sleep(Duration::from_millis(2));
        }
        let errors = writer.shared.0.lock().expect("lock slot").write_err_count;
        // Only what the elapsed time allows; the old code wrote all fifty.
        let allowed = 2 + u64::try_from(start.elapsed().as_millis() / 400).expect("small");
        assert!(errors <= allowed, "{errors} writes, {allowed} allowed");
        assert!(writer.has_write_failure(), "still failing, still flagged");

        fs::remove_file(&blocker).expect("remove blocker file");
        let deadline = Instant::now() + Duration::from_secs(20);
        while writer.has_write_failure() {
            assert!(
                Instant::now() < deadline,
                "a good write must clear the flag"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // The flag cleared only with the NEWEST snapshot on disk.
        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(state))
        );
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_epoch_fence_blocks_stale_detached_writer_rename() {
        let dir = temp_dir("epoch");
        let path = dir.join("trading-safety.state.json");

        let stale_epoch = next_path_writer_epoch(&path);
        let newer_epoch = next_path_writer_epoch(&path);

        let mut fresh = sample_state();
        fresh.oms.paper_order_counter = 99;
        write_safety_state_atomic_fenced(&path, &fresh, Some(newer_epoch))
            .expect("newer epoch write succeeds");

        let mut stale = sample_state();
        stale.oms.paper_order_counter = 1;
        assert_eq!(
            write_safety_state_atomic_fenced(&path, &stale, Some(stale_epoch)),
            Err(WriteError::Superseded)
        );
        // Newer checkpoint must remain intact and no stray .tmp files left behind.
        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(fresh))
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "superseded write must unlink tmp file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_spawn_with_alert_sink_persists_checkpoint() {
        let dir = temp_dir("alert_sink");
        let path = dir.join("trading-safety.state.json");
        let sink = Arc::new(CountingAlertSink {
            fires: AtomicU64::new(0),
        });
        let writer = SafetyStateWriter::spawn_with_alert_sink(path.clone(), Some(sink.clone()))
            .expect("spawn_with_alert_sink");
        let state = sample_state();
        writer.publish(state.clone());
        assert!(writer.flush_blocking(Duration::from_secs(2)));
        drop(writer);
        assert_eq!(sink.fires.load(Ordering::Relaxed), 0);
        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(state))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_exhaustive_decode_validate_io_and_superseded_thread_branches() {
        let state = sample_state();

        // Decode framing & JSON error branches.
        assert!(decode_framed_safety_state(&[0xff, 0xfe]).is_err());
        assert!(decode_framed_safety_state(b"TVSAFETY1 no-newline").is_err());
        assert!(decode_framed_safety_state(b"TVSAFETY1 shorthex\n{}\n").is_err());
        assert!(
            decode_framed_safety_state(format!("TVSAFETY1 {}\n{{}}\n", "G".repeat(64)).as_bytes())
                .is_err()
        );
        assert!(
            decode_framed_safety_state(
                format!("TVSAFETY1 {}\nline1\nline2\n", "0".repeat(64)).as_bytes()
            )
            .is_err()
        );
        let bad_json = "{not-valid-json";
        let bad_json_framed = format!(
            "TVSAFETY1 {}\n{bad_json}\n",
            sha256_hex(bad_json.as_bytes())
        );
        assert!(decode_framed_safety_state(bad_json_framed.as_bytes()).is_err());

        // Semantic validation error branches (position & order floats/quantities/ids).
        let mut neg_pos_price = state.clone();
        neg_pos_price.risk.positions[0].info.avg_entry_price = -1.0;
        assert!(encode_framed_safety_state(&neg_pos_price).is_err());

        let mut nan_pos_pnl = state.clone();
        nan_pos_pnl.risk.positions[0].info.realized_pnl = f64::INFINITY;
        assert!(encode_framed_safety_state(&nan_pos_pnl).is_err());

        let mut empty_id = state.clone();
        empty_id.oms.active_orders[0].order_id.clear();
        assert!(encode_framed_safety_state(&empty_id).is_err());

        let mut zero_qty = state.clone();
        zero_qty.oms.active_orders[0].quantity = 0;
        assert!(encode_framed_safety_state(&zero_qty).is_err());

        let mut neg_order_price = state.clone();
        neg_order_price.oms.active_orders[0].avg_traded_price = -0.5;
        assert!(encode_framed_safety_state(&neg_order_price).is_err());

        let mut empty_canon = state.clone();
        empty_canon
            .oms
            .order_no_aliases
            .push(("ALIAS".to_owned(), String::new()));
        assert!(encode_framed_safety_state(&empty_canon).is_err());

        // Non-regular directory target & missing filename rejected on load and write.
        let dir = temp_dir("branches");
        assert!(matches!(
            load_safety_state(&dir),
            SafetyLoadOutcome::Corrupt { .. }
        ));
        assert!(write_safety_state_atomic(&dir, &state).is_err());
        assert!(write_safety_state_atomic(Path::new("/"), &state).is_err());

        // Live superseded writer thread exits cleanly without clobbering newer writer.
        let path = dir.join("superseded-live.state.json");
        let writer_a = SafetyStateWriter::spawn(path.clone()).expect("spawn writer A");
        let writer_b = SafetyStateWriter::spawn(path.clone()).expect("spawn writer B");
        let mut state_b = sample_state();
        state_b.oms.paper_order_counter = 777;
        writer_b.publish(state_b.clone());
        assert!(writer_b.flush_blocking(Duration::from_secs(2)));

        let mut state_a = sample_state();
        state_a.oms.paper_order_counter = 111;
        writer_a.publish(state_a);
        assert!(writer_a.flush_blocking(Duration::from_secs(2)));
        drop(writer_a);
        drop(writer_b);

        assert_eq!(
            load_safety_state(&path),
            SafetyLoadOutcome::Loaded(Box::new(state_b))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave33_canonical_epoch_key_and_fenced_epoch_serialization() {
        let dir = temp_dir("canon-epoch");
        let real_sub = dir.join("real");
        fs::create_dir_all(&real_sub).expect("create real dir");
        let real_path = real_sub.join("trading-safety.state.json");
        let dot_path = real_sub.join(".").join("trading-safety.state.json");

        assert_eq!(
            canonical_epoch_key(&real_path),
            canonical_epoch_key(&dot_path),
            "dot-segment path must canonicalize to exact same epoch key"
        );

        // Non-existent nested subdir under existing parent resolves identically
        // before and after directory creation.
        let nested_before = canonical_epoch_key(&real_sub.join("future/sub/state.json"));
        fs::create_dir_all(real_sub.join("future/sub")).expect("create nested");
        let nested_after = canonical_epoch_key(&real_sub.join("future/sub/state.json"));
        assert_eq!(nested_before, nested_after);

        // Absolute path under non-existent root directory must stay absolute (not CWD-prefixed).
        let abs_missing =
            canonical_epoch_key(Path::new("/definitely_nonexistent_tv_dir_w33/state.json"));
        assert_eq!(
            abs_missing,
            PathBuf::from("/definitely_nonexistent_tv_dir_w33/state.json")
        );

        #[cfg(unix)]
        {
            let link_dir = dir.join("link_to_real");
            std::os::unix::fs::symlink(&real_sub, &link_dir).expect("symlink dir");
            let linked_path = link_dir.join("trading-safety.state.json");
            assert_eq!(
                canonical_epoch_key(&real_path),
                canonical_epoch_key(&linked_path),
                "symlinked parent dir must resolve to exact same epoch key"
            );

            // Stale writer using real_path MUST be fenced out by newer epoch
            // obtained via symlinked parent dir linked_path.
            let stale_epoch = next_path_writer_epoch(&real_path);
            let newer_epoch = next_path_writer_epoch(&linked_path);
            assert!(newer_epoch > stale_epoch);

            let mut fresh = sample_state();
            fresh.oms.paper_order_counter = 9_999;
            let mut stale = sample_state();
            stale.oms.paper_order_counter = 1;

            write_safety_state_atomic_fenced(&linked_path, &fresh, Some(newer_epoch))
                .expect("newer epoch write succeeds");
            assert!(matches!(
                write_safety_state_atomic_fenced(&real_path, &stale, Some(stale_epoch)),
                Err(WriteError::Superseded)
            ));
            assert_eq!(
                load_safety_state(&real_path),
                SafetyLoadOutcome::Loaded(Box::new(fresh))
            );
        }

        // Concurrent contention test: 8 stale threads racing against a newer
        // epoch bump + write must never leave stale state on disk.
        let race_path = real_sub.join("race.state.json");
        for round in 0..8_u64 {
            let stale_ep = next_path_writer_epoch(&race_path);
            let barrier = Arc::new(std::sync::Barrier::new(5));
            let mut handles = Vec::new();
            for tid in 0..4_u64 {
                let b = Arc::clone(&barrier);
                let p = race_path.clone();
                let mut s = sample_state();
                s.oms.paper_order_counter = round * 100 + tid;
                handles.push(thread::spawn(move || {
                    b.wait();
                    let _ = write_safety_state_atomic_fenced(&p, &s, Some(stale_ep));
                }));
            }
            let fresh_ep = next_path_writer_epoch(&race_path);
            let mut fresh_state = sample_state();
            fresh_state.oms.paper_order_counter = 50_000 + round;
            barrier.wait();
            write_safety_state_atomic_fenced(&race_path, &fresh_state, Some(fresh_ep))
                .expect("fresh epoch write succeeds");
            for h in handles {
                h.join().expect("join stale worker");
            }
            assert_eq!(
                load_safety_state(&race_path),
                SafetyLoadOutcome::Loaded(Box::new(fresh_state)),
                "stale epoch thread must never clobber newer epoch checkpoint (round {round})"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave33_canonical_epoch_key_does_not_drop_unconsumed_parent_prefix() {
        let canon_cwd = fs::canonicalize(".").expect("canonicalize cwd");
        let direct = canonical_epoch_key(Path::new("state.json"));
        let escaped = canonical_epoch_key(Path::new("missing/../../state.json"));
        assert_eq!(direct, canon_cwd.join("state.json"));
        assert_eq!(escaped, canon_cwd.join("missing/../../state.json"));
        assert_ne!(
            escaped, direct,
            "unconsumed relative '..' prefix must never collide with <cwd>/state.json"
        );

        let nested_direct = canonical_epoch_key(Path::new("sub/state.json"));
        let nested_escaped = canonical_epoch_key(Path::new("missing/../../sub/state.json"));
        assert_ne!(
            nested_escaped, nested_direct,
            "unconsumed relative '..' prefix before nested subdir must never collide"
        );

        let plain_rel = canonical_epoch_key(Path::new("nonexistent_w33_dir/sub/state.json"));
        let dot_rel = canonical_epoch_key(Path::new("./nonexistent_w33_dir/sub/state.json"));
        assert_eq!(plain_rel, dot_rel);
        assert_eq!(
            plain_rel,
            canon_cwd.join("nonexistent_w33_dir/sub/state.json")
        );
    }

    #[test]
    fn test_booked_baselines_validation_and_in_flight_across_alert_sink() {
        let mut base = sample_state();
        base.oms.active_orders[0].lot_size = 50;
        base.oms.active_orders[0].quantity = 150;
        base.oms.active_orders[0].traded_qty = 80;
        base.oms.booked_baselines = vec![(base.oms.active_orders[0].order_id.clone(), 50, 100.0)];
        assert!(encode_framed_safety_state(&base).is_ok());

        // Lot-aligned order (traded_qty % lot == 0) must not carry a booked_baseline.
        let mut aligned = base.clone();
        aligned.oms.active_orders[0].traded_qty = 100;
        aligned.oms.booked_baselines =
            vec![(aligned.oms.active_orders[0].order_id.clone(), 100, 100.0)];
        assert!(encode_framed_safety_state(&aligned).is_err());

        // Mismatched booked_qty (!= (traded_qty / lot) * lot) rejected.
        let mut wrong_qty = base.clone();
        wrong_qty.oms.booked_baselines =
            vec![(wrong_qty.oms.active_orders[0].order_id.clone(), 0, 0.0)];
        assert!(encode_framed_safety_state(&wrong_qty).is_err());

        // Implausible booked_avg (> MAX_PLAUSIBLE_MARK_PRICE) rejected.
        let mut huge_avg = base.clone();
        huge_avg.oms.booked_baselines = vec![(
            huge_avg.oms.active_orders[0].order_id.clone(),
            50,
            crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
        )];
        assert!(encode_framed_safety_state(&huge_avg).is_err());

        // `slot.in_flight` stays true across unlocked `alert_sink.fire_risk_halt` so
        // `flush_blocking` (and `Drop`) honors the timeout instead of returning early.
        struct BlockingSink {
            entered: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
        }
        impl RiskAlertSink for BlockingSink {
            fn fire_risk_halt(&self, _reason: &'static str) {
                self.entered.wait();
                self.release.wait();
            }
        }
        let dir = temp_dir("alert-inflight");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let sink: Arc<dyn RiskAlertSink> = Arc::new(BlockingSink {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        // Writing to a directory target fails deterministically and triggers `fire_alert`.
        let writer = SafetyStateWriter::spawn_inner(
            dir.clone(),
            Some(sink),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .expect("spawn writer");
        writer.publish(sample_state());
        entered.wait();
        assert!(
            !writer.flush_blocking(Duration::from_millis(30)),
            "flush_blocking must wait while alert_sink is still executing"
        );
        release.wait();
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave45_validate_state_semantics_positions_boundary_l371() {
        let make_positions = |count: usize| -> Vec<PositionSnapshotEntry> {
            (0..count)
                .map(|i| PositionSnapshotEntry {
                    security_id: (i as u64).saturating_add(1),
                    exchange_segment: ExchangeSegment::NseFno,
                    info: PositionInfo {
                        net_lots: 0,
                        avg_entry_price: 0.0,
                        realized_pnl: 0.0,
                        lot_size: 25,
                    },
                    mark_price: None,
                })
                .collect()
        };

        let max_base = crate::risk::RiskEngine::MAX_TRACKED_POSITIONS;
        let max_halted = max_base.saturating_mul(2);

        // Unhalted and ManualHalt both enforce exact `<= MAX_TRACKED_POSITIONS`.
        for halt_reason in [None, Some(RiskBreach::ManualHalt)] {
            let mut at_limit = sample_state();
            at_limit.risk.halted = halt_reason.is_some();
            at_limit.risk.halt_reason = halt_reason;
            at_limit.risk.positions = make_positions(max_base);
            assert!(
                validate_state_semantics(&at_limit).is_ok(),
                "exact MAX_TRACKED_POSITIONS must be accepted for halt_reason={halt_reason:?}"
            );

            at_limit.risk.positions.push(PositionSnapshotEntry {
                security_id: (max_base as u64).saturating_add(1),
                exchange_segment: ExchangeSegment::NseFno,
                info: PositionInfo {
                    net_lots: 0,
                    avg_entry_price: 0.0,
                    realized_pnl: 0.0,
                    lot_size: 25,
                },
                mark_price: None,
            });
            assert!(
                validate_state_semantics(&at_limit).is_err(),
                "MAX_TRACKED_POSITIONS + 1 must be rejected for halt_reason={halt_reason:?}"
            );
        }

        // Non-resumable breach (PositionCapacityExhausted) enforces exact `<= 2 * MAX_TRACKED_POSITIONS`.
        let mut halted_at_2x = sample_state();
        halted_at_2x.risk.halted = true;
        halted_at_2x.risk.halt_reason = Some(RiskBreach::PositionCapacityExhausted);
        halted_at_2x.risk.positions = make_positions(max_halted);
        assert!(
            validate_state_semantics(&halted_at_2x).is_ok(),
            "exact 2 * MAX_TRACKED_POSITIONS must be accepted under non-resumable halt"
        );

        halted_at_2x.risk.positions.push(PositionSnapshotEntry {
            security_id: (max_halted as u64).saturating_add(1),
            exchange_segment: ExchangeSegment::NseFno,
            info: PositionInfo {
                net_lots: 0,
                avg_entry_price: 0.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        });
        assert!(
            validate_state_semantics(&halted_at_2x).is_err(),
            "2 * MAX_TRACKED_POSITIONS + 1 must be rejected"
        );
    }
}
