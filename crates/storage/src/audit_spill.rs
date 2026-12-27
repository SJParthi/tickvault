//! Disk tier for order-side audits and daily tick conservation receipts.
//!
//! # Why this exists
//!
//! `order_audit`, `pnl_audit`, `order_leg_pnl` and `live_order_events` each
//! flush one ILP batch per order event. Until 2026-10-01 a failed flush
//! DISCARDED the batch (the poisoned-buffer defense), counted and coded, so a
//! QuestDB outage during the session cost every order-side audit row written
//! in it. The rows are SEBI forensics, and a counted loss is still a loss.
//!
//! Now a failed flush writes the batch's exact ILP bytes to a file under
//! `data/spill/audit/<table>/`, and one drain task per table POSTs them back
//! to QuestDB's `/write` once it answers. A row is lost only when the disk
//! tier itself refuses it (cap reached, write failed) or QuestDB permanently
//! refuses the payload. Both are counted. For the three order-side tables a
//! refused spill reaches the order-audit chain-loss alarm on the writer's own
//! discard counter (`tv_order_audit_rows_discarded_total` for `order_audit`,
//! `tv_order_audit_chain_lost_total` for the two P&L tables). For
//! `live_order_events` it is counted on its local
//! `tv_live_order_events_rows_discarded_total` and pages through
//! `audit-rows-lost` (`tv_audit_spill_refused_rows_total`), not chain-loss
//! (noise lock §2.22-a). A permanent refusal is counted on
//! `tv_order_audit_chain_lost_total`.
//!
//! `ws_event_audit` (which contract was on which socket) and `feed_gap_audit`
//! joined on 2026-12-24 with their own code, `AUDIT-WS-01`. Their writers keep a
//! batch the disk refused in memory and try again, so a refusal there is not yet
//! a loss; one last try is made before a full buffer would be discarded.
//! The daily tables (coverage, quality, expiry, conservation gaps, scorecards)
//! stay in memory only, on purpose: each is rebuilt from data that is already
//! saved, so a lost row costs a re-run, not a fact.
//!
//! A daily tick conservation receipt uses the same directory protocol before
//! its first send. A process exit during the request leaves the receipt replayable.
//!
//! # How an outage still pages
//!
//! A spilled batch makes the writer's flush succeed, so the counters that
//! used to page on a failed flush stay at zero. The drain therefore pages
//! itself: once the oldest file still waiting is
//! [`AUDIT_SPILL_BACKLOG_PAGE_SECS`] old, it counts one
//! `tv_order_audit_persist_errors_total{stage="spill_backlog"}` (a leg of the
//! same alarm) and logs AUDIT-06, once per backlog episode. A table outside
//! that alarm counts one `tv_audit_spill_backlog_stuck_total` instead, which
//! `audit-rows-lost` reads (2026-12-25, noise lock §2.26 row 4; until then
//! only its failed rounds paged). A failed round alone pages nothing: its rows
//! are still on disk. A file left by an earlier run counts from this start:
//! see [`backlog_age_this_run`].
//!
//! # Why this is not `tick_spill_replay`
//!
//! `replay_spill_dir` keeps only lines stamped inside the live session window
//! and truncates the file afterwards. That is right for ticks and wrong here:
//! an end-of-day P&L row and an after-hours order update are stamped outside
//! that window, and would be dropped without a count. This module reuses the
//! window-free helpers only (`write_url`, `list_spill_files`,
//! `is_permanent_refusal`, `describe_send_error`, `ilp_chunk_ranges`).
//!
//! # Why one immutable file per failed flush
//!
//! Each spill is written to `<name>.ilp.tmp`, synced, then renamed to
//! `<name>.ilp`, so the drain never sees a partial file and never reads a
//! file that is still growing. There is no offset bookkeeping to drift.
//!
//! # Why replay is safe to repeat
//!
//! Every row carries its own designated timestamp (`.at(..)` in each writer),
//! and each table's DEDUP key starts with that `ts` plus the row's identity
//! columns. A re-POST therefore UPSERTs identical bytes onto the same row and
//! can never overwrite a newer one. That is what makes a crash between a
//! successful POST and the file delete harmless.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use reqwest::Client;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

use crate::tick_spill_replay::{
    LineIsolation, QUARANTINE_DIR, QuarantineStreak, REPLAY_MAX_CHUNK_BYTES, SPILL_FILE_EXTENSION,
    SpillSinkView, describe_send_error, ilp_chunk_ranges, is_permanent_refusal, is_row_end,
    isolate_refused_lines, list_spill_files, set_aside_rejected_lines, write_url,
};

/// Base directory of the audit disk tier. Relative, like the tick and depth
/// spill directories next to it (`data/spill/ticks`, `data/spill/depth`).
pub const AUDIT_SPILL_BASE: &str = "data/spill/audit";

/// Byte ceiling for the files still waiting in one table directory.
///
/// An order-side row is a few hundred bytes, so this holds well over 100,000
/// rows per table: more than a full session of order events at the vendor's
/// 7,000/day order budget, several events each. Quarantined files do not
/// count: they grow only by permanent refusals, each already counted as lost
/// and paged, and letting them fill the cap would refuse every later spill.
pub const AUDIT_SPILL_MAX_BYTES_PER_TABLE: u64 = 64 * 1024 * 1024;

/// File ceiling for the files still waiting in one table directory
/// (quarantine excluded, as above).
///
/// Bounds the directory scan the cap check makes on every spill (O(files)).
pub const AUDIT_SPILL_MAX_FILES_PER_TABLE: usize = 50_000;

/// Age of the oldest waiting spill file at which the drain pages, once per
/// backlog episode. Thirty minutes: long enough that a QuestDB restart or a
/// short outage drains without a page, short enough that SEBI rows do not
/// sit on local disk unwatched for a session.
pub const AUDIT_SPILL_BACKLOG_PAGE_SECS: u64 = 1_800;

/// Seconds between drain rounds.
pub const AUDIT_SPILL_DRAIN_INTERVAL_SECS: u64 = 60;

/// Request timeout for one `/write` POST from the drain.
pub const AUDIT_SPILL_REQUEST_TIMEOUT_SECS: u64 = 30;

/// A `.tmp` file older than this is from a crash between write and rename.
/// It is set aside in quarantine, never deleted.
pub const AUDIT_SPILL_STALE_TMP_SECS: u64 = 3_600;

/// The chain-loss counter every audit loss path counts on (audit PR42a).
const CHAIN_LOST_COUNTER: &str = "tv_order_audit_chain_lost_total";

/// Extension of a spill file that is still being written.
const TMP_EXTENSION: &str = "tmp";

/// Process-wide sequence so two spills in the same nanosecond get distinct names.
static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

/// The audit tables that spill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditSpillTable {
    /// `order_audit` (order consumer and Dhan push consumer both write it).
    OrderAudit,
    /// `pnl_audit`.
    PnlAudit,
    /// `order_leg_pnl`.
    OrderLegPnl,
    /// `live_order_events` (plan item LF-5, 2026-11-12): the paper order event
    /// log of the live signal-timing work.
    LiveOrderEvents,
    /// Daily market-data conservation receipts.
    TickConservationAudit,
    /// Wave-22: daily Closing Auction Session (CAS) conservation & entitlement receipts.
    CasSessionAudit,
    /// `order_update_events`: the full broker order push record (2026-12-24).
    OrderUpdateEvents,
    /// `position_update_events`: the full broker position push record (2026-12-24).
    PositionUpdateEvents,
    /// `ws_event_audit`: one row per socket event (2026-12-24).
    WsEventAudit,
    /// `feed_gap_audit`: one row per stretch a socket was down (2026-12-24).
    FeedGapAudit,
    /// `token_event_audit`: what happened to our Dhan token (2026-12-24).
    TokenEventAudit,
}

impl AuditSpillTable {
    /// Every table, for metric seeding.
    pub const ALL: [Self; 11] = [
        Self::OrderAudit,
        Self::PnlAudit,
        Self::OrderLegPnl,
        Self::LiveOrderEvents,
        Self::TickConservationAudit,
        Self::CasSessionAudit,
        Self::OrderUpdateEvents,
        Self::PositionUpdateEvents,
        Self::WsEventAudit,
        Self::FeedGapAudit,
        Self::TokenEventAudit,
    ];

    /// The QuestDB table name, also the spill sub-directory name.
    #[must_use]
    pub const fn table_name(self) -> &'static str {
        match self {
            Self::OrderAudit => crate::order_audit_persistence::ORDER_AUDIT_TABLE,
            Self::PnlAudit => crate::pnl_audit_persistence::PNL_AUDIT_TABLE,
            Self::OrderLegPnl => crate::order_leg_pnl_persistence::ORDER_LEG_PNL_TABLE,
            Self::LiveOrderEvents => crate::live_order_events_persistence::LIVE_ORDER_EVENTS_TABLE,
            Self::TickConservationAudit => {
                crate::tick_conservation_audit_persistence::TICK_CONSERVATION_AUDIT_TABLE
            }
            Self::CasSessionAudit => crate::cas_session_audit_persistence::CAS_SESSION_AUDIT_TABLE,
            Self::OrderUpdateEvents => {
                crate::order_update_events_persistence::ORDER_UPDATE_EVENTS_TABLE
            }
            Self::PositionUpdateEvents => {
                crate::position_update_events_persistence::POSITION_UPDATE_EVENTS_TABLE
            }
            Self::WsEventAudit => crate::ws_event_audit_persistence::WS_EVENT_AUDIT_TABLE,
            Self::FeedGapAudit => crate::feed_gap_audit_persistence::FEED_GAP_AUDIT_TABLE,
            Self::TokenEventAudit => crate::token_event_audit_persistence::TOKEN_EVENT_AUDIT_TABLE,
        }
    }

    /// The `source` label this table's lost rows carry on the chain counter.
    #[must_use]
    pub const fn lost_source(self) -> &'static str {
        match self {
            Self::OrderAudit => "order_audit_spill_lost",
            Self::PnlAudit => "pnl_audit_spill_lost",
            Self::OrderLegPnl => "order_leg_pnl_spill_lost",
            Self::LiveOrderEvents => "live_order_events_spill_lost",
            Self::TickConservationAudit => "tick_conservation_spill_lost",
            Self::CasSessionAudit => "cas_session_audit_spill_lost",
            Self::OrderUpdateEvents => "order_update_events_spill_lost",
            Self::PositionUpdateEvents => "position_update_events_spill_lost",
            Self::WsEventAudit => "ws_event_audit_spill_lost",
            Self::FeedGapAudit => "feed_gap_audit_spill_lost",
            Self::TokenEventAudit => "token_event_audit_spill_lost",
        }
    }

    /// Error code emitted on spill / drain / quarantine failures for this table.
    ///
    /// `CasSessionAudit` stays strictly isolated on `CAS-CAPTURE-01` (log-only)
    /// so a CAS audit hiccup never pages the order/P&L SEBI chain-loss alarm.
    #[must_use]
    pub const fn error_code(self) -> ErrorCode {
        match self {
            Self::CasSessionAudit => ErrorCode::CasCapture01Anomaly,
            Self::OrderUpdateEvents | Self::PositionUpdateEvents => {
                ErrorCode::OrderEvt01PersistFailed
            }
            Self::WsEventAudit | Self::FeedGapAudit => ErrorCode::AuditWs01EventWriteFailed,
            Self::TokenEventAudit => ErrorCode::StorageGap03AuditWriteFailed,
            Self::OrderAudit
            | Self::PnlAudit
            | Self::OrderLegPnl
            | Self::LiveOrderEvents
            | Self::TickConservationAudit => ErrorCode::Audit06OrderWriteFailed,
        }
    }

    /// Whether permanent loss / stale backlog on this table should increment
    /// the order-side SEBI chain-loss alarm counters.
    ///
    /// The two broker push records do not: they are the broker's words, not our
    /// order chain. Nor do the two socket records or the token events. Their refused and
    /// quarantined rows still count on the generic `tv_audit_spill_*` counters.
    #[must_use]
    pub const fn counts_as_order_chain_loss(self) -> bool {
        !matches!(
            self,
            Self::CasSessionAudit
                | Self::OrderUpdateEvents
                | Self::PositionUpdateEvents
                | Self::WsEventAudit
                | Self::FeedGapAudit
                | Self::TokenEventAudit
        )
    }

    /// The production spill directory for this table.
    #[must_use]
    // TEST-EXEMPT: exercised by the drain tests in this file, which spill and drain each table's default directory
    pub fn default_dir(self) -> PathBuf {
        Path::new(AUDIT_SPILL_BASE).join(self.table_name())
    }

    const fn index(self) -> usize {
        match self {
            Self::OrderAudit => 0,
            Self::PnlAudit => 1,
            Self::OrderLegPnl => 2,
            Self::LiveOrderEvents => 3,
            Self::TickConservationAudit => 4,
            Self::CasSessionAudit => 5,
            Self::OrderUpdateEvents => 6,
            Self::PositionUpdateEvents => 7,
            Self::WsEventAudit => 8,
            Self::FeedGapAudit => 9,
            Self::TokenEventAudit => 10,
        }
    }
}

/// Pre-registers every audit-spill series at zero, so the first spill of a
/// session is not consumed as a delta baseline.
// TEST-EXEMPT: metric registration only; called once from the drain task start
pub fn register_audit_spill_baseline() {
    for table in AuditSpillTable::ALL {
        let name = table.table_name();
        metrics::counter!("tv_audit_spill_rows_total", "table" => name).increment(0);
        metrics::counter!("tv_audit_spill_replayed_rows_total", "table" => name).increment(0);
        metrics::counter!("tv_audit_spill_refused_rows_total", "table" => name).increment(0);
        metrics::counter!("tv_audit_spill_quarantined_rows_total", "table" => name).increment(0);
        metrics::counter!("tv_audit_spill_replay_failed_total", "table" => name).increment(0);
        metrics::counter!("tv_audit_spill_backlog_stuck_total", "table" => name).increment(0);
        metrics::gauge!("tv_audit_spill_awaiting_confirm_files", "table" => name).set(0.0);
        if table.counts_as_order_chain_loss() {
            metrics::counter!(CHAIN_LOST_COUNTER, "source" => table.lost_source()).increment(0);
        }
    }
    metrics::counter!(BACKLOG_PAGE_COUNTER, "stage" => BACKLOG_PAGE_STAGE).increment(0);
}

/// One slot per table, sized from [`AuditSpillTable::ALL`]: a fixed length would
/// panic on the first drain round of a table added past it.
static AUDIT_SPILL_AWAITING_CONFIRM: [AtomicU64; AuditSpillTable::ALL.len()] =
    [const { AtomicU64::new(0) }; AuditSpillTable::ALL.len()];

fn record_audit_spill_awaiting_confirm(table: AuditSpillTable, files: u64) {
    AUDIT_SPILL_AWAITING_CONFIRM[table.index()].store(files, Ordering::Relaxed);
    metrics::gauge!(
        "tv_audit_spill_awaiting_confirm_files",
        "table" => table.table_name()
    )
    .set(files as f64);
}

/// Total ACKed audit spill files currently held on disk awaiting DA-13b
/// durability confirmation (2 clean WAL probes + `WATERMARK_DURABILITY_LAG_SECS`)
/// across every audit spill table. O(1) lock-free atomic reads.
#[must_use]
pub fn audit_spill_awaiting_confirm_total() -> u64 {
    AUDIT_SPILL_AWAITING_CONFIRM.iter().fold(0u64, |acc, slot| {
        acc.saturating_add(slot.load(Ordering::Relaxed))
    })
}

/// The shipped counter a stale backlog pages on: a leg of the order-audit
/// chain-loss alarm (`order-side-alarms.tf`, m2).
const BACKLOG_PAGE_COUNTER: &str = "tv_order_audit_persist_errors_total";

/// The `stage` label of a backlog page on [`BACKLOG_PAGE_COUNTER`].
const BACKLOG_PAGE_STAGE: &str = "spill_backlog";

/// Cache refresh window for [`AuditSpillUsageCache`], in seconds. Mirrors the
/// 5-second TTL used by `SpillHeldBytesCache` in tick/depth persistence so an
/// outage burst of thousands of audit spills stays O(1) instead of scanning up
/// to 50,000 files on every single spill (`O(N^2)` `stat(2)` syscalls).
const AUDIT_SPILL_USAGE_CACHE_TTL_SECS: u64 = 5;
const AUDIT_SPILL_USAGE_CACHE_TTL: Duration = Duration::from_secs(AUDIT_SPILL_USAGE_CACHE_TTL_SECS);
/// Shorter O(1) cache TTL when the cached count is already AT/OVER the byte or
/// file ceiling and the directory `(mtime, len)` fingerprint has NOT changed.
/// Prevents a saturated spill directory (50,000 files) from falling back to an
/// O(50,000) `stat(2)` scan on every refused spill while still re-checking
/// within 1 second if a coarse filesystem tick hides an external drain delete.
const AUDIT_SPILL_CEILING_CACHE_TTL_SECS: u64 = 1;
const AUDIT_SPILL_CEILING_CACHE_TTL: Duration =
    Duration::from_secs(AUDIT_SPILL_CEILING_CACHE_TTL_SECS);
/// Below this file count, `dir_usage` is bounded O(<=64) (~20 µs) and runs
/// directly so external single-file sparse fillers or deletes inside the same
/// coarse filesystem clock tick are observed with 1-byte exactness. Above it,
/// steady-state outage bursts use the O(1) cached counters gated by a single
/// `stat(dir)` `(mtime, len)` fingerprint.
const AUDIT_SPILL_CACHE_MIN_FILES: usize = 64;

