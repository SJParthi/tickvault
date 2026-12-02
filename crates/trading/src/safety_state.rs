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
//! - **Size cap:** [`MAX_STATE_FILE_BYTES`] (1 MiB) enforced before allocating.
//! - **Symlink guard:** `symlink_metadata` refuses symlinks and non-regular files.
//! - **Atomic write:** `<file>.<pid>.<seq>.tmp` (`0o600` on Unix) -> `write_all`
//!   -> `sync_all` -> `rename` -> parent directory `sync_all`.
//! - **Fail-closed on corruption:** A corrupted, truncated, tampered, or
//!   schema-mismatched file returns [`SafetyLoadOutcome::Corrupt`]. The caller
//!   halts BOTH [`RiskEngine`] (`RiskBreach::CorruptSafetyState`, never cleared
//!   by `reset_daily`) and [`OrderManagementSystem`] (`"CORRUPT_STATE"` +
//!   exhausted daily `OrderBudget`) and does NOT spawn a writer so the corrupt
//!   file is preserved intact for forensic inspection.
//! - **O(1) hot path / zero Tokio-worker disk I/O:** [`SafetyStateWriter`] runs
//!   a single dedicated OS thread (`tv-safety-state`) fed by a 1-slot coalescing
//!   `Condvar` hand-off (`publish` overwrites the pending slot in O(1) and never
//!   touches disk on the calling thread).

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
use crate::risk::types::{PositionInfo, RiskBreach};

/// Default on-disk checkpoint path (sibling to `data/state/evening-drain.state`).
pub const DEFAULT_SAFETY_STATE_PATH: &str = "data/state/trading-safety.state.json";

/// Wire framing magic prefix followed by 64 lowercase SHA-256 hex chars and `\n`.
const MAGIC_PREFIX: &str = "TVSAFETY1 ";
/// Current schema version.
pub const SAFETY_STATE_SCHEMA_VERSION: u32 = 1;
/// Hard ceiling on file size read from disk (1 MiB DoS cap).
const MAX_STATE_FILE_BYTES: u64 = 1_048_576;
/// Bounded flush wait on graceful shutdown (`Drop`), in milliseconds.
const DROP_FLUSH_TIMEOUT_MS: u64 = 500;
/// Bounded wait when flushing the last snapshot on graceful shutdown (`Drop`).
const DROP_FLUSH_TIMEOUT: Duration = Duration::from_millis(DROP_FLUSH_TIMEOUT_MS);

/// Monotonic sequence suffix for collision-free atomic temp file names.
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Serializable snapshots
// ---------------------------------------------------------------------------

/// Serializable position entry for composite `(security_id, exchange_segment)` key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionSnapshotEntry {
    pub security_id: u64,
    pub exchange_segment: ExchangeSegment,
    pub info: PositionInfo,
}

/// Serializable checkpoint of [`crate::risk::engine::RiskEngine`] daily state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskSafetySnapshot {
    pub total_realized_pnl: f64,
    pub halted: bool,
    pub halt_reason: Option<RiskBreach>,
    pub positions: Vec<PositionSnapshotEntry>,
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