fn dir_fingerprint(dir: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::symlink_metadata(dir).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

#[derive(Debug, Default)]
struct AuditSpillUsageState {
    bytes: u64,
    files: usize,
    refreshed_at: Option<std::time::Instant>,
    dir_fp: Option<(std::time::SystemTime, u64)>,
}

/// Shared O(1) cached `(bytes, files)` counter for one [`AuditSpill`] target.
#[derive(Debug, Default)]
struct AuditSpillUsageCache {
    inner: std::sync::Mutex<AuditSpillUsageState>,
}

impl AuditSpillUsageCache {
    /// Returns cached `(bytes, files)`, refreshing via `dir_usage` when:
    /// - uninitialized or stale (> 5s under ceiling, > 1s at/over ceiling),
    /// - file count is below [`AUDIT_SPILL_CACHE_MIN_FILES`] (bounded O(1) scan),
    /// - or directory `(mtime, len)` changed externally (e.g. drain or sibling writer).
    fn check_usage(&self, dir: &Path, new_bytes: u64) -> (u64, usize) {
        let now = std::time::Instant::now();
        let current_fp = dir_fingerprint(dir);
        let cached = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.refreshed_at {
                Some(ts)
                    if guard.files >= AUDIT_SPILL_CACHE_MIN_FILES
                        && current_fp.is_some()
                        && guard.dir_fp == current_fp =>
                {
                    let under_ceiling = guard.files < AUDIT_SPILL_MAX_FILES_PER_TABLE
                        && guard.bytes.saturating_add(new_bytes) <= AUDIT_SPILL_MAX_BYTES_PER_TABLE;
                    let ttl = if under_ceiling {
                        AUDIT_SPILL_USAGE_CACHE_TTL
                    } else {
                        AUDIT_SPILL_CEILING_CACHE_TTL
                    };
                    (now.saturating_duration_since(ts) < ttl).then_some((guard.bytes, guard.files))
                }
                _ => None,
            }
        };
        if let Some(hit) = cached {
            return hit;
        }
        // Perform directory scan OUTSIDE the mutex so concurrent callers never
        // serialize on filesystem I/O.
        let (bytes, files) = dir_usage(dir);
        let post_fp = dir_fingerprint(dir);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.bytes = bytes;
        guard.files = files;
        guard.refreshed_at = Some(now);
        guard.dir_fp = post_fp;
        (bytes, files)
    }

    /// O(1) incremental update after a spill file lands on disk.
    fn record_added(&self, dir: &Path, added_bytes: u64) {
        let post_fp = dir_fingerprint(dir);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.refreshed_at.is_some() {
            guard.bytes = guard.bytes.saturating_add(added_bytes);
            guard.files = guard.files.saturating_add(1);
            guard.dir_fp = post_fp;
        }
    }
}

/// Process-wide shared usage caches per production audit spill table so
/// multiple writers targeting the same table share O(1) accounting.
static SHARED_TABLE_CACHES: [std::sync::OnceLock<std::sync::Arc<AuditSpillUsageCache>>;
    AuditSpillTable::ALL.len()] =
    [const { std::sync::OnceLock::new() }; AuditSpillTable::ALL.len()];

fn shared_table_cache(table: AuditSpillTable) -> std::sync::Arc<AuditSpillUsageCache> {
    std::sync::Arc::clone(
        SHARED_TABLE_CACHES[table.index()]
            .get_or_init(|| std::sync::Arc::new(AuditSpillUsageCache::default())),
    )
}

/// One table's spill target, held by a writer.
#[derive(Debug, Clone)]
pub struct AuditSpill {
    dir: PathBuf,
    table: AuditSpillTable,
    usage_cache: std::sync::Arc<AuditSpillUsageCache>,
}

impl AuditSpill {
    /// The production spill target for `table`.
    #[must_use]
    // TEST-EXEMPT: one-line constructor; the spill tests in this file build the same struct and the audit writers call it
    pub fn for_table(table: AuditSpillTable) -> Self {
        Self {
            dir: table.default_dir(),
            table,
            usage_cache: shared_table_cache(table),
        }
    }

    /// A spill target in an explicit directory, with its own usage cache.
    #[must_use]
    pub(crate) fn in_dir(table: AuditSpillTable, dir: PathBuf) -> Self {
        Self {
            dir,
            table,
            usage_cache: std::sync::Arc::new(AuditSpillUsageCache::default()),
        }
    }

    /// The directory this target writes to (tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Writes one failed batch (`payload`, holding `rows` whole rows) to a new
    /// immutable spill file and returns its path.
    ///
    /// O(1) steady-state cap check via a 5-second cached `(bytes, files)`
    /// tracker (rescanned lazily on init/TTL or when approaching the ceiling so
    /// drain completions never cause false `StorageFull` refusals); one file
    /// write, one `fsync` of the file and one of the directory. Order writers
    /// call it after a failed flush. The daily conservation task calls it
    /// before sending its receipt.
    ///
    /// # Errors
    /// `StorageFull` when the directory is at its byte or file ceiling,
    /// `InvalidInput` for an empty batch, or the underlying I/O error.
    pub fn spill(&self, payload: &[u8], rows: usize) -> std::io::Result<PathBuf> {
        if payload.is_empty() || rows == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "empty audit spill batch",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let new_bytes = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        let (bytes, files) = self.usage_cache.check_usage(&self.dir, new_bytes);
        if files >= AUDIT_SPILL_MAX_FILES_PER_TABLE
            || bytes.saturating_add(new_bytes) > AUDIT_SPILL_MAX_BYTES_PER_TABLE
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                format!(
                    "audit spill directory at its ceiling ({bytes} bytes, {files} files; \
                     caps {AUDIT_SPILL_MAX_BYTES_PER_TABLE} bytes, \
                     {AUDIT_SPILL_MAX_FILES_PER_TABLE} files)"
                ),
            ));
        }
        let name = spill_file_name(rows);
        let final_path = self.dir.join(&name);
        let tmp_path = self.dir.join(format!("{name}.{TMP_EXTENSION}"));
        let written = write_and_sync(&tmp_path, payload)
            .and_then(|()| crate::seal_spill::rename_noreplace(&tmp_path, &final_path));
        if let Err(err) = written {
            // A tmp file left behind would be quarantined as stale later;
            // remove it now so the failed spill leaves nothing half-done.
            if let Err(remove_err) = std::fs::remove_file(&tmp_path) {
                tracing::debug!(%remove_err, "could not remove a failed audit spill tmp file");
            }
            return Err(err);
        }
        self.usage_cache.record_added(&self.dir, new_bytes);
        // The file is complete and in place, so the drain will replay it.
        // A failed directory sync only weakens its survival of a power cut;
        // reporting the batch as refused would count rows as lost that are
        // in fact replayed.
        if let Err(err) = sync_dir(&self.dir) {
            let code = self.table.error_code().code_str();
            error!(
                code = code,
                table = self.table.table_name(),
                path = %final_path.display(),
                %err,
                "{code}: an audit spill file is written but its directory could not be \
                 synced — the rows are kept and replayed, though a power cut now could \
                 lose the file"
            );
        }
        Ok(final_path)
    }
}

/// Spills a failed writer batch, or reports why it could not.
///
/// Returns `true` when the rows are safe on disk; the caller then clears its
/// buffer WITHOUT counting a discard. Returns `false` when there is no spill
/// target or the spill failed; the caller then discards and counts as before.
/// A refused spill is counted here and logged once with the table's error code.
pub fn spill_failed_batch(spill: Option<&AuditSpill>, payload: &[u8], rows: usize) -> bool {
    let Some(spill) = spill else {
        return false;
    };
    let name = spill.table.table_name();
    let code = spill.table.error_code().code_str();
    match store_batch(spill, payload, rows) {
        Ok(path) => {
            error!(
                code = code,
                table = name,
                rows,
                path = %path.display(),
                "{code}: {name} flush failed — {rows} row(s) written to the disk tier, \
                 not lost; they are replayed into QuestDB once it answers"
            );
            true
        }
        Err(err) => {
            error!(
                code = code,
                table = name,
                rows,
                %err,
                "{code}: {name} flush failed and the disk tier refused the batch — \
                 {rows} row(s) will be discarded"
            );
            false
        }
    }
}

/// Writes `rows` whole rows to `spill` and counts them as stored or refused.
fn store_batch(spill: &AuditSpill, payload: &[u8], rows: usize) -> std::io::Result<PathBuf> {
    let name = spill.table.table_name();
    let stored = spill.spill(payload, rows);
    if stored.is_ok() {
        metrics::counter!("tv_audit_spill_rows_total", "table" => name).increment(rows as u64);
    } else {
        metrics::counter!("tv_audit_spill_refused_rows_total", "table" => name)
            .increment(rows as u64);
    }
    stored
}

/// Moves a writer's buffered rows to the disk tier, for a writer that keeps
/// its rows after a failed flush. Returns whether they are on disk; the buffer
/// is then empty. Otherwise the rows stay in memory, as before.
///
/// Only a refusal is logged: the caller has already said the flush failed.
pub(crate) fn spill_buffered_rows(
    spill: Option<&AuditSpill>,
    buffer: &mut questdb::ingress::Buffer,
    pending: &mut usize,
) -> bool {
    let Some(spill) = spill.filter(|_| *pending > 0) else {
        return false;
    };
    if let Err(err) = store_batch(spill, buffer.as_bytes(), *pending) {
        let code = spill.table.error_code().code_str();
        error!(
            code = code,
            table = spill.table.table_name(),
            rows = *pending,
            %err,
            "{code}: the disk tier refused these rows; they are held in memory only"
        );
        return false;
    }
    buffer.clear();
    *pending = 0;
    true
}

/// [`spill_buffered_rows`], once such a buffer has reached the bound at which
/// `ilp_overflow` would discard it. Returns the rows saved.
pub(crate) fn spill_when_full(
    spill: Option<&AuditSpill>,
    buffer: &mut questdb::ingress::Buffer,
    pending: &mut usize,
) -> usize {
    let rows = *pending;
    if rows >= crate::ilp_overflow::MAX_PENDING_ROWS && spill_buffered_rows(spill, buffer, pending)
    {
        rows
    } else {
        0
    }
}

/// Rewinds an ILP `Buffer` back to its pre-row marker after a partial encode
/// failure. Falls back to clearing the whole buffer + resetting counters only
/// if no marker was set. O(1).
pub(crate) fn rewind_ilp_buffer_after_error(
    buffer: &mut questdb::ingress::Buffer,
    pending: &mut usize,
    committed_len: Option<&mut usize>,
) {
    if buffer.rewind_to_marker().is_err() {
        buffer.clear();
        *pending = 0;
        if let Some(len) = committed_len {
            *len = 0;
        }
    }
}

/// Post-flush WAL-suspect check (DA-13b): returns `Ok(true)` when the flush is
/// clean and confirmed, `Ok(false)` when WAL turned suspect or an episode
/// intervened mid-flush AND the batch was durably rescued to `spill`, or
/// `Err(())` when WAL turned suspect AND the disk tier refused the batch.
pub(crate) fn confirm_or_rescue_post_flush(
    spill: Option<&AuditSpill>,
    pre_episode: u64,
    saved_bytes: &[u8],
    rows: usize,
) -> std::result::Result<bool, ()> {
    confirm_or_rescue_post_flush_on(
        spill,
        crate::wal_applied_watermark::applied_watermark(),
        pre_episode,
        saved_bytes,
        rows,
    )
}

/// Same as [`confirm_or_rescue_post_flush`], reading from an explicit watermark
/// instance (allows isolated unit testing without mutating the process global).
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_token_and_audit_writers_respect_da13b_sink_suspect
pub(crate) fn confirm_or_rescue_post_flush_on(
    spill: Option<&AuditSpill>,
    wm: &crate::wal_applied_watermark::AppliedWatermark,
    pre_episode: u64,
    saved_bytes: &[u8],
    rows: usize,
) -> std::result::Result<bool, ()> {
    confirm_or_rescue_post_flush_with(
        spill,
        wm.is_sink_suspect(),
        wm.suspect_episode_count(),
        pre_episode,
        saved_bytes,
        rows,
    )
}

fn confirm_or_rescue_post_flush_with(
    spill: Option<&AuditSpill>,
    is_suspect: bool,
    post_episode: u64,
    pre_episode: u64,
    saved_bytes: &[u8],
    rows: usize,
) -> std::result::Result<bool, ()> {
    if !is_suspect && post_episode == pre_episode {
        return Ok(true);
    }
    if spill_failed_batch(spill, saved_bytes, rows) {
        Ok(false)
    } else {
        Err(())
    }
}

/// Bytes and file count of the files directly in `dir` (waiting and `.tmp`
/// files). The quarantine sub-directory is not counted.
fn dir_usage(dir: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut files = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (bytes, files);
    };
    for entry in entries.filter_map(std::result::Result::ok) {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
            files = files.saturating_add(1);
        }
    }
    (bytes, files)
}

fn parse_spill_file_nanos(path: &Path) -> Option<i64> {
    path.file_name()?
        .to_str()?
        .split('-')
        .next()?
        .parse::<i64>()
        .ok()
}

/// Age in seconds, at `now_nanos`, of the oldest waiting spill file in an
/// already-sorted `files` list (`list_spill_files` returns oldest first).
/// O(1) on well-formed spill filenames — avoids re-listing the directory.
fn oldest_spill_age_secs_from_files(files: &[PathBuf], now_nanos: i64) -> Option<u64> {
    let oldest = files.iter().find_map(|path| parse_spill_file_nanos(path))?;
    let age_nanos = now_nanos.saturating_sub(oldest).max(0);
    Some(u64::try_from(age_nanos / 1_000_000_000).unwrap_or(0))
}

/// Age in seconds, at `now_nanos`, of the oldest waiting spill file in `dir`,
/// read from its name. `None` when nothing waits.
#[cfg(test)]
fn oldest_spill_age_secs(dir: &Path, now_nanos: i64) -> Option<u64> {
    let files = list_spill_files(dir);
    oldest_spill_age_secs_from_files(&files, now_nanos)
}

/// `<unix_nanos:020>-<pid>-<seq:010>-<rows>.ilp`: sorts oldest first, unique
/// per process, and carries the row count so the drain never has to parse
/// ILP (a string field may hold an escaped newline).
fn spill_file_name(rows: usize) -> String {
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0).max(0);
    let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{nanos:020}-{}-{seq:010}-{rows}.{SPILL_FILE_EXTENSION}",
        std::process::id()
    )
}

/// The row count encoded in a spill file name (`.ilp`, or an unfinished
/// `.ilp.tmp`), or `None` for a foreign name.
#[must_use]
pub fn rows_in_spill_file_name(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let name = name
        .strip_suffix(&format!(".{TMP_EXTENSION}"))
        .unwrap_or(name);
    let stem = name.strip_suffix(&format!(".{SPILL_FILE_EXTENSION}"))?;
    stem.rsplit('-').next()?.parse().ok()
}

/// Mode of an audit spill file: owner read/write only. These rows are order
/// and P&L history kept for SEBI; the process default umask left them
/// readable by every local user (2026-10-11).
const AUDIT_SPILL_FILE_MODE: u32 = 0o600;

fn write_and_sync(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(AUDIT_SPILL_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "audit spill temp path is not a regular file",
        ));
    }
    file.write_all(payload)?;
    file.sync_all()
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    crate::seal_spill::sync_directory(dir)
}

/// Reads an audit spill file without following symlinks or blocking on FIFOs,
/// enforcing [`AUDIT_SPILL_MAX_BYTES_PER_TABLE`] as a hard upper bound on RAM.
fn read_audit_spill_file_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("audit spill path {} is not a regular file", path.display()),
        ));
    }
    if meta.len() > AUDIT_SPILL_MAX_BYTES_PER_TABLE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "audit spill file {} exceeds {AUDIT_SPILL_MAX_BYTES_PER_TABLE}-byte cap ({} bytes)",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(AUDIT_SPILL_MAX_BYTES_PER_TABLE.saturating_add(1))
        .read_to_end(&mut buf)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > AUDIT_SPILL_MAX_BYTES_PER_TABLE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "audit spill file {} grew past {AUDIT_SPILL_MAX_BYTES_PER_TABLE}-byte cap",
                path.display()
            ),
        ));
    }
    Ok(buf)
}

/// What one drain round did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AuditDrainOutcome {
    /// Files fully accepted by QuestDB and deleted.
    pub files_replayed: u64,
    /// Rows in those files.
    pub rows_replayed: u64,
    /// Files QuestDB permanently refused, moved to quarantine.
    pub files_quarantined: u64,
    /// Empty (0-byte) spill files removed without POSTing.
    pub files_empty_deleted: u64,
    /// Rows QuestDB refused one by one (line isolation) and set aside in
    /// `quarantine/<file>.rejected-lines`; the rest of their file landed.
    pub rows_isolated: u64,
    /// Files whose `/write` POST returned 2xx and that are held intact on disk
    /// awaiting DA-13b confirmation (2 clean WAL-suspension probes +
    /// `WATERMARK_DURABILITY_LAG_SECS` with zero intervening suspicion episodes).
    pub files_awaiting_confirm: u64,
    /// The round stopped after [`crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP`]
    /// files in a row were quarantined with the same status: the server is
    /// refusing the table, not a file, so the rest wait for a fix (B1).
    pub stopped_on_refusal_streak: bool,
    /// The round ended early (a transient failure, suspect sink, or the refusal
    /// streak above); the remaining files stay for the next round.
    pub failed: bool,
}

/// Clean `wal_suspension_watcher` probes required after HTTP 2xx before an
/// audit spill file may be unlinked (matches `SPILL_EMPTY_CONFIRM_PROBES`).
const AUDIT_SPILL_CONFIRM_PROBES: u64 = 2;

/// Hard O(1) memory bound on in-flight DA-13b ack confirmation entries per table.
const MAX_AUDIT_SPILL_CONFIRM_ENTRIES: usize = 512;

/// Per-file DA-13b acknowledgement watermark held across drain rounds so an
/// audit spill file is NEVER deleted before QuestDB WAL apply has confirmed
/// durability across two clean probes + `WATERMARK_DURABILITY_LAG_SECS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AuditSpillAckState {
    first_episode: u64,
    /// Monotonic second (`wal_applied_watermark::mono_nanos() / 1_000_000_000`)
    /// at last ACK so `WATERMARK_DURABILITY_LAG_SECS` is immune to NTP jumps.
    mono_secs: u64,
    last_ack_probes: u64,
    rejected_rows: u64,
    rows_in_file: u64,
    /// When `Some(status)`, the file had earlier chunks accepted (HTTP 2xx)
    /// and a later chunk permanently refused (`status`). Quarantine is deferred
    /// until DA-13b confirms the accepted prefix so a mid-round WAL suspension
    /// rewinds and replays the whole file instead of losing Chunk 1 (Reviewer 2 HIGH #6).
    refused_status: Option<u16>,
    accepted_rows: u64,
}