fn validate_state_semantics(state: &TradingSafetyState) -> Result<(), String> {
    if state.schema_version != SAFETY_STATE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {} (expected {})",
            state.schema_version, SAFETY_STATE_SCHEMA_VERSION
        ));
    }
    if !state.risk.total_realized_pnl.is_finite() {
        return Err("non-finite risk.total_realized_pnl".to_owned());
    }
    for entry in &state.risk.positions {
        if !entry.info.avg_entry_price.is_finite()
            || !entry.info.realized_pnl.is_finite()
            || entry.info.avg_entry_price < 0.0
        {
            return Err(format!(
                "invalid position floats for security_id={}",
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
    for order in &state.oms.active_orders {
        if order.order_id.is_empty() || order.is_terminal() {
            return Err("invalid or terminal order in oms.active_orders".to_owned());
        }
        if order.lot_size == 0
            || order.quantity <= 0
            || order.traded_qty < 0
            || order.traded_qty > order.quantity
        {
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
/// Never returns `Err`; classifies cleanly into `Absent`, `Loaded`, or `Corrupt`
/// so callers handle missing vs corrupted files deterministically.
#[must_use]
pub fn load_safety_state(path: &Path) -> SafetyLoadOutcome {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return SafetyLoadOutcome::Absent;
        }
        Err(err) => {
            return SafetyLoadOutcome::Corrupt {
                reason: format!("symlink_metadata failed: {err}"),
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
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return SafetyLoadOutcome::Corrupt {
                reason: format!("open failed: {err}"),
            };
        }
    };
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
/// Unix), `sync_all`, atomic `rename`, and parent directory `sync_all`.
///
/// # Errors
/// Returns a descriptive error string if encoding, directory creation, write,
/// fsync, or rename fails. Never leaves partial data at `path`.
fn write_safety_state_atomic(path: &Path, state: &TradingSafetyState) -> Result<(), String> {
    let encoded = encode_framed_safety_state(state)?;
    if (encoded.len() as u64) > MAX_STATE_FILE_BYTES {
        return Err(format!(
            "encoded safety state ({} bytes) exceeds {} byte cap",
            encoded.len(),
            MAX_STATE_FILE_BYTES
        ));
    }
    // Refuse replacing a symlink target.
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err("refusing to overwrite non-regular/symlink safety state path".to_owned());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "safety state path has no valid file name".to_owned())?;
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
        .map_err(|e| format!("create tmp file failed: {e}"))?;

    let write_res = tmp_file
        .write_all(&encoded)
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if let Err(err) = write_res {
        if let Err(rm_err) = fs::remove_file(&tmp_path) {
            // APPROVED: best-effort orphan tmp cleanup; primary write error is already returned to caller
            warn!(?rm_err, path = %tmp_path.display(), "safety state tmp cleanup failed");
        }
        return Err(format!("tmp write/fsync failed: {err}"));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        if let Err(rm_err) = fs::remove_file(&tmp_path) {
            // APPROVED: best-effort orphan tmp cleanup after rename failed; primary rename error is returned and escalated via coded error!
            warn!(?rm_err, path = %tmp_path.display(), "safety state tmp cleanup after rename err failed");
        }
        return Err(format!("atomic rename failed: {err}"));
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

// ---------------------------------------------------------------------------
// Dedicated O(1) non-blocking coalescing background writer (`tv-safety-state`)
// ---------------------------------------------------------------------------

struct WriterSlot {
    latest: Option<TradingSafetyState>,
    in_flight: bool,
    shutdown: bool,
    write_ok_count: u64,
    write_err_count: u64,
}

/// Non-blocking 1-slot coalescing persistence writer backed by a single OS thread
/// (`tv-safety-state`). Calling [`Self::publish`] never performs disk I/O on
/// the caller's thread (safe for Tokio workers and single-owner order loops).
pub struct SafetyStateWriter {
    shared: Arc<(Mutex<WriterSlot>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl SafetyStateWriter {
    /// Spawns the dedicated `tv-safety-state` writer thread for `path`.
    ///
    /// # Errors
    /// Returns an error if OS thread spawning fails (caller degrades loudly).
    pub fn spawn(path: PathBuf) -> Result<Self, String> {
        // Zero-baseline counter registration (first-sample delta discipline).
        metrics::counter!("tv_safety_state_writes_total", "outcome" => "ok").absolute(0);
        metrics::counter!("tv_safety_state_writes_total", "outcome" => "err").absolute(0);

        let shared = Arc::new((
            Mutex::new(WriterSlot {
                latest: None,
                in_flight: false,
                shutdown: false,
                write_ok_count: 0,
                write_err_count: 0,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("tv-safety-state".to_owned())
            .spawn(move || writer_loop(&path, &worker_shared))
            .map_err(|e| format!("failed to spawn tv-safety-state thread: {e}"))?;
        Ok(Self {
            shared,
            thread: Some(handle),
        })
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
        while slot.latest.is_some() || slot.in_flight {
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
                // Do not block a Tokio worker indefinitely if disk/fsync is wedged
                // past DROP_FLUSH_TIMEOUT; detach the OS thread cleanly.
                warn!(
                    timeout_ms = DROP_FLUSH_TIMEOUT_MS,
                    "tv-safety-state did not finish flushing within shutdown budget — detaching writer thread"
                );
            }
        }
    }
}

fn writer_loop(path: &Path, shared: &Arc<(Mutex<WriterSlot>, Condvar)>) {
    let (lock, cv) = &**shared;
    loop {
        let next_state = {
            let mut slot = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            while slot.latest.is_none() && !slot.shutdown {
                slot = match cv.wait(slot) {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            if let Some(state) = slot.latest.take() {
                slot.in_flight = true;
                Some(state)
            } else {
                // shutdown == true && latest == None
                None
            }
        };

        let Some(state) = next_state else {
            break;
        };

        let write_result = write_safety_state_atomic(path, &state);
        let mut slot = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.in_flight = false;
        match write_result {
            Ok(()) => {
                slot.write_ok_count = slot.write_ok_count.saturating_add(1);
                metrics::counter!("tv_safety_state_writes_total", "outcome" => "ok").increment(1);
            }
            Err(reason) => {
                slot.write_err_count = slot.write_err_count.saturating_add(1);
                metrics::counter!("tv_safety_state_writes_total", "outcome" => "err").increment(1);
                error!(
                    code = ErrorCode::RiskGapPreTrade.code_str(),
                    path = %path.display(),
                    reason = %reason,
                    "RISK-GAP-01: trading safety state checkpoint write FAILED — daily risk/OMS \
                     crash persistence is degraded until the next write succeeds"
                );
            }
        }
        cv.notify_all();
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
                }],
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

        // 5. Non-finite float / negative price / zero lot_size -> rejected.
        let mut nan_state = state.clone();
        nan_state.risk.total_realized_pnl = f64::NAN;
        assert!(encode_framed_safety_state(&nan_state).is_err());

        let mut zero_lot = state.clone();
        zero_lot.risk.positions[0].info.lot_size = 0;
        assert!(encode_framed_safety_state(&zero_lot).is_err());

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

        // Oversize (> 1 MiB) -> Corrupt outcome.
        fs::write(&path, vec![b'a'; (MAX_STATE_FILE_BYTES as usize) + 16]).expect("write oversize");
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
}