impl AuditSpillAckState {
    /// DA-13b confirmation verdict: `Ok(true)` when durable, `Ok(false)` when
    /// still waiting for probes/lag, `Err(())` when a suspicion episode began
    /// before confirmation (caller MUST re-POST; DEDUP UPSERT makes replay safe).
    fn confirm_status(&self, view: &SpillSinkView) -> Result<bool, ()> {
        if view.suspect {
            return Err(());
        }
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let needed_probes = self
            .last_ack_probes
            .saturating_add(AUDIT_SPILL_CONFIRM_PROBES);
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

/// Bounded map of ACKed audit spill files awaiting DA-13b durability confirmation.
#[derive(Debug, Default)]
struct AuditSpillConfirmMap {
    entries: BTreeMap<PathBuf, AuditSpillAckState>,
}

impl AuditSpillConfirmMap {
    fn prune_absent(&mut self, live_files: &[PathBuf]) {
        if self.entries.is_empty() {
            return;
        }
        let live: std::collections::HashSet<&Path> =
            live_files.iter().map(PathBuf::as_path).collect();
        self.entries.retain(|path, _| live.contains(path.as_path()));
    }

    fn get(&self, path: &Path) -> Option<AuditSpillAckState> {
        self.entries.get(path).copied()
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_full(&self) -> bool {
        self.entries.len() >= MAX_AUDIT_SPILL_CONFIRM_ENTRIES
    }

    fn insert_bounded(&mut self, path: PathBuf, state: AuditSpillAckState) -> bool {
        if self.entries.contains_key(&path) || !self.is_full() {
            self.entries.insert(path, state);
            true
        } else {
            false
        }
    }

    fn clear_stopped_refused(&mut self, prev_streak: QuarantineStreak) {
        self.entries.retain(|path, ack| {
            let stale = ack
                .refused_status
                .is_some_and(|st| streak_already_stopped_for(prev_streak, st));
            if stale {
                forget_audit_rejected_high_water(path);
            }
            !stale
        });
    }
}

/// Bounded per-file high-water byte offset of chunks whose permanently refused
/// lines have ALREADY been set aside into `quarantine/<file>.rejected-lines`,
/// tagged with the QuestDB suspicion `episode` in which it was recorded
/// (Wave-33 Attacker 2 H4). Mismatched episodes read as `0` so a suspicion
/// transition can never hide newly refused lines behind stale high-water state.
#[derive(Default)]
struct AuditRejectedHighWaterStore {
    map: BTreeMap<PathBuf, (u64, usize)>,
    order: std::collections::VecDeque<PathBuf>,
}

impl AuditRejectedHighWaterStore {
    fn get(&self, path: &Path, episode: u64) -> usize {
        self.map
            .get(path)
            .copied()
            .filter(|&(ep, _)| ep == episode)
            .map_or(0, |(_, hw)| hw)
    }

    fn advance(&mut self, path: &Path, episode: u64, end: usize) {
        if end == 0 {
            return;
        }
        if let Some((ep, prev)) = self.map.get_mut(path) {
            if *ep == episode {
                *prev = (*prev).max(end);
            } else {
                *ep = episode;
                *prev = end;
            }
            return;
        }
        while self.map.len() >= MAX_AUDIT_SPILL_CONFIRM_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        let owned = path.to_path_buf();
        self.map.insert(owned.clone(), (episode, end));
        self.order.push_back(owned);
    }

    fn remove(&mut self, path: &Path) {
        self.map.remove(path);
        if self.order.len() > MAX_AUDIT_SPILL_CONFIRM_ENTRIES.saturating_mul(2) {
            self.order.retain(|p| self.map.contains_key(p));
        }
    }

    fn prune_dir_absent(&mut self, dir: &Path, live_files: &[PathBuf]) {
        if self.map.is_empty() {
            return;
        }
        let live: std::collections::HashSet<&Path> =
            live_files.iter().map(PathBuf::as_path).collect();
        self.map
            .retain(|p, _| p.parent() != Some(dir) || live.contains(p.as_path()));
        self.order.retain(|p| self.map.contains_key(p));
    }
}

static AUDIT_REJECTED_HIGH_WATER: std::sync::LazyLock<
    std::sync::Mutex<AuditRejectedHighWaterStore>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(AuditRejectedHighWaterStore::default()));

fn audit_rejected_high_water(path: &Path, episode: u64) -> usize {
    AUDIT_REJECTED_HIGH_WATER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path, episode)
}

fn advance_audit_rejected_high_water(path: &Path, episode: u64, end: usize) {
    AUDIT_REJECTED_HIGH_WATER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .advance(path, episode, end);
}

fn forget_audit_rejected_high_water(path: &Path) {
    AUDIT_REJECTED_HIGH_WATER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

fn prune_audit_rejected_high_water(dir: &Path, live_files: &[PathBuf]) {
    AUDIT_REJECTED_HIGH_WATER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .prune_dir_absent(dir, live_files);
}

/// Reads a bracketed [`SpillSinkView`] snapshot (live via `SpillSinkView::current()`
/// when `view.live` is true, or deterministic test `view` otherwise). O(1).
fn fresh_sink_view(view: &SpillSinkView) -> SpillSinkView {
    if view.live {
        SpillSinkView::current()
    } else {
        *view
    }
}

/// Replays every spill file in `dir` into QuestDB, oldest first.
///
/// O(files) per round. A 2xx deletes the file (immediately in direct test calls;
/// after DA-13b WAL-apply confirmation in `run_drain_loop`). A permanent refusal
/// (400, 413 or 422) first isolates the refused rows by bisection, as the tick
/// replay does (B1, 2026-11-13): every row QuestDB takes lands, only the rows it
/// refuses one by one are set aside in `quarantine/<file>.rejected-lines`,
/// and the file is then deleted. A refusal no row of the file survives (or
/// past the isolation caps) moves the whole file to `quarantine/` and counts
/// the rows that did not land as lost; after
/// [`crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP`] such files in
/// a row with the same status the round stops, so a refusal of the whole
/// table does not set the backlog aside. The drain loop carries that streak
/// across rounds (B1 review): while the same status keeps coming back, later
/// rounds keep the next file in place and stop, so at most that many files
/// are ever set aside until a file lands again. Anything else ends the round with
/// the file kept, so a struggling QuestDB is not pushed harder; the next
/// round starts from the same file. No session-window filter is applied:
/// every row is replayed as written.
// TEST-EXEMPT: covered by the drain tests in this file (replay, refusal and quarantine outcomes)
pub async fn drain_audit_spill_dir(
    dir: &Path,
    table: AuditSpillTable,
    url: &str,
    client: &Client,
) -> AuditDrainOutcome {
    drain_with_streak_and_view(
        dir,
        table,
        url,
        client,
        &mut QuarantineStreak::default(),
        None,
        None,
    )
    .await
}

/// Whether a whole-file refusal with `status` continues a refusal streak that
/// ALREADY reached [`crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP`]
/// (B1 review, 2026-11-13). Such a file is kept in place, not set aside: the
/// server is refusing the table, and the streak lives across rounds, so the
/// backlog waits for a fix instead of draining into quarantine three files a
/// round. Pure, O(1).
fn streak_already_stopped_for(streak: QuarantineStreak, status: u16) -> bool {
    let mut next = streak;
    streak.count() >= crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP
        && next.record(status)
        && next.count() > streak.count()
}

/// Per spill folder, the last file probed past a head file kept in place by a
/// tripped refusal streak (2026-12-24).
///
/// A tripped streak keeps the oldest file and tries ONE file past it each
/// round. That was always the same second file, so five bad files in a row
/// blocked every good file behind them until a restart. The probe now moves on
/// one file each round (wrapping at the end), so a good file is reached within
/// as many rounds as there are waiting files. At most one entry per folder.
static PROBED_PAST_HEAD: std::sync::Mutex<BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(BTreeMap::new());

fn probed_past_head_cursor(dir: &Path) -> Option<PathBuf> {
    PROBED_PAST_HEAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(dir)
        .cloned()
}

/// Remembers `probed` as `dir`'s last probe; `None` starts over from the file
/// after the head.
fn set_probed_past_head_cursor(dir: &Path, probed: Option<PathBuf>) {
    let mut cursors = PROBED_PAST_HEAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match probed {
        Some(path) => cursors.insert(dir.to_path_buf(), path),
        None => cursors.remove(dir),
    };
}

/// Records row accounting and unlinks a fully accepted audit spill file.
/// Returns `Ok(())` on successful unlink (metrics credited once) or `Err(())`
/// when removal failed (metrics deferred to the round that removes it).
async fn finalize_accepted_file(
    path: &Path,
    table: AuditSpillTable,
    rows_in_file: u64,
    rejected_rows: u64,
    outcome: &mut AuditDrainOutcome,
) -> Result<(), ()> {
    let name = table.table_name();
    let code = table.error_code().code_str();
    let landed_rows = rows_in_file.saturating_sub(rejected_rows);
    if let Err(err) = remove_replayed_file(path).await {
        // Re-POSTed next round; the DEDUP key makes that harmless.
        // B1 review: the isolated rows are NOT counted here; the
        // round that removes the file counts them, once. (The
        // `.rejected-lines` file can gain a second copy of them.)
        error!(
            code = code,
            table = name,
            path = %path.display(),
            %err,
            "{code}: replayed an audit spill file but could not delete it — \
             it will be re-sent (idempotent)"
        );
        outcome.failed = true;
        return Err(());
    }
    forget_audit_rejected_high_water(path);
    if rejected_rows > 0 {
        outcome.rows_isolated = outcome.rows_isolated.saturating_add(rejected_rows);
        metrics::counter!("tv_audit_spill_quarantined_rows_total", "table" => name)
            .increment(rejected_rows);
        if table.counts_as_order_chain_loss() {
            metrics::counter!(CHAIN_LOST_COUNTER, "source" => table.lost_source())
                .increment(rejected_rows);
        }
        error!(
            code = code,
            table = name,
            rows = rejected_rows,
            path = %path.display(),
            "{code}: QuestDB refused {rejected_rows} row(s) of an audit spill \
             file one by one; they are kept in quarantine (.rejected-lines), the \
             rest of the file was replayed"
        );
    }
    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
    outcome.rows_replayed = outcome.rows_replayed.saturating_add(landed_rows);
    metrics::counter!("tv_audit_spill_replayed_rows_total", "table" => name).increment(landed_rows);
    Ok(())
}

/// [`drain_audit_spill_dir`] with the refusal streak carried in from earlier
/// rounds (kept for synchronous tests that bypass DA-13b probe waiting).
#[cfg(test)]
async fn drain_with_streak(
    dir: &Path,
    table: AuditSpillTable,
    url: &str,
    client: &Client,
    streak: &mut QuarantineStreak,
) -> AuditDrainOutcome {
    drain_with_streak_and_view(dir, table, url, client, streak, None, None).await
}

/// [`drain_audit_spill_dir`] with cross-round refusal streak and optional
/// DA-13b `SpillSinkView` durability confirmation.
#[allow(clippy::too_many_arguments)] // APPROVED: cold drain helper threading streak + optional DA-13b confirmation state
async fn drain_with_streak_and_view(
    dir: &Path,
    table: AuditSpillTable,
    url: &str,
    client: &Client,
    streak: &mut QuarantineStreak,
    view: Option<&SpillSinkView>,
    confirm: Option<&mut AuditSpillConfirmMap>,
) -> AuditDrainOutcome {
    let dir_tmp = dir.to_path_buf();
    crate::off_worker::off_worker(move || quarantine_stale_tmp_files(&dir_tmp, table));
    let files = crate::off_worker::off_worker(|| list_spill_files(dir));
    drain_listed_with_streak_and_view(dir, &files, table, url, client, streak, view, confirm).await
}

#[allow(clippy::too_many_arguments)] // APPROVED: internal drain worker over pre-listed files
async fn drain_listed_with_streak_and_view(
    dir: &Path,
    files: &[PathBuf],
    table: AuditSpillTable,
    url: &str,
    client: &Client,
    streak: &mut QuarantineStreak,
    view: Option<&SpillSinkView>,
    mut confirm: Option<&mut AuditSpillConfirmMap>,
) -> AuditDrainOutcome {
    let name = table.table_name();
    let code = table.error_code().code_str();
    let mut outcome = AuditDrainOutcome::default();
    prune_audit_rejected_high_water(dir, files);
    if let Some(map) = confirm.as_deref_mut() {
        map.prune_absent(files);
    }
    // Wave-25 (DA-13b): never POST or delete audit spill files while QuestDB's
    // WAL sink is suspect — wait until the table recovers so 2xx ACKs cannot
    // delete SEBI rows from disk while WAL apply is suspended.
    if view.is_some_and(|v| v.suspect) {
        if !files.is_empty() {
            outcome.failed = true;
        }
        // Wave-32 F15: preserve awaiting-confirm count during an active outage
        // so `tv_audit_spill_awaiting_confirm_files` never drops to 0.
        if let Some(map) = confirm.as_deref() {
            outcome.files_awaiting_confirm = map.len() as u64;
        }
        return outcome;
    }
    // B1 review 2: whether this round already kept a refused head file in
    // place and went on to probe the next file once.
    let mut probed_past_head = false;
    // 2026-12-24: which file that probe is (`PROBED_PAST_HEAD`).
    let mut probe_sent = false;
    let mut last_probed = None;
    for path in files {
        let _receipt_owner = if table == AuditSpillTable::TickConservationAudit {
            Some(
                crate::tick_conservation_audit_persistence::RECEIPT_DELIVERY
                    .lock()
                    .await,
            )
        } else {
            None
        };
        if let (Some(v), Some(map)) = (view, confirm.as_deref_mut())
            && let Some(ack) = map.get(path)
        {
            match ack.confirm_status(v) {
                Ok(true) => {
                    if let Some(status) = ack.refused_status {
                        // Wave-32 F13 + Hostile Review #2: when the refusal streak is
                        // already stopped and earlier chunks are DA-13b confirmed, clear
                        // the confirmed entry and fall through to re-POST `path` as a
                        // live canary probe: while QuestDB still refuses with `status`,
                        // the downstream `streak_already_stopped_for` arm keeps `path`
                        // staged without quarantining and probes 1 file past head; once
                        // QuestDB recovers, 204 resets the streak and drains the backlog.
                        if streak_already_stopped_for(*streak, status) {
                            map.remove(path);
                            forget_audit_rejected_high_water(path);
                        } else {
                            match crate::off_worker::off_worker(|| quarantine(dir, path, table)) {
                                Ok(target) => {
                                    map.remove(path);
                                    forget_audit_rejected_high_water(path);
                                    let landed = ack.accepted_rows.min(ack.rows_in_file);
                                    if landed > 0 {
                                        outcome.rows_replayed =
                                            outcome.rows_replayed.saturating_add(landed);
                                        metrics::counter!(
                                            "tv_audit_spill_replayed_rows_total",
                                            "table" => name
                                        )
                                        .increment(landed);
                                    }
                                    let lost_rows = ack.rows_in_file.saturating_sub(landed);
                                    outcome.files_quarantined =
                                        outcome.files_quarantined.saturating_add(1);
                                    metrics::counter!(
                                        "tv_audit_spill_quarantined_rows_total",
                                        "table" => name
                                    )
                                    .increment(lost_rows);
                                    if table.counts_as_order_chain_loss() {
                                        metrics::counter!(
                                            CHAIN_LOST_COUNTER,
                                            "source" => table.lost_source()
                                        )
                                        .increment(lost_rows);
                                    }
                                    error!(
                                        code = code,
                                        table = name,
                                        status,
                                        rows = lost_rows,
                                        accepted_rows = landed,
                                        path = %target.display(),
                                        "{code}: DA-13b confirmed earlier chunks; quarantined permanently refused audit spill file ({lost_rows} row(s) set aside, not deleted)"
                                    );
                                    if streak.record(status) {
                                        outcome.stopped_on_refusal_streak = true;
                                        outcome.failed = true;
                                        error!(
                                            code = code,
                                            table = name,
                                            status,
                                            "{code}: QuestDB refused several {name} spill files in a row the same way; the round stops and the rest of the backlog waits on disk for a fix instead of being set aside"
                                        );
                                        break;
                                    }
                                    continue;
                                }
                                Err(err) => {
                                    error!(
                                        code = code,
                                        table = name,
                                        status,
                                        path = %path.display(),
                                        %err,
                                        "{code}: confirmed partially-accepted refused audit spill file could not be set aside — stopping round"
                                    );
                                    outcome.failed = true;
                                    break;
                                }
                            }
                        }
                    } else {
                        if finalize_accepted_file(
                            path,
                            table,
                            ack.rows_in_file,
                            ack.rejected_rows,
                            &mut outcome,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                        map.remove(path);
                        continue;
                    }
                }
                Ok(false) => {
                    outcome.files_awaiting_confirm =
                        outcome.files_awaiting_confirm.saturating_add(1);
                    continue;
                }
                Err(()) => {
                    warn!(
                        table = name,
                        path = %path.display(),
                        "QuestDB suspicion episode began before audit spill ACK was confirmed; re-POSTing file (DEDUP UPSERT idempotent)"
                    );
                    map.remove(path);
                    // Wave-32 F06: clear rejected high-water on suspicion rewind so
                    // rows returning 400 after rewind are never silently dropped.
                    forget_audit_rejected_high_water(path);
                }
            }
        }
        // Wave-26 / Wave-33 M10: if the confirmation map is at cap, do not
        // read/POST new files (avoids repeated POST + duplicate
        // `.rejected-lines` amplification on file #513), while continuing the
        // loop so already-ACKed files confirm. Do NOT prematurely increment
        // `outcome.files_awaiting_confirm` here; the exact `map.len()` is
        // published at the end of the round.
        if confirm
            .as_deref()
            .is_some_and(AuditSpillConfirmMap::is_full)
        {
            continue;
        }
        if probed_past_head && !probe_sent {
            // Skip the files earlier rounds already probed (sorted by name).
            if last_probed.as_ref().is_some_and(|last| path <= last) {
                continue;
            }
            probe_sent = true;
            set_probed_past_head_cursor(dir, Some(path.clone()));
        }
        let read_path = path.clone();
        let read_res =
            tokio::task::spawn_blocking(move || read_audit_spill_file_capped(&read_path))
                .await
                .unwrap_or_else(|err| {
                    Err(std::io::Error::other(format!(
                        "audit spill read task failed: {err}"
                    )))
                });
        let payload = match read_res {
            Ok(payload) => payload,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                error!(
                    code = code,
                    table = name,
                    path = %path.display(),
                    %err,
                    "{code}: could not read an audit spill file — kept for the next round"
                );
                outcome.failed = true;
                break;
            }
        };
        if payload.is_empty() {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {
                    outcome.files_empty_deleted = outcome.files_empty_deleted.saturating_add(1);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    outcome.files_empty_deleted = outcome.files_empty_deleted.saturating_add(1);
                }
                Err(err) => {
                    tracing::debug!(%err, "could not remove an empty audit spill file");
                }
            }
            continue;
        }
        let rows = rows_in_spill_file_name(path).unwrap_or_else(|| count_rows(&payload));
        // A database restore can replace the schema during a long-lived backlog.
        // Each conservation file contains exactly one daily receipt.
        if table == AuditSpillTable::TickConservationAudit
            && !crate::tick_conservation_audit_persistence::ensure_schema_before_replay(client, url)
                .await
        {
            outcome.failed = true;
            break;
        }
        // Wave-26 (DA-13b): bracket `post_file` with pre/post `SpillSinkView`
        // snapshots so an episode that starts AND clears during a slow POST
        // never gets stamped as clean `first_episode` and silently unlinked.
        let pre_post = view.map(fresh_sink_view);
        if pre_post.is_some_and(|p| p.suspect) {
            outcome.failed = true;
            break;
        }
        let pre_ep = pre_post.map_or(0, |p| p.suspect_episodes);
        let mut chunk_hw = audit_rejected_high_water(path, pre_ep);
        let verdict = post_file(&payload, url, client, dir, path, &mut chunk_hw).await;
        match verdict {
            PostVerdict::Accepted { rejected_rows } => {
                // Wave-33 H2 + H4: check post-POST suspicion BEFORE advancing
                // rejected high-water or resetting the refusal streak so a fake
                // 2xx into a WAL-suspended table can never wipe streak state or
                // poison high-water across an episode transition.
                let post_view = view.map(fresh_sink_view);
                if let Some(post) = post_view
                    && (post.suspect || post.suspect_episodes != pre_ep)
                {
                    forget_audit_rejected_high_water(path);
                    outcome.failed = true;
                    break;
                }
                advance_audit_rejected_high_water(path, pre_ep, chunk_hw);
                let prev_streak = *streak;
                streak.reset();
                if let Some(map) = confirm.as_deref_mut() {
                    map.clear_stopped_refused(prev_streak);
                }
                if probed_past_head {
                    set_probed_past_head_cursor(dir, None);
                    // The probe landed: this round did not stop on the streak.
                    outcome.stopped_on_refusal_streak = false;
                    outcome.failed = false;
                }
                if let (Some(post), Some(map)) = (post_view, confirm.as_deref_mut()) {
                    let ack = AuditSpillAckState {
                        first_episode: pre_ep,
                        mono_secs: post.mono_secs,
                        last_ack_probes: post.clean_probes,
                        rejected_rows,
                        rows_in_file: rows,
                        refused_status: None,
                        accepted_rows: 0,
                    };
                    if !map.insert_bounded(path.clone(), ack) {
                        break;
                    }
                } else if finalize_accepted_file(path, table, rows, rejected_rows, &mut outcome)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            PostVerdict::Refused { status, .. } if streak_already_stopped_for(*streak, status) => {
                // B1 review: the table is still refused the same way as when
                // the streak stopped an earlier round; keep this file where
                // it is (re-probed once a round) instead of setting it aside.
                let post_view = view.map(fresh_sink_view);
                if post_view.is_some_and(|p| p.suspect || p.suspect_episodes != pre_ep) {
                    forget_audit_rejected_high_water(path);
                } else {
                    advance_audit_rejected_high_water(path, pre_ep, chunk_hw);
                }
                outcome.stopped_on_refusal_streak = true;
                outcome.failed = true;
                // B1 review 2: one file past it is probed once a round. If it
                // lands, the refusals were per file, not the table: the streak
                // resets (above), the good files behind drain now, and the
                // kept file is judged anew (and set aside) next round. Before,
                // four bad files in a row blocked every later file for good.
                if !probed_past_head {
                    probed_past_head = true;
                    last_probed = probed_past_head_cursor(dir);
                    continue;
                }
                break;
            }
            PostVerdict::Refused {
                status,
                accepted_rows,
            } => {
                // Wave-28 (DB-H3 + Reviewer 2 HIGH #6): when earlier chunks of
                // this file were acked before a later chunk was refused, defer
                // quarantine until DA-13b confirmation (2 clean probes +
                // WATERMARK_DURABILITY_LAG_SECS with zero intervening episodes)
                // so a silent mid-round WAL suspension rewinds and replays the
                // whole file instead of losing Chunk 1.
                if accepted_rows > 0
                    && let Some(v) = view
                {
                    let post = fresh_sink_view(v);
                    if post.suspect || post.suspect_episodes != pre_ep {
                        warn!(
                            code = code,
                            table = name,
                            status,
                            accepted_rows,
                            path = %path.display(),
                            "QuestDB turned suspect before audit spill refusal on partially-accepted file; keeping file staged instead of quarantining"
                        );
                        // Wave-32 F06 / Wave-33 H4: clear rejected high-water on suspicion rewind.
                        forget_audit_rejected_high_water(path);
                        outcome.failed = true;
                        break;
                    }
                    advance_audit_rejected_high_water(path, pre_ep, chunk_hw);
                    if let Some(map) = confirm.as_deref_mut() {
                        let ack = AuditSpillAckState {
                            first_episode: pre_ep,
                            mono_secs: post.mono_secs,
                            last_ack_probes: post.clean_probes,
                            rejected_rows: 0,
                            rows_in_file: rows,
                            refused_status: Some(status),
                            accepted_rows,
                        };
                        if !map.insert_bounded(path.clone(), ack) {
                            break;
                        }
                        continue;
                    }
                }
                match crate::off_worker::off_worker(|| quarantine(dir, path, table)) {
                    Ok(target) => {
                        forget_audit_rejected_high_water(path);
                        // Rows of earlier chunks of the same file already landed;
                        // credit them as replayed and count only the rest as lost.
                        let landed = accepted_rows.min(rows);
                        if landed > 0 {
                            outcome.rows_replayed = outcome.rows_replayed.saturating_add(landed);
                            metrics::counter!("tv_audit_spill_replayed_rows_total", "table" => name)
                            .increment(landed);
                        }
                        let lost_rows = rows.saturating_sub(landed);
                        outcome.files_quarantined = outcome.files_quarantined.saturating_add(1);
                        metrics::counter!("tv_audit_spill_quarantined_rows_total", "table" => name)
                            .increment(lost_rows);
                        if table.counts_as_order_chain_loss() {
                            metrics::counter!(CHAIN_LOST_COUNTER, "source" => table.lost_source())
                                .increment(lost_rows);
                        }
                        error!(
                            code = code,
                            table = name,
                            status,
                            rows = lost_rows,
                            accepted_rows = landed,
                            path = %target.display(),
                            "{code}: QuestDB permanently refused an audit spill file — \
                             {lost_rows} row(s) set aside in quarantine (kept, not deleted)"
                        );
                        if streak.record(status) {
                            outcome.stopped_on_refusal_streak = true;
                            outcome.failed = true;
                            error!(
                                code = code,
                                table = name,
                                status,
                                "{code}: QuestDB refused several {name} spill files in a row the \
                             same way; the round stops and the rest of the backlog waits on \
                             disk for a fix instead of being set aside"
                            );
                            break;
                        }
                    }
                    Err(err) => {
                        error!(
                            code = code,
                            table = name,
                            status,
                            path = %path.display(),
                            %err,
                            "{code}: QuestDB refused an audit spill file and it could not be \
                             set aside — the round stops so it is not skipped silently"
                        );
                        outcome.failed = true;
                        break;
                    }
                }
            }
            PostVerdict::Transient => {
                // Wave-33 H4: only advance rejected high-water across transient
                // failures when post-POST confirms the sink stayed clean in the
                // same suspicion episode.
                let post_view = view.map(fresh_sink_view);
                if post_view.is_some_and(|p| p.suspect || p.suspect_episodes != pre_ep) {
                    forget_audit_rejected_high_water(path);
                } else {
                    advance_audit_rejected_high_water(path, pre_ep, chunk_hw);
                }
                outcome.failed = true;
                break;
            }
            PostVerdict::SetAsideFailed(err) => {
                let post_view = view.map(fresh_sink_view);
                if post_view.is_some_and(|p| p.suspect || p.suspect_episodes != pre_ep) {
                    forget_audit_rejected_high_water(path);
                } else {
                    advance_audit_rejected_high_water(path, pre_ep, chunk_hw);
                }
                error!(
                    code = code,
                    table = name,
                    path = %path.display(),
                    %err,
                    "{code}: QuestDB refused some rows of an audit spill file and they \
                     could not be set aside; the file is kept and the round stops"
                );
                outcome.failed = true;
                break;
            }
        }
    }
    if probed_past_head && !probe_sent {
        // Every waiting file has had its turn: start over next round.
        set_probed_past_head_cursor(dir, None);
    }
    // Wave-32 F15 / Wave-33 M10: publish exact awaiting-confirm count from the
    // confirmation map (never inflated by skipped files past cap 512, and never
    // dropped to 0 on early loop exit).
    if let Some(map) = confirm.as_deref() {
        outcome.files_awaiting_confirm = map.len() as u64;
    }
    outcome
}

enum PostVerdict {
    /// Every row landed except `rejected_rows`, which were set aside.
    Accepted {
        rejected_rows: u64,
    },
    /// Quarantine the whole file; `accepted_rows` of its rows already landed.
    Refused {
        status: u16,
        accepted_rows: u64,
    },
    Transient,
    /// Isolated rows could not be written to quarantine; keep the file.
    SetAsideFailed(std::io::Error),
}

/// Rows in `bytes`: row-ending newlines, plus a final row with none (including
/// a payload terminating on an escaped `\\\n` inside a quoted string). An
/// escaped newline inside a string field does not count. O(bytes), cold.
fn count_rows(bytes: &[u8]) -> u64 {
    // O(1) EXEMPT: begin: cold replay path, one pass over a chunk.
    let ends = (0..bytes.len()).filter(|&i| is_row_end(bytes, i)).count();
    // O(1) EXEMPT: end
    let torn_tail = !bytes.is_empty() && !is_row_end(bytes, bytes.len() - 1);
    u64::try_from(ends)
        .unwrap_or(u64::MAX)
        .saturating_add(u64::from(torn_tail))
}

async fn post_file(
    payload: &[u8],
    url: &str,
    client: &Client,
    dir: &Path,
    path: &Path,
    rejected_high_water: &mut usize,
) -> PostVerdict {
    let mut accepted_rows = 0_u64;
    let mut rejected_rows = 0_u64;
    for range in ilp_chunk_ranges(payload, REPLAY_MAX_CHUNK_BYTES) {
        let chunk_end = range.end;
        let chunk = bytes::Bytes::copy_from_slice(&payload[range]);
        match client.post(url).body(chunk.clone()).send().await {
            Ok(response) if response.status().is_success() => {
                accepted_rows = accepted_rows.saturating_add(count_rows(&chunk));
            }
            Ok(response) => {
                let status = response.status().as_u16();
                if !is_permanent_refusal(status) {
                    return PostVerdict::Transient;
                }
                // B1 (2026-11-13): find the refused rows instead of setting
                // the whole file aside for one bad row.
                match isolate_refused_lines(client, url, &chunk, accepted_rows > 0).await {
                    LineIsolation::Isolated(ranges) => {
                        if !ranges.is_empty() && chunk_end > *rejected_high_water {
                            if let Err(err) = crate::off_worker::off_worker(|| {
                                set_aside_rejected_lines(dir, path, &chunk, &ranges)
                            }) {
                                return PostVerdict::SetAsideFailed(err);
                            }
                            *rejected_high_water = (*rejected_high_water).max(chunk_end);
                        }
                        // O(1) EXEMPT: cold, at most the isolation's line cap.
                        let lost: u64 = ranges
                            .iter()
                            .map(|r| count_rows(chunk.get(r.clone()).unwrap_or_default()))
                            .sum();
                        rejected_rows = rejected_rows.saturating_add(lost);
                        accepted_rows =
                            accepted_rows.saturating_add(count_rows(&chunk).saturating_sub(lost));
                    }
                    LineIsolation::WholeFile => {
                        return PostVerdict::Refused {
                            status,
                            accepted_rows,
                        };
                    }
                    LineIsolation::Transient => return PostVerdict::Transient,
                }
            }
            Err(err) => {
                tracing::debug!(
                    kind = describe_send_error(&err),
                    "audit spill POST failed in transit"
                );
                return PostVerdict::Transient;
            }
        }
    }
    PostVerdict::Accepted { rejected_rows }
}

fn quarantine(dir: &Path, path: &Path, table: AuditSpillTable) -> std::io::Result<PathBuf> {
    quarantine_synced_by(dir, path, table, crate::seal_spill::sync_directory)
}

/// [`quarantine`] with the directory sync given, so a test can fail it.
///
/// 2026-12-24: once the rename succeeded the file HAS moved, so a failed
/// directory sync is logged and the move still reported. Before, it returned
/// the sync error: the caller skipped its loss counters, and the next round no
/// longer listed the file, so its rows were never counted.
fn quarantine_synced_by(
    dir: &Path,
    path: &Path,
    table: AuditSpillTable,
    sync_directory: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let target_dir = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&target_dir)?;
    let file_name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("unnamed.ilp")); // APPROVED: infallible fallback, no panic on a pathological path
    let target = rename_into_free_quarantine_slot(path, &target_dir, file_name)?;
    if let Err(err) = sync_directory(&target_dir).and_then(|()| sync_directory(dir)) {
        let code = table.error_code().code_str();
        error!(
            code = code,
            table = table.table_name(),
            path = %target.display(),
            %err,
            "{code}: an audit spill file was moved to quarantine but its directory could \
             not be synced — a power cut now could undo the move"
        );
    }
    Ok(target)
}

/// Atomically moves `src` into `target_dir/file_name` (or numbered suffix on
/// collision) using `RENAME_NOREPLACE` so an existing quarantined audit file or
/// symlink is never silently clobbered. Fails closed on probe errors other than
/// `NotFound`.
fn rename_into_free_quarantine_slot(
    src: &Path,
    target_dir: &Path,
    file_name: &std::ffi::OsStr,
) -> std::io::Result<PathBuf> {
    const MAX_SUFFIX: u32 = 1000;
    let first = target_dir.join(file_name);
    match crate::seal_spill::rename_noreplace(src, &first) {
        Ok(()) => return Ok(first),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let stem = file_name.to_string_lossy();
    for suffix in 1..=MAX_SUFFIX {
        let candidate = target_dir.join(format!("{stem}.{suffix}"));
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        match crate::seal_spill::rename_noreplace(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "quarantine slot exhausted for {stem} in {}",
            target_dir.display()
        ),
    ))
}

/// Extracts the PID encoded in `<unix_nanos>-<pid>-<seq>-<rows>.ilp[.tmp]`.
fn pid_in_spill_file_name(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let mut parts = name.split('-');
    let _nanos = parts.next()?;
    parts.next()?.parse().ok()
}

/// Moves `.tmp` files older than [`AUDIT_SPILL_STALE_TMP_SECS`] to quarantine.
/// They are from a crash between write and rename and may be partial.
/// Files carrying the current process PID are skipped so a live slow write
/// or a clock jump can never quarantine an in-progress spill from this process.
fn quarantine_stale_tmp_files(dir: &Path, table: AuditSpillTable) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let code = table.error_code().code_str();
    let stale = Duration::from_secs(AUDIT_SPILL_STALE_TMP_SECS);
    let own_pid = std::process::id();
    for path in entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
    {
        let is_tmp = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(TMP_EXTENSION));
        if !is_tmp {
            continue;
        }
        if pid_in_spill_file_name(&path) == Some(own_pid) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path).ok();
        let is_regular = meta.as_ref().is_some_and(|m| m.file_type().is_file());
        let old_enough = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= stale);
        if is_regular && old_enough {
            let moved = quarantine(dir, &path, table);
            // The process crashed before `spill` returned, so these rows were
            // never counted anywhere; they are not replayed, so they are lost.
            let rows = rows_in_spill_file_name(&path).unwrap_or(0);
            if moved.is_ok() && table.counts_as_order_chain_loss() {
                metrics::counter!(CHAIN_LOST_COUNTER, "source" => table.lost_source())
                    .increment(rows);
            }
            error!(
                code = code,
                table = table.table_name(),
                path = %path.display(),
                rows,
                moved = moved.is_ok(),
                "{code}: an audit spill file was never finished (crash between write and \
                 rename) — {rows} row(s) set aside in quarantine for a manual look, not \
                 replayed, and counted as lost"
            );
        }
    }
}

/// One flag per table, so the drain is spawned once however many writers
/// share the table.
static DRAIN_SPAWNED: [AtomicBool; AuditSpillTable::ALL.len()] =
    [const { AtomicBool::new(false) }; AuditSpillTable::ALL.len()];

/// Spawns `table`'s drain task once per process. Later calls are no-ops.
///
/// The drain re-runs the table's `ensure_*_table` before it replays a
/// backlog, so a boot whose own ensure failed cannot let `/write`
/// auto-create the table without its DEDUP key.
///
/// Returns `true` when this call spawned the task.
pub fn spawn_audit_spill_drain_once(table: AuditSpillTable, questdb: &QuestDbConfig) -> bool {
    if DRAIN_SPAWNED[table.index()].swap(true, Ordering::AcqRel) {
        return false;
    }
    register_audit_spill_baseline();
    let url = audit_write_url(questdb);
    let dir = table.default_dir();
    tokio::spawn(run_drain_loop(dir, table, url, questdb.clone()));
    true
}

/// The drain's `/write` URL with nanosecond precision stated, the unit every
/// writer's `.at(..)` stamps, rather than relying on the server default.
fn audit_write_url(questdb: &QuestDbConfig) -> String {
    format!(
        "{}?precision=n",
        write_url(&questdb.host, questdb.http_port)
    )
}

/// Runs the table's own idempotent `ensure_*_table` (create, add missing
/// columns, enable the DEDUP key). Returns whether the table is keyed.
async fn ensure_table(table: AuditSpillTable, questdb: &QuestDbConfig) -> bool {
    match table {
        AuditSpillTable::OrderAudit => {
            crate::order_audit_persistence::ensure_order_audit_table(questdb).await
        }
        AuditSpillTable::PnlAudit => {
            crate::pnl_audit_persistence::ensure_pnl_audit_table(questdb).await
        }
        AuditSpillTable::OrderLegPnl => {
            crate::order_leg_pnl_persistence::ensure_order_leg_pnl_table(questdb).await
        }
        AuditSpillTable::LiveOrderEvents => {
            crate::live_order_events_persistence::ensure_live_order_events_table(questdb).await
        }
        // This table confirms its schema immediately before every file POST.
        AuditSpillTable::TickConservationAudit => true,
        AuditSpillTable::CasSessionAudit => {
            crate::cas_session_audit_persistence::ensure_cas_session_audit_table(questdb).await
        }
        AuditSpillTable::OrderUpdateEvents => {
            crate::order_update_events_persistence::ensure_order_update_events_table(questdb).await
        }
        AuditSpillTable::PositionUpdateEvents => {
            crate::position_update_events_persistence::ensure_position_update_events_table(questdb)
                .await
        }
        AuditSpillTable::WsEventAudit => {
            crate::ws_event_audit_persistence::ensure_ws_event_audit_table(questdb).await
        }
        AuditSpillTable::FeedGapAudit => {
            crate::feed_gap_audit_persistence::ensure_feed_gap_audit_table(questdb).await
        }
        AuditSpillTable::TokenEventAudit => {
            crate::token_event_audit_persistence::ensure_token_event_audit_table(questdb).await
        }
    }
}

/// The oldest waiting file's age, no more than this drain has been running.
///
/// Hours the server was off are not a stuck backlog. A count in the first
/// seconds is also lost: it is the first sample of its series, which the
/// metrics agent drops, and the latch then keeps the rest of the day silent.
/// Honest limit: a process that never stays up 30 minutes sends no page.
fn backlog_age_this_run(oldest_age_secs: Option<u64>, running_secs: u64) -> Option<u64> {
    oldest_age_secs.map(|age| age.min(running_secs))
}

/// Edge latch for the stale-backlog page: one page per backlog episode.
/// Tracks the monotonic first-seen [`std::time::Instant`] alongside wall-clock
/// age so a backward NTP step cannot mask a stuck backlog.
#[derive(Debug, Default)]
struct BacklogPager {
    paged: bool,
    first_seen: Option<std::time::Instant>,
}

impl BacklogPager {
    /// Feeds one observation of the oldest waiting file's age. Returns `true`
    /// on the round that crosses [`AUDIT_SPILL_BACKLOG_PAGE_SECS`]; re-arms
    /// once nothing waits.
    fn observe(&mut self, oldest_age_secs: Option<u64>) -> bool {
        match oldest_age_secs {
            None => {
                self.paged = false;
                self.first_seen = None;
                false
            }
            Some(age) if age >= AUDIT_SPILL_BACKLOG_PAGE_SECS && !self.paged => {
                self.paged = true;
                true
            }
            Some(_) => false,
        }
    }

    /// Combines wall-clock age (capped to `running_secs`) with monotonic
    /// first-seen elapsed age via `max`, returning `Some(effective_age_secs)`
    /// on the rising edge that crosses [`AUDIT_SPILL_BACKLOG_PAGE_SECS`].
    fn observe_at(
        &mut self,
        oldest_wall_age_secs: Option<u64>,
        running_secs: u64,
        now: std::time::Instant,
    ) -> Option<u64> {
        let Some(wall_age) = backlog_age_this_run(oldest_wall_age_secs, running_secs) else {
            self.paged = false;
            self.first_seen = None;
            return None;
        };
        let first_seen = *self.first_seen.get_or_insert(now);
        let mono_age = now.saturating_duration_since(first_seen).as_secs();
        let effective = wall_age.max(mono_age);
        self.observe(Some(effective)).then_some(effective)
    }
}

/// Counts one stale backlog on the counter that pages for `table`: the
/// order-audit chain-loss alarm for an order-side table, `audit-rows-lost` for
/// every other one. Exactly one of the two moves.
fn count_stale_backlog(table: AuditSpillTable) {
    if table.counts_as_order_chain_loss() {
        metrics::counter!(BACKLOG_PAGE_COUNTER, "stage" => BACKLOG_PAGE_STAGE).increment(1);
    } else {
        metrics::counter!("tv_audit_spill_backlog_stuck_total", "table" => table.table_name())
            .increment(1);
    }
}

/// Drains at once, then every [`AUDIT_SPILL_DRAIN_INTERVAL_SECS`]. Never
/// returns. A failing round is logged on its rising edge only; recovery is
/// one `info!`.
async fn run_drain_loop(dir: PathBuf, table: AuditSpillTable, url: String, questdb: QuestDbConfig) {
    let name = table.table_name();
    let code = table.error_code().code_str();
    let interval = Duration::from_secs(AUDIT_SPILL_DRAIN_INTERVAL_SECS);
    let started = std::time::Instant::now();
    let client = loop {
        match crate::http_client::build_probe_client(AUDIT_SPILL_REQUEST_TIMEOUT_SECS) {
            Ok(client) => break client,
            Err(err) => {
                error!(
                    code = code,
                    table = name,
                    %err,
                    "{code}: the audit spill drain could not build an HTTP client — \
                     spilled rows stay on disk; retrying"
                );
                tokio::time::sleep(interval).await;
            }
        }
    };
    let mut failing = false;
    // Ensured once per backlog episode: re-run after a failed round or once
    // the directory has emptied, never on every quiet round.
    let mut ensured = false;
    let mut pager = BacklogPager::default();
    // B1 review: the refusal streak lives across rounds, so a table QuestDB
    // keeps refusing sets aside at most REPLAY_QUARANTINE_STREAK_STOP files
    // in all, not that many every round.
    let mut streak = QuarantineStreak::default();
    // Wave-25 (DA-13b): ACKed audit spill files stay on disk until two clean
    // WAL-suspension probes + WATERMARK_DURABILITY_LAG_SECS pass without a
    // suspicion episode, matching tick/depth/CAS DLQ durability guarantees.
    let mut confirm = AuditSpillConfirmMap::default();
    loop {
        // Directory scans run off the shared worker (sweep S5): a slow disk
        // must not hold the worker the frame drain and the readers use.
        let dir_for_scan = dir.clone();
        let listed = crate::off_worker::off_worker(move || {
            quarantine_stale_tmp_files(&dir_for_scan, table);
            list_spill_files(&dir_for_scan)
        });
        let removed_count = if listed.is_empty() {
            ensured = false;
            confirm.entries.clear();
            record_audit_spill_awaiting_confirm(table, 0);
            0u64
        } else {
            if !ensured {
                ensured = ensure_table(table, &questdb).await;
            }
            // Audit J3 (2026-10-26): a table QuestDB has not confirmed keyed is
            // never replayed into, because a replay into an ILP-auto-created
            // table would land with no DEDUP key. The rows stay on disk and the
            // round counts as failed, so the ensure runs again next round and
            // the backlog page still fires if it never clears.
            let view = SpillSinkView::current();
            let outcome = if ensured {
                drain_listed_with_streak_and_view(
                    &dir,
                    &listed,
                    table,
                    &url,
                    &client,
                    &mut streak,
                    Some(&view),
                    Some(&mut confirm),
                )
                .await
            } else {
                // Wave-32 F15: preserve the accurate awaiting-confirm count
                // while table ensure is failing during an outage.
                confirm.prune_absent(&listed);
                AuditDrainOutcome {
                    failed: true,
                    files_awaiting_confirm: confirm.len() as u64,
                    ..AuditDrainOutcome::default()
                }
            };
            record_audit_spill_awaiting_confirm(table, outcome.files_awaiting_confirm);
            if outcome.failed {
                // The rows stay on disk; this counts rounds that could not finish.
                metrics::counter!("tv_audit_spill_replay_failed_total", "table" => name)
                    .increment(1);
                ensured = false;
                if !failing {
                    error!(
                        code = code,
                        table = name,
                        "{code}: QuestDB is not accepting the {name} spill backlog — the \
                         rows stay on disk and are retried every \
                         {AUDIT_SPILL_DRAIN_INTERVAL_SECS}s"
                    );
                }
            }
            if !outcome.failed && failing {
                info!(table = name, "the {name} spill backlog drains again");
            }
            failing = outcome.failed;
            if outcome.files_replayed > 0 {
                info!(
                    table = name,
                    files = outcome.files_replayed,
                    rows = outcome.rows_replayed,
                    "replayed {name} rows from the disk tier into QuestDB"
                );
            }
            outcome
                .files_replayed
                .saturating_add(outcome.files_quarantined)
                .saturating_add(outcome.files_empty_deleted)
        };
        let now_nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        // O(1) oldest spill age directly from the already-sorted `listed` vec:
        // zero extra `read_dir` calls when idle, when nothing was removed, or
        // when all listed files were cleared.
        let oldest = if listed.is_empty()
            || usize::try_from(removed_count).is_ok_and(|n| n >= listed.len())
        {
            None
        } else if removed_count == 0 {
            oldest_spill_age_secs_from_files(&listed, now_nanos)
        } else {
            crate::off_worker::off_worker(|| {
                let oldest_nanos = listed
                    .iter()
                    .find_map(|p| p.exists().then(|| parse_spill_file_nanos(p)).flatten())?;
                let age_nanos = now_nanos.saturating_sub(oldest_nanos).max(0);
                Some(u64::try_from(age_nanos / 1_000_000_000).unwrap_or(0))
            })
        };
        if let Some(effective_age_secs) = pager.observe_at(
            oldest,
            started.elapsed().as_secs(),
            std::time::Instant::now(),
        ) {
            count_stale_backlog(table);
            error!(
                code = code,
                table = name,
                oldest_age_secs = effective_age_secs,
                "{code}: {name} rows have waited on local disk for at least \
                 {AUDIT_SPILL_BACKLOG_PAGE_SECS}s — QuestDB is not taking the backlog; \
                 the rows are kept, not lost, but are not yet in the database"
            );
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A one-shot HTTP server for the drain tests.

    use std::time::{Duration, Instant};

    /// Serves `n` requests with the raw `status` response (or stops after
    /// five seconds) and returns how many it served.
    pub(crate) fn status_server(
        status: &'static str,
        n: usize,
    ) -> (String, std::thread::JoinHandle<usize>) {
        response_server(move |_| status, n)
    }

    /// Serves a response selected from the raw request for each test exchange.
    pub(crate) fn response_server(
        response: impl Fn(&str) -> &'static str + Send + 'static,
        n: usize,
    ) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("set_nonblocking");
        let handle = std::thread::spawn(move || {
            let give_up_at = Instant::now() + Duration::from_secs(5);
            let mut served = 0usize;
            while served < n && Instant::now() < give_up_at {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 65_536];
                        let bytes = sock.read(&mut buf).unwrap_or_default();
                        let reply = response(&String::from_utf8_lossy(&buf[..bytes]));
                        let _ = sock.write_all(reply.as_bytes());
                        let _ = sock.flush();
                        served += 1;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            served
        });
        (format!("http://127.0.0.1:{port}/write"), handle)
    }

    /// A unique scratch directory removed on drop.
    pub(crate) struct TestDir(std::path::PathBuf);

    impl TestDir {
        pub(crate) fn new() -> Self {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!("tv-audit-spill-{}-{nanos}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create test dir");
            Self(dir)
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) const OK_204: &str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
    pub(crate) const BAD_400: &str =
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    pub(crate) const ERR_500: &str =
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
}

#[cfg(test)]
mod tests {
    use super::test_support::{BAD_400, ERR_500, OK_204, TestDir, status_server};
    use super::*;

    const ROWS: &[u8] =
        b"order_audit,feed=dhan detail=\"a\\\nb\" 1\norder_audit,feed=dhan x=1i 2\n";

    fn client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client")
    }

    #[test]
    fn spill_writes_the_exact_bytes_under_a_name_carrying_the_row_count() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let path = spill.spill(ROWS, 2).expect("spill");
        assert_eq!(std::fs::read(&path).expect("read"), ROWS);
        assert_eq!(rows_in_spill_file_name(&path), Some(2));
        assert_eq!(
            path.extension().and_then(|e| e.to_str()),
            Some(SPILL_FILE_EXTENSION)
        );
        // No tmp file is left behind.
        assert_eq!(list_spill_files(tmp.path()), vec![path]);
        assert_eq!(std::fs::read_dir(tmp.path()).expect("dir").count(), 1);
    }

    // Regression: 2026-10-11 — audit spill files took the process umask, so
    // order and P&L rows kept for SEBI were readable by every local user.
    #[cfg(unix)]
    #[test]
    fn test_regression_audit_spill_file_is_owner_read_write_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderLegPnl, tmp.path().to_path_buf());
        let path = spill.spill(ROWS, 2).expect("spill");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, AUDIT_SPILL_FILE_MODE, "got {mode:o}");
    }

    #[test]
    fn spill_names_sort_oldest_first_and_never_collide() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        let first = spill.spill(b"a 1\n", 1).expect("first");
        let second = spill.spill(b"b 2\n", 1).expect("second");
        assert_ne!(first, second);
        assert_eq!(list_spill_files(tmp.path()), vec![first, second]);
    }

    #[test]
    fn spill_refuses_an_empty_batch() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        assert!(spill.spill(b"", 0).is_err());
        assert!(spill.spill(ROWS, 0).is_err());
    }

    #[test]
    fn spill_refuses_past_the_byte_ceiling_of_waiting_files() {
        let tmp = TestDir::new();
        let big = std::fs::File::create(tmp.path().join("00000000000000000001-1-0000000000-1.ilp"))
            .expect("create");
        big.set_len(AUDIT_SPILL_MAX_BYTES_PER_TABLE)
            .expect("set_len");
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let err = spill.spill(ROWS, 2).expect_err("must refuse");
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);
    }

    #[test]
    fn a_full_quarantine_never_refuses_a_new_spill() {
        let tmp = TestDir::new();
        let q = tmp.path().join(QUARANTINE_DIR);
        std::fs::create_dir_all(&q).expect("mkdir");
        let big = std::fs::File::create(q.join("old.ilp")).expect("create");
        big.set_len(AUDIT_SPILL_MAX_BYTES_PER_TABLE.saturating_mul(2))
            .expect("set_len");
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let path = spill.spill(ROWS, 2).expect("quarantine does not count");
        assert_eq!(list_spill_files(tmp.path()), vec![path]);
    }

    #[test]
    fn oldest_spill_age_reads_the_oldest_name_and_none_when_empty() {
        let tmp = TestDir::new();
        assert_eq!(oldest_spill_age_secs(tmp.path(), 10_000_000_000), None);
        std::fs::write(
            tmp.path().join("00000000003000000000-1-0000000001-1.ilp"),
            b"a 1\n",
        )
        .expect("newer");
        std::fs::write(
            tmp.path().join("00000000001000000000-1-0000000000-1.ilp"),
            b"a 1\n",
        )
        .expect("older");
        // A quarantined or foreign file is not a waiting file.
        std::fs::write(tmp.path().join("0-1-1-1.ilp.tmp"), b"a 1\n").expect("tmp");
        assert_eq!(oldest_spill_age_secs(tmp.path(), 10_000_000_000), Some(9));
        // A clock behind the name reads as age 0, never a wrap.
        assert_eq!(oldest_spill_age_secs(tmp.path(), 0), Some(0));
    }

    #[test]
    fn backlog_pager_pages_once_per_episode_and_rearms_when_empty() {
        let mut pager = BacklogPager::default();
        assert!(!pager.observe(None));
        assert!(!pager.observe(Some(AUDIT_SPILL_BACKLOG_PAGE_SECS - 1)));
        assert!(pager.observe(Some(AUDIT_SPILL_BACKLOG_PAGE_SECS)));
        assert!(!pager.observe(Some(AUDIT_SPILL_BACKLOG_PAGE_SECS * 10)));
        assert!(!pager.observe(None));
        assert!(pager.observe(Some(AUDIT_SPILL_BACKLOG_PAGE_SECS + 1)));
    }

    /// Regression, 2026-12-25: a file left over a stop was counted in the first
    /// round, before any metrics scrape, so its page never came and the latch
    /// kept it silent all day. Bite: pass `oldest` to the pager uncapped.
    #[test]
    fn test_regression_a_backlog_from_the_last_run_is_not_counted_in_the_first_round() {
        use crate::tick_spill_replay::tests::{OneCounterRecorder, counter_test_runtime};
        let tmp = TestDir::new();
        // Written in 1970: hours past the page age at the first look.
        std::fs::write(
            tmp.path().join("00000000000000000001-1-0000000000-1.ilp"),
            b"ws_event_audit x=1i 1\n",
        )
        .expect("left over");
        let nobody_listens = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let rt = counter_test_runtime();
        // One round each: the next is AUDIT_SPILL_DRAIN_INTERVAL_SECS away.
        let first_round = |counter: &'static str| {
            let drain = run_drain_loop(
                tmp.path().to_path_buf(),
                AuditSpillTable::WsEventAudit,
                audit_write_url(&nobody_listens),
                nobody_listens.clone(),
            );
            OneCounterRecorder::new(counter)
                .count_during(&rt, async {
                    let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
                })
                .1
        };
        assert_eq!(first_round("tv_audit_spill_replay_failed_total"), 1);
        assert_eq!(first_round("tv_audit_spill_backlog_stuck_total"), 0);
    }

    /// The left-over file still pages, once this run has waited 30 minutes for
    /// it, and a file written in this run pages at its own age.
    #[test]
    fn test_backlog_age_this_run_pages_thirty_minutes_after_the_start() {
        let overnight = Some(50_000);
        let page = AUDIT_SPILL_BACKLOG_PAGE_SECS;
        let mut pager = BacklogPager::default();
        for (running, pages) in [
            (0, false),
            (page - 1, false),
            (page, true),
            (page + 60, false),
        ] {
            assert_eq!(
                pager.observe(backlog_age_this_run(overnight, running)),
                pages,
                "{running}"
            );
        }
        assert_eq!(backlog_age_this_run(Some(60), 9_000), Some(60));
        assert_eq!(backlog_age_this_run(None, 9_000), None);
    }

    /// 2026-12-25 (noise lock §2.26 row 4): a backlog older than 30 minutes
    /// moves exactly one paged counter for EVERY table. Six tables only logged.
    #[test]
    fn test_regression_a_stale_backlog_moves_one_paged_counter_for_every_table() {
        use crate::tick_spill_replay::tests::{OneCounterRecorder, counter_test_runtime};
        let rt = counter_test_runtime();
        let moved = |counter: &'static str, table: AuditSpillTable| {
            OneCounterRecorder::new(counter)
                .count_during(&rt, async { count_stale_backlog(table) })
                .1
        };
        for table in AuditSpillTable::ALL {
            let order_side = moved(BACKLOG_PAGE_COUNTER, table);
            let other = moved("tv_audit_spill_backlog_stuck_total", table);
            let expected = if table.counts_as_order_chain_loss() {
                (1, 0)
            } else {
                (0, 1)
            };
            assert_eq!((order_side, other), expected, "{}", table.table_name());
        }
    }

    #[test]
    fn the_drain_url_states_nanosecond_precision() {
        let cfg = QuestDbConfig {
            host: "tv-questdb".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert_eq!(
            audit_write_url(&cfg),
            "http://tv-questdb:9000/write?precision=n"
        );
    }

    #[test]
    fn spill_failed_batch_reports_false_with_no_target_or_a_refusal() {
        assert!(!spill_failed_batch(None, ROWS, 2));
        let tmp = TestDir::new();
        // A FILE where the directory should be makes create_dir_all fail.
        let blocker = tmp.path().join("blocked");
        std::fs::write(&blocker, b"x").expect("write");
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, blocker);
        assert!(!spill_failed_batch(Some(&spill), ROWS, 2));
        let ok = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().join("ok"));
        assert!(spill_failed_batch(Some(&ok), ROWS, 2));
    }

    /// A kept buffer goes to disk whole and is emptied only when the disk took
    /// it; below the bound `spill_when_full` leaves it for the next try.
    #[test]
    fn test_spill_buffered_rows_and_spill_when_full_empty_the_buffer_only_when_the_rows_are_safe() {
        use questdb::ingress::{Buffer, ProtocolVersion, TimestampNanos};
        let filled = || {
            let mut buffer = Buffer::new(ProtocolVersion::V1);
            buffer
                .table("ws_event_audit")
                .and_then(|b| b.column_i64("x", 1))
                .and_then(|b| b.at(TimestampNanos::new(1)))
                .expect("one row");
            buffer
        };
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::WsEventAudit, tmp.path().join("ok"));
        let full = crate::ilp_overflow::MAX_PENDING_ROWS;

        let (mut buffer, mut pending) = (filled(), full - 1);
        assert_eq!(spill_when_full(Some(&spill), &mut buffer, &mut pending), 0);
        assert_eq!(
            (pending, buffer.as_bytes().is_empty()),
            (full - 1, false),
            "kept"
        );
        pending = full;
        let want = buffer.as_bytes().to_vec();
        assert_eq!(
            spill_when_full(Some(&spill), &mut buffer, &mut pending),
            full
        );
        assert_eq!((pending, buffer.as_bytes().is_empty()), (0, true));
        let files = list_spill_files(spill.dir());
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(&files[0]).expect("spill"), want);

        // Nothing to save, no disk tier, and a disk that refuses.
        assert!(!spill_buffered_rows(
            Some(&spill),
            &mut buffer,
            &mut pending
        ));
        let (mut buffer, mut pending) = (filled(), 1);
        assert!(!spill_buffered_rows(None, &mut buffer, &mut pending));
        std::fs::write(tmp.path().join("file"), b"").expect("a file in the way");
        let refused = AuditSpill::in_dir(AuditSpillTable::WsEventAudit, tmp.path().join("file"));
        assert!(!spill_buffered_rows(
            Some(&refused),
            &mut buffer,
            &mut pending
        ));
        assert_eq!(
            (pending, buffer.as_bytes().is_empty()),
            (1, false),
            "still held"
        );
        assert!(spill_buffered_rows(Some(&spill), &mut buffer, &mut pending));
        assert_eq!(list_spill_files(spill.dir()).len(), 2);
    }

    #[test]
    fn rows_in_spill_file_name_reads_the_last_segment() {
        assert_eq!(
            rows_in_spill_file_name(Path::new("00000000000000000001-7-0000000003-12.ilp")),
            Some(12)
        );
        assert_eq!(rows_in_spill_file_name(Path::new("garbage.ilp")), None);
        // An unfinished file still names its rows, so its loss can be counted.
        assert_eq!(
            rows_in_spill_file_name(Path::new("00000000000000000001-7-0000000003-12.ilp.tmp")),
            Some(12)
        );
        assert_eq!(
            rows_in_spill_file_name(Path::new("00000000000000000001-7-0000000003-12.txt")),
            None
        );
    }

    #[test]
    fn every_table_has_a_distinct_dir_and_loss_source() {
        let dirs: Vec<PathBuf> = AuditSpillTable::ALL
            .iter()
            .map(|t| t.default_dir())
            .collect();
        assert_eq!(dirs[0], Path::new("data/spill/audit/order_audit"));
        assert_eq!(dirs[1], Path::new("data/spill/audit/pnl_audit"));
        assert_eq!(dirs[2], Path::new("data/spill/audit/order_leg_pnl"));
        assert_eq!(dirs[3], Path::new("data/spill/audit/live_order_events"));
        let mut sources: Vec<&str> = AuditSpillTable::ALL
            .iter()
            .map(|t| t.lost_source())
            .collect();
        sources.sort_unstable();
        sources.dedup();
        assert_eq!(
            dirs[4],
            Path::new("data/spill/audit/tick_conservation_audit")
        );
        assert_eq!(dirs[5], Path::new("data/spill/audit/cas_session_audit"));
        assert_eq!(dirs[6], Path::new("data/spill/audit/order_update_events"));
        assert_eq!(
            dirs[7],
            Path::new("data/spill/audit/position_update_events")
        );
        assert_eq!(dirs[8], Path::new("data/spill/audit/ws_event_audit"));
        assert_eq!(dirs[9], Path::new("data/spill/audit/feed_gap_audit"));
        assert_eq!(dirs[10], Path::new("data/spill/audit/token_event_audit"));
        for table in [AuditSpillTable::WsEventAudit, AuditSpillTable::FeedGapAudit] {
            assert_eq!(table.error_code(), ErrorCode::AuditWs01EventWriteFailed);
        }
        assert_eq!(sources.len(), AuditSpillTable::ALL.len());
        let indexes: Vec<usize> = AuditSpillTable::ALL.iter().map(|t| t.index()).collect();
        assert_eq!(indexes, (0..AuditSpillTable::ALL.len()).collect::<Vec<_>>());
        assert_eq!(DRAIN_SPAWNED.len(), AuditSpillTable::ALL.len());
    }

    #[tokio::test]
    async fn drain_deletes_each_file_questdb_accepts_in_order() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        spill.spill(ROWS, 2).expect("one");
        spill.spill(b"order_audit x=1i 3\n", 1).expect("two");
        let (url, server) = status_server(OK_204, 2);
        let outcome =
            drain_audit_spill_dir(tmp.path(), AuditSpillTable::OrderAudit, &url, &client()).await;
        assert_eq!(server.join().expect("join"), 2);
        assert_eq!(outcome.files_replayed, 2);
        assert_eq!(outcome.rows_replayed, 3);
        assert!(!outcome.failed);
        assert!(list_spill_files(tmp.path()).is_empty());
    }

    #[tokio::test]
    async fn drain_keeps_the_files_when_questdb_is_unreachable() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        let path = spill.spill(ROWS, 2).expect("spill");
        let outcome = drain_audit_spill_dir(
            tmp.path(),
            AuditSpillTable::PnlAudit,
            "http://127.0.0.1:1/write",
            &client(),
        )
        .await;
        assert!(outcome.failed);
        assert_eq!(outcome.files_replayed, 0);
        assert_eq!(list_spill_files(tmp.path()), vec![path]);
    }

    #[tokio::test]
    async fn drain_stops_the_round_on_a_server_error_and_keeps_every_file() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderLegPnl, tmp.path().to_path_buf());
        spill.spill(ROWS, 2).expect("one");
        spill.spill(ROWS, 2).expect("two");
        let (url, server) = status_server(ERR_500, 1);
        let outcome =
            drain_audit_spill_dir(tmp.path(), AuditSpillTable::OrderLegPnl, &url, &client()).await;
        assert_eq!(
            server.join().expect("join"),
            1,
            "one POST, then the round stops"
        );
        assert!(outcome.failed);
        assert_eq!(list_spill_files(tmp.path()).len(), 2);
    }

    #[tokio::test]
    async fn drain_quarantines_a_permanently_refused_file_and_moves_on() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let bad = spill.spill(ROWS, 2).expect("bad");
        // B1: the whole-file POST, then one POST per row while isolating;
        // no row is taken, so the whole file is set aside as before.
        let (url, server) = status_server(BAD_400, 3);
        let outcome =
            drain_audit_spill_dir(tmp.path(), AuditSpillTable::OrderAudit, &url, &client()).await;
        assert_eq!(server.join().expect("join"), 3);
        assert_eq!(outcome.files_quarantined, 1);
        assert!(!outcome.failed);
        assert!(list_spill_files(tmp.path()).is_empty());
        let moved = tmp
            .path()
            .join(QUARANTINE_DIR)
            .join(bad.file_name().expect("name"));
        assert_eq!(
            std::fs::read(moved).expect("kept"),
            ROWS,
            "kept, not deleted"
        );
    }

    /// Answers 400 to a request whose body holds `BAD`, 204 otherwise, for
    /// up to `n` requests; returns how many it served.
    fn judging_server(n: usize) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("set_nonblocking");
        let handle = std::thread::spawn(move || {
            let give_up_at = std::time::Instant::now() + Duration::from_secs(5);
            let mut served = 0usize;
            while served < n && std::time::Instant::now() < give_up_at {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));
                        let mut seen = Vec::new();
                        let mut buf = [0u8; 65_536];
                        // Read until the body arrives (the head may come alone).
                        while let Ok(k) = sock.read(&mut buf) {
                            if k == 0 {
                                break;
                            }
                            seen.extend_from_slice(&buf[..k]);
                            let head_end = seen.windows(4).position(|w| w == b"\r\n\r\n");
                            if let Some(h) = head_end {
                                let head = String::from_utf8_lossy(&seen[..h]).to_lowercase();
                                let len = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                if seen.len() >= h + 4 + len {
                                    break;
                                }
                            }
                        }
                        let bad = seen.windows(3).any(|w| w == b"BAD");
                        let reply = if bad { BAD_400 } else { OK_204_CLOSE };
                        let _ = sock.write_all(reply.as_bytes());
                        let _ = sock.flush();
                        served += 1;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            served
        });
        (format!("http://127.0.0.1:{port}/write"), handle)
    }

    const OK_204_CLOSE: &str =
        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    /// Regression, B1 (2026-11-13): one refused row no longer sets its whole
    /// file aside. The good rows (one with a newline escaped inside a string)
    /// land, only the refused row is kept in `.rejected-lines`, and the file
    /// is gone. Before, the whole file went to quarantine and every row in it
    /// was counted lost.
    #[tokio::test]
    async fn test_regression_drain_isolates_one_refused_row_and_replays_the_rest() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let rows: &[u8] = b"order_audit,feed=dhan detail=\"a\\\nb\" 1\n\
            order_audit,feed=dhan BAD=1i 2\norder_audit,feed=dhan x=1i 3\n";
        let path = spill.spill(rows, 3).expect("spill");
        let (url, server) = judging_server(64);
        let outcome =
            drain_audit_spill_dir(tmp.path(), AuditSpillTable::OrderAudit, &url, &client()).await;
        drop(server);
        assert!(!outcome.failed, "{outcome:?}");
        assert_eq!(
            outcome.files_quarantined, 0,
            "the file is not set aside whole"
        );
        assert_eq!(outcome.files_replayed, 1);
        assert_eq!(outcome.rows_replayed, 2);
        assert_eq!(outcome.rows_isolated, 1);
        assert!(list_spill_files(tmp.path()).is_empty());
        let kept = tmp.path().join(QUARANTINE_DIR).join(format!(
            "{}{}",
            path.file_name().and_then(|n| n.to_str()).expect("name"),
            crate::tick_spill_replay::REJECTED_LINES_SUFFIX
        ));
        assert_eq!(
            std::fs::read(kept).expect("the refused row is kept"),
            b"order_audit,feed=dhan BAD=1i 2\n"
        );
    }

    /// Regression, B1 (2026-11-13): when QuestDB refuses every file the same
    /// way (a column type changed), the round stops after three files in a
    /// row instead of setting the whole backlog aside.
    #[tokio::test]
    async fn test_regression_drain_stops_after_three_files_refused_the_same_way() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        for _ in 0..5 {
            spill.spill(b"pnl_audit BAD=1i 1\n", 1).expect("spill");
        }
        let (url, server) = judging_server(64);
        let outcome =
            drain_audit_spill_dir(tmp.path(), AuditSpillTable::PnlAudit, &url, &client()).await;
        drop(server);
        assert_eq!(
            outcome.files_quarantined,
            u64::from(crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP)
        );
        assert!(outcome.stopped_on_refusal_streak);
        assert!(outcome.failed, "the round ends early");
        assert_eq!(
            list_spill_files(tmp.path()).len(),
            2,
            "the rest wait on disk"
        );
    }

    /// Regression, B1 review (2026-11-13): the refusal streak lives across
    /// rounds (the drain loop keeps it). Before, every 60 s round started a
    /// fresh streak and set three more files aside, so a table QuestDB kept
    /// refusing drained its whole backlog into quarantine within minutes.
    #[tokio::test]
    async fn test_regression_refusal_streak_holds_across_rounds() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        for _ in 0..6 {
            spill.spill(b"pnl_audit BAD=1i 1\n", 1).expect("spill");
        }
        let mut streak = QuarantineStreak::default();
        let mut quarantined = 0_u64;
        for _round in 0..3 {
            let (url, server) = judging_server(64);
            let outcome = drain_with_streak(
                tmp.path(),
                AuditSpillTable::PnlAudit,
                &url,
                &client(),
                &mut streak,
            )
            .await;
            drop(server);
            assert!(outcome.failed && outcome.stopped_on_refusal_streak);
            quarantined += outcome.files_quarantined;
        }
        assert_eq!(
            quarantined,
            u64::from(crate::tick_spill_replay::REPLAY_QUARANTINE_STREAK_STOP),
            "at most one streak's worth is ever set aside"
        );
        assert_eq!(
            list_spill_files(tmp.path()).len(),
            3,
            "the rest wait on disk"
        );
        // A file that lands breaks the streak; a later refusal is judged anew.
        assert!(streak_already_stopped_for(streak, 400));
        assert!(!streak_already_stopped_for(streak, 422), "another status");
        let mut fresh = streak;
        fresh.reset();
        assert!(!streak_already_stopped_for(fresh, 400));
    }

    /// Regression, B1 review 2 (2026-11-13): four single-row files QuestDB
    /// refuses one by one, then good files. Round 1 sets three aside and stops
    /// on the streak; before, every later round kept the fourth in place and
    /// stopped, so the good files behind it never drained. Now each such round
    /// probes one file past it: a probe that lands resets the streak, the good
    /// files drain in that round, and the bad file is set aside the next.
    #[tokio::test]
    async fn test_regression_refused_head_file_does_not_block_the_good_files_behind_it() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        for _ in 0..4 {
            spill.spill(b"pnl_audit BAD=1i 1\n", 1).expect("spill bad");
        }
        for _ in 0..3 {
            spill
                .spill(b"pnl_audit,feed=dhan x=1i 1\n", 1)
                .expect("spill good");
        }
        let mut streak = QuarantineStreak::default();
        let mut replayed = 0_u64;
        let mut quarantined = 0_u64;
        for _round in 0..3 {
            let (url, server) = judging_server(64);
            let outcome = drain_with_streak(
                tmp.path(),
                AuditSpillTable::PnlAudit,
                &url,
                &client(),
                &mut streak,
            )
            .await;
            drop(server);
            replayed += outcome.files_replayed;
            quarantined += outcome.files_quarantined;
        }
        assert_eq!(replayed, 3, "every good file drained");
        assert_eq!(quarantined, 4, "each bad file set aside once");
        assert!(list_spill_files(tmp.path()).is_empty());
    }

    /// Regression (2026-12-24): MORE than four bad files in a row. The one
    /// probe past the kept head was always the same second file, so with five
    /// or more bad files the good ones behind them waited until a restart. The
    /// probe now moves on one file each round.
    #[tokio::test]
    async fn test_regression_probe_past_the_head_moves_on_to_reach_the_good_files() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        for _ in 0..7 {
            spill.spill(b"pnl_audit BAD=1i 1\n", 1).expect("spill bad");
        }
        for _ in 0..3 {
            spill
                .spill(b"pnl_audit,feed=dhan x=1i 1\n", 1)
                .expect("spill good");
        }
        let mut streak = QuarantineStreak::default();
        let mut replayed = 0_u64;
        // Round 1 sets three files aside; rounds 2 to 4 keep the fourth and
        // probe the fifth, sixth and seventh; round 5 reaches a good file and
        // drains the ones behind it.
        for _round in 0..5 {
            let (url, server) = judging_server(64);
            let outcome = drain_with_streak(
                tmp.path(),
                AuditSpillTable::PnlAudit,
                &url,
                &client(),
                &mut streak,
            )
            .await;
            drop(server);
            replayed += outcome.files_replayed;
        }
        assert_eq!(replayed, 3, "every good file drained");
        assert_eq!(
            list_spill_files(tmp.path()).len(),
            4,
            "the kept bad files wait to be judged anew"
        );
        assert_eq!(probed_past_head_cursor(tmp.path()), None, "cursor cleared");
    }

    /// The probe cursor wraps: once every waiting file has had its turn the
    /// next round starts over, so a table that recovers is still noticed.
    #[tokio::test]
    async fn test_probed_past_head_cursor_wraps_after_the_last_file() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::PnlAudit, tmp.path().to_path_buf());
        for _ in 0..5 {
            spill.spill(b"pnl_audit BAD=1i 1\n", 1).expect("spill bad");
        }
        let mut streak = QuarantineStreak::default();
        let mut cursors = Vec::new();
        for _round in 0..4 {
            let (url, server) = judging_server(64);
            let outcome = drain_with_streak(
                tmp.path(),
                AuditSpillTable::PnlAudit,
                &url,
                &client(),
                &mut streak,
            )
            .await;
            drop(server);
            assert!(outcome.failed && outcome.stopped_on_refusal_streak);
            cursors.push(probed_past_head_cursor(tmp.path()));
        }
        let waiting = list_spill_files(tmp.path());
        assert_eq!(waiting.len(), 2, "nothing past the streak is set aside");
        let last = waiting.last().cloned();
        assert_eq!(cursors, vec![None, last.clone(), None, last]);
    }

    /// Regression (2026-12-24): a directory sync that fails AFTER the rename
    /// must still report the move, or the caller never counts the file's rows
    /// and no later round lists it again.
    #[test]
    fn test_regression_quarantine_reports_the_move_when_the_directory_sync_fails() {
        let tmp = TestDir::new();
        let path = tmp.path().join("1-1-1-1.ilp");
        std::fs::write(&path, ROWS).expect("write");
        let moved = quarantine_synced_by(tmp.path(), &path, AuditSpillTable::OrderAudit, |_| {
            Err(std::io::Error::other("sync refused"))
        });
        let target = moved.expect("the file moved, whatever the sync said");
        assert!(!path.exists());
        assert_eq!(std::fs::read(target).expect("read"), ROWS);
        // A rename that fails is still an error: nothing moved.
        assert!(quarantine(tmp.path(), &path, AuditSpillTable::OrderAudit).is_err());
    }

    /// Regression, B1 review (2026-11-13): an isolated row is counted lost
    /// ONCE, by the round that removes its file. Before, the count ran ahead
    /// of the remove, so a file that could not be removed was re-sent,
    /// re-isolated and counted lost again every round.
    #[tokio::test]
    async fn test_regression_isolated_row_is_counted_once_when_the_remove_fails() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let rows: &[u8] = b"order_audit,feed=dhan x=1i 1\norder_audit,feed=dhan BAD=1i 2\n";
        spill.spill(rows, 2).expect("spill");
        let mut isolated = 0_u64;
        for fail in [true, false] {
            FAIL_REMOVE_FOR_TEST.with(|f| f.set(fail));
            let (url, server) = judging_server(64);
            let outcome =
                drain_audit_spill_dir(tmp.path(), AuditSpillTable::OrderAudit, &url, &client())
                    .await;
            drop(server);
            assert_eq!(outcome.failed, fail, "{outcome:?}");
            isolated += outcome.rows_isolated;
        }
        FAIL_REMOVE_FOR_TEST.with(|f| f.set(false));
        assert_eq!(isolated, 1, "one refused row, counted once");
        assert!(list_spill_files(tmp.path()).is_empty());
    }

    #[tokio::test]
    async fn drain_ignores_a_fresh_tmp_file_and_quarantines_a_stale_one() {
        let tmp = TestDir::new();
        let fresh = tmp.path().join("1-1-1-1.ilp.tmp");
        std::fs::write(&fresh, ROWS).expect("fresh");
        let stale = tmp.path().join("0-1-1-1.ilp.tmp");
        std::fs::write(&stale, ROWS).expect("stale");
        let old =
            std::time::SystemTime::now() - Duration::from_secs(AUDIT_SPILL_STALE_TMP_SECS + 60);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .expect("open")
            .set_modified(old)
            .expect("set_modified");
        let outcome = drain_audit_spill_dir(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:1/write",
            &client(),
        )
        .await;
        assert_eq!(
            outcome,
            AuditDrainOutcome::default(),
            "no .ilp file to send"
        );
        assert!(
            fresh.exists(),
            "a tmp file still being written is left alone"
        );
        assert!(!stale.exists());
        assert!(
            tmp.path()
                .join(QUARANTINE_DIR)
                .join("0-1-1-1.ilp.tmp")
                .exists()
        );
    }

    #[tokio::test]
    async fn drain_on_a_missing_directory_is_a_no_op() {
        let tmp = TestDir::new();
        let outcome = drain_audit_spill_dir(
            &tmp.path().join("never-created"),
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:1/write",
            &client(),
        )
        .await;
        assert_eq!(outcome, AuditDrainOutcome::default());
    }

    #[test]
    fn the_drain_never_applies_the_tick_session_window() {
        let src = include_str!("audit_spill.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(!production.contains("retain_lines_in_open_window"));
        assert!(!production.contains("replay_spill_dir("));
    }

    #[tokio::test]
    async fn spawn_audit_spill_drain_once_spawns_only_once_per_table() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        // Other tests in this binary may have spawned it already, so only the
        // second call's answer is fixed.
        let _ = spawn_audit_spill_drain_once(AuditSpillTable::OrderLegPnl, &cfg);
        assert!(!spawn_audit_spill_drain_once(
            AuditSpillTable::OrderLegPnl,
            &cfg
        ));
    }

    #[tokio::test]
    async fn test_wave25_audit_spill_da13b_holds_until_confirmed_and_rewinds_on_episode() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        spill.spill(ROWS, 2).expect("spill");

        let (url, server) = status_server(OK_204, 2);
        let c = client();
        let mut streak = QuarantineStreak::default();
        let mut confirm = AuditSpillConfirmMap::default();

        // 1) Suspect sink holds without POSTing or deleting.
        let suspect_view = SpillSinkView {
            suspect: true,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        let out_suspect = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &c,
            &mut streak,
            Some(&suspect_view),
            Some(&mut confirm),
        )
        .await;
        assert!(out_suspect.failed);
        assert_eq!(out_suspect.files_replayed, 0);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);

        // 2) Clean POST (request #1): file ACKed but kept on disk awaiting DA-13b probes + lag.
        let base_view = SpillSinkView {
            suspect: false,
            ..suspect_view
        };
        let out_ack = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &c,
            &mut streak,
            Some(&base_view),
            Some(&mut confirm),
        )
        .await;
        assert!(!out_ack.failed);
        assert_eq!(out_ack.files_replayed, 0);
        assert_eq!(out_ack.files_awaiting_confirm, 1);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);

        // 3) Only 1 probe elapsed -> still awaiting confirm, ZERO extra HTTP POSTs.
        let wait_view = SpillSinkView {
            clean_probes: 11,
            now_unix_secs: 1_030,
            mono_secs: 1_030,
            ..base_view
        };
        let out_wait = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &c,
            &mut streak,
            Some(&wait_view),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(out_wait.files_awaiting_confirm, 1);
        assert_eq!(out_wait.files_replayed, 0);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);

        // 4) Suspicion episode began before confirmation -> rewinds and re-POSTs (request #2).
        let ep1_view = SpillSinkView {
            suspect_episodes: 1,
            clean_probes: 11,
            now_unix_secs: 1_040,
            mono_secs: 1_040,
            ..base_view
        };
        let out_rewind = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &c,
            &mut streak,
            Some(&ep1_view),
            Some(&mut confirm),
        )
        .await;
        assert!(!out_rewind.failed);
        assert_eq!(out_rewind.files_awaiting_confirm, 1);
        assert_eq!(out_rewind.files_replayed, 0);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);

        // 5) Two clean probes + durability lag at episode 1 -> confirms and unlinks cleanly.
        let confirmed_view = SpillSinkView {
            suspect_episodes: 1,
            clean_probes: 13,
            now_unix_secs: 1_040 + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
            mono_secs: 1_040 + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
            ..base_view
        };
        let out_done = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &c,
            &mut streak,
            Some(&confirmed_view),
            Some(&mut confirm),
        )
        .await;
        assert!(!out_done.failed);
        assert_eq!(out_done.files_replayed, 1);
        assert_eq!(out_done.rows_replayed, 2);
        assert_eq!(out_done.files_awaiting_confirm, 0);
        assert!(list_spill_files(tmp.path()).is_empty());
        assert_eq!(server.join().expect("join"), 2, "exactly 2 POSTs total");
    }

    #[test]
    fn test_wave25_count_rows_cas_isolation_and_ceiling_cache_hit() {
        assert_eq!(count_rows(b""), 0);
        assert_eq!(count_rows(b"order_audit detail=\"a\\\n"), 1);
        assert_eq!(count_rows(b"order_audit detail=\"a\\\nb\" 1\n"), 1);
        assert_eq!(count_rows(ROWS), 2);

        // CasSessionAudit stays isolated from order-side chain-loss alarms.
        assert_eq!(
            AuditSpillTable::CasSessionAudit.error_code(),
            ErrorCode::CasCapture01Anomaly
        );
        assert!(!AuditSpillTable::CasSessionAudit.counts_as_order_chain_loss());
        for other in [
            AuditSpillTable::OrderAudit,
            AuditSpillTable::PnlAudit,
            AuditSpillTable::OrderLegPnl,
            AuditSpillTable::LiveOrderEvents,
            AuditSpillTable::TickConservationAudit,
        ] {
            assert_eq!(other.error_code(), ErrorCode::Audit06OrderWriteFailed);
            assert!(other.counts_as_order_chain_loss());
        }

        // O(1) cache hit at ceiling within 1s TTL when directory fingerprint is unchanged.
        let tmp = TestDir::new();
        let cache = AuditSpillUsageCache::default();
        let fp = dir_fingerprint(tmp.path());
        {
            let mut guard = cache
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.files = AUDIT_SPILL_MAX_FILES_PER_TABLE;
            guard.bytes = AUDIT_SPILL_MAX_BYTES_PER_TABLE;
            guard.refreshed_at = Some(std::time::Instant::now());
            guard.dir_fp = fp;
        }
        // Directory is actually empty on disk; receiving the cached ceiling proves
        // `check_usage` served the O(1) hit without invoking an O(N) `dir_usage` scan.
        let (bytes, files) = cache.check_usage(tmp.path(), 128);
        assert_eq!(bytes, AUDIT_SPILL_MAX_BYTES_PER_TABLE);
        assert_eq!(files, AUDIT_SPILL_MAX_FILES_PER_TABLE);
    }

    #[test]
    fn test_wave26_audit_spill_awaiting_confirm_total_and_full_tracker_gate() {
        let mut tracker = AuditSpillConfirmMap::default();
        assert!(!tracker.is_full());
        let ack = AuditSpillAckState {
            first_episode: 0,
            mono_secs: 1_000,
            last_ack_probes: 10,
            rejected_rows: 0,
            rows_in_file: 2,
            ..AuditSpillAckState::default()
        };
        let mut paths = Vec::with_capacity(MAX_AUDIT_SPILL_CONFIRM_ENTRIES);
        for i in 0..MAX_AUDIT_SPILL_CONFIRM_ENTRIES {
            let p = PathBuf::from(format!("/tmp/audit-spill-{i:04}.ilp"));
            assert!(tracker.insert_bounded(p.clone(), ack));
            paths.push(p);
        }
        assert!(tracker.is_full());
        // Updating an already-tracked path succeeds; inserting file #513 is refused.
        assert!(tracker.insert_bounded(paths[0].clone(), ack));
        assert!(!tracker.insert_bounded(PathBuf::from("/tmp/audit-spill-overflow.ilp"), ack));
        assert_eq!(tracker.entries.len(), MAX_AUDIT_SPILL_CONFIRM_ENTRIES);

        // O(M+N) prune_absent retains only present paths and frees slots.
        tracker.prune_absent(&paths[..3]);
        assert_eq!(tracker.entries.len(), 3);
        assert!(!tracker.is_full());

        // Atomic awaiting-confirm gauge helper reflects live per-table counts.
        // Every table has a slot: each drain loop writes one on its first round.
        for table in AuditSpillTable::ALL {
            record_audit_spill_awaiting_confirm(table, 5);
        }
        assert!(audit_spill_awaiting_confirm_total() >= 5);
        for table in AuditSpillTable::ALL {
            record_audit_spill_awaiting_confirm(table, 0);
        }
    }

    #[test]
    fn test_rewind_ilp_buffer_after_error_rewinds_or_clears() {
        // 1) With marker set: rewinds cleanly without clearing pending.
        let mut buf = questdb::ingress::Buffer::new(questdb::ingress::ProtocolVersion::V2);
        buf.table("t")
            .unwrap()
            .column_i64("a", 1)
            .unwrap()
            .at_now()
            .unwrap();
        let kept_len = buf.len();
        buf.set_marker().unwrap();
        buf.table("t").unwrap().column_i64("a", 2).unwrap();
        let mut pending = 1usize;
        let mut committed = kept_len;
        rewind_ilp_buffer_after_error(&mut buf, &mut pending, Some(&mut committed));
        assert_eq!(buf.len(), kept_len);
        assert_eq!(pending, 1);

        // 2) Without marker: clears buffer and resets counters.
        buf.clear_marker();
        rewind_ilp_buffer_after_error(&mut buf, &mut pending, Some(&mut committed));
        assert_eq!(buf.len(), 0);
        assert_eq!(pending, 0);
        assert_eq!(committed, 0);
    }

    #[test]
    fn test_confirm_or_rescue_post_flush_handles_clean_suspect_and_refused() {
        let dir = std::env::temp_dir().join(format!("tv-w27-post-flush-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, dir.clone());
        assert_eq!(
            confirm_or_rescue_post_flush_with(Some(&spill), false, 3, 3, b"row\n", 1),
            Ok(true)
        );
        assert_eq!(
            confirm_or_rescue_post_flush_with(Some(&spill), true, 3, 3, b"row\n", 1),
            Ok(false)
        );
        assert_eq!(
            confirm_or_rescue_post_flush_with(None, false, 4, 3, b"row\n", 1),
            Err(())
        );
        // Exercise the production wrapper against the process watermark too.
        let wm = crate::wal_applied_watermark::applied_watermark();
        let pre_ep = wm.suspect_episode_count();
        let live_res = confirm_or_rescue_post_flush(Some(&spill), pre_ep, b"row\n", 1);
        assert!(live_res.is_ok());
        // Exercise AuditSpillAckState::confirm_status settled-before-episode branch.
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let ack = AuditSpillAckState {
            first_episode: 5,
            mono_secs: 1_000,
            last_ack_probes: 10,
            rejected_rows: 0,
            rows_in_file: 2,
            ..AuditSpillAckState::default()
        };
        let settled_view = SpillSinkView {
            suspect: false,
            clean_probes: 20,
            suspect_episodes: 6,
            episode_start: Some(crate::tick_spill_replay::EpisodeStart {
                episode: 6,
                clean_probes: 10 + AUDIT_SPILL_CONFIRM_PROBES,
                unix_secs: 1_000 + lag,
                mono_secs: 1_000 + lag,
            }),
            now_unix_secs: 1_000 + lag + 10,
            mono_secs: 1_000 + lag + 10,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        assert_eq!(ack.confirm_status(&settled_view), Ok(true));
        let unsettled_view = SpillSinkView {
            episode_start: Some(crate::tick_spill_replay::EpisodeStart {
                episode: 6,
                clean_probes: 10,
                unix_secs: 1_000,
                mono_secs: 1_000,
            }),
            ..settled_view
        };
        assert_eq!(ack.confirm_status(&unsettled_view), Err(()));
        // Forward NTP wall jump without monotonic lag must NOT confirm;
        // backward NTP wall jump with monotonic lag MUST confirm.
        let ntp_fwd = SpillSinkView {
            suspect_episodes: 5,
            episode_start: None,
            now_unix_secs: 9_999_999,
            mono_secs: 1_000 + lag - 1,
            ..settled_view
        };
        assert_eq!(ack.confirm_status(&ntp_fwd), Ok(false));
        let ntp_back = SpillSinkView {
            suspect_episodes: 5,
            episode_start: None,
            now_unix_secs: 0,
            mono_secs: 1_000 + lag,
            ..settled_view
        };
        assert_eq!(ack.confirm_status(&ntp_back), Ok(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave28_partial_chunk_refusal_defers_quarantine_until_da13b_confirm() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        // Build a 2-chunk file (> REPLAY_MAX_CHUNK_BYTES = 8 MiB = 8,388,608 B):
        // 80 good lines x 104,849 B = 8,387,920 B (exact Chunk 1) + 70 bad lines (exact Chunk 2,
        // > REPLAY_MAX_REJECTED_LINES_PER_CHUNK=64 so isolation returns LineIsolation::WholeFile).
        let pad_good = "g".repeat(104_820);
        let pad_bad = "b".repeat(1_000);
        let mut payload = Vec::with_capacity(9 * 1024 * 1024);
        for i in 0..80usize {
            payload.extend_from_slice(
                format!("order_audit,tag=ok msg=\"{pad_good}\" {i:02}\n").as_bytes(),
            );
        }
        for i in 80..150usize {
            payload.extend_from_slice(
                format!("order_audit,tag=bad msg=\"{pad_bad}\" {i:03}\n").as_bytes(),
            );
        }
        assert!(payload.len() > REPLAY_MAX_CHUNK_BYTES);
        assert!(spill.spill(&payload, 150).is_ok());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 65_536];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = sock.read(&mut buf).await {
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
                    let has_bad = body.windows(7).any(|w| w == b"tag=bad");
                    let resp = if has_bad {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let url = format!("http://{addr}/write?precision=n");
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let v0 = SpillSinkView {
            suspect: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        let mut streak = QuarantineStreak::default();
        // Pre-load streak with 2 prior 400 refusals so this confirmed quarantine hits the streak stop.
        assert!(!streak.record(400));
        assert!(!streak.record(400));
        let mut confirm = AuditSpillConfirmMap::default();

        // Round 1: Chunk 1 accepted (204), Chunk 2 refused (400) -> deferred for DA-13b confirmation.
        let r1 = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v0),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r1.files_awaiting_confirm, 1);
        assert_eq!(r1.files_quarantined, 0);
        assert_eq!(list_spill_files(tmp.path()).len(), 1);

        // Round 1b: Not yet confirmed -> still awaiting confirm without quarantining.
        let r1b = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v0),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r1b.files_awaiting_confirm, 1);
        assert_eq!(r1b.files_quarantined, 0);

        // Round 2: DA-13b confirmed (+2 clean probes, +lag secs) -> quarantines file, credits
        // Chunk 1 landed rows, increments ORDER_CHAIN_LOST for lost rows, and stops on 3rd streak refusal.
        let v_confirmed = SpillSinkView {
            clean_probes: v0.clean_probes + AUDIT_SPILL_CONFIRM_PROBES,
            now_unix_secs: v0.now_unix_secs + lag,
            mono_secs: v0.mono_secs + lag,
            ..v0
        };
        let r2 = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v_confirmed),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r2.files_quarantined, 1);
        assert!(
            r2.rows_replayed >= 80,
            "landed chunk 1 rows must be credited"
        );
        assert!(r2.stopped_on_refusal_streak);
        assert!(r2.failed);
        assert!(list_spill_files(tmp.path()).is_empty());

        srv.abort();
    }

    /// Wave-32 F06: DA-13b suspicion rewind MUST clear
    /// `audit_rejected_high_water(&path)` so rows that return 400 after rewind
    /// are isolated and written to `.rejected-lines` instead of being silently
    /// dropped as `<= chunk_hw`.
    #[tokio::test]
    async fn test_wave32_f06_suspicion_rewind_forgets_rejected_high_water() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        let payload = b"order_audit,tag=ok a=0i 50\norder_audit,tag=good a=1i 100\norder_audit,tag=bad a=2i 200\n";
        assert!(spill.spill(payload, 3).is_ok());

        let reject_good_too = Arc::new(AtomicBool::new(false));
        let reject_good_srv = Arc::clone(&reject_good_too);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let reject_good_srv = Arc::clone(&reject_good_srv);
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = sock.read(&mut buf).await {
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
                    let bad = body.windows(7).any(|w| w == b"tag=bad")
                        || (reject_good_srv.load(Ordering::Acquire)
                            && body.windows(8).any(|w| w == b"tag=good"));
                    let resp = if bad {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let url = format!("http://{addr}/write?precision=n");
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let v0 = SpillSinkView {
            suspect: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        let mut streak = QuarantineStreak::default();
        let mut confirm = AuditSpillConfirmMap::default();
        let file = list_spill_files(tmp.path()).pop().unwrap();

        // Round 1: isolates `tag=bad` -> advances `audit_rejected_high_water(&file)` to payload.len().
        let r1 = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v0),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r1.files_awaiting_confirm, 1);
        assert_eq!(
            audit_rejected_high_water(&file, v0.suspect_episodes),
            payload.len()
        );
        assert_eq!(
            audit_rejected_high_water(&file, v0.suspect_episodes + 1),
            0,
            "Wave-33 H4: mismatched suspicion episode must treat high-water as 0"
        );

        // Clear the `.rejected-lines` file and make `tag=good` (at offset < old_hw!)
        // ALSO return 400 after the suspicion rewind — proving F06 resets high-water
        // so rows returning 400 after rewind are NEVER silently dropped!
        let rej = tmp.path().join(QUARANTINE_DIR).join(format!(
            "{}{}",
            file.file_name().unwrap().to_str().unwrap(),
            crate::tick_spill_replay::REJECTED_LINES_SUFFIX
        ));
        let _ = std::fs::remove_file(&rej);
        reject_good_too.store(true, Ordering::Release);

        // Round 2: suspicion episode fires before confirmation -> rewinds AND clears high-water.
        let v_rewind = SpillSinkView {
            suspect_episodes: v0.suspect_episodes + 1,
            ..v0
        };
        let r2 = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v_rewind),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r2.files_awaiting_confirm, 1);
        assert!(
            rej.exists(),
            "F06: after suspicion rewind, 400 rows MUST be written to .rejected-lines (not silently skipped by stale chunk_hw)"
        );
        let rej_text = std::fs::read_to_string(&rej).expect("read rejected-lines");
        assert!(
            rej_text.contains("tag=good"),
            "missing tag=good: {rej_text}"
        );
        assert!(rej_text.contains("tag=bad"), "missing tag=bad: {rej_text}");

        // Round 3: confirm and clean up.
        let v_ok = SpillSinkView {
            clean_probes: v_rewind.clean_probes + AUDIT_SPILL_CONFIRM_PROBES,
            mono_secs: v_rewind.mono_secs + lag,
            now_unix_secs: v_rewind.now_unix_secs + lag,
            ..v_rewind
        };
        let r3 = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &url,
            &client,
            &mut streak,
            Some(&v_ok),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(r3.files_replayed, 1);
        assert_eq!(r3.rows_isolated, 2);
        srv.abort();
    }

    /// Wave-32 F13 + F15: confirmed `refused_status` honors refusal streak stop,
    /// and early returns (`view.suspect` / early loop break) preserve the
    /// tracker's accurate `files_awaiting_confirm` count instead of dropping to 0.
    #[tokio::test]
    async fn test_wave32_f13_and_f15_confirmed_refused_streak_stop_and_suspect_awaiting_count() {
        let tmp = TestDir::new();
        let spill = AuditSpill::in_dir(AuditSpillTable::OrderAudit, tmp.path().to_path_buf());
        for i in 0..4u64 {
            assert!(
                spill
                    .spill(format!("order_audit a={i}i {i}\n").as_bytes(), 1)
                    .is_ok()
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let files = list_spill_files(tmp.path());
        assert_eq!(files.len(), 4);

        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let v0 = SpillSinkView {
            suspect: false,
            clean_probes: 10,
            suspect_episodes: 0,
            episode_start: None,
            now_unix_secs: 1_000,
            mono_secs: 1_000,
            live: false,
            market_data_floor_unix_nanos: None,
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        };
        let mut confirm = AuditSpillConfirmMap::default();
        for f in &files {
            assert!(confirm.insert_bounded(
                f.clone(),
                AuditSpillAckState {
                    first_episode: v0.suspect_episodes,
                    mono_secs: v0.mono_secs,
                    last_ack_probes: v0.clean_probes,
                    rejected_rows: 0,
                    rows_in_file: 1,
                    refused_status: Some(400),
                    accepted_rows: 1,
                },
            ));
        }
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let mut streak = QuarantineStreak::default();

        // F15: during active outage (`view.suspect == true`), early return MUST
        // preserve `files_awaiting_confirm == 4` (never drop to 0!).
        let v_suspect = SpillSinkView {
            suspect: true,
            ..v0
        };
        let out_suspect = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:1/write",
            &client,
            &mut streak,
            Some(&v_suspect),
            Some(&mut confirm),
        )
        .await;
        assert!(out_suspect.failed);
        assert_eq!(
            out_suspect.files_awaiting_confirm, 4,
            "F15: active suspicion outage must NOT drop files_awaiting_confirm to 0"
        );

        // F13: pre-trip streak to 3 with status 400, then run confirmed view
        // against a server still returning 400 -> NONE of the 4 confirmed
        // refused files may be quarantined (canary re-POST hits 400 and stays
        // staged), AND `files_awaiting_confirm` reports the untouched remaining files!
        let status_code = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(400));
        let status_for_srv = std::sync::Arc::clone(&status_code);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = listener.accept().await {
                let st = status_for_srv.load(std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let resp = if st == 204 {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 10\r\nConnection: close\r\n\r\nbad schema"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        let srv_url = format!("http://{addr}/write");
        assert!(!streak.record(400));
        assert!(!streak.record(400));
        assert!(streak.record(400));
        let v_confirmed = SpillSinkView {
            clean_probes: v0.clean_probes + AUDIT_SPILL_CONFIRM_PROBES,
            mono_secs: v0.mono_secs + lag,
            now_unix_secs: v0.now_unix_secs + lag,
            ..v0
        };
        let out_stopped = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &srv_url,
            &client,
            &mut streak,
            Some(&v_confirmed),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(
            out_stopped.files_quarantined, 0,
            "F13: confirmed refused_status files must NOT quarantine when streak is already stopped"
        );
        assert!(out_stopped.stopped_on_refusal_streak);
        assert_eq!(list_spill_files(tmp.path()).len(), 4);

        // Wave-32 Hostile Review #2: once QuestDB recovers (204), the next
        // drain round MUST re-POST the staged files, reset the streak, and
        // drain the backlog (never permanently wedged with zero HTTP traffic).
        status_code.store(204, std::sync::atomic::Ordering::SeqCst);
        let out_recovered = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            &srv_url,
            &client,
            &mut streak,
            Some(&v_confirmed),
            Some(&mut confirm),
        )
        .await;
        assert!(
            !out_recovered.stopped_on_refusal_streak,
            "recovery 204 must clear refusal streak"
        );
        assert!(
            !streak_already_stopped_for(streak, 400),
            "streak counter must reset on recovery 204"
        );
        assert_eq!(
            out_recovered.files_awaiting_confirm, 4,
            "all 4 recovered files must enter confirmation map"
        );
    }

    #[tokio::test]
    async fn test_wave33_m10_cap_512_awaiting_confirm_exact_and_h4_episode_tagged_high_water() {
        let tmp = TestDir::new();
        let client = crate::http_client::build_probe_client(5).expect("client");
        let mut confirm = AuditSpillConfirmMap::default();
        let mut streak = QuarantineStreak::default();
        let v0 = SpillSinkView {
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
            suspect: false,
            live: false,
            clean_probes: 10,
            suspect_episodes: 5,
            episode_start: None,
            now_unix_secs: 1_796_900_000,
            mono_secs: 1_000,
            market_data_floor_unix_nanos: None,
        };
        let total_files = MAX_AUDIT_SPILL_CONFIRM_ENTRIES + 3;
        for i in 0..total_files {
            let p = tmp.path().join(format!("order_audit-{i:04}.ilp"));
            std::fs::write(&p, b"order_audit,ok=1 v=1i 1\n").expect("write");
            if i < MAX_AUDIT_SPILL_CONFIRM_ENTRIES {
                let inserted = confirm.insert_bounded(
                    p,
                    AuditSpillAckState {
                        first_episode: v0.suspect_episodes,
                        mono_secs: v0.mono_secs,
                        last_ack_probes: v0.clean_probes,
                        rejected_rows: 0,
                        rows_in_file: 1,
                        refused_status: None,
                        accepted_rows: 1,
                    },
                );
                assert!(inserted);
            }
        }
        assert!(confirm.is_full());
        assert_eq!(confirm.len(), MAX_AUDIT_SPILL_CONFIRM_ENTRIES);

        // Drain with unconfirmed v0: files #512..#514 hit the cap-512 skip arm
        // and MUST NOT inflate `files_awaiting_confirm` above `confirm.len()` (512).
        let out = drain_with_streak_and_view(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:9/write",
            &client,
            &mut streak,
            Some(&v0),
            Some(&mut confirm),
        )
        .await;
        assert_eq!(
            out.files_awaiting_confirm, MAX_AUDIT_SPILL_CONFIRM_ENTRIES as u64,
            "M10: files_awaiting_confirm must equal confirm.len() (512), never include skipped overflow files"
        );

        // H4: episode-tagged rejected high-water returns 0 on mismatched episode.
        let p = tmp.path().join("order_audit-0000.ilp");
        advance_audit_rejected_high_water(&p, 5, 256);
        assert_eq!(audit_rejected_high_water(&p, 5), 256);
        assert_eq!(
            audit_rejected_high_water(&p, 6),
            0,
            "H4: mismatched episode must treat stale rejected high-water as 0"
        );
        forget_audit_rejected_high_water(&p);
        assert_eq!(audit_rejected_high_water(&p, 5), 0);
    }

    #[test]
    fn test_wave42_m4_quarantine_skips_current_pid_tmp_and_backlog_age_uses_monotonic_clock() {
        let tmp = TestDir::new();
        let my_pid = std::process::id();
        let other_pid = my_pid.wrapping_add(1).max(1);
        let own_tmp = tmp
            .path()
            .join(format!("1700000000000000000-{my_pid}-0-1.ilp.tmp"));
        let dead_tmp = tmp
            .path()
            .join(format!("1700000000000000001-{other_pid}-0-1.ilp.tmp"));
        std::fs::write(&own_tmp, b"in-flight-write\n").expect("write own tmp");
        std::fs::write(&dead_tmp, b"crashed-process\n").expect("write other tmp");
        let old_mtime = std::time::SystemTime::now()
            - std::time::Duration::from_secs(AUDIT_SPILL_STALE_TMP_SECS + 60);
        for p in [&own_tmp, &dead_tmp] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(p)
                .expect("open tmp")
                .set_modified(old_mtime)
                .expect("backdate mtime");
        }

        quarantine_stale_tmp_files(tmp.path(), AuditSpillTable::OrderAudit);
        assert!(
            own_tmp.exists(),
            "current process's active .tmp file must never be quarantined even when mtime looks stale"
        );
        assert!(
            !dead_tmp.exists(),
            "stale .tmp file from another PID must be quarantined"
        );
        let qdir = tmp.path().join(QUARANTINE_DIR);
        let qcount = std::fs::read_dir(&qdir)
            .expect("quarantine dir")
            .flatten()
            .count();
        assert_eq!(qcount, 1, "only the foreign-PID .tmp may be quarantined");

        // BacklogPager uses max(wall_age, monotonic_age): even if wall-clock
        // jumped backward so wall_age is 0, monotonic elapsed >= threshold
        // still pages.
        let mut pager = BacklogPager::default();
        let t0 = std::time::Instant::now();
        let thresh = std::time::Duration::from_secs(AUDIT_SPILL_BACKLOG_PAGE_SECS);
        let past = t0.checked_sub(thresh + std::time::Duration::from_secs(5));
        if let Some(earlier) = past {
            assert!(
                pager.observe_at(Some(0), 0, earlier).is_none(),
                "first observation starts monotonic clock at `earlier`"
            );
            let paged_age = pager
                .observe_at(Some(0), 0, t0)
                .expect("monotonic elapsed past threshold must page even when wall_age == 0");
            assert!(paged_age >= AUDIT_SPILL_BACKLOG_PAGE_SECS);
            assert!(
                pager.observe_at(None, 0, t0).is_none(),
                "empty backlog resets first_seen and paged state"
            );
            assert!(
                pager.observe_at(Some(0), 0, t0).is_none(),
                "fresh backlog after reset does not immediately page"
            );
        }
    }

    #[tokio::test]
    async fn test_drain_counts_deleted_empty_spill_files() {
        let tmp = TestDir::new();
        let empty = tmp.path().join("00000000000000000001-0-0.ilp");
        std::fs::write(&empty, b"").expect("write 0-byte file");
        let client = crate::http_client::build_probe_client(5).expect("client");
        let mut streak = QuarantineStreak::default();
        let outcome = drain_with_streak(
            tmp.path(),
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:9/write",
            &client,
            &mut streak,
        )
        .await;
        assert_eq!(outcome.files_empty_deleted, 1);
        assert_eq!(outcome.files_replayed, 0);
        assert!(!outcome.failed);
        assert!(!empty.exists(), "0-byte empty spill file must be deleted");
    }

    #[test]
    fn test_wave45_audit_spill_nofollow_fifo_and_noreplace_quarantine() {
        let tmp = TestDir::new();
        let q_dir = tmp.path().join(QUARANTINE_DIR);
        std::fs::create_dir_all(&q_dir).expect("mkdir quarantine");

        // Pre-populate an existing quarantined file with the same name so
        // RENAME_NOREPLACE must preserve it and choose a numbered slot.
        let existing_q = q_dir.join("00000000000000000042-1-1.ilp");
        std::fs::write(&existing_q, b"original-quarantine\n").expect("seed existing");

        let src = tmp.path().join("00000000000000000042-1-1.ilp");
        std::fs::write(&src, b"new-refused-audit\n").expect("seed src");
        let moved = quarantine(tmp.path(), &src, AuditSpillTable::OrderAudit)
            .expect("quarantine must fall back to numbered slot on collision");
        assert_ne!(
            moved, existing_q,
            "RENAME_NOREPLACE must not clobber an existing quarantined audit file"
        );
        assert_eq!(
            std::fs::read(&existing_q).expect("read original"),
            b"original-quarantine\n"
        );
        assert_eq!(
            std::fs::read(&moved).expect("read moved"),
            b"new-refused-audit\n"
        );

        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.txt");
            std::fs::write(&target, b"secret").expect("write target");
            let sym = tmp.path().join("sym.ilp");
            std::os::unix::fs::symlink(&target, &sym).expect("symlink");
            assert!(
                read_audit_spill_file_capped(&sym).is_err(),
                "O_NOFOLLOW must reject symlink audit spill file"
            );

            let fifo = tmp.path().join("fifo.ilp");
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &fifo,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                0,
            )
            .expect("create fifo");
            assert!(
                read_audit_spill_file_capped(&fifo).is_err(),
                "O_NONBLOCK + is_file must reject FIFO audit spill file without hanging"
            );
        }
    }
}

// Kept below the tests module: `the_drain_never_applies_the_tick_session_window`
// reads the production code as the text before the first test-only attribute.

/// Removes a replayed spill file. A test can make it fail (B1 review), to
/// prove an isolated row is counted lost once even when its file must be
/// re-sent.
async fn remove_replayed_file(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_REMOVE_FOR_TEST.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("remove failure injected by a test"));
    }
    tokio::fs::remove_file(path).await
}

#[cfg(test)]
thread_local! {
    static FAIL_REMOVE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
