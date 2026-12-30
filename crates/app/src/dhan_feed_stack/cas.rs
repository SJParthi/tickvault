//! Wave-19B / Wave-21 / Wave-22: DhanHQ v2.6 Closing Auction Session (CAS)
//! live-feed orchestrator and O(1) frame-drain ingest helpers.
//!
//! Runs zero extra WebSockets (overlays `RequestCode 23/24` on MainFeed
//! Socket 0 with `CAS_RESERVED_SLOTS = 400` carved out of Socket 0's spare
//! top-up budget before late-attach sees it). Every decoded Code 9/10/11
//! packet routes exclusively to `cas_snapshots` via `TickWriter::append_cas_*`
//! — never into `ticks`, `candles_*`, `SpotPriceStore`, `PrevCloseStore`, or
//! `feed_aux_packets`.
//!
//! ## Wave-22 Production Hardening
//! - **F&O-first prioritized CAS cohort (`build_cas_cohort_prioritized`):**
//!   orders Core NSE Indices (`NIFTY 50`, `INDIA VIX`, `BANKNIFTY`, `FINNIFTY`,
//!   `MIDCPNIFTY`) -> ALL SEBI CAS 2.0 Phase-1 F&O underlyings (~215–225 stocks
//!   from today's `fno_underlying_artifact_path`, so `RELIANCE`/`TCS`/`INFY`/`SBIN`
//!   are NEVER truncated by alphabetical NTM ordering) -> remaining `IDX_I` ->
//!   remaining `NSE_EQ` up to `CAS_RESERVED_SLOTS`, publishing exact readiness
//!   and truncation counts to `CasLiveSnapshot`.
//! - **Dynamic Socket-0 headroom trim:** caps `CasSubscribe` to available
//!   Socket-0 headroom (`5_000 - socket0_continuous_len()`) on `full_master`
//!   fallback boots instead of triggering all-or-nothing `REASON_ABOVE_CAP`.
//! - **Late-ack & NTP-rollback safety:** continues watching `ack_rx` across
//!   the active window wait loop, latches `completed_session_day_ist` against
//!   backward NTP steps, uses monotonic `cur_date > session_date` wait expiry,
//!   and passes pre-subscribe `start_snap.total_packets()` into
//!   `set_cas_window_state_with_base`.
//! - **Unconditional daily QuestDB audit (`cas_session_audit`):** persists one
//!   SEBI 5-year receipt per trading day (with real `SELECT count() FROM
//!   cas_snapshots WHERE ts IN '<today>'` cross-check and automatic
//!   `AuditSpillTable::CasSessionAudit` durability).
//! - **WAL refold isolation:** routes `ingest.replaying_wal` frames through
//!   `from_wire_replay` / `from_by_*_replay` so WAL refold never double-counts
//!   live CAS counters or clobbers `CAS_LAST_PACKET_UTC_SECS`.

mod coverage;
mod halted_retry;
mod plan_latch;
mod receipt;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{Datelike, NaiveDate, Timelike};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{
    CAS_WINDOW_CLOSE_SECS_OF_DAY_IST, CAS_WINDOW_OPEN_SECS_OF_DAY_IST, IST_UTC_OFFSET_SECONDS_I64,
    SUBSCRIPTION_BATCH_SIZE,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::{
    SessionDayInfo, installed_calendar_session_day, installed_muhurat_session_secs,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::{CasIndexPacket, CasStockPacket};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::cas::{
    CasOutcome, cas_abort_state, cas_overlay_live_len, socket0_continuous_len,
    take_cas_replay_halted,
};
use tickvault_core::websocket::pool_supervisor::{
    LiveSubscriptionCommand, SubscribeInstrument, main_feed_overflow_widen_permitted,
    subscribed_wall_ms,
};
use tickvault_storage::cas_persistence::{
    CasIndexRow, CasLiveSnapshot, CasStockRow, cas_live_snapshot, prewarm_cas_counters,
    record_cas_breaker_804_day, set_cas_cohort_stats, set_cas_window_state,
    set_cas_window_state_with_base,
};
use tickvault_storage::cas_session_audit_persistence::{
    CasSessionAuditRow, CasSessionAuditWriteOutcome, query_db_cas_rows_for_day,
    write_or_queue_cas_session_audit_row,
};

use self::coverage::{
    ACCOUNT_POLL, ACCOUNT_POLLS_MAX, DB_RECOUNT_MAX, DB_RECOUNT_PAUSE, OverlayCoverage,
    count_until_landed, wait_until_accounted,
};
use self::halted_retry::HaltedRetry;
use super::{LiveIngest, capture_seq_from_frame_seq, counters, shutdown_requested};

/// Reserved slot headroom on MainFeed Socket 0 for the prioritized CAS cohort
/// (Core NSE Indices + ALL ~215–225 F&O underlyings + remaining `IDX_I` + NTM).
pub const CAS_RESERVED_SLOTS: usize = 400;

/// Core NSE index security IDs guaranteed Tier-1 priority ahead of other `IDX_I`:
/// NIFTY 50 (13), INDIA VIX (21), BANKNIFTY (25), FINNIFTY (27), MIDCPNIFTY (442).
const CORE_NSE_INDEX_IDS: [u64; 5] = [13, 21, 25, 27, 442];

/// BSE-only `IDX_I` security IDs that MUST NEVER be sent in an NSE Closing
/// Auction Session (`RequestCode 23`) subscribe payload: SENSEX (`51`, matching
/// `tickvault_common::constants::SPOT_1M_REST_INDICES`).
///
/// SEBI CAS 2.0 is an NSE-only session (`15:30:00`–`15:40:00 IST`). Sending a
/// BSE `IDX_I` security ID in NSE CAS `RequestCode 23` risks a Dhan `813`
/// (`Invalid SecurityId`) or `814` (`Invalid Request`) disconnect, which trips
/// the day's NSE CAS circuit breaker for all NSE instruments.
pub const BSE_ONLY_INDEX_IDS: [u64; 1] =
    [tickvault_common::constants::BSE_SENSEX_INDEX_SECURITY_ID];

const _: () = assert!(
    BSE_ONLY_INDEX_IDS[0] == tickvault_common::constants::BSE_ONLY_INDEX_IDS[0],
    "app BSE_ONLY_INDEX_IDS must match tickvault_common::constants::BSE_ONLY_INDEX_IDS"
);

/// Lock-free set of dynamically discovered BSE-only `IDX_I` security IDs
/// parsed from `"BSE_INDEX"` rows in today's mapping artifact (protects NSE
/// CAS even if Dhan renumbers SENSEX from `51`). Keyed by composite
/// `(ExchangeSegment, u64)` (I-P1-11). O(1) lookup, pre-sized.
static DYNAMIC_BSE_ONLY_INDEX_IDS: LazyLock<ArcSwap<HashSet<(ExchangeSegment, u64)>>> =
    LazyLock::new(|| ArcSwap::from_pointee(HashSet::new()));

/// Publishes dynamic BSE-only `IDX_I` security IDs from `dhan_live_universe`
/// so NSE CAS `RequestCode 23` excludes them alongside static
/// [`BSE_ONLY_INDEX_IDS`]. Filters out zero IDs. Cold path, O(ids).
pub(crate) fn set_bse_only_index_ids(ids: &[u64]) {
    let mut set = HashSet::with_capacity(ids.len());
    for &id in ids {
        if id != 0 {
            set.insert((ExchangeSegment::IdxI, id));
        }
    }
    DYNAMIC_BSE_ONLY_INDEX_IDS.store(Arc::new(set));
}

/// True iff `inst` is an NSE-eligible `IDX_I` index for CAS `RequestCode 23`
/// (i.e. `ExchangeSegment::IdxI`, non-zero ID, not in static
/// [`BSE_ONLY_INDEX_IDS`], and not in `dynamic_bse`). O(1).
#[must_use]
fn is_nse_cas_eligible_index_with(
    inst: SubscribeInstrument,
    dynamic_bse: &HashSet<(ExchangeSegment, u64)>,
) -> bool {
    if !matches!(inst.segment, ExchangeSegment::IdxI) || inst.security_id == 0 {
        return false;
    }
    if BSE_ONLY_INDEX_IDS.contains(&inst.security_id)
        || inst.security_id == tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID
    {
        return false;
    }
    // O(1) EXEMPT: HashSet::contains on cold CAS universe publish / 15:30 cohort build
    !dynamic_bse.contains(&(inst.segment, inst.security_id))
}

/// True iff `inst` is eligible for NSE CAS `RequestCode 23`: an NSE-eligible
/// `IDX_I` index or (when NSE equities are subscribed) a non-zero `NSE_EQ`
/// cash equity. O(1).
#[must_use]
fn is_nse_cas_eligible_with(
    inst: SubscribeInstrument,
    dynamic_bse: &HashSet<(ExchangeSegment, u64)>,
) -> bool {
    is_nse_cas_eligible_index_with(inst, dynamic_bse)
        || (cas_include_nse_equities()
            && matches!(inst.segment, ExchangeSegment::NseEquity)
            && inst.security_id != 0)
}

/// Regular-day CAS subscribe time: `15:30:00 IST` (strictly after `15:29:59`
/// cash continuous trading closes, 60 s before NSE CAS order entry opens at `15:31:00`).
pub const CAS_SUBSCRIBE_SOD_IST: u32 = CAS_WINDOW_OPEN_SECS_OF_DAY_IST;

/// Regular-day CAS unsubscribe time: `15:41:00 IST` (60 s tail after 15:40 close).
pub const CAS_UNSUBSCRIBE_SOD_IST: u32 = CAS_WINDOW_CLOSE_SECS_OF_DAY_IST + 60;

/// Bounded wait when sending a CAS command to Socket 0's mpsc channel.
const CAS_CMD_SEND_TIMEOUT_SECS: u64 = 10;
const CAS_CMD_SEND_TIMEOUT: Duration = Duration::from_secs(CAS_CMD_SEND_TIMEOUT_SECS);

/// Bounded wait for Socket 0's wire ack on CAS subscribe/unsubscribe.
const CAS_CMD_ACK_TIMEOUT_SECS: u64 = 20;
const CAS_CMD_ACK_TIMEOUT: Duration = Duration::from_secs(CAS_CMD_ACK_TIMEOUT_SECS);

/// Max wait on mid-CAS boot for Socket 0's initial continuous subscribe to land.
const CAS_MID_BOOT_WAIT_MAX_SECS: u64 = 30;
const CAS_MID_BOOT_WAIT_MAX: Duration = Duration::from_secs(CAS_MID_BOOT_WAIT_MAX_SECS);

/// Poll interval while waiting for Socket 0's initial subscribe on mid-CAS boot.
const CAS_MID_BOOT_POLL_MS: u64 = 250;
const CAS_MID_BOOT_POLL: Duration = Duration::from_millis(CAS_MID_BOOT_POLL_MS);

/// Post-unsubscribe flush settle wait before end-of-window O(1) conservation audit.
const CAS_AUDIT_SETTLE_SECS: u64 = 2;
const CAS_AUDIT_SETTLE: Duration = Duration::from_secs(CAS_AUDIT_SETTLE_SECS);

/// Wave-28 (WS-H2): bounded shutdown join window so CAS scheduler can flush its
/// durable SEBI audit receipt after observing `tx.closed()`.
const CAS_SHUTDOWN_JOIN_TIMEOUT_SECS: u64 = 5;
const CAS_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(CAS_SHUTDOWN_JOIN_TIMEOUT_SECS);

/// Retry pause when mid-CAS boot skips subscribe because Socket 0 is not ready yet.
const CAS_MID_BOOT_RETRY_PAUSE_SECS: u64 = 30;
const CAS_MID_BOOT_RETRY_PAUSE: Duration = Duration::from_secs(CAS_MID_BOOT_RETRY_PAUSE_SECS);

/// Retry pause when dynamic cohort is still empty at subscribe time.
const CAS_EMPTY_COHORT_RETRY_PAUSE_SECS: u64 = 60;
const CAS_EMPTY_COHORT_RETRY_PAUSE: Duration =
    Duration::from_secs(CAS_EMPTY_COHORT_RETRY_PAUSE_SECS);

/// Max sleep step inside post-abort / completed-day waits so shutdown/channel-close exits fast.
const CAS_SLEEP_STEP_MAX_SECS: u64 = 15;

/// Maximum remaining window duration allowed for `CasSubscribe.expires_at`
/// even if a backward NTP clock step moves `cur_sod` before `subscribe_sod`.
pub const CAS_MAX_WINDOW_REMAINING_SECS: u64 = 3_600;

/// Maximum single-step elapsed duration charged to `OverlayCoverage::observe`
/// so a VM pause or clock jump cannot distort a whole session's coverage.
pub const CAS_MAX_OBSERVE_STEP_SECS: u64 = 60;
const CAS_MAX_OBSERVE_STEP: Duration = Duration::from_secs(CAS_MAX_OBSERVE_STEP_SECS);

/// Bounded number of times a dropped/unanswered `HaltedRetry` ack can re-arm
/// `HaltedRetry` inside a single CAS window (prevents unbounded tight retries).
const HALTED_RETRY_REARM_MAX: u8 = 3;

/// Computes a bounded remaining CAS window duration (seconds) for `expires_at`,
/// clamping backward NTP jumps below `subscribe_sod` so a clock step can never
/// keep the overlay armed for hours. Pure, O(1).
#[must_use]
fn bounded_window_remaining_secs(subscribe_sod: u32, unsubscribe_sod: u32, cur_sod: u32) -> u64 {
    let effective_sod = cur_sod.max(subscribe_sod);
    u64::from(unsubscribe_sod.saturating_sub(effective_sod).max(1))
        .min(CAS_MAX_WINDOW_REMAINING_SECS)
}

/// Clamps `cur_sod` into `[subscribe_sod, unsubscribe_sod]` before charging
/// late-start coverage so a wild forward or backward NTP clock jump cannot
/// corrupt the day's coverage accounting. Pure, O(1).
#[must_use]
fn bounded_late_start_sod(subscribe_sod: u32, unsubscribe_sod: u32, cur_sod: u32) -> u32 {
    if unsubscribe_sod >= subscribe_sod {
        cur_sod.clamp(subscribe_sod, unsubscribe_sod)
    } else {
        subscribe_sod
    }
}

/// Computes a bounded monotonic elapsed interval between scheduler polls,
/// capping VM pauses and preventing backward-instant underflow. Pure, O(1).
#[must_use]
fn bounded_observe_elapsed(last_look: tokio::time::Instant, now: tokio::time::Instant) -> Duration {
    now.saturating_duration_since(last_look)
        .min(CAS_MAX_OBSERVE_STEP)
}

/// Computes a bounded sleep step in seconds toward `target_sod` (`[1, max_step_secs]`).
/// Pure, O(1).
#[must_use]
fn bounded_sleep_step_secs(target_sod: u32, cur_sod: u32, max_step_secs: u64) -> u64 {
    u64::from(target_sod.saturating_sub(cur_sod).max(1)).min(max_step_secs)
}

/// Re-arms a `HaltedRetry` whose in-flight retry ack was lost (channel dropped
/// or transient zero-sent wire failure), bounded by [`HALTED_RETRY_REARM_MAX`].
fn rearm_halted_retry(retry: &mut HaltedRetry, rearms: &mut u8) -> bool {
    if *rearms >= HALTED_RETRY_REARM_MAX {
        return false;
    }
    *rearms = rearms.saturating_add(1);
    let send_now = retry.due(true, true, false);
    debug_assert!(!send_now);
    true
}

/// Poll slice inside `sleep_or_closed` so a hung Socket 0 (open channel) never
/// starves `shutdown_cas_scheduler`'s 5s timeout once `shutdown_requested()`
/// becomes `true` (Wave-32 F-2).
const CAS_SHUTDOWN_POLL_MS: u64 = 250;
const CAS_SHUTDOWN_POLL: Duration = Duration::from_millis(CAS_SHUTDOWN_POLL_MS);

/// Tight QuestDB write timeout during shutdown inside `persist_daily_cas_audit_with_verdict`
/// so a hung QuestDB falls back immediately to `AuditSpillTable::CasSessionAudit`
/// well inside `CAS_SHUTDOWN_JOIN_TIMEOUT` (5s) (Wave-32 F-2 / Wave-33 C2).
pub const CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS: u64 = 2;
/// Alias retained for existing Wave-32 guard tests.
pub const CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS: u64 = CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS;
const CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT: Duration =
    Duration::from_secs(CAS_SHUTDOWN_AUDIT_TIMEOUT_SECS);

/// Process-wide shutdown wake for the CAS scheduler so mid-command `send`/`ack`,
/// `probe_db_rows`, and `write_row` awaits wake in 0ms when `stop_feed_sockets`
/// or `shutdown_cas_scheduler` initiates shutdown (Wave-33 C2).
static CAS_SHUTDOWN_NOTIFY: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Latched when [`notify_cas_shutdown`] fires so `drain_done` stops (even when
/// `SOCKET_STOP` was not set) and pre-registration wakeups are never lost.
static CAS_SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// True ONLY when a real planned process shutdown (`SOCKET_STOP`) has been
/// requested. Used to classify `"planned_shutdown_*"` audit reasons and
/// suppress false `CasCapture01Anomaly` `error!` alerts; an unexpected
/// mid-window feed/drain death (`drain_done` while `SOCKET_STOP == false`)
/// MUST NOT satisfy this predicate.
#[inline]
fn planned_shutdown_requested() -> bool {
    #[cfg(test)]
    if let Some(planned) = tests::test_planned_shutdown_override() {
        return planned;
    }
    shutdown_requested()
}

/// True whenever the CAS scheduler should wake/exit loops promptly and use the
/// fast 2s shutdown audit write timeout (either planned `SOCKET_STOP` or
/// `drain_done` / `notify_cas_shutdown`). Never used to suppress anomaly alerts
/// or classify `"planned_shutdown_*"` audit reasons.
#[inline]
fn cas_stop_requested() -> bool {
    planned_shutdown_requested() || CAS_SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

/// Alias retained for `cas_receipt_wiring_guard.rs` inside `wait_until_accounted`.
#[inline]
fn cas_shutdown_requested() -> bool {
    cas_stop_requested()
}

/// Wakes any in-flight CAS wait immediately on planned or drain-exit stop. O(1).
pub fn notify_cas_shutdown() {
    CAS_SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    CAS_SHUTDOWN_NOTIFY.notify_waiters();
}

/// Resolves as soon as planned or CAS stop has been requested (waking
/// immediately via [`notify_cas_shutdown`] with pinned+enabled registration,
/// or within [`CAS_SHUTDOWN_POLL`] if `SOCKET_STOP` was set directly).
async fn wait_for_cas_shutdown() {
    if cas_stop_requested() {
        return;
    }
    loop {
        let notified = CAS_SHUTDOWN_NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if cas_stop_requested() {
            return;
        }
        tokio::select! {
            biased;
            () = &mut notified => {
                if cas_stop_requested() {
                    return;
                }
            }
            () = tokio::time::sleep(CAS_SHUTDOWN_POLL) => {
                if cas_stop_requested() {
                    return;
                }
            }
        }
    }
}

/// Outcome of awaiting a bounded CAS channel operation raced against shutdown.
#[derive(Debug, PartialEq, Eq)]
pub enum CasWaitOutcome<T> {
    /// The operation finished before both the timeout and shutdown.
    Completed(T),
    /// The operation's per-command timeout elapsed first.
    TimedOut,
    /// Shutdown fired while the operation was still pending.
    Shutdown,
}

/// Awaits `fut` up to `timeout`, racing against `shutdown_signal` (biased
/// toward shutdown) so a stopping process never stalls on a 10s/20s Socket 0
/// send/ack wait before persisting `cas_session_audit` (Wave-33 C2).
pub async fn await_cas_op_or_shutdown<T, F, S>(
    timeout: Duration,
    fut: F,
    shutdown_signal: S,
) -> CasWaitOutcome<T>
where
    F: std::future::Future<Output = T>,
    S: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = shutdown_signal => CasWaitOutcome::Shutdown,
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(v) => CasWaitOutcome::Completed(v),
            Err(_) => CasWaitOutcome::TimedOut,
        },
    }
}

/// Process-wide enable flag populated from `[dhan_universe] cas_feed_enabled`.
static CAS_FEED_ENABLED: AtomicBool = AtomicBool::new(false);

/// Process-wide flag populated from `[dhan_universe] subscribe_nse_equities`
/// (Wave 53 Quote 73). Default `true`; when `false`, CAS subscribes only
/// NSE-eligible `IDX_I` indices and skips loading F&O equity artifacts.
static CAS_INCLUDE_NSE_EQUITIES: AtomicBool = AtomicBool::new(true);

/// Lock-free, dynamically updated MainFeed instrument snapshot so
/// `widen_running_session` refreshes the full eligible CAS universe at runtime
/// (keeping ALL eligible `IDX_I` + `NSE_EQ` un-truncated so `15:30:00 IST`
/// prioritization against today's F&O artifact sees every stock).
static LIVE_CAS_UNIVERSE: LazyLock<ArcSwap<Vec<SubscribeInstrument>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

/// Publishes the latest MainFeed eligible `(IDX_I | NSE_EQ)` universe for
/// dynamic F&O-prioritized CAS cohort construction at `15:30:00 IST` (O(1) swap).
pub(crate) fn publish_live_cas_universe(instruments: &[SubscribeInstrument]) {
    if instruments.is_empty() {
        return;
    }
    let dynamic_bse = DYNAMIC_BSE_ONLY_INDEX_IDS.load();
    let mut seen: HashSet<(ExchangeSegment, u64)> = HashSet::with_capacity(instruments.len());
    let mut eligible = Vec::with_capacity(instruments.len());
    for &inst in instruments {
        if is_nse_cas_eligible_with(inst, &dynamic_bse)
            && seen.insert((inst.segment, inst.security_id))
        {
            eligible.push(inst);
        }
    }
    if !eligible.is_empty() {
        let snap = cas_live_snapshot();
        if !snap.window_active {
            let truncated = eligible.len().saturating_sub(CAS_RESERVED_SLOTS);
            set_cas_cohort_stats(
                eligible.len() as u64,
                snap.cohort_fno_count,
                truncated as u64,
            );
        }
        LIVE_CAS_UNIVERSE.store(Arc::new(eligible));
    }
}

/// Lock-free O(1) snapshot of the currently published eligible CAS universe.
#[must_use]
pub(crate) fn live_cas_universe() -> Arc<Vec<SubscribeInstrument>> {
    LIVE_CAS_UNIVERSE.load_full()
}

/// Sets the process-wide CAS live-feed enable flag at boot. O(1).
pub fn set_cas_feed_enabled(enabled: bool) {
    CAS_FEED_ENABLED.store(enabled, Ordering::Release);
}

/// Reads whether the CAS live-feed overlay is enabled. O(1).
#[must_use]
#[inline]
pub fn cas_feed_enabled() -> bool {
    CAS_FEED_ENABLED.load(Ordering::Acquire)
}

/// Sets whether NSE cash equities (`NSE_EQ`) are included in the CAS cohort
/// (wired at boot from `[dhan_universe] subscribe_nse_equities`). O(1).
pub fn set_cas_include_nse_equities(enabled: bool) {
    CAS_INCLUDE_NSE_EQUITIES.store(enabled, Ordering::Release);
}

/// Reads whether NSE cash equities (`NSE_EQ`) are included in the CAS cohort.
/// O(1).
#[must_use]
#[inline]
pub fn cas_include_nse_equities() -> bool {
    #[cfg(test)]
    if let Some(override_val) =
        tests::TEST_CAS_INCLUDE_NSE_EQUITIES_OVERRIDE.with(std::cell::Cell::get)
    {
        return override_val;
    }
    CAS_INCLUDE_NSE_EQUITIES.load(Ordering::Acquire)
}

/// Captures Socket 0's command channel BEFORE `.filter(*spare > 0).max_by_key`
/// and reserves [`CAS_RESERVED_SLOTS`] on Socket 0 when CAS is enabled.
///
/// Pure O(connections) helper (`connections <= 5`).
#[must_use]
pub fn split_socket0_for_cas(
    topups: Vec<(mpsc::Sender<LiveSubscriptionCommand>, usize)>,
) -> (
    Option<mpsc::Sender<LiveSubscriptionCommand>>,
    Option<(mpsc::Sender<LiveSubscriptionCommand>, usize)>,
) {
    split_socket0_for_cas_with_flag(topups, cas_feed_enabled())
}

/// Pure, testable form of [`split_socket0_for_cas`].
#[must_use]
pub fn split_socket0_for_cas_with_flag(
    mut topups: Vec<(mpsc::Sender<LiveSubscriptionCommand>, usize)>,
    enabled: bool,
) -> (
    Option<mpsc::Sender<LiveSubscriptionCommand>>,
    Option<(mpsc::Sender<LiveSubscriptionCommand>, usize)>,
) {
    let cas_socket = topups.first().map(|(tx, _)| tx.clone());
    if enabled && let Some((_, spare)) = topups.first_mut() {
        *spare = spare.saturating_sub(CAS_RESERVED_SLOTS);
    }
    let spot_topup = topups
        .into_iter()
        .filter(|(_, spare)| *spare > 0)
        .max_by_key(|(_, spare)| *spare);
    (cas_socket, spot_topup)
}

/// Result of F&O-prioritized CAS cohort selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasCohortSelection {
    pub instruments: Vec<SubscribeInstrument>,
    pub universe_eligible: usize,
    pub fno_included: usize,
    pub truncated: usize,
}

/// Builds the CAS cohort with deterministic 4-tier priority inside `max_slots`:
/// 1. Core NSE `IDX_I` indices (`CORE_NSE_INDEX_IDS`).
/// 2. All `NSE_EQ` F&O underlyings (100% of SEBI CAS 2.0 Phase-1 equities —
///    never truncated by alphabetical NTM ordering), when
///    [`cas_include_nse_equities`] is `true`.
/// 3. Remaining NSE-eligible `IDX_I` indices (excluding static
///    [`BSE_ONLY_INDEX_IDS`], `GIFTNIFTY`, and dynamically published
///    `"BSE_INDEX"` IDs).
/// 4. Remaining `NSE_EQ` equities from `main_feed_instruments`, when
///    [`cas_include_nse_equities`] is `true`.
///
/// Deduplicates by composite `(ExchangeSegment, u64)` (I-P1-11). O(N).
#[must_use]
pub fn build_cas_cohort_prioritized(
    main_feed_instruments: &[SubscribeInstrument],
    fno_underlyings: &[SubscribeInstrument],
    max_slots: usize,
) -> CasCohortSelection {
    let dynamic_bse = DYNAMIC_BSE_ONLY_INDEX_IDS.load();
    let include_equities = cas_include_nse_equities();
    let mut fno_set: HashSet<(ExchangeSegment, u64)> = if include_equities {
        HashSet::with_capacity(fno_underlyings.len())
    } else {
        HashSet::new()
    };
    if include_equities {
        for &inst in fno_underlyings {
            if inst.segment == ExchangeSegment::NseEquity && inst.security_id != 0 {
                fno_set.insert((inst.segment, inst.security_id));
            }
        }
    }

    let mut all_eligible_seen: HashSet<(ExchangeSegment, u64)> =
        HashSet::with_capacity(main_feed_instruments.len().saturating_add(fno_set.len()));
    for &inst in main_feed_instruments {
        if is_nse_cas_eligible_with(inst, &dynamic_bse) {
            all_eligible_seen.insert((inst.segment, inst.security_id));
        }
    }
    for &key in &fno_set {
        all_eligible_seen.insert(key);
    }
    let universe_eligible = all_eligible_seen.len();

    let cap = max_slots.min(universe_eligible);
    let mut seen: HashSet<(ExchangeSegment, u64)> = HashSet::with_capacity(cap);
    let mut out = Vec::with_capacity(cap);
    let mut fno_included = 0usize;

    // Tier 1: Core NSE indices (NIFTY 50, INDIA VIX, BANKNIFTY, FINNIFTY, MIDCPNIFTY).
    for &inst in main_feed_instruments {
        if out.len() >= max_slots {
            break;
        }
        if is_nse_cas_eligible_index_with(inst, &dynamic_bse)
            && CORE_NSE_INDEX_IDS.contains(&inst.security_id)
            && seen.insert((inst.segment, inst.security_id))
        {
            out.push(inst);
        }
    }

    // Tier 2: ALL NSE_EQ F&O underlyings (first those present in main_feed_instruments,
    // then any additional F&O underlying from today's artifact).
    if include_equities {
        for &inst in main_feed_instruments {
            if out.len() >= max_slots {
                break;
            }
            let key = (inst.segment, inst.security_id);
            // O(1) EXEMPT: HashSet::contains is O(1) on cold 15:30:00 cohort build
            if inst.segment == ExchangeSegment::NseEquity
                && inst.security_id != 0
                && fno_set.contains(&key)
                && seen.insert(key)
            {
                out.push(inst);
                fno_included = fno_included.saturating_add(1);
            }
        }
        for &inst in fno_underlyings {
            if out.len() >= max_slots {
                break;
            }
            if inst.segment == ExchangeSegment::NseEquity
                && inst.security_id != 0
                && seen.insert((inst.segment, inst.security_id))
            {
                out.push(inst);
                fno_included = fno_included.saturating_add(1);
            }
        }
    }

    // Tier 3: Remaining NSE-eligible IDX_I indices (excludes static + dynamic BSE-only IDX_I).
    for &inst in main_feed_instruments {
        if out.len() >= max_slots {
            break;
        }
        if is_nse_cas_eligible_index_with(inst, &dynamic_bse)
            && seen.insert((inst.segment, inst.security_id))
        {
            out.push(inst);
        }
    }

    // Tier 4: Remaining NSE_EQ equities.
    if include_equities {
        for &inst in main_feed_instruments {
            if out.len() >= max_slots {
                break;
            }
            if inst.segment == ExchangeSegment::NseEquity
                && inst.security_id != 0
                && seen.insert((inst.segment, inst.security_id))
            {
                out.push(inst);
            }
        }
    }

    let truncated = universe_eligible.saturating_sub(out.len());
    CasCohortSelection {
        instruments: out,
        universe_eligible,
        fno_included,
        truncated,
    }
}

/// Builds the CAS cohort from the MainFeed instrument universe without an F&O list
/// (keeps `IDX_I` ahead of `NSE_EQ`, deduplicated and capped at [`CAS_RESERVED_SLOTS`]).
#[must_use]
pub fn build_cas_cohort(main_feed_instruments: &[SubscribeInstrument]) -> Vec<SubscribeInstrument> {
    build_cas_cohort_prioritized(main_feed_instruments, &[], CAS_RESERVED_SLOTS).instruments
}

/// Computes the effective CAS slot budget given Socket 0's live continuous
/// subscription count so `full_master` fallback boots (>4,600 spots on Socket 0)
/// trim the prioritized cohort gracefully instead of refusing all instruments.
/// Pure, O(1).
#[must_use]
pub fn effective_cas_slot_budget(socket0_continuous: usize, socket_cap: usize) -> usize {
    if socket0_continuous == 0 {
        return CAS_RESERVED_SLOTS;
    }
    CAS_RESERVED_SLOTS.min(socket_cap.saturating_sub(socket0_continuous))
}

/// Interprets Socket 0's [`CasOutcome`] for `CasSubscribe`, returning
/// `(estimated_live_subscribed, clean_full_apply)`.
#[must_use]
pub const fn cas_subscribe_applied_from_outcome(outcome: &CasOutcome) -> (usize, bool) {
    match *outcome {
        CasOutcome::Applied { subscribed } => (subscribed, true),
        CasOutcome::WireFailed {
            sent,
            total,
            timed_out,
        } => {
            if sent > 0 || timed_out {
                let est = if timed_out {
                    let plus_batch = sent.saturating_add(SUBSCRIPTION_BATCH_SIZE);
                    if plus_batch < total {
                        plus_batch
                    } else {
                        total
                    }
                } else {
                    sent
                };
                (est, false)
            } else {
                (0, false)
            }
        }
        // Transient disconnect left `cas_overlay.active` armed for reconnect replay;
        // nothing is live on the wire right now until `replay_cas_overlay` runs.
        CasOutcome::DeferredToReconnect { .. }
        | CasOutcome::Refused { .. }
        | CasOutcome::Unsubscribed { .. } => (0, false),
    }
}

/// One IST trading day's CAS subscribe/unsubscribe schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CasSchedule {
    /// IST date encoded as `YYYYMMDD` (e.g. `20261208`).
    pub session_day_ist: u32,
    /// Seconds-of-day IST to send `RequestCode 23`.
    pub subscribe_sod: u32,
    /// Seconds-of-day IST to send `RequestCode 24`.
    pub unsubscribe_sod: u32,
}

/// O(1) per-session CAS delta computed between window subscribe (`15:30:00`)
/// and unsubscribe (`15:41:00`) so WAL refold / prior-day process totals never
/// skew today's conservation audit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CasSessionDelta {
    pub stock_packets: u64,
    pub index_id_packets: u64,
    pub index_name_packets: u64,
    pub ato_market_order_packets: u64,
    pub rows_staged: u64,
    pub rows_encoded: u64,
    pub rows_spilled: u64,
    pub rows_wal_deferred: u64,
    pub rows_dropped: u64,
    pub rows_encode_failed: u64,
    pub dlq_rescued: u64,
    pub dlq_replayed: u64,
}

impl CasSessionDelta {
    /// Total CAS packets observed during this window. O(1).
    #[must_use]
    pub const fn total_packets(self) -> u64 {
        self.stock_packets
            .saturating_add(self.index_id_packets)
            .saturating_add(self.index_name_packets)
    }

    /// Total CAS rows accounted for across Tier-1 QuestDB, Tier-2 spill,
    /// Tier-3 DLQ, and WAL-deferred replay.
    ///
    /// Note: `dlq_replayed` is NOT added here because those rows were already
    /// accounted in `dlq_rescued` when rescued. O(1).
    #[must_use]
    pub const fn total_accounted_rows(self) -> u64 {
        self.rows_encoded
            .saturating_add(self.rows_spilled)
            .saturating_add(self.dlq_rescued)
            .saturating_add(self.rows_wal_deferred)
    }

    /// True when staged rows exceed all accounted persistence tiers. O(1).
    #[must_use]
    pub const fn has_conservation_mismatch(self) -> bool {
        self.rows_staged > self.total_accounted_rows()
    }
}

/// Pure O(1) saturating diff between end-of-window and start-of-window snapshots.
#[must_use]
pub const fn compute_cas_session_delta(
    start: CasLiveSnapshot,
    end: CasLiveSnapshot,
) -> CasSessionDelta {
    CasSessionDelta {
        stock_packets: end.stock_packets.saturating_sub(start.stock_packets),
        index_id_packets: end.index_id_packets.saturating_sub(start.index_id_packets),
        index_name_packets: end
            .index_name_packets
            .saturating_sub(start.index_name_packets),
        ato_market_order_packets: end
            .ato_market_order_packets
            .saturating_sub(start.ato_market_order_packets),
        rows_staged: end.rows_staged.saturating_sub(start.rows_staged),
        rows_encoded: end.rows_encoded.saturating_sub(start.rows_encoded),
        rows_spilled: end.rows_spilled.saturating_sub(start.rows_spilled),
        rows_wal_deferred: end
            .rows_wal_deferred
            .saturating_sub(start.rows_wal_deferred),
        rows_dropped: end
            .total_rows_dropped()
            .saturating_sub(start.total_rows_dropped()),
        rows_encode_failed: end
            .rows_encode_failed
            .saturating_sub(start.rows_encode_failed),
        dlq_rescued: end.dlq_rescued.saturating_sub(start.dlq_rescued),
        dlq_replayed: end.dlq_replayed.saturating_sub(start.dlq_replayed),
    }
}

/// Pure end-of-window audit verdict: `(zero_packets_alert, conservation_mismatch_alert)`. O(1).
#[must_use]
pub const fn evaluate_cas_session_audit(
    applied_subscribed: usize,
    aborted_today: bool,
    delta: CasSessionDelta,
) -> (bool, bool) {
    let zero_packets = applied_subscribed > 0 && !aborted_today && delta.total_packets() == 0;
    let mismatch = delta.has_conservation_mismatch();
    (zero_packets, mismatch)
}

/// [`classify_cas_session_verdict_with_db`] for a database that holds every
/// row: what the day reads when only its rows are left to check. O(1).
#[must_use]
pub const fn classify_cas_session_verdict(
    applied_subscribed: usize,
    aborted_today: bool,
    abort_code: u16,
    delta: CasSessionDelta,
) -> (&'static str, &'static str) {
    classify_cas_session_verdict_with_db(
        applied_subscribed,
        aborted_today,
        abort_code,
        delta,
        i64::MAX,
    )
}

/// Pure `(verdict, reason)` classification including QuestDB `cas_snapshots`
/// `count()` cross-check and wire-drop-all detection (Wave-25). O(1).
///
/// `some_rows_dropped`: refused packets are never staged, so no row count can
/// show them; until 2026-12-24 one good row was enough for `ok`.
///
/// `db_partial`: the table holds fewer rows for the day than this window
/// staged. The rest are on disk (spill, fallback queue or frame log) or not
/// applied yet. Until 2026-12-24 one row in the table was enough for `ok`.
#[must_use]
pub const fn classify_cas_session_verdict_with_db(
    applied_subscribed: usize,
    aborted_today: bool,
    abort_code: u16,
    delta: CasSessionDelta,
    db_cas_rows: i64,
) -> (&'static str, &'static str) {
    if aborted_today {
        return match abort_code {
            tickvault_common::constants::DATA_API_INSTRUMENTS_EXCEED_LIMIT => {
                ("aborted", "breaker_804")
            }
            tickvault_common::constants::DATA_API_EXCEEDED_ACTIVE_CONNECTIONS => {
                ("aborted", "disconnect_805")
            }
            tickvault_common::constants::DATA_API_NOT_SUBSCRIBED => ("aborted", "disconnect_806"),
            tickvault_common::constants::DATA_API_INVALID_EXPIRY_DATE => {
                ("aborted", "disconnect_811")
            }
            tickvault_common::constants::DATA_API_INVALID_DATE_FORMAT => {
                ("aborted", "disconnect_812")
            }
            tickvault_common::constants::DATA_API_INVALID_SECURITY_ID => {
                ("aborted", "disconnect_813")
            }
            tickvault_common::constants::DATA_API_INVALID_REQUEST => ("aborted", "disconnect_814"),
            _ => ("aborted", "socket_abort"),
        };
    }
    if applied_subscribed == 0 {
        return ("subscribe_failed", "zero_subscribed");
    }
    if delta.has_conservation_mismatch() {
        return ("mismatch", "staged_exceeds_accounted");
    }
    if delta.total_packets() == 0 {
        return ("zero_packets", "entitlement_or_blackout");
    }
    if delta.rows_staged == 0 && delta.rows_dropped > 0 {
        return ("all_dropped", "wire_rows_dropped");
    }
    if delta.rows_encoded > 0 && db_cas_rows == 0 {
        return ("db_missing", "zero_db_rows_after_encode");
    }
    if db_cas_rows < 0 {
        return ("db_unverified", "questdb_count_unavailable");
    }
    if db_cas_rows.unsigned_abs() < delta.rows_staged {
        return ("db_partial", "rows_not_yet_in_db");
    }
    if delta.rows_dropped > 0 {
        return ("partial", "some_rows_dropped");
    }
    ("ok", "window_complete")
}

/// Masks a latched abort disconnect code to `0` unless the latched day matches
/// `session_day_ist` (prevents Day-1 `804` from leaking into Day-2 audit rows). O(1).
#[must_use]
pub const fn mask_session_abort_code(
    aborted_day_ist: u32,
    abort_code: u16,
    session_day_ist: u32,
) -> u16 {
    if session_day_ist != 0 && aborted_day_ist == session_day_ist {
        abort_code
    } else {
        0
    }
}

/// Converts an IST session `NaiveDate` to IST midnight in IST-epoch nanoseconds
/// so late Muhurat audits running past `00:00:00 IST` still file under their
/// true `session_date` (Wave-25). O(1).
#[must_use]
pub fn ist_midnight_nanos(session_date: NaiveDate) -> i64 {
    session_date.and_hms_opt(0, 0, 0).map_or(0, |dt| {
        dt.and_utc().timestamp().saturating_mul(1_000_000_000)
    })
}

/// Pure O(1) monotonic predicate deciding whether the active CAS window wait loop
/// must exit: either the IST calendar date advanced past `session_date` (e.g.
/// midnight on a late Muhurat session) or `cur_date == session_date && cur_sod >= unsubscribe_sod`.
/// Resilient to backward NTP steps across midnight (`cur_date < session_date` does NOT exit early).
#[must_use]
pub fn cas_window_wait_expired(
    session_date: NaiveDate,
    cur_date: NaiveDate,
    cur_sod: u32,
    unsubscribe_sod: u32,
) -> bool {
    cur_date > session_date || (cur_date == session_date && cur_sod >= unsubscribe_sod)
}

/// Encodes a `NaiveDate` as `YYYYMMDD`. Pure, O(1).
#[must_use]
pub fn yyyymmdd(date: NaiveDate) -> u32 {
    let y = u32::try_from(date.year().max(0)).unwrap_or(0);
    y.saturating_mul(10_000)
        .saturating_add(date.month().saturating_mul(100))
        .saturating_add(date.day())
}

/// Loads today's F&O underlying spot artifact, falling back up to 7 prior
/// calendar days (matching `dhan_live_universe`'s 7-day instrument-cache window)
/// so a single-day master download outage never drops F&O Tier-2 prioritization.
/// Pure helper parameterized by loader for O(1) bounded probing (`<= 8` checks).
pub fn load_fno_spot_instruments_with_fallback<F, E>(
    today: NaiveDate,
    mut loader: F,
) -> (Vec<SubscribeInstrument>, Option<String>)
where
    F: FnMut(&str) -> Result<Vec<SubscribeInstrument>, E>,
{
    for offset in 0..=7_u64 {
        let Some(probe_date) = today.checked_sub_days(chrono::Days::new(offset)) else {
            break;
        };
        let date_str = probe_date.format("%Y-%m-%d").to_string();
        if let Ok(spots) = loader(&date_str)
            && !spots.is_empty()
        {
            return (spots, Some(date_str));
        }
    }
    (Vec::new(), None)
}

/// Muhurat-first CAS schedule for IST `date`, reading the installed calendar. O(1).
#[must_use]
pub fn cas_schedule_for_day(date: NaiveDate) -> Option<CasSchedule> {
    cas_schedule_for_info(
        date,
        installed_muhurat_session_secs(date),
        installed_calendar_session_day(date),
    )
}

/// Pure, testable form of [`cas_schedule_for_day`].
#[must_use]
pub fn cas_schedule_for_info(
    date: NaiveDate,
    muhurat_secs: Option<(u32, u32)>,
    session_day: Option<SessionDayInfo>,
) -> Option<CasSchedule> {
    let session_day_ist = yyyymmdd(date);
    if let Some((start, end)) = muhurat_secs
        && end > start
    {
        // Start CAS subscribe at exact start of Muhurat 10-min closing auction
        // window (never 15s early during continuous trading).
        let subscribe_sod = end.saturating_sub(600).max(start);
        let unsubscribe_sod = end.saturating_add(60).min(86_399);
        return Some(CasSchedule {
            session_day_ist,
            subscribe_sod,
            unsubscribe_sod,
        });
    }
    let is_regular_trading = match session_day {
        Some(info) => info.trading,
        None => !matches!(date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun),
    };
    if is_regular_trading {
        Some(CasSchedule {
            session_day_ist,
            subscribe_sod: CAS_SUBSCRIBE_SOD_IST,
            unsubscribe_sod: CAS_UNSUBSCRIBE_SOD_IST,
        })
    } else {
        None
    }
}

fn current_ist_date_and_sod() -> (NaiveDate, u32) {
    #[cfg(test)]
    if let Some(override_now) = tests::test_ist_clock_override() {
        return override_now;
    }
    let ist_secs = chrono::Utc::now()
        .timestamp()
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let dt = chrono::DateTime::from_timestamp(ist_secs, 0).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    let sod = dt.num_seconds_from_midnight();
    (dt.date_naive(), sod)
}

#[inline]
fn socket0_subscribed_ready() -> bool {
    #[cfg(test)]
    if let Some(ready) = tests::test_socket0_ready_override() {
        return ready;
    }
    subscribed_wall_ms(0).is_some()
}

/// Clears `CAS_WINDOW_ACTIVE` on task abort/cancellation so `/dashboard` and
/// `GET /api/debug/cas` never stay stuck on `"capturing"` if the drain exits mid-CAS.
struct CasWindowDropGuard;

impl Drop for CasWindowDropGuard {
    fn drop(&mut self) {
        set_cas_window_state(false, 0, 0);
    }
}

/// Wave-28 (WS-H2) / Wave-33 (C2): wake any in-flight CAS wait immediately,
/// then wait up to [`CAS_SHUTDOWN_JOIN_TIMEOUT`] for the CAS scheduler to
/// persist its SEBI audit receipt before aborting.
pub(super) async fn shutdown_cas_scheduler(mut task: tokio::task::JoinHandle<()>) {
    notify_cas_shutdown();
    if tokio::time::timeout(CAS_SHUTDOWN_JOIN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// Runs alongside `drain.join()` for the lifetime of the lane (Wave-33 H7):
/// idles until planned shutdown fires, `drain_done` signals that the drain
/// exited, or `task` completes on its own, then runs [`shutdown_cas_scheduler`]
/// concurrently with the drain's own shutdown flush rather than sequentially
/// after it.
pub(super) async fn shutdown_cas_scheduler_on_stop(
    mut task: tokio::task::JoinHandle<()>,
    mut drain_done: tokio::sync::oneshot::Receiver<()>,
) {
    tokio::select! {
        biased;
        () = wait_for_cas_shutdown() => {
            shutdown_cas_scheduler(task).await;
        }
        _ = &mut drain_done => {
            shutdown_cas_scheduler(task).await;
        }
        _ = &mut task => {}
    }
}

/// Spawns the background CAS overlay scheduler for MainFeed Socket 0.
///
/// Prewarms CAS Prometheus handles idempotently, seeds `LIVE_CAS_UNIVERSE`,
/// and stays armed whenever `[dhan_universe] cas_feed_enabled` is `true` — even
/// if the boot cohort is initially empty — so `widen_running_session` can
/// dynamically supply the cohort before `15:30:00 IST`.
#[must_use]
// TEST-EXEMPT: async wall-clock scheduler; pure schedule/cohort/split/delta/verdict/wait/ingest invariants are unit-tested below
pub fn spawn_cas_scheduler(
    cas_socket: Option<mpsc::Sender<LiveSubscriptionCommand>>,
    main_feed_instruments: &[SubscribeInstrument],
    questdb: QuestDbConfig,
) -> tokio::task::JoinHandle<()> {
    CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    prewarm_cas_counters();
    // Wave-23: unconditionally arm the `cas_session_audit` spill drain on every
    // boot (even if `cas_feed_enabled=false` today) so any SEBI receipt spilled
    // during an earlier QuestDB outage replays immediately and never stalls
    // evening `drain_hold`. Idempotent (`OnceLock`-guarded).
    let _ = tickvault_storage::audit_spill::spawn_audit_spill_drain_once(
        tickvault_storage::audit_spill::AuditSpillTable::CasSessionAudit,
        &questdb,
    );
    // Wave-24: eagerly ensure `cas_session_audit` with its 3-column DEDUP key at
    // boot (not lazily at 15:41 IST) so Grafana Panel 21 and `aws-control.yml`
    // immediately observe a healthy 0-row table instead of `NA` before close.
    let boot_qdb = questdb.clone();
    drop(tokio::spawn(async move {
        if !tickvault_storage::cas_session_audit_persistence::ensure_cas_session_audit_table(
            &boot_qdb,
        )
        .await
        {
            let _ = crate::candle_ddl_boot::spawn_audit_ensure_until_keyed_once(&boot_qdb);
        }
    }));
    publish_live_cas_universe(main_feed_instruments);
    if !cas_feed_enabled() {
        set_cas_window_state(false, 0, 0);
        return tokio::spawn(async {});
    }
    let Some(tx) = cas_socket else {
        set_cas_window_state(false, 0, 0);
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_scheduler_unarmed",
            "CAS-CAPTURE-01: cas_feed_enabled=true but MainFeed Socket 0 command channel is absent"
        );
        return tokio::spawn(async {});
    };
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = plan_latch::keep_refusals_on_disk() => {}
            () = run_cas_scheduler(tx, questdb) => {}
        }
    })
}

async fn sleep_until_window_end_or_closed(
    tx: &mpsc::Sender<LiveSubscriptionCommand>,
    session_date: NaiveDate,
    unsubscribe_sod: u32,
) -> bool {
    loop {
        if tx.is_closed() || cas_stop_requested() {
            return false;
        }
        let (cur_date, cur_sod) = current_ist_date_and_sod();
        if cas_window_wait_expired(session_date, cur_date, cur_sod, unsubscribe_sod) {
            return true;
        }
        let step = bounded_sleep_step_secs(unsubscribe_sod, cur_sod, CAS_SLEEP_STEP_MAX_SECS);
        sleep_or_closed(tx, Duration::from_secs(step)).await;
    }
}

/// Sleeps for `dur` OR wakes promptly when Socket 0's live subscription command
/// channel closes OR `is_shutdown()` becomes `true` (Wave-32 F-2).
///
/// Polling `is_shutdown` on `CAS_SHUTDOWN_POLL` slices guarantees a hung
/// Socket 0 whose receiver hasn't closed yet never traps the CAS scheduler
/// inside a 300s-3600s sleep past `CAS_SHUTDOWN_JOIN_TIMEOUT` (5s).
pub async fn sleep_or_closed_with_shutdown<F>(
    tx: &mpsc::Sender<LiveSubscriptionCommand>,
    dur: Duration,
    mut is_shutdown: F,
) where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        if tx.is_closed() || is_shutdown() {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        let step = remaining.min(CAS_SHUTDOWN_POLL);
        tokio::select! {
            () = tx.closed() => return,
            () = tokio::time::sleep(step) => {}
        }
    }
}

/// Sleeps for `dur` OR wakes immediately on Socket 0 channel close or planned shutdown.
async fn sleep_or_closed(tx: &mpsc::Sender<LiveSubscriptionCommand>, dur: Duration) {
    #[cfg(test)]
    let dur = tests::cap_test_sleep(dur);
    tokio::select! {
        biased;
        () = wait_for_cas_shutdown() => {}
        () = sleep_or_closed_with_shutdown(tx, dur, cas_stop_requested) => {}
    }
}

async fn run_cas_scheduler(tx: mpsc::Sender<LiveSubscriptionCommand>, questdb: QuestDbConfig) {
    let _drop_guard = CasWindowDropGuard;
    // Latches the last completed IST trading day (`YYYYMMDD`) so a backward
    // NTP clock step across `unsubscribe_sod` can never re-enter the same day.
    let mut completed_session_day_ist: u32 = 0;
    // The day whose receipt was looked for after a start past its window.
    // Its own latch: a clock put back into the window must still capture.
    let mut receipt_settled_day_ist: u32 = 0;
    // Wave-25: remembers an empty-cohort or socket-not-ready attempt during
    // today's CAS window so `cas_session_audit` ALWAYS receives a durable SEBI
    // receipt at window end, midnight rollover (even into a holiday/weekend),
    // or unexpected channel close.
    let mut pending_skip_day: Option<(
        NaiveDate,
        u32,
        String,
        CasCohortSelection,
        &'static str,
        &'static str,
    )> = None;

    info!(
        boot_eligible_len = live_cas_universe().len(),
        "CAS live-feed scheduler armed on MainFeed Socket 0 (F&O-prioritized dynamic cohort, zero extra connections)"
    );
    loop {
        let (today, now_sod) = current_ist_date_and_sod();
        let today_yyyymmdd = yyyymmdd(today);
        let sched_opt = cas_schedule_for_day(today);

        // Flush any pending skip-day receipt before channel-close/shutdown return,
        // midnight rollover (including Muhurat -> weekend/holiday), or window end.
        if let Some((_, p_day, _, _, _, _)) = pending_skip_day.as_ref() {
            let expired = *p_day != today_yyyymmdd
                || tx.is_closed()
                || cas_stop_requested()
                || sched_opt.is_none_or(|s| now_sod >= s.unsubscribe_sod);
            if expired
                && completed_session_day_ist != *p_day
                && let Some((s_date, s_day, date_str, sel, verdict, reason)) =
                    pending_skip_day.take()
            {
                let _ = persist_daily_cas_audit_with_verdict(
                    &questdb,
                    (s_date, &date_str),
                    &sel,
                    0,
                    (false, 0),
                    CasSessionDelta::default(),
                    Some((verdict, reason)),
                    OverlayCoverage::default(),
                )
                .await;
                completed_session_day_ist = s_day;
            } else if expired {
                pending_skip_day = None;
            }
        }

        if tx.is_closed() || cas_stop_requested() {
            set_cas_window_state(false, 0, 0);
            return;
        }
        let (aborted_sync, _) = cas_abort_state();
        if aborted_sync != 0 {
            record_cas_breaker_804_day(aborted_sync);
        }
        let Some(sched) = sched_opt else {
            set_cas_window_state(false, 0, today_yyyymmdd);
            let sleep_secs = u64::from(86_400_u32.saturating_sub(now_sod).saturating_add(60));
            sleep_or_closed(&tx, Duration::from_secs(sleep_secs.min(3_600))).await;
            continue;
        };

        if completed_session_day_ist == sched.session_day_ist || now_sod >= sched.unsubscribe_sod {
            set_cas_window_state(false, 0, sched.session_day_ist);
            if completed_session_day_ist != sched.session_day_ist
                && receipt_settled_day_ist != sched.session_day_ist
                && receipt::settle_after_restart(&questdb, today).await
            {
                receipt_settled_day_ist = sched.session_day_ist;
            }
            let sleep_secs = u64::from(86_400_u32.saturating_sub(now_sod).saturating_add(60));
            sleep_or_closed(&tx, Duration::from_secs(sleep_secs.min(300))).await;
            continue;
        }

        if now_sod < sched.subscribe_sod {
            let wait_secs = u64::from(sched.subscribe_sod - now_sod);
            set_cas_window_state(false, 0, sched.session_day_ist);
            sleep_or_closed(&tx, Duration::from_secs(wait_secs.min(300))).await;
            continue;
        }

        // Dhan refused the auction (806) and the owner has not confirmed the
        // plan since. On the refused day itself its own receipt stands.
        if let Some(refused_day) = plan_latch::standing(Path::new(plan_latch::CAS_PLAN_LATCH_PATH))
        {
            set_cas_window_state(false, 0, sched.session_day_ist);
            if refused_day != sched.session_day_ist {
                plan_latch::note_day_not_asked(&questdb, today, refused_day).await;
                completed_session_day_ist = sched.session_day_ist;
            }
            if !sleep_until_window_end_or_closed(&tx, today, sched.unsubscribe_sod).await {
                return;
            }
            continue;
        }

        let ist_date_str = today.format("%Y-%m-%d").to_string();

        // Mid-CAS boot guard: wait up to 30s for Socket 0's continuous
        // subscription to land FIRST so `socket0_continuous_len()` is populated
        // accurately before computing headroom and building the CAS cohort.
        let wait_deadline = tokio::time::Instant::now() + CAS_MID_BOOT_WAIT_MAX;
        while !socket0_subscribed_ready() && tokio::time::Instant::now() < wait_deadline {
            if tx.is_closed() || cas_stop_requested() {
                set_cas_window_state(false, 0, sched.session_day_ist);
                let empty_sel = CasCohortSelection {
                    instruments: Vec::new(),
                    universe_eligible: live_cas_universe().len(),
                    fno_included: 0,
                    truncated: 0,
                };
                let planned_shutdown = planned_shutdown_requested();
                if !planned_shutdown {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "socket0_closed_mid_boot",
                        session_day_ist = sched.session_day_ist,
                        "CAS-CAPTURE-01: feed/drain stopped unexpectedly mid-CAS boot before Socket 0 was ready"
                    );
                }
                let reason = if planned_shutdown {
                    "planned_shutdown_mid_boot"
                } else {
                    "channel_closed_mid_boot"
                };
                let _ = persist_daily_cas_audit_with_verdict(
                    &questdb,
                    (today, &ist_date_str),
                    &empty_sel,
                    0,
                    (false, 0),
                    CasSessionDelta::default(),
                    Some(("socket_closed", reason)),
                    OverlayCoverage::default(),
                )
                .await;
                return;
            }
            sleep_or_closed(&tx, CAS_MID_BOOT_POLL).await;
        }

        let (cur_date_after_wait, sod_now) = current_ist_date_and_sod();
        if !socket0_subscribed_ready()
            || cas_window_wait_expired(today, cur_date_after_wait, sod_now, sched.unsubscribe_sod)
        {
            let skip_reason = if !socket0_subscribed_ready() {
                "socket0_not_ready"
            } else {
                "window_expired_during_boot"
            };
            pending_skip_day = Some((
                today,
                sched.session_day_ist,
                ist_date_str.clone(),
                CasCohortSelection {
                    instruments: Vec::new(),
                    universe_eligible: live_cas_universe().len(),
                    fno_included: 0,
                    truncated: 0,
                },
                "socket_not_ready",
                skip_reason,
            ));
            set_cas_window_state(false, 0, sched.session_day_ist);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_mid_boot_skipped",
                session_day_ist = sched.session_day_ist,
                socket0_ready = socket0_subscribed_ready(),
                sod_now,
                unsubscribe_sod = sched.unsubscribe_sod,
                "CAS-CAPTURE-01: skipping CAS subscribe — Socket 0 not ready or window already closed"
            );
            sleep_or_closed(&tx, CAS_MID_BOOT_RETRY_PAUSE).await;
            continue;
        }

        // Dynamic runtime F&O-prioritized cohort build at `15:30:00 IST`:
        // reads today's (or up to 7d prior cached) F&O underlying artifact
        // off-worker so 100% of SEBI CAS 2.0 Phase-1 F&O stocks + Core NSE
        // indices always land first inside Socket 0's available headroom.
        let fno_spots = if cas_include_nse_equities() {
            let (fno_spots, fno_date_loaded) = tokio::task::spawn_blocking(move || {
                load_fno_spot_instruments_with_fallback(
                    today,
                    crate::depth20_static::read_fno_spot_instruments,
                )
            })
            .await
            .unwrap_or_else(|_| (Vec::new(), None));
            match fno_date_loaded.as_deref() {
                Some(loaded) if loaded == ist_date_str => {}
                Some(loaded) => {
                    warn!(
                        today = %ist_date_str,
                        fallback_date = loaded,
                        fno_count = fno_spots.len(),
                        "CAS scheduler: today's F&O underlying artifact missing; using prior cached F&O artifact for Tier-2 prioritization"
                    );
                }
                None => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_fno_cache_missing",
                        date = %ist_date_str,
                        "CAS-CAPTURE-01: no F&O underlying artifact readable in last 7 days; falling back to live universe order"
                    );
                }
            }
            fno_spots
        } else {
            Vec::new()
        };
        let socket_cap =
            usize::try_from(DhanEndpointType::MainFeed.max_instruments_per_connection())
                .unwrap_or(5_000);
        let continuous_now = usize::try_from(socket0_continuous_len()).unwrap_or(0);
        let slot_budget = effective_cas_slot_budget(continuous_now, socket_cap);
        let universe_snap = live_cas_universe();
        let mut selection = build_cas_cohort_prioritized(&universe_snap, &fno_spots, slot_budget);
        set_cas_cohort_stats(
            selection.universe_eligible as u64,
            selection.fno_included as u64,
            selection.truncated as u64,
        );
        if slot_budget < CAS_RESERVED_SLOTS {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_trimmed_to_socket_cap",
                session_day_ist = sched.session_day_ist,
                socket0_continuous = continuous_now,
                slot_budget,
                selected = selection.instruments.len(),
                fno_included = selection.fno_included,
                "CAS-CAPTURE-01: trimmed prioritized CAS cohort to Socket-0 remaining headroom"
            );
        } else if selection.truncated > 0 {
            info!(
                session_day_ist = sched.session_day_ist,
                selected = selection.instruments.len(),
                fno_included = selection.fno_included,
                universe_eligible = selection.universe_eligible,
                truncated = selection.truncated,
                "CAS cohort prioritized Core NSE Indices + all F&O underlyings inside reserved 400 slots"
            );
        }
        let mut cohort = std::mem::take(&mut selection.instruments);
        if cohort.is_empty() {
            let empty_reason = if slot_budget == 0 {
                "zero_headroom"
            } else {
                "empty_universe"
            };
            pending_skip_day = Some((
                today,
                sched.session_day_ist,
                ist_date_str.clone(),
                selection,
                "cohort_empty",
                empty_reason,
            ));
            set_cas_window_state(false, 0, sched.session_day_ist);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_cohort_empty",
                reason = empty_reason,
                session_day_ist = sched.session_day_ist,
                "CAS-CAPTURE-01: dynamic CAS cohort is empty at subscribe time; retrying"
            );
            sleep_or_closed(&tx, CAS_EMPTY_COHORT_RETRY_PAUSE).await;
            continue;
        }
        pending_skip_day = None;

        let start_snap = cas_live_snapshot();
        let (aborted, abort_code_pre) = cas_abort_state();
        if aborted != 0 {
            record_cas_breaker_804_day(aborted);
        }
        if aborted == sched.session_day_ist {
            set_cas_window_state(false, 0, sched.session_day_ist);
            let delta = CasSessionDelta::default();
            persist_daily_cas_audit(
                &questdb,
                (today, &ist_date_str),
                &selection,
                0,
                (true, abort_code_pre),
                delta,
                OverlayCoverage::default(),
            )
            .await;
            completed_session_day_ist = sched.session_day_ist;
            if !sleep_until_window_end_or_closed(&tx, today, sched.unsubscribe_sod).await {
                return;
            }
            continue;
        }

        let remaining_secs =
            bounded_window_remaining_secs(sched.subscribe_sod, sched.unsubscribe_sod, sod_now);
        let expires_at = tokio::time::Instant::now() + Duration::from_secs(remaining_secs);
        let mut applied_subscribed: usize = 0;
        let mut sent_subscribe = false;
        let mut pending_ack: Option<tokio::sync::oneshot::Receiver<CasOutcome>> = None;
        let mut coverage = OverlayCoverage::default();
        let mut halted_retry = HaltedRetry::default();
        let mut halted_retry_in_flight = false;
        let mut halted_retry_rearms: u8 = 0;

        // Send `CasSubscribe`, with one automatic adaptive re-trim retry if
        // Socket 0 returned `REASON_ABOVE_CAP` (after publishing authoritative
        // `guard.len()` into `SOCKET0_CONTINUOUS_LEN`).
        for attempt in 0..2_u8 {
            let requested_len = cohort.len();
            coverage.requested = requested_len;
            let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
            let cmd = LiveSubscriptionCommand::CasSubscribe {
                instruments: cohort,
                session_day_ist: sched.session_day_ist,
                expires_at,
                ack: Some(ack_tx),
            };
            cohort = Vec::new();

            match await_cas_op_or_shutdown(
                CAS_CMD_SEND_TIMEOUT,
                tx.send(cmd),
                wait_for_cas_shutdown(),
            )
            .await
            {
                CasWaitOutcome::Completed(Ok(())) => {
                    sent_subscribe = true;
                    match await_cas_op_or_shutdown(
                        CAS_CMD_ACK_TIMEOUT,
                        &mut ack_rx,
                        wait_for_cas_shutdown(),
                    )
                    .await
                    {
                        CasWaitOutcome::Completed(Ok(outcome)) => {
                            halted_retry.note(&outcome);
                            let (aborted_now, _) = cas_abort_state();
                            if aborted_now != 0 {
                                record_cas_breaker_804_day(aborted_now);
                            }
                            if attempt == 0
                                && matches!(
                                    outcome,
                                    CasOutcome::Refused {
                                        reason: CasOutcome::REASON_ABOVE_CAP
                                    }
                                )
                            {
                                let refreshed_cont =
                                    usize::try_from(socket0_continuous_len()).unwrap_or(0);
                                let refreshed_budget =
                                    effective_cas_slot_budget(refreshed_cont, socket_cap);
                                if refreshed_budget > 0 && refreshed_budget < requested_len {
                                    let mut retrimmed = build_cas_cohort_prioritized(
                                        &universe_snap,
                                        &fno_spots,
                                        refreshed_budget,
                                    );
                                    set_cas_cohort_stats(
                                        retrimmed.universe_eligible as u64,
                                        retrimmed.fno_included as u64,
                                        retrimmed.truncated as u64,
                                    );
                                    cohort = std::mem::take(&mut retrimmed.instruments);
                                    selection = retrimmed;
                                    if !cohort.is_empty() {
                                        warn!(
                                            session_day_ist = sched.session_day_ist,
                                            socket0_continuous = refreshed_cont,
                                            refreshed_budget,
                                            selected = cohort.len(),
                                            "CAS subscribe hit above_cap race; retrying once with trimmed prioritized cohort"
                                        );
                                        sent_subscribe = false;
                                        continue;
                                    }
                                }
                            }
                            if matches!(
                                outcome,
                                CasOutcome::Refused { .. }
                                    | CasOutcome::WireFailed {
                                        sent: 0,
                                        timed_out: false,
                                        ..
                                    }
                            ) {
                                sent_subscribe = false;
                            }
                            let (subscribed, full_ok) =
                                cas_subscribe_applied_from_outcome(&outcome);
                            if full_ok {
                                applied_subscribed = subscribed;
                                set_cas_window_state_with_base(
                                    true,
                                    subscribed as u64,
                                    sched.session_day_ist,
                                    Some(start_snap.total_packets()),
                                );
                                info!(
                                    session_day_ist = sched.session_day_ist,
                                    subscribed,
                                    fno_included = selection.fno_included,
                                    "CAS overlay subscribed on Socket 0 (RequestCode 23)"
                                );
                            } else if matches!(outcome, CasOutcome::DeferredToReconnect { .. }) {
                                // Overlay remains armed in `cas_overlay.active` for
                                // `replay_cas_overlay`; keep `sent_subscribe = true` so
                                // 15:41 always sends `CasUnsubscribe`, and promote
                                // `window_active` as soon as `cas_overlay_live_len() > 0`.
                                set_cas_window_state(false, 0, sched.session_day_ist);
                                warn!(
                                    session_day_ist = sched.session_day_ist,
                                    outcome = ?outcome,
                                    "Socket 0 disconnected transiently during CAS subscribe; overlay remains armed for reconnect replay"
                                );
                            } else {
                                if subscribed > 0 && aborted_now != sched.session_day_ist {
                                    applied_subscribed = subscribed;
                                    set_cas_window_state_with_base(
                                        true,
                                        subscribed as u64,
                                        sched.session_day_ist,
                                        Some(start_snap.total_packets()),
                                    );
                                } else {
                                    set_cas_window_state(false, 0, sched.session_day_ist);
                                }
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_subscribe_outcome",
                                    outcome = ?outcome,
                                    partial_subscribed = subscribed,
                                    "CAS-CAPTURE-01: Socket 0 did not cleanly apply full CAS overlay"
                                );
                            }
                        }
                        CasWaitOutcome::Completed(Err(_)) => {
                            set_cas_window_state(false, 0, sched.session_day_ist);
                            if planned_shutdown_requested() {
                                info!(
                                    session_day_ist = sched.session_day_ist,
                                    "CAS subscribe ack channel closed during shutdown"
                                );
                            } else {
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_subscribe_ack_timeout",
                                    "CAS-CAPTURE-01: Socket 0 dropped CAS subscribe ack channel"
                                );
                            }
                        }
                        CasWaitOutcome::TimedOut => {
                            // Keep watching `ack_rx` inside the wait loop: if Socket 0 was
                            // mid-reconnect and applies CasSubscribe seconds later, we promote
                            // `applied_subscribed` and `window_active` immediately instead of
                            // staying blind on `/dashboard` and skipping the daily audit!
                            pending_ack = Some(ack_rx);
                            set_cas_window_state(false, 0, sched.session_day_ist);
                            error!(
                                code = ErrorCode::CasCapture01Anomaly.code_str(),
                                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                stage = "cas_subscribe_ack_timeout",
                                "CAS-CAPTURE-01: timed out waiting 20s for Socket 0 CAS subscribe ack; continuing to monitor late ack"
                            );
                        }
                        CasWaitOutcome::Shutdown => {
                            set_cas_window_state(false, 0, sched.session_day_ist);
                            let live_len = usize::try_from(cas_overlay_live_len()).unwrap_or(0);
                            let sub_count = applied_subscribed.max(live_len);
                            let delta = compute_cas_session_delta(start_snap, cas_live_snapshot());
                            let (ab_day, ab_code) = cas_abort_state();
                            let ab_today = ab_day == sched.session_day_ist;
                            let ab_code_today =
                                mask_session_abort_code(ab_day, ab_code, sched.session_day_ist);
                            let planned_shutdown = planned_shutdown_requested();
                            if !planned_shutdown {
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "socket0_closed_mid_window",
                                    session_day_ist = sched.session_day_ist,
                                    abort_code = ab_code_today,
                                    "CAS-CAPTURE-01: feed/drain stopped unexpectedly while awaiting CAS subscribe ack"
                                );
                            }
                            let override_v = (!ab_today).then_some((
                                "socket_closed",
                                if planned_shutdown {
                                    "planned_shutdown_at_subscribe_ack"
                                } else {
                                    "channel_closed_at_subscribe_ack"
                                },
                            ));
                            let _ = persist_daily_cas_audit_with_verdict(
                                &questdb,
                                (today, &ist_date_str),
                                &selection,
                                sub_count,
                                (ab_today, ab_code_today),
                                delta,
                                override_v,
                                coverage,
                            )
                            .await;
                            return;
                        }
                    }
                }
                CasWaitOutcome::Completed(Err(_)) | CasWaitOutcome::Shutdown => {
                    set_cas_window_state(false, 0, sched.session_day_ist);
                    let delta = compute_cas_session_delta(start_snap, cas_live_snapshot());
                    let (ab_day, ab_code) = cas_abort_state();
                    let ab_today = ab_day == sched.session_day_ist;
                    let ab_code_today =
                        mask_session_abort_code(ab_day, ab_code, sched.session_day_ist);
                    let planned_shutdown = planned_shutdown_requested();
                    let override_v = (!ab_today).then_some((
                        "socket_closed",
                        if planned_shutdown {
                            "planned_shutdown_at_subscribe"
                        } else {
                            "channel_closed_at_subscribe"
                        },
                    ));
                    if !planned_shutdown {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "socket0_closed_mid_window",
                            session_day_ist = sched.session_day_ist,
                            abort_code = ab_code_today,
                            "CAS-CAPTURE-01: Socket 0 command channel closed while sending CAS subscribe"
                        );
                    }
                    let _ = persist_daily_cas_audit_with_verdict(
                        &questdb,
                        (today, &ist_date_str),
                        &selection,
                        0,
                        (ab_today, ab_code_today),
                        delta,
                        override_v,
                        coverage,
                    )
                    .await;
                    return;
                }
                CasWaitOutcome::TimedOut => {
                    set_cas_window_state(false, 0, sched.session_day_ist);
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_subscribe_send_timeout",
                        "CAS-CAPTURE-01: timed out sending CAS subscribe command to Socket 0"
                    );
                }
            }
            break;
        }

        // Wait until unsubscribe time (watching midnight rollover, 804/805/806 abort,
        // late subscribe ack after reconnect, late above_cap retry, reconnect replay
        // promotion, and channel close).
        let mut aborted_mid_window = false;
        let mut late_above_cap_retried = false;
        let late_sod = bounded_late_start_sod(
            sched.subscribe_sod,
            sched.unsubscribe_sod,
            current_ist_date_and_sod().1,
        );
        coverage.charge_late_start(sched.subscribe_sod, late_sod);
        let mut last_look = tokio::time::Instant::now();
        loop {
            if let Some(ref mut rx) = pending_ack {
                match rx.try_recv() {
                    Ok(outcome) => {
                        pending_ack = None;
                        let was_halted_retry = std::mem::take(&mut halted_retry_in_flight);
                        halted_retry.note(&outcome);
                        let (aborted_now, _) = cas_abort_state();
                        if aborted_now != 0 {
                            record_cas_breaker_804_day(aborted_now);
                        }
                        if !late_above_cap_retried
                            && matches!(
                                outcome,
                                CasOutcome::Refused {
                                    reason: CasOutcome::REASON_ABOVE_CAP
                                }
                            )
                        {
                            late_above_cap_retried = true;
                            let refreshed_cont =
                                usize::try_from(socket0_continuous_len()).unwrap_or(0);
                            let refreshed_budget =
                                effective_cas_slot_budget(refreshed_cont, socket_cap);
                            if refreshed_budget > 0 {
                                let mut retrimmed = build_cas_cohort_prioritized(
                                    &universe_snap,
                                    &fno_spots,
                                    refreshed_budget,
                                );
                                set_cas_cohort_stats(
                                    retrimmed.universe_eligible as u64,
                                    retrimmed.fno_included as u64,
                                    retrimmed.truncated as u64,
                                );
                                let retry_cohort = std::mem::take(&mut retrimmed.instruments);
                                selection = retrimmed;
                                if !retry_cohort.is_empty() {
                                    coverage.requested = retry_cohort.len();
                                    let (retry_tx, retry_rx) = tokio::sync::oneshot::channel();
                                    let retry_cmd = LiveSubscriptionCommand::CasSubscribe {
                                        instruments: retry_cohort,
                                        session_day_ist: sched.session_day_ist,
                                        expires_at,
                                        ack: Some(retry_tx),
                                    };
                                    match await_cas_op_or_shutdown(
                                        CAS_CMD_SEND_TIMEOUT,
                                        tx.send(retry_cmd),
                                        wait_for_cas_shutdown(),
                                    )
                                    .await
                                    {
                                        CasWaitOutcome::Completed(Ok(())) => {
                                            sent_subscribe = true;
                                            halted_retry_in_flight = was_halted_retry;
                                            pending_ack = Some(retry_rx);
                                            warn!(
                                                session_day_ist = sched.session_day_ist,
                                                socket0_continuous = refreshed_cont,
                                                refreshed_budget,
                                                "CAS late above_cap ack arrived after reconnect; sent single trimmed retry"
                                            );
                                            continue;
                                        }
                                        CasWaitOutcome::Completed(Err(_))
                                        | CasWaitOutcome::TimedOut
                                        | CasWaitOutcome::Shutdown => {}
                                    }
                                }
                            }
                        }
                        let (subscribed, _) = cas_subscribe_applied_from_outcome(&outcome);
                        if subscribed > 0 && aborted_now != sched.session_day_ist {
                            halted_retry_rearms = 0;
                            applied_subscribed = subscribed;
                            set_cas_window_state_with_base(
                                true,
                                subscribed as u64,
                                sched.session_day_ist,
                                Some(start_snap.total_packets()),
                            );
                            info!(
                                session_day_ist = sched.session_day_ist,
                                subscribed,
                                "Socket 0 late CAS subscribe ack arrived after reconnect; promoted window active"
                            );
                        } else if matches!(outcome, CasOutcome::DeferredToReconnect { .. }) {
                            // Keep `sent_subscribe = true`; reconnect replay below will promote.
                            set_cas_window_state(false, 0, sched.session_day_ist);
                        } else {
                            // Explicit rollback if an earlier poll had promoted prematurely
                            // before a late Refused / WireFailed(0) ack arrived.
                            applied_subscribed = halted_retry.applied_before;
                            if matches!(
                                outcome,
                                CasOutcome::Refused { .. }
                                    | CasOutcome::WireFailed {
                                        sent: 0,
                                        timed_out: false,
                                        ..
                                    }
                            ) {
                                sent_subscribe = false;
                            }
                            if was_halted_retry
                                && matches!(
                                    outcome,
                                    CasOutcome::WireFailed {
                                        sent: 0,
                                        timed_out: false,
                                        ..
                                    }
                                )
                                && !rearm_halted_retry(&mut halted_retry, &mut halted_retry_rearms)
                            {
                                tracing::debug!(
                                    session_day_ist = sched.session_day_ist,
                                    rearms = halted_retry_rearms,
                                    "CAS halted-retry re-arm budget exhausted after zero-sent wire failure"
                                );
                            }
                            set_cas_window_state(false, 0, sched.session_day_ist);
                        }
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        pending_ack = None;
                        if std::mem::take(&mut halted_retry_in_flight)
                            && !rearm_halted_retry(&mut halted_retry, &mut halted_retry_rearms)
                        {
                            tracing::debug!(
                                session_day_ist = sched.session_day_ist,
                                rearms = halted_retry_rearms,
                                "CAS halted-retry re-arm budget exhausted after dropped ack channel"
                            );
                        }
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }

            if halted_retry.due(
                take_cas_replay_halted(sched.session_day_ist),
                pending_ack.is_some(),
                main_feed_overflow_widen_permitted(),
            ) {
                let continuous = usize::try_from(socket0_continuous_len()).unwrap_or(0);
                let budget = effective_cas_slot_budget(continuous, socket_cap);
                let mut again = build_cas_cohort_prioritized(&universe_snap, &fno_spots, budget);
                let instruments = std::mem::take(&mut again.instruments);
                let requested = instruments.len();
                if requested > 0
                    && let Some(rx) = halted_retry
                        .send(
                            &tx,
                            |ack| LiveSubscriptionCommand::CasSubscribe {
                                instruments,
                                session_day_ist: sched.session_day_ist,
                                expires_at,
                                ack: Some(ack),
                            },
                            wait_for_cas_shutdown(),
                        )
                        .await
                {
                    set_cas_cohort_stats(
                        again.universe_eligible as u64,
                        again.fno_included as u64,
                        again.truncated as u64,
                    );
                    selection = again;
                    halted_retry.applied_before = applied_subscribed;
                    coverage.requested = requested;
                    sent_subscribe = true;
                    halted_retry_in_flight = true;
                    pending_ack = Some(rx);
                    warn!(
                        session_day_ist = sched.session_day_ist,
                        requested,
                        "the main feed has recovered from an 805; asking for the closing \
                         auction again"
                    );
                }
            }

            let (cur_date, cur_sod) = current_ist_date_and_sod();
            let (aborted_now, abort_code_now) = cas_abort_state();
            if aborted_now != 0 {
                record_cas_breaker_804_day(aborted_now);
            }
            if aborted_now == sched.session_day_ist {
                aborted_mid_window = true;
                set_cas_window_state(false, 0, sched.session_day_ist);
                break;
            }
            // Unconditionally reconcile `cas_overlay_live_len()` so reconnect replay
            // after `DeferredToReconnect`, partial send, or late ack promotes
            // `applied_subscribed` and `window_active` without staying blind.
            let live_len = usize::try_from(cas_overlay_live_len()).unwrap_or(0);
            if live_len > applied_subscribed {
                sent_subscribe = true;
                applied_subscribed = live_len;
                set_cas_window_state_with_base(
                    true,
                    live_len as u64,
                    sched.session_day_ist,
                    Some(start_snap.total_packets()),
                );
            }
            let look = tokio::time::Instant::now();
            coverage.observe(live_len, bounded_observe_elapsed(last_look, look));
            last_look = look;
            if tx.is_closed() || cas_stop_requested() {
                set_cas_window_state(false, 0, sched.session_day_ist);
                let abort_code_today =
                    mask_session_abort_code(aborted_now, abort_code_now, sched.session_day_ist);
                let planned_shutdown = planned_shutdown_requested();
                if planned_shutdown {
                    info!(
                        session_day_ist = sched.session_day_ist,
                        applied_subscribed,
                        "CAS scheduler stopping during planned shutdown while CAS window open"
                    );
                } else {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "socket0_closed_mid_window",
                        session_day_ist = sched.session_day_ist,
                        applied_subscribed,
                        abort_code = abort_code_today,
                        "CAS-CAPTURE-01: Socket 0 command channel closed mid-CAS window"
                    );
                }
                let delta = compute_cas_session_delta(start_snap, cas_live_snapshot());
                let override_verdict = (aborted_now != sched.session_day_ist).then_some((
                    "socket_closed",
                    if planned_shutdown {
                        "planned_shutdown_mid_window"
                    } else {
                        "channel_closed_mid_window"
                    },
                ));
                let _ = persist_daily_cas_audit_with_verdict(
                    &questdb,
                    (today, &ist_date_str),
                    &selection,
                    applied_subscribed,
                    (aborted_now == sched.session_day_ist, abort_code_today),
                    delta,
                    override_verdict,
                    coverage,
                )
                .await;
                return;
            }
            if cas_window_wait_expired(today, cur_date, cur_sod, sched.unsubscribe_sod) {
                break;
            }
            let step =
                bounded_sleep_step_secs(sched.unsubscribe_sod, cur_sod, CAS_SLEEP_STEP_MAX_SECS);
            sleep_or_closed(&tx, Duration::from_secs(step)).await;
        }

        // Always send idempotent CasUnsubscribe whenever CasSubscribe reached Socket 0
        // OR any CAS overlay is live on the wire (covers DeferredToReconnect, partial
        // WireFailed, and late-ack so the overlay never leaks past 15:41).
        let mut channel_closed_at_unsub = false;
        if !aborted_mid_window && (sent_subscribe || cas_overlay_live_len() > 0) {
            let (unsub_tx, unsub_rx) = tokio::sync::oneshot::channel();
            let unsub_cmd = LiveSubscriptionCommand::CasUnsubscribe {
                session_day_ist: sched.session_day_ist,
                ack: Some(unsub_tx),
            };
            match await_cas_op_or_shutdown(
                CAS_CMD_SEND_TIMEOUT,
                tx.send(unsub_cmd),
                wait_for_cas_shutdown(),
            )
            .await
            {
                CasWaitOutcome::Completed(Ok(())) => match await_cas_op_or_shutdown(
                    CAS_CMD_ACK_TIMEOUT,
                    unsub_rx,
                    wait_for_cas_shutdown(),
                )
                .await
                {
                    CasWaitOutcome::Completed(Ok(CasOutcome::Unsubscribed {
                        removed,
                        idx_restored,
                    })) => {
                        info!(
                            session_day_ist = sched.session_day_ist,
                            removed,
                            idx_restored,
                            "CAS overlay unsubscribed on Socket 0 (RequestCode 24 + IDX_I 18->17 restore)"
                        );
                    }
                    CasWaitOutcome::Completed(Ok(other)) => {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_unsubscribe_outcome",
                            session_day_ist = sched.session_day_ist,
                            outcome = ?other,
                            "CAS-CAPTURE-01: Socket 0 CAS unsubscribe did not complete cleanly"
                        );
                    }
                    CasWaitOutcome::Completed(Err(_)) | CasWaitOutcome::TimedOut => {
                        if planned_shutdown_requested() {
                            info!(
                                session_day_ist = sched.session_day_ist,
                                "CAS unsubscribe ack channel closed during shutdown"
                            );
                        } else {
                            error!(
                                code = ErrorCode::CasCapture01Anomaly.code_str(),
                                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                stage = "cas_unsubscribe_ack_timeout",
                                session_day_ist = sched.session_day_ist,
                                "CAS-CAPTURE-01: timed out waiting for Socket 0 CAS unsubscribe ack"
                            );
                        }
                    }
                    CasWaitOutcome::Shutdown => {
                        if planned_shutdown_requested() {
                            info!(
                                session_day_ist = sched.session_day_ist,
                                "CAS scheduler stopping during planned shutdown while awaiting unsubscribe ack; persisting daily SEBI audit"
                            );
                        } else {
                            error!(
                                code = ErrorCode::CasCapture01Anomaly.code_str(),
                                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                stage = "cas_unsubscribe_ack_timeout",
                                session_day_ist = sched.session_day_ist,
                                "CAS-CAPTURE-01: feed/drain stopped unexpectedly while awaiting Socket 0 CAS unsubscribe ack; persisting daily SEBI audit"
                            );
                        }
                    }
                },
                CasWaitOutcome::Completed(Err(_)) | CasWaitOutcome::Shutdown => {
                    channel_closed_at_unsub = true;
                    if !planned_shutdown_requested() {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_unsubscribe_send_timeout",
                            session_day_ist = sched.session_day_ist,
                            "CAS-CAPTURE-01: Socket 0 command channel closed before CAS unsubscribe; still persisting daily SEBI audit"
                        );
                    }
                }
                CasWaitOutcome::TimedOut => {
                    error!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_unsubscribe_send_timeout",
                        session_day_ist = sched.session_day_ist,
                        "CAS-CAPTURE-01: timed out sending CAS unsubscribe command to Socket 0"
                    );
                }
            }
        }

        set_cas_window_state(false, 0, sched.session_day_ist);
        let (aborted_pre_settle, abort_code_pre_settle) = cas_abort_state();
        if aborted_pre_settle != 0 {
            record_cas_breaker_804_day(aborted_pre_settle);
        }

        // Unconditional end-of-window O(1) structured daily conservation,
        // silent-entitlement audit, QuestDB `count()` cross-check, AND durable
        // `cas_session_audit` SEBI 5-year table persistence.
        sleep_or_closed(&tx, CAS_AUDIT_SETTLE).await;
        // A save still on its way is not a lost row.
        wait_until_accounted(
            || {
                tx.is_closed()
                    || cas_shutdown_requested()
                    || !compute_cas_session_delta(start_snap, cas_live_snapshot())
                        .has_conservation_mismatch()
            },
            || sleep_or_closed(&tx, ACCOUNT_POLL),
            ACCOUNT_POLLS_MAX,
        )
        .await;
        // Wave-25: re-read `cas_abort_state()` AFTER settle so any late 15:41
        // unsubscribe disconnect (`804`/`805`/`806`) is captured, and mask
        // prior-day codes so Day-1 aborts never leak into Day-2 audit rows.
        let (aborted_post_settle, abort_code_post_settle) = cas_abort_state();
        if aborted_post_settle != 0 {
            record_cas_breaker_804_day(aborted_post_settle);
        }
        let abort_code_today = {
            let post = mask_session_abort_code(
                aborted_post_settle,
                abort_code_post_settle,
                sched.session_day_ist,
            );
            if post != 0 {
                post
            } else {
                mask_session_abort_code(
                    aborted_pre_settle,
                    abort_code_pre_settle,
                    sched.session_day_ist,
                )
            }
        };
        let end_snap = cas_live_snapshot();
        let delta = compute_cas_session_delta(start_snap, end_snap);
        let aborted_today = aborted_mid_window
            || aborted_pre_settle == sched.session_day_ist
            || aborted_post_settle == sched.session_day_ist;
        let db_cas_rows = persist_daily_cas_audit(
            &questdb,
            (today, &ist_date_str),
            &selection,
            applied_subscribed,
            (aborted_today, abort_code_today),
            delta,
            coverage,
        )
        .await;
        info!(
            stage = "cas_session_summary",
            session_day_ist = sched.session_day_ist,
            subscribed = applied_subscribed,
            fno_included = selection.fno_included,
            aborted_today,
            abort_code = abort_code_today,
            stock_packets = delta.stock_packets,
            index_id_packets = delta.index_id_packets,
            index_name_packets = delta.index_name_packets,
            ato_packets = delta.ato_market_order_packets,
            rows_staged = delta.rows_staged,
            rows_encoded = delta.rows_encoded,
            rows_spilled = delta.rows_spilled,
            rows_wal_deferred = delta.rows_wal_deferred,
            rows_dropped = delta.rows_dropped,
            rows_encode_failed = delta.rows_encode_failed,
            dlq_rescued = delta.dlq_rescued,
            dlq_replayed = delta.dlq_replayed,
            db_cas_rows,
            "CAS end-of-window daily conservation summary"
        );
        let (zero_packets_alert, mismatch_alert) =
            evaluate_cas_session_audit(applied_subscribed, aborted_today, delta);
        if zero_packets_alert {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "zero_packets_session",
                session_day_ist = sched.session_day_ist,
                subscribed = applied_subscribed,
                "CAS-CAPTURE-01: zero CAS packets arrived across entire 15:30-15:40 session \
                 despite active RequestCode 23 overlay (check DhanHQ Data API entitlement)"
            );
        }
        if mismatch_alert {
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "conservation_mismatch",
                session_day_ist = sched.session_day_ist,
                rows_staged = delta.rows_staged,
                rows_encoded = delta.rows_encoded,
                rows_spilled = delta.rows_spilled,
                rows_wal_deferred = delta.rows_wal_deferred,
                dlq_rescued = delta.dlq_rescued,
                db_cas_rows,
                "CAS-CAPTURE-01: end-of-window CAS conservation mismatch \
                 (staged rows exceed QuestDB + spill + DLQ + WAL-deferred accounted rows)"
            );
        }

        // Latch completed day so a backward NTP step cannot re-enter today.
        completed_session_day_ist = sched.session_day_ist;
        if channel_closed_at_unsub || cas_stop_requested() {
            return;
        }
        if aborted_mid_window
            && !sleep_until_window_end_or_closed(&tx, today, sched.unsubscribe_sod).await
        {
            return;
        }
    }
}

/// Executes the CAS daily audit probe + write sequence with mid-flight
/// shutdown-notify racing (Wave-33 C2):
/// - If `shutting_down` is `true` OR `shutdown_signal` resolves during
///   `probe_db_rows()`: immediately abandons the 10s QuestDB count query
///   (`db_cas_rows = -1`), runs `write_row(row)` bounded by
///   `shutdown_write_timeout` (2s), and on timeout/failure invokes `spill_row(row)`.
/// - If `shutdown_signal` resolves while `write_row(row)` is already in flight:
///   bounds the SAME in-flight write future to `shutdown_write_timeout` (2s)
///   and immediately invokes `spill_row(row)` on timeout/failure so the SEBI
///   5-year `cas_session_audit` receipt hits durable `AuditSpill` before
///   `shutdown_cas_scheduler`'s 5s abort fires.
pub async fn persist_cas_audit_with_shutdown_notify<FSig, FP, FutP, FW, FutW, FS, FutS>(
    shutting_down: bool,
    shutdown_write_timeout: Duration,
    shutdown_signal: FSig,
    probe_db_rows: FP,
    build_row: impl FnOnce(i64) -> CasSessionAuditRow,
    write_row: FW,
    spill_row: FS,
) -> (i64, CasSessionAuditWriteOutcome)
where
    FSig: std::future::Future<Output = ()>,
    FP: FnOnce() -> FutP,
    FutP: std::future::Future<Output = Option<i64>>,
    FW: FnOnce(CasSessionAuditRow) -> FutW,
    FutW: std::future::Future<Output = CasSessionAuditWriteOutcome>,
    FS: FnOnce(CasSessionAuditRow) -> FutS,
    FutS: std::future::Future<Output = CasSessionAuditWriteOutcome>,
{
    let mut shutdown_sig = std::pin::pin!(shutdown_signal);
    let mut triggered = shutting_down;
    let db_cas_rows = if triggered {
        -1
    } else {
        tokio::select! {
            biased;
            () = &mut shutdown_sig => {
                triggered = true;
                -1
            }
            res = probe_db_rows() => res.unwrap_or(-1),
        }
    };
    let row = build_row(db_cas_rows);
    let outcome = if triggered {
        match tokio::time::timeout(shutdown_write_timeout, write_row(row)).await {
            Ok(CasSessionAuditWriteOutcome::Persisted) => CasSessionAuditWriteOutcome::Persisted,
            Ok(CasSessionAuditWriteOutcome::Spilled) => CasSessionAuditWriteOutcome::Spilled,
            Ok(CasSessionAuditWriteOutcome::Failed) | Err(_) => spill_row(row).await,
        }
    } else {
        let mut write_fut = std::pin::pin!(write_row(row));
        tokio::select! {
            biased;
            () = &mut shutdown_sig => {
                match tokio::time::timeout(shutdown_write_timeout, &mut write_fut).await {
                    Ok(CasSessionAuditWriteOutcome::Persisted) => {
                        CasSessionAuditWriteOutcome::Persisted
                    }
                    Ok(CasSessionAuditWriteOutcome::Spilled) => {
                        CasSessionAuditWriteOutcome::Spilled
                    }
                    Ok(CasSessionAuditWriteOutcome::Failed) | Err(_) => spill_row(row).await,
                }
            }
            res = &mut write_fut => res,
        }
    };
    (db_cas_rows, outcome)
}

/// Executes the CAS daily audit probe + write sequence with shutdown-aware
/// bounding (Wave-32 F-2):
/// - When `shutting_down` is `false`: runs `probe_db_rows()` and `write_row(row)`
///   normally without extra shutdown timeout.
/// - When `shutting_down` is `true`: skips the 10s `probe_db_rows()`
///   (`db_cas_rows = -1`) and wraps `write_row(row)` in `shutdown_write_timeout`;
///   on timeout or failure, immediately invokes `spill_row(row)` so the SEBI
///   `cas_session_audit` receipt hits `AuditSpill` before `shutdown_cas_scheduler`'s
///   5s timeout can abort the task.
pub async fn persist_cas_audit_with_shutdown_policy<FP, FutP, FW, FutW, FS, FutS>(
    shutting_down: bool,
    shutdown_write_timeout: Duration,
    probe_db_rows: FP,
    build_row: impl FnOnce(i64) -> CasSessionAuditRow,
    write_row: FW,
    spill_row: FS,
) -> (i64, CasSessionAuditWriteOutcome)
where
    FP: FnOnce() -> FutP,
    FutP: std::future::Future<Output = Option<i64>>,
    FW: FnOnce(CasSessionAuditRow) -> FutW,
    FutW: std::future::Future<Output = CasSessionAuditWriteOutcome>,
    FS: FnOnce(CasSessionAuditRow) -> FutS,
    FutS: std::future::Future<Output = CasSessionAuditWriteOutcome>,
{
    persist_cas_audit_with_shutdown_notify(
        shutting_down,
        shutdown_write_timeout,
        std::future::pending(),
        probe_db_rows,
        build_row,
        write_row,
        spill_row,
    )
    .await
}

async fn spill_cas_session_audit_row_now(
    questdb: &QuestDbConfig,
    row: &CasSessionAuditRow,
) -> CasSessionAuditWriteOutcome {
    let payload =
        match tickvault_storage::cas_session_audit_persistence::encode_cas_session_audit_ilp(row) {
            Ok(p) => p,
            Err(err) => {
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_audit_encode_failed",
                    ?err,
                    "CAS-CAPTURE-01: failed encoding cas_session_audit ILP row during shutdown spill"
                );
                return CasSessionAuditWriteOutcome::Failed;
            }
        };
    let spool = tickvault_storage::audit_spill::AuditSpill::for_table(
        tickvault_storage::audit_spill::AuditSpillTable::CasSessionAudit,
    );
    let spilled = tickvault_storage::off_worker::off_worker(|| {
        tickvault_storage::audit_spill::spill_failed_batch(Some(&spool), &payload, 1)
    });
    let _ = tickvault_storage::audit_spill::spawn_audit_spill_drain_once(
        tickvault_storage::audit_spill::AuditSpillTable::CasSessionAudit,
        questdb,
    );
    if spilled {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_audit_shutdown_spilled",
            verdict = row.verdict,
            reason = row.reason,
            "CAS-CAPTURE-01: shutdown CAS audit write timed out or failed; spooled receipt to data/spill/audit/cas_session_audit/"
        );
        CasSessionAuditWriteOutcome::Spilled
    } else {
        CasSessionAuditWriteOutcome::Failed
    }
}

async fn persist_daily_cas_audit(
    questdb: &QuestDbConfig,
    session_day: (NaiveDate, &str),
    selection: &CasCohortSelection,
    applied_subscribed: usize,
    abort_info: (bool, u16),
    delta: CasSessionDelta,
    coverage: OverlayCoverage,
) -> i64 {
    persist_daily_cas_audit_with_verdict(
        questdb,
        session_day,
        selection,
        applied_subscribed,
        abort_info,
        delta,
        None,
        coverage,
    )
    .await
}

async fn persist_daily_cas_audit_with_verdict(
    questdb: &QuestDbConfig,
    (session_date, ist_date_str): (NaiveDate, &str),
    selection: &CasCohortSelection,
    applied_subscribed: usize,
    (aborted_today, abort_code): (bool, u16),
    delta: CasSessionDelta,
    override_verdict: Option<(&'static str, &'static str)>,
    coverage: OverlayCoverage,
) -> i64 {
    let shutting_down = cas_stop_requested();
    // Wait for the rows only when they are what is left to check (`partial`
    // here is a refused packet; the rows that were taken still count).
    let judged = classify_cas_session_verdict(applied_subscribed, aborted_today, abort_code, delta);
    let expected_rows = if override_verdict.is_none() && matches!(judged.0, "ok" | "partial") {
        delta.rows_staged
    } else {
        0
    };
    let mut chosen_verdict = "";
    let mut chosen_reason = "";
    let (db_cas_rows, outcome) = persist_cas_audit_with_shutdown_notify(
        shutting_down,
        CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT,
        wait_for_cas_shutdown(),
        || {
            count_until_landed(expected_rows, DB_RECOUNT_PAUSE, DB_RECOUNT_MAX, move || {
                query_db_cas_rows_for_day(questdb, ist_date_str)
            })
        },
        |db_cas_rows| {
            let now_ist_nanos =
                CasSessionAuditRow::ist_nanos_from_utc_secs(chrono::Utc::now().timestamp());
            let day_ist_nanos = ist_midnight_nanos(session_date);
            let (verdict, reason) = override_verdict.unwrap_or_else(|| {
                let judged = classify_cas_session_verdict_with_db(
                    applied_subscribed,
                    aborted_today,
                    abort_code,
                    delta,
                    db_cas_rows,
                );
                coverage.refine(judged, applied_subscribed)
            });
            chosen_verdict = verdict;
            chosen_reason = reason;
            tickvault_storage::cas_persistence::record_cas_last_audit_verdict(
                yyyymmdd(session_date),
                verdict,
            );
            CasSessionAuditRow {
                checked_at_ist_nanos: now_ist_nanos,
                day_ist_nanos,
                feed: Feed::Dhan,
                verdict,
                reason,
                cohort_universe_len: i64::try_from(selection.universe_eligible).unwrap_or(i64::MAX),
                cohort_fno_count: i64::try_from(selection.fno_included).unwrap_or(i64::MAX),
                cohort_truncated_count: i64::try_from(selection.truncated).unwrap_or(i64::MAX),
                subscribed: i64::try_from(applied_subscribed).unwrap_or(i64::MAX),
                aborted_today,
                abort_code: i64::from(abort_code),
                stock_packets: i64::try_from(delta.stock_packets).unwrap_or(i64::MAX),
                index_id_packets: i64::try_from(delta.index_id_packets).unwrap_or(i64::MAX),
                index_name_packets: i64::try_from(delta.index_name_packets).unwrap_or(i64::MAX),
                ato_packets: i64::try_from(delta.ato_market_order_packets).unwrap_or(i64::MAX),
                rows_staged: i64::try_from(delta.rows_staged).unwrap_or(i64::MAX),
                rows_encoded: i64::try_from(delta.rows_encoded).unwrap_or(i64::MAX),
                rows_spilled: i64::try_from(delta.rows_spilled).unwrap_or(i64::MAX),
                rows_wal_deferred: i64::try_from(delta.rows_wal_deferred).unwrap_or(i64::MAX),
                rows_dropped: i64::try_from(delta.rows_dropped).unwrap_or(i64::MAX),
                rows_encode_failed: i64::try_from(delta.rows_encode_failed).unwrap_or(i64::MAX),
                dlq_rescued: i64::try_from(delta.dlq_rescued).unwrap_or(i64::MAX),
                dlq_replayed: i64::try_from(delta.dlq_replayed).unwrap_or(i64::MAX),
                db_cas_rows,
            }
        },
        |row| async move { write_or_queue_cas_session_audit_row(questdb, &row).await },
        |row| async move { spill_cas_session_audit_row_now(questdb, &row).await },
    )
    .await;
    if matches!(outcome, CasSessionAuditWriteOutcome::Failed) {
        error!(
            code = ErrorCode::CasCapture01Anomaly.code_str(),
            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
            stage = "cas_audit_spill_failed",
            session_date = ist_date_str,
            verdict = chosen_verdict,
            reason = chosen_reason,
            "CAS-CAPTURE-01: failed both QuestDB /write and audit_spill for daily cas_session_audit receipt"
        );
    }
    db_cas_rows
}

// ---------------------------------------------------------------------------
// O(1) frame-drain & WAL-refold CAS ingest helpers (zero allocation)
// ---------------------------------------------------------------------------

/// Routes one decoded Code 9 stock CAS packet into `cas_snapshots`.
///
/// O(1), zero heap allocation inside the staged batch's pre-size. When
/// `ingest.replaying_wal` is `true`, uses `from_wire_replay` so WAL refold
/// never double-counts live CAS packet counters or clobbers
/// `CAS_LAST_PACKET_UTC_SECS`.
#[inline]
pub(crate) fn ingest_stock(
    ingest: &mut LiveIngest,
    cas: &CasStockPacket,
    frame_seq: u64,
    packet_index: u32,
    received_at_nanos: i64,
) -> bool {
    let Some(capture_seq) =
        tickvault_storage::ws_frame_spill::packet_capture_seq(frame_seq, u64::from(packet_index))
            .and_then(capture_seq_from_frame_seq)
    else {
        ingest.seq_refused = ingest.seq_refused.saturating_add(1);
        counters().ingest_seq_refused.increment(1);
        return false;
    };
    let row = if ingest.replaying_wal {
        CasStockRow::from_wire_replay(
            cas.security_id,
            cas.exchange_segment_code,
            received_at_nanos,
            capture_seq,
            cas.iep,
            cas.buy_qty_at_iep,
            cas.sell_qty_at_iep,
            cas.imbalance_qty,
            cas.reference_price,
            cas.has_market_orders,
            cas.depth,
        )
    } else {
        CasStockRow::from_wire(
            cas.security_id,
            cas.exchange_segment_code,
            received_at_nanos,
            capture_seq,
            cas.iep,
            cas.buy_qty_at_iep,
            cas.sell_qty_at_iep,
            cas.imbalance_qty,
            cas.reference_price,
            cas.has_market_orders,
            cas.depth,
        )
    };
    let Some(row) = row else {
        return false;
    };
    if ingest.writer.append_cas_stock(&row).is_err() {
        return false;
    }
    ingest.pending_rows = ingest.pending_rows.saturating_add(1);
    true
}

/// Routes one decoded Code 10 or Code 11 indicative index packet into `cas_snapshots`.
///
/// O(1), zero heap allocation inside the staged batch's pre-size. Respects
/// `ingest.replaying_wal` to prevent WAL refold from polluting live counters.
#[inline]
pub(crate) fn ingest_index(
    ingest: &mut LiveIngest,
    idx: &CasIndexPacket,
    frame_seq: u64,
    packet_index: u32,
    received_at_nanos: i64,
) -> bool {
    let Some(capture_seq) =
        tickvault_storage::ws_frame_spill::packet_capture_seq(frame_seq, u64::from(packet_index))
            .and_then(capture_seq_from_frame_seq)
    else {
        ingest.seq_refused = ingest.seq_refused.saturating_add(1);
        counters().ingest_seq_refused.increment(1);
        return false;
    };
    let row = match *idx {
        CasIndexPacket::ById {
            security_id,
            exchange_segment_code,
            indicative_value,
            ..
        } => {
            if ingest.replaying_wal {
                CasIndexRow::from_by_id_replay(
                    security_id,
                    exchange_segment_code,
                    received_at_nanos,
                    capture_seq,
                    indicative_value,
                )
            } else {
                CasIndexRow::from_by_id(
                    security_id,
                    exchange_segment_code,
                    received_at_nanos,
                    capture_seq,
                    indicative_value,
                )
            }
        }
        CasIndexPacket::ByName {
            exchange_segment_code,
            index_name,
            index_name_len,
            indicative_close,
            ..
        } => {
            if ingest.replaying_wal {
                CasIndexRow::from_by_name_replay(
                    exchange_segment_code,
                    received_at_nanos,
                    capture_seq,
                    index_name,
                    index_name_len,
                    indicative_close,
                )
            } else {
                CasIndexRow::from_by_name(
                    exchange_segment_code,
                    received_at_nanos,
                    capture_seq,
                    index_name,
                    index_name_len,
                    indicative_close,
                )
            }
        }
    };
    let Some(row) = row else {
        return false;
    };
    if ingest.writer.append_cas_index(&row).is_err() {
        return false;
    }
    ingest.pending_rows = ingest.pending_rows.saturating_add(1);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::constants::CAS_INDEX_NAME_LEN;
    use tickvault_common::tick_types::MarketDepthLevel;

    static CAS_APP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    thread_local! {
        pub(super) static TEST_CAS_INCLUDE_NSE_EQUITIES_OVERRIDE: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
    }

    fn inst(seg: ExchangeSegment, id: u64) -> SubscribeInstrument {
        SubscribeInstrument {
            segment: seg,
            security_id: id,
        }
    }

    #[test]
    fn test_set_cas_feed_enabled_and_cas_feed_enabled_and_yyyymmdd() {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = cas_feed_enabled();
        set_cas_feed_enabled(true);
        assert!(cas_feed_enabled());
        set_cas_feed_enabled(false);
        assert!(!cas_feed_enabled());
        set_cas_feed_enabled(prev);

        let d = NaiveDate::from_ymd_opt(2026, 12, 8).expect("valid date");
        assert_eq!(yyyymmdd(d), 20_261_208);
    }

    #[test]
    fn test_set_cas_include_nse_equities_and_cas_include_nse_equities_and_giftnifty_exclusion() {
        struct ResetOverride;
        impl Drop for ResetOverride {
            fn drop(&mut self) {
                TEST_CAS_INCLUDE_NSE_EQUITIES_OVERRIDE.with(|c| c.set(None));
            }
        }
        let _reset = ResetOverride;
        // Exercise the global setter safely with its default (`true`) so
        // parallel CAS tests never observe `false`.
        set_cas_include_nse_equities(true);
        assert!(cas_include_nse_equities());
        TEST_CAS_INCLUDE_NSE_EQUITIES_OVERRIDE.with(|c| c.set(Some(false)));
        assert!(!cas_include_nse_equities());
        let main = vec![
            inst(ExchangeSegment::IdxI, 13),
            inst(
                ExchangeSegment::IdxI,
                tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID,
            ),
            inst(ExchangeSegment::NseEquity, 2885),
        ];
        let fno = vec![inst(ExchangeSegment::NseEquity, 2885)];
        let sel = build_cas_cohort_prioritized(&main, &fno, 100);
        assert_eq!(sel.instruments, vec![inst(ExchangeSegment::IdxI, 13)]);
        assert_eq!(sel.fno_included, 0);
        TEST_CAS_INCLUDE_NSE_EQUITIES_OVERRIDE.with(|c| c.set(None));
        assert!(cas_include_nse_equities());
    }

    #[test]
    fn test_publish_live_cas_universe_and_live_cas_universe_and_cas_subscribe_applied_from_outcome()
    {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = live_cas_universe();
        let fresh = vec![
            inst(ExchangeSegment::NseFno, 99_999),
            inst(ExchangeSegment::NseEquity, 1333),
            inst(ExchangeSegment::IdxI, 13),
        ];
        publish_live_cas_universe(&fresh);
        let snap = live_cas_universe();
        assert_eq!(snap.len(), 2);
        assert_eq!(cas_live_snapshot().cohort_universe_len, 2);
        // Empty refresh must NOT wipe out an existing dynamic cohort.
        publish_live_cas_universe(&[]);
        assert_eq!(live_cas_universe().len(), 2);
        LIVE_CAS_UNIVERSE.store(prev);

        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::Applied { subscribed: 215 }),
            (215, true)
        );
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::WireFailed {
                sent: 100,
                total: 215,
                timed_out: false
            }),
            (100, false)
        );
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::WireFailed {
                sent: 100,
                total: 215,
                timed_out: true
            }),
            (200, false)
        );
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::WireFailed {
                sent: 0,
                total: 215,
                timed_out: true
            }),
            (100, false)
        );
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::WireFailed {
                sent: 0,
                total: 215,
                timed_out: false
            }),
            (0, false)
        );
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::Refused {
                reason: "respawn_used"
            }),
            (0, false)
        );
    }

    #[test]
    fn test_split_socket0_for_cas_and_split_socket0_for_cas_with_flag_carves_reserved_slots() {
        let (tx0, _rx0) = mpsc::channel(4);
        let (tx1, _rx1) = mpsc::channel(4);

        let (cas_off, spot_off) =
            split_socket0_for_cas_with_flag(vec![(tx0.clone(), 600), (tx1.clone(), 500)], false);
        assert!(cas_off.is_some());
        assert_eq!(spot_off.map(|(_, s)| s), Some(600));

        let (cas_on, spot_on) =
            split_socket0_for_cas_with_flag(vec![(tx0.clone(), 600), (tx1.clone(), 500)], true);
        assert!(cas_on.is_some());
        assert_eq!(spot_on.map(|(_, s)| s), Some(500));

        let (cas_tight, spot_tight) = split_socket0_for_cas_with_flag(vec![(tx0, 350)], true);
        assert!(cas_tight.is_some());
        assert!(spot_tight.is_none());

        let (cas_empty, spot_empty) = split_socket0_for_cas_with_flag(vec![], true);
        assert!(cas_empty.is_none());
        assert!(spot_empty.is_none());
    }

    #[test]
    fn test_build_cas_cohort_build_cas_cohort_prioritized_and_effective_cas_slot_budget() {
        // Production NTM shape: 119 IDX_I + 750 NSE_EQ (alphabetical), with
        // 220 F&O underlyings including heavyweights at the very end (IDs 1700..1750).
        let mut universe = Vec::new();
        universe.push(inst(ExchangeSegment::NseFno, 50_001));
        universe.push(inst(ExchangeSegment::BseEquity, 532_540));
        // 5 core NSE indices + 114 non-core indices
        for id in CORE_NSE_INDEX_IDS {
            universe.push(inst(ExchangeSegment::IdxI, id));
        }
        for id in 500..614 {
            universe.push(inst(ExchangeSegment::IdxI, id));
        }
        // 750 NTM equities (1000..1750)
        for id in 1_000..1_750 {
            universe.push(inst(ExchangeSegment::NseEquity, id));
        }
        // 220 F&O underlyings sitting at the TAIL of the NTM list (1530..1750 — e.g. RELIANCE/TCS/INFY/SBIN)
        let fno: Vec<_> = (1_530..1_750)
            .map(|id| inst(ExchangeSegment::NseEquity, id))
            .collect();

        let sel = build_cas_cohort_prioritized(&universe, &fno, CAS_RESERVED_SLOTS);
        assert_eq!(sel.instruments.len(), CAS_RESERVED_SLOTS);
        assert_eq!(sel.universe_eligible, 119 + 750);
        assert_eq!(sel.fno_included, 220);
        assert_eq!(sel.truncated, (119 + 750) - CAS_RESERVED_SLOTS);

        // Tier 1: all 5 core indices first.
        assert_eq!(sel.instruments[0], inst(ExchangeSegment::IdxI, 13));
        // Tier 2: EVERY SINGLE ONE of the 220 tail F&O underlyings is guaranteed included!
        for &fno_inst in &fno {
            assert!(
                sel.instruments.contains(&fno_inst),
                "F&O underlying {fno_inst:?} must never be dropped by NTM truncation"
            );
        }
        // Also verify headroom trimming on full_master fallback (e.g. 4650 continuous on Socket 0 -> 350 slots,
        // and full 5,000 continuous -> 0 slots instead of sending a guaranteed-refused 400-instrument batch).
        assert_eq!(effective_cas_slot_budget(4_650, 5_000), 350);
        assert_eq!(effective_cas_slot_budget(5_000, 5_000), 0);
        assert_eq!(effective_cas_slot_budget(869, 5_000), CAS_RESERVED_SLOTS);
        assert_eq!(effective_cas_slot_budget(0, 5_000), CAS_RESERVED_SLOTS);

        // DeferredToReconnect reports 0 live on wire right now (reconnect replay will promote).
        assert_eq!(
            cas_subscribe_applied_from_outcome(&CasOutcome::DeferredToReconnect {
                sent: 0,
                total: 400,
            }),
            (0, false)
        );

        // Legacy wrapper still filters & caps cleanly.
        let basic = build_cas_cohort(&universe);
        assert_eq!(basic.len(), CAS_RESERVED_SLOTS);
        assert!(basic.iter().all(|i| matches!(
            i.segment,
            ExchangeSegment::IdxI | ExchangeSegment::NseEquity
        )));
    }

    fn is_nse_cas_eligible_index(inst: SubscribeInstrument) -> bool {
        let dynamic_bse = DYNAMIC_BSE_ONLY_INDEX_IDS.load();
        is_nse_cas_eligible_index_with(inst, &dynamic_bse)
    }

    fn is_nse_cas_eligible(inst: SubscribeInstrument) -> bool {
        let dynamic_bse = DYNAMIC_BSE_ONLY_INDEX_IDS.load();
        is_nse_cas_eligible_with(inst, &dynamic_bse)
    }

    #[test]
    fn test_bse_sensex_idx_i_excluded_from_cas_universe_and_cohorts() {
        let sensex = inst(ExchangeSegment::IdxI, 51);
        assert_eq!(BSE_ONLY_INDEX_IDS, [51]);
        assert!(!is_nse_cas_eligible_index(sensex));
        assert!(!is_nse_cas_eligible(sensex));
        for id in CORE_NSE_INDEX_IDS {
            assert!(is_nse_cas_eligible_index(inst(ExchangeSegment::IdxI, id)));
        }
        assert!(is_nse_cas_eligible_index(inst(ExchangeSegment::IdxI, 500)));
        // Composite identity: security_id 51 on NSE_EQ is NOT a BSE index.
        assert!(is_nse_cas_eligible(inst(ExchangeSegment::NseEquity, 51)));

        let mut universe = vec![
            sensex,
            inst(ExchangeSegment::IdxI, 500),
            inst(ExchangeSegment::NseEquity, 1333),
            inst(ExchangeSegment::NseEquity, 2885),
            inst(ExchangeSegment::NseFno, 99_999),
            inst(ExchangeSegment::BseFno, 88_888),
        ];
        for id in CORE_NSE_INDEX_IDS {
            universe.push(inst(ExchangeSegment::IdxI, id));
        }
        let fno = vec![inst(ExchangeSegment::NseEquity, 2885)];

        // 1) publish_live_cas_universe excludes (51, IdxI) from stored universe and stats.
        {
            let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev_universe = live_cas_universe();
            let prev_snap = cas_live_snapshot();
            publish_live_cas_universe(&universe);
            let live = live_cas_universe();
            assert!(
                !live.contains(&sensex),
                "BSE SENSEX (51, IDX_I) must never enter LIVE_CAS_UNIVERSE"
            );
            assert_eq!(
                live.len(),
                8,
                "5 core NSE indices + 1 other NSE IDX_I + 2 NSE_EQ = 8"
            );
            assert_eq!(cas_live_snapshot().cohort_universe_len, 8);
            for id in CORE_NSE_INDEX_IDS {
                assert!(live.contains(&inst(ExchangeSegment::IdxI, id)));
            }
            assert!(live.contains(&inst(ExchangeSegment::IdxI, 500)));
            assert!(live.contains(&inst(ExchangeSegment::NseEquity, 1333)));
            assert!(live.contains(&inst(ExchangeSegment::NseEquity, 2885)));
            LIVE_CAS_UNIVERSE.store(prev_universe);
            set_cas_cohort_stats(
                prev_snap.cohort_universe_len,
                prev_snap.cohort_fno_count,
                prev_snap.cohort_truncated_count,
            );
        }

        // 2) build_cas_cohort_prioritized never counts or selects (51, IdxI).
        let sel = build_cas_cohort_prioritized(&universe, &fno, CAS_RESERVED_SLOTS);
        assert!(
            !sel.instruments.contains(&sensex),
            "BSE SENSEX (51, IDX_I) must never be selected in prioritized CAS cohort"
        );
        assert_eq!(sel.universe_eligible, 8);
        assert_eq!(sel.instruments.len(), 8);
        assert_eq!(sel.fno_included, 1);
        assert_eq!(sel.truncated, 0);
        for id in CORE_NSE_INDEX_IDS {
            assert!(sel.instruments.contains(&inst(ExchangeSegment::IdxI, id)));
        }
        assert!(sel.instruments.contains(&inst(ExchangeSegment::IdxI, 500)));
        assert!(
            sel.instruments
                .contains(&inst(ExchangeSegment::NseEquity, 1333))
        );
        assert!(
            sel.instruments
                .contains(&inst(ExchangeSegment::NseEquity, 2885))
        );

        // Tight slot budget: truncation math still ignores (51, IdxI).
        let tight = build_cas_cohort_prioritized(&universe, &fno, 6);
        assert!(!tight.instruments.contains(&sensex));
        assert_eq!(tight.universe_eligible, 8);
        assert_eq!(tight.instruments.len(), 6);
        assert_eq!(tight.truncated, 2);

        // 3) build_cas_cohort delegates cleanly and excludes (51, IdxI).
        let basic = build_cas_cohort(&universe);
        assert!(
            !basic.contains(&sensex),
            "BSE SENSEX (51, IDX_I) must never enter build_cas_cohort output"
        );
        assert_eq!(basic.len(), 8);
        for id in CORE_NSE_INDEX_IDS {
            assert!(basic.contains(&inst(ExchangeSegment::IdxI, id)));
        }
        assert!(basic.contains(&inst(ExchangeSegment::IdxI, 500)));
        assert!(basic.contains(&inst(ExchangeSegment::NseEquity, 1333)));
        assert!(basic.contains(&inst(ExchangeSegment::NseEquity, 2885)));
    }

    #[test]
    fn test_set_bse_only_index_ids_excludes_renumbered_sensex() {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_bse = DYNAMIC_BSE_ONLY_INDEX_IDS.load_full();
        let prev_universe = live_cas_universe();
        let prev_snap = cas_live_snapshot();

        struct RestoreGuard {
            prev_bse: Arc<HashSet<(ExchangeSegment, u64)>>,
            prev_universe: Arc<Vec<SubscribeInstrument>>,
            prev_snap: CasLiveSnapshot,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                DYNAMIC_BSE_ONLY_INDEX_IDS.store(Arc::clone(&self.prev_bse));
                LIVE_CAS_UNIVERSE.store(Arc::clone(&self.prev_universe));
                set_cas_cohort_stats(
                    self.prev_snap.cohort_universe_len,
                    self.prev_snap.cohort_fno_count,
                    self.prev_snap.cohort_truncated_count,
                );
            }
        }
        let _restore = RestoreGuard {
            prev_bse,
            prev_universe,
            prev_snap,
        };

        let renumbered_sensex = inst(ExchangeSegment::IdxI, 9_051);
        let static_sensex = inst(ExchangeSegment::IdxI, 51);
        let nifty = inst(ExchangeSegment::IdxI, 13);
        let eq_9051 = inst(ExchangeSegment::NseEquity, 9_051);
        let reliance = inst(ExchangeSegment::NseEquity, 2_885);

        // Publish a dynamically renumbered BSE SENSEX ID (9_051) plus a zero sentinel.
        set_bse_only_index_ids(&[9_051, 0]);
        assert!(!is_nse_cas_eligible_index(renumbered_sensex));
        assert!(!is_nse_cas_eligible(renumbered_sensex));
        assert!(!is_nse_cas_eligible_index(static_sensex));
        assert!(is_nse_cas_eligible_index(nifty));
        // Composite identity: (9_051, NSE_EQ) is NOT a BSE index.
        assert!(is_nse_cas_eligible(eq_9051));

        let universe = vec![
            renumbered_sensex,
            static_sensex,
            inst(ExchangeSegment::IdxI, 0),
            nifty,
            eq_9051,
            reliance,
        ];
        let fno = vec![reliance];

        publish_live_cas_universe(&universe);
        let live = live_cas_universe();
        assert!(!live.contains(&renumbered_sensex));
        assert!(!live.contains(&static_sensex));
        assert!(!live.contains(&inst(ExchangeSegment::IdxI, 0)));
        assert_eq!(live.len(), 3);
        assert!(live.contains(&nifty));
        assert!(live.contains(&eq_9051));
        assert!(live.contains(&reliance));
        assert_eq!(cas_live_snapshot().cohort_universe_len, 3);

        let sel = build_cas_cohort_prioritized(&universe, &fno, CAS_RESERVED_SLOTS);
        assert!(!sel.instruments.contains(&renumbered_sensex));
        assert!(!sel.instruments.contains(&static_sensex));
        assert_eq!(sel.universe_eligible, 3);
        assert_eq!(sel.instruments.len(), 3);
        assert_eq!(sel.fno_included, 1);
        assert_eq!(sel.truncated, 0);
        assert!(sel.instruments.contains(&nifty));
        assert!(sel.instruments.contains(&eq_9051));
        assert!(sel.instruments.contains(&reliance));

        // Clearing the dynamic set re-enables 9_051 while static 51 stays excluded.
        set_bse_only_index_ids(&[]);
        assert!(is_nse_cas_eligible_index(renumbered_sensex));
        assert!(!is_nse_cas_eligible_index(static_sensex));
    }

    #[test]
    fn test_load_fno_spot_instruments_with_fallback_recovers_prior_trading_day_cache() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 11).expect("valid date");
        let reliance = inst(ExchangeSegment::NseEquity, 2885);
        // Today (Dec 11) missing, yesterday (Dec 10) present -> loads Dec 10!
        let (spots, loaded_date) = load_fno_spot_instruments_with_fallback(today, |d| {
            if d == "2026-12-10" {
                Ok(vec![reliance])
            } else {
                anyhow::bail!("missing {d}")
            }
        });
        assert_eq!(spots, vec![reliance]);
        assert_eq!(loaded_date.as_deref(), Some("2026-12-10"));

        // All 8 days missing -> returns empty cleanly without panic.
        let (none_spots, none_date) =
            load_fno_spot_instruments_with_fallback(today, |_| anyhow::bail!("all missing"));
        assert!(none_spots.is_empty());
        assert_eq!(none_date, None);
    }

    #[test]
    fn test_cas_schedule_for_info_checks_muhurat_before_regular_trading_day() {
        let sunday = NaiveDate::from_ymd_opt(2026, 11, 8).expect("valid date");
        let muhurat = cas_schedule_for_info(
            sunday,
            Some((18 * 3600, 19 * 3600)),
            Some(SessionDayInfo {
                trading: false,
                muhurat_end_secs: Some(19 * 3600),
            }),
        )
        .expect("Muhurat session must schedule CAS even when trading == false");
        assert_eq!(muhurat.session_day_ist, 20_261_108);
        assert_eq!(muhurat.subscribe_sod, 19 * 3600 - 600);
        assert_eq!(muhurat.unsubscribe_sod, 19 * 3600 + 60);

        let tuesday = NaiveDate::from_ymd_opt(2026, 12, 8).expect("valid date");
        let reg = cas_schedule_for_info(
            tuesday,
            None,
            Some(SessionDayInfo {
                trading: true,
                muhurat_end_secs: None,
            }),
        )
        .expect("regular trading day");
        assert_eq!(reg.session_day_ist, 20_261_208);
        assert_eq!(reg.subscribe_sod, 15 * 3600 + 30 * 60);
        assert_eq!(reg.unsubscribe_sod, 15 * 3600 + 41 * 60);

        assert_eq!(
            cas_schedule_for_info(
                tuesday,
                None,
                Some(SessionDayInfo {
                    trading: false,
                    muhurat_end_secs: None,
                }),
            ),
            None
        );
        assert_eq!(cas_schedule_for_info(sunday, None, None), None);
    }

    #[test]
    fn test_ingest_stock_and_ingest_index_isolate_ticks_and_wal_refold_counters() {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut ingest = LiveIngest::new(
            tickvault_storage::tick_persistence::TickWriter::for_test(Feed::Dhan),
            64,
        );
        let cas = CasStockPacket {
            security_id: 1333,
            exchange_segment_code: 1,
            received_at_nanos: 1_795_447_800_000_000_000,
            iep: 817.80,
            buy_qty_at_iep: 5_137_854,
            sell_qty_at_iep: 3_872_091,
            imbalance_qty: 53_857,
            reference_price: 817.60,
            depth: [MarketDepthLevel::default(); 5],
            has_market_orders: true,
        };
        assert!(ingest_stock(
            &mut ingest,
            &cas,
            1_000,
            0,
            1_795_447_800_000_000_000
        ));
        let mut name = [0u8; CAS_INDEX_NAME_LEN];
        name[..8].copy_from_slice(b"Nifty 50");
        assert!(ingest_index(
            &mut ingest,
            &CasIndexPacket::ById {
                security_id: 13,
                exchange_segment_code: 0,
                received_at_nanos: 1_795_447_800_000_000_000,
                indicative_value: 24_852.45,
            },
            1_000,
            1,
            1_795_447_800_000_000_000,
        ));
        assert!(ingest_index(
            &mut ingest,
            &CasIndexPacket::ByName {
                exchange_segment_code: 0,
                received_at_nanos: 1_795_447_800_000_000_000,
                index_name: name,
                index_name_len: 8,
                indicative_close: 24_852.45,
            },
            1_000,
            2,
            1_795_447_800_000_000_000,
        ));

        assert_eq!(ingest.pending_rows, 3);
        assert_eq!(ingest.writer.tick_rows_appended(), 0);
        assert_eq!(ingest.writer.quote_rows_appended(), 0);
        assert_eq!(ingest.writer.aux_rows_appended(), 0);
        assert_eq!(ingest.writer.cas_rows_appended(), 3);

        // WAL refold must stage rows identically WITHOUT incrementing live CAS
        // packet/staged counters or moving CAS_LAST_PACKET_UTC_SECS backwards!
        let snap_before_replay = cas_live_snapshot();
        ingest.replaying_wal = true;
        let old_ts = 1_700_000_000_000_000_000_i64;
        assert!(ingest_stock(&mut ingest, &cas, 1_001, 0, old_ts));
        assert!(ingest_index(
            &mut ingest,
            &CasIndexPacket::ById {
                security_id: 13,
                exchange_segment_code: 0,
                received_at_nanos: old_ts,
                indicative_value: 24_852.45,
            },
            1_001,
            1,
            old_ts,
        ));
        assert!(ingest_index(
            &mut ingest,
            &CasIndexPacket::ByName {
                exchange_segment_code: 0,
                received_at_nanos: old_ts,
                index_name: name,
                index_name_len: 8,
                indicative_close: 24_852.45,
            },
            1_001,
            2,
            old_ts,
        ));
        assert_eq!(ingest.writer.cas_rows_appended(), 6);
        let snap_after_replay = cas_live_snapshot();
        assert_eq!(
            snap_after_replay.stock_packets,
            snap_before_replay.stock_packets
        );
        assert_eq!(
            snap_after_replay.rows_staged,
            snap_before_replay.rows_staged
        );
        assert_eq!(
            snap_after_replay.last_packet_utc_secs,
            snap_before_replay.last_packet_utc_secs
        );
    }

    #[test]
    fn test_compute_cas_session_delta_evaluate_cas_session_audit_classify_cas_session_verdict_cas_window_wait_expired_and_drop_guard()
     {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let start = CasLiveSnapshot {
            stock_packets: 100,
            index_id_packets: 10,
            index_name_packets: 5,
            ato_market_order_packets: 8,
            rows_staged: 115,
            rows_encoded: 110,
            rows_spilled: 3,
            rows_wal_deferred: 0,
            rows_dropped_non_finite: 1,
            dlq_rescued: 2,
            dlq_replayed: 1,
            ..CasLiveSnapshot::default()
        };
        let end_clean = CasLiveSnapshot {
            stock_packets: 600,
            index_id_packets: 30,
            index_name_packets: 15,
            ato_market_order_packets: 28,
            rows_staged: 645,
            rows_encoded: 632,
            rows_spilled: 8,
            rows_wal_deferred: 3,
            rows_dropped_non_finite: 1,
            rows_dropped_invalid_wire: 2,
            dlq_rescued: 2,
            // Replaying 2 DLQ rows must NEVER double-count total_accounted_rows!
            dlq_replayed: 3,
            ..CasLiveSnapshot::default()
        };
        let delta = compute_cas_session_delta(start, end_clean);
        assert_eq!(delta.total_packets(), 530);
        assert_eq!(delta.rows_staged, 530);
        assert_eq!(delta.dlq_replayed, 2);
        assert_eq!(delta.total_accounted_rows(), 530);
        assert!(!delta.has_conservation_mismatch());
        assert_eq!(
            evaluate_cas_session_audit(215, false, delta),
            (false, false)
        );
        // The two refused rows never reach the database, so the day is not ok.
        assert_eq!(delta.rows_dropped, 2);
        assert_eq!(
            classify_cas_session_verdict(215, false, 0, delta),
            ("partial", "some_rows_dropped")
        );
        let none_dropped = CasSessionDelta {
            rows_dropped: 0,
            ..delta
        };
        assert_eq!(
            classify_cas_session_verdict(215, false, 0, none_dropped),
            ("ok", "window_complete")
        );
        assert_eq!(
            classify_cas_session_verdict(215, true, 804, delta),
            ("aborted", "breaker_804")
        );
        assert_eq!(
            classify_cas_session_verdict(0, false, 0, delta),
            ("subscribe_failed", "zero_subscribed")
        );

        let zero_delta = compute_cas_session_delta(start, start);
        assert_eq!(
            evaluate_cas_session_audit(215, false, zero_delta),
            (true, false)
        );
        assert_eq!(
            classify_cas_session_verdict(215, false, 0, zero_delta),
            ("zero_packets", "entitlement_or_blackout")
        );

        let mut end_loss = end_clean;
        end_loss.rows_encoded -= 5;
        let loss_delta = compute_cas_session_delta(start, end_loss);
        assert!(loss_delta.has_conservation_mismatch());
        assert_eq!(
            classify_cas_session_verdict(215, false, 0, loss_delta),
            ("mismatch", "staged_exceeds_accounted")
        );

        // Monotonic wait expiry: forward midnight exits, backward NTP date does NOT exit early!
        let d0 = NaiveDate::from_ymd_opt(2026, 11, 7).expect("date");
        let d1 = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let d2 = NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
        assert!(!cas_window_wait_expired(d1, d0, 86_399, 86_399));
        assert!(!cas_window_wait_expired(d1, d1, 86_395, 86_399));
        assert!(cas_window_wait_expired(d1, d1, 86_399, 86_399));
        assert!(cas_window_wait_expired(d1, d2, 2, 86_399));

        let before = cas_live_snapshot();
        {
            let _guard = CasWindowDropGuard;
            set_cas_window_state_with_base(true, 100, 20_261_209, Some(42));
            let s = cas_live_snapshot();
            assert!(s.window_active);
            assert_eq!(s.window_start_packets, 42);
        }
        assert!(!cas_live_snapshot().window_active);
        set_cas_window_state(
            before.window_active,
            before.overlay_subscribed,
            before.session_day_ist,
        );
    }

    /// Regression: the receipt read `ok` with every row still on disk, and
    /// with one row of many applied.
    #[test]
    fn test_regression_classify_cas_session_verdict_with_db_needs_every_staged_row() {
        let spilled = CasSessionDelta {
            stock_packets: 60_000,
            rows_staged: 60_000,
            rows_spilled: 60_000,
            ..CasSessionDelta::default()
        };
        let encoded = CasSessionDelta {
            rows_encoded: 60_000,
            rows_spilled: 0,
            ..spilled
        };
        let with_db =
            |delta, rows| classify_cas_session_verdict_with_db(400, false, 0, delta, rows);
        let partial = ("db_partial", "rows_not_yet_in_db");
        assert_eq!(with_db(spilled, 0), partial);
        assert_eq!(with_db(encoded, 1), partial);
        assert_eq!(with_db(encoded, 59_999), partial);
        assert_eq!(with_db(encoded, 0).0, "db_missing");
        // A spill that has been replayed since is in the table; a restart
        // that day leaves more rows than this process staged.
        for landed in [60_000, 75_000] {
            assert_eq!(with_db(spilled, landed), ("ok", "window_complete"));
            assert_eq!(with_db(encoded, landed), ("ok", "window_complete"));
        }
        // Refused packets keep the day from `ok`, but never hide a worse
        // finding about the rows that were taken.
        let refused = CasSessionDelta {
            stock_packets: 72_000,
            rows_dropped: 12_000,
            ..encoded
        };
        assert_eq!(with_db(refused, 60_000), ("partial", "some_rows_dropped"));
        assert_eq!(with_db(refused, 59_999), partial);
        assert_eq!(with_db(refused, 0).0, "db_missing");
    }

    #[test]
    fn test_wave25_verdict_with_db_abort_masking_muhurat_midnight_and_fno_count_preservation() {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut snap = CasLiveSnapshot {
            stock_packets: 10,
            rows_staged: 10,
            rows_encoded: 10,
            ..CasLiveSnapshot::default()
        };
        let clean_delta = compute_cas_session_delta(CasLiveSnapshot::default(), snap);
        // 1) Normal OK when DB has rows.
        assert_eq!(
            classify_cas_session_verdict_with_db(100, false, 0, clean_delta, 10),
            ("ok", "window_complete")
        );
        // 2) DB missing when encoded > 0 but QuestDB has 0 rows.
        assert_eq!(
            classify_cas_session_verdict_with_db(100, false, 0, clean_delta, 0),
            ("db_missing", "zero_db_rows_after_encode")
        );
        // 3) DB unverified when QuestDB probe returned < 0 (-1 sentinel).
        assert_eq!(
            classify_cas_session_verdict_with_db(100, false, 0, clean_delta, -1),
            ("db_unverified", "questdb_count_unavailable")
        );
        // 4) All dropped when packets arrived, rows_staged == 0, and every wire row dropped.
        snap.rows_staged = 0;
        snap.rows_encoded = 0;
        snap.rows_dropped_non_finite = 10;
        let all_dropped = compute_cas_session_delta(CasLiveSnapshot::default(), snap);
        assert_eq!(
            classify_cas_session_verdict_with_db(100, false, 0, all_dropped, 0),
            ("all_dropped", "wire_rows_dropped")
        );
        // 5) Distinct abort reasons for 804 / 805 / 806 / unknown.
        assert_eq!(
            classify_cas_session_verdict_with_db(100, true, 804, clean_delta, 0),
            ("aborted", "breaker_804")
        );
        assert_eq!(
            classify_cas_session_verdict_with_db(100, true, 805, clean_delta, 0),
            ("aborted", "disconnect_805")
        );
        assert_eq!(
            classify_cas_session_verdict_with_db(100, true, 806, clean_delta, 0),
            ("aborted", "disconnect_806")
        );
        assert_eq!(
            classify_cas_session_verdict_with_db(100, true, 999, clean_delta, 0),
            ("aborted", "socket_abort")
        );

        // 6) Cross-day abort masking prevents Day-1 abort_code leaking into Day-2 receipt.
        assert_eq!(mask_session_abort_code(20_261_209, 804, 20_261_210), 0);
        assert_eq!(mask_session_abort_code(20_261_210, 806, 20_261_210), 806);

        // 7) Muhurat midnight rollover: `ist_midnight_nanos` anchors to `session_date`, not `now`.
        let muhurat_day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let day_nanos = ist_midnight_nanos(muhurat_day);
        assert_eq!(day_nanos % (86_400 * 1_000_000_000), 0);
        let next_day = NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
        assert_eq!(
            ist_midnight_nanos(next_day) - day_nanos,
            86_400 * 1_000_000_000
        );

        // 8) `publish_live_cas_universe` preserves `cohort_fno_count` instead of zeroing it.
        let saved = cas_live_snapshot();
        set_cas_window_state(false, 0, saved.session_day_ist);
        set_cas_cohort_stats(800, 224, 400);
        publish_live_cas_universe(&[
            SubscribeInstrument {
                security_id: 1333,
                segment: ExchangeSegment::NseEquity,
            },
            SubscribeInstrument {
                security_id: 2885,
                segment: ExchangeSegment::NseEquity,
            },
        ]);
        assert_eq!(cas_live_snapshot().cohort_fno_count, 224);
        assert_eq!(cas_live_snapshot().cohort_universe_len, 2);
        set_cas_cohort_stats(
            saved.cohort_universe_len,
            saved.cohort_fno_count,
            saved.cohort_truncated_count,
        );
        set_cas_window_state(
            saved.window_active,
            saved.overlay_subscribed,
            saved.session_day_ist,
        );
    }

    static TEST_IST_CLOCK: LazyLock<std::sync::Mutex<Option<(NaiveDate, u32)>>> =
        LazyLock::new(|| std::sync::Mutex::new(None));
    static TEST_SOCKET0_READY: LazyLock<std::sync::Mutex<Option<bool>>> =
        LazyLock::new(|| std::sync::Mutex::new(None));
    static TEST_PLANNED_SHUTDOWN: LazyLock<std::sync::Mutex<Option<bool>>> =
        LazyLock::new(|| std::sync::Mutex::new(None));
    static TEST_FAST_SLEEP: AtomicBool = AtomicBool::new(false);

    pub(super) fn test_ist_clock_override() -> Option<(NaiveDate, u32)> {
        *TEST_IST_CLOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn test_socket0_ready_override() -> Option<bool> {
        *TEST_SOCKET0_READY.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn test_planned_shutdown_override() -> Option<bool> {
        *TEST_PLANNED_SHUTDOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn cap_test_sleep(dur: Duration) -> Duration {
        if TEST_FAST_SLEEP.load(Ordering::Acquire) {
            dur.min(Duration::from_millis(5))
        } else {
            dur
        }
    }

    fn set_test_clock(val: Option<(NaiveDate, u32)>) {
        *TEST_IST_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = val;
    }

    fn set_test_socket0_ready(val: Option<bool>) {
        *TEST_SOCKET0_READY.lock().unwrap_or_else(|e| e.into_inner()) = val;
    }

    fn set_test_planned_shutdown(val: Option<bool>) {
        *TEST_PLANNED_SHUTDOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = val;
    }

    struct CasAnomalyCountSubscriber {
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct CasAnomalyFieldVisitor {
        matched: bool,
    }

    impl tracing::field::Visit for CasAnomalyFieldVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "code" && value == ErrorCode::CasCapture01Anomaly.code_str() {
                self.matched = true;
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "code"
                && format!("{value:?}").contains(ErrorCode::CasCapture01Anomaly.code_str())
            {
                self.matched = true;
            }
        }
    }

    impl tracing::Subscriber for CasAnomalyCountSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::ERROR {
                let mut visitor = CasAnomalyFieldVisitor { matched: false };
                event.record(&mut visitor);
                if visitor.matched {
                    self.count.fetch_add(1, Ordering::AcqRel);
                }
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    struct MockQuestDbServer {
        port: u16,
        writes: Arc<std::sync::Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockQuestDbServer {
        fn start() -> Self {
            use std::io::{Read as _, Write as _};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock qdb");
            let port = listener.local_addr().expect("local addr").port();
            listener.set_nonblocking(true).expect("nonblocking");
            let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let writes_bg = Arc::clone(&writes);
            let stop_bg = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut buf = Vec::with_capacity(2048);
                            let mut tmp = [0u8; 1024];
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            loop {
                                match stream.read(&mut tmp) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if header_end.is_none()
                                            && let Some(pos) =
                                                buf.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            header_end = Some(pos + 4);
                                            let hdrs = String::from_utf8_lossy(&buf[..pos]);
                                            for line in hdrs.lines() {
                                                if let Some((k, v)) = line.split_once(':')
                                                    && k.eq_ignore_ascii_case("content-length")
                                                {
                                                    content_len =
                                                        v.trim().parse::<usize>().unwrap_or(0);
                                                }
                                            }
                                        }
                                        if let Some(he) = header_end
                                            && buf.len() >= he.saturating_add(content_len)
                                        {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let req_str = String::from_utf8_lossy(&buf);
                            if req_str.starts_with("POST /write") {
                                if let Some(he) = header_end {
                                    let body = String::from_utf8_lossy(&buf[he..]).into_owned();
                                    writes_bg
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push(body);
                                }
                                let _ = stream.write_all(
                                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                                );
                            } else {
                                let body = br#"{"dataset":[[42]]}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(body);
                            }
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                writes,
                stop,
                handle: Some(handle),
            }
        }

        fn config(&self) -> QuestDbConfig {
            QuestDbConfig {
                host: "127.0.0.1".to_owned(),
                http_port: self.port,
                pg_port: 8812,
                ilp_port: 9009,
            }
        }

        fn take_writes(&self) -> Vec<String> {
            std::mem::take(&mut *self.writes.lock().unwrap_or_else(|e| e.into_inner()))
        }
    }

    impl Drop for MockQuestDbServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct CasTestEnvGuard {
        prev_universe: Arc<Vec<SubscribeInstrument>>,
        prev_enabled: bool,
        prev_snap: CasLiveSnapshot,
    }

    impl CasTestEnvGuard {
        fn enter() -> Self {
            let prev_universe = live_cas_universe();
            let prev_enabled = cas_feed_enabled();
            let prev_snap = cas_live_snapshot();
            set_test_planned_shutdown(None);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            TEST_FAST_SLEEP.store(true, Ordering::Release);
            Self {
                prev_universe,
                prev_enabled,
                prev_snap,
            }
        }
    }

    impl Drop for CasTestEnvGuard {
        fn drop(&mut self) {
            set_test_clock(None);
            set_test_socket0_ready(None);
            set_test_planned_shutdown(None);
            TEST_FAST_SLEEP.store(false, Ordering::Release);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            LIVE_CAS_UNIVERSE.store(Arc::clone(&self.prev_universe));
            set_cas_feed_enabled(self.prev_enabled);
            set_cas_window_state(
                self.prev_snap.window_active,
                self.prev_snap.overlay_subscribed,
                self.prev_snap.session_day_ist,
            );
            set_cas_cohort_stats(
                self.prev_snap.cohort_universe_len,
                self.prev_snap.cohort_fno_count,
                self.prev_snap.cohort_truncated_count,
            );
        }
    }

    #[test]
    fn test_wave45_cas_scheduler_drain_shutdown_halted_retry_and_coverage_lift() {
        let _lock = CAS_APP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = CasTestEnvGuard::enter();

        // 1. Pure NTP jump & elapsed duration caps.
        // Backward NTP step before subscribe_sod must NOT inflate expires_at beyond window span.
        assert_eq!(
            bounded_window_remaining_secs(CAS_SUBSCRIBE_SOD_IST, CAS_UNSUBSCRIBE_SOD_IST, 0),
            u64::from(CAS_UNSUBSCRIBE_SOD_IST - CAS_SUBSCRIBE_SOD_IST)
        );
        assert_eq!(
            bounded_window_remaining_secs(
                CAS_SUBSCRIBE_SOD_IST,
                CAS_UNSUBSCRIBE_SOD_IST,
                CAS_UNSUBSCRIBE_SOD_IST + 100
            ),
            1
        );
        assert_eq!(
            bounded_window_remaining_secs(0, 86_399, 0),
            CAS_MAX_WINDOW_REMAINING_SECS
        );
        assert_eq!(
            bounded_late_start_sod(CAS_SUBSCRIBE_SOD_IST, CAS_UNSUBSCRIBE_SOD_IST, 0),
            CAS_SUBSCRIBE_SOD_IST
        );
        assert_eq!(
            bounded_late_start_sod(CAS_SUBSCRIBE_SOD_IST, CAS_UNSUBSCRIBE_SOD_IST, 86_000),
            CAS_UNSUBSCRIBE_SOD_IST
        );
        assert_eq!(
            bounded_late_start_sod(
                CAS_SUBSCRIBE_SOD_IST,
                CAS_UNSUBSCRIBE_SOD_IST,
                CAS_SUBSCRIBE_SOD_IST + 45
            ),
            CAS_SUBSCRIBE_SOD_IST + 45
        );
        assert_eq!(bounded_late_start_sod(500, 100, 300), 500);
        assert_eq!(bounded_sleep_step_secs(100, 200, 15), 1);
        assert_eq!(bounded_sleep_step_secs(500, 100, 15), 15);
        assert_eq!(bounded_sleep_step_secs(110, 100, 15), 10);

        // 2. Bounded HaltedRetry re-arm helper.
        let mut hr = HaltedRetry::default();
        let mut rearms = 0u8;
        assert!(!hr.due(false, false, true));
        for expected in 1..=HALTED_RETRY_REARM_MAX {
            assert!(rearm_halted_retry(&mut hr, &mut rearms));
            assert_eq!(rearms, expected);
            assert!(hr.due(false, false, true));
        }
        assert!(!rearm_halted_retry(&mut hr, &mut rearms));

        // 3. Real fallback clock / schedule / split / ingest error paths.
        set_test_clock(None);
        let (real_d, _real_sod) = current_ist_date_and_sod();
        let _sched_today = cas_schedule_for_day(real_d);
        let (s_tx, _s_rx) = mpsc::channel(2);
        let (cas_s, _) = split_socket0_for_cas(vec![(s_tx, 500)]);
        assert!(cas_s.is_some());

        let mut bad_ingest = LiveIngest::new(
            tickvault_storage::tick_persistence::TickWriter::for_test(Feed::Dhan),
            8,
        );
        let nan_cas = CasStockPacket {
            security_id: 1333,
            exchange_segment_code: 1,
            received_at_nanos: 1_795_447_800_000_000_000,
            iep: f32::NAN,
            buy_qty_at_iep: 1,
            sell_qty_at_iep: 1,
            imbalance_qty: 0,
            reference_price: 100.0,
            depth: [MarketDepthLevel::default(); 5],
            has_market_orders: false,
        };
        // Seq overflow refused + NaN wire row refused.
        assert!(!ingest_stock(&mut bad_ingest, &nan_cas, u64::MAX, 0, 100));
        assert!(!ingest_stock(&mut bad_ingest, &nan_cas, 1, 0, 100));
        let nan_idx = CasIndexPacket::ById {
            security_id: 13,
            exchange_segment_code: 0,
            received_at_nanos: 100,
            indicative_value: f32::NAN,
        };
        assert!(!ingest_index(&mut bad_ingest, &nan_idx, u64::MAX, 0, 100));
        assert!(!ingest_index(&mut bad_ingest, &nan_idx, 1, 0, 100));

        // 4. Full async scheduler scenarios driven against local mock QuestDB HTTP server.
        let mock_qdb = MockQuestDbServer::start();
        let qdb_cfg = mock_qdb.config();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        let anomaly_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _sub_guard = tracing::subscriber::set_default(CasAnomalyCountSubscriber {
            count: Arc::clone(&anomaly_counter),
        });

        rt.block_on(async {
            // Monotonic observe elapsed cap (normal, huge jump, reversed).
            let t0 = tokio::time::Instant::now();
            let t_big = t0 + Duration::from_secs(3_600);
            assert_eq!(bounded_observe_elapsed(t0, t_big), CAS_MAX_OBSERVE_STEP);
            assert_eq!(bounded_observe_elapsed(t_big, t0), Duration::ZERO);
            assert_eq!(
                bounded_observe_elapsed(t0, t0 + Duration::from_secs(10)),
                Duration::from_secs(10)
            );

            // await_cas_op_or_shutdown: Completed, TimedOut, Shutdown.
            assert_eq!(
                await_cas_op_or_shutdown(
                    Duration::from_secs(1),
                    async { 7u8 },
                    std::future::pending::<()>(),
                )
                .await,
                CasWaitOutcome::Completed(7u8)
            );
            assert_eq!(
                await_cas_op_or_shutdown(
                    Duration::from_millis(5),
                    std::future::pending::<u8>(),
                    std::future::pending::<()>(),
                )
                .await,
                CasWaitOutcome::TimedOut
            );
            assert_eq!(
                await_cas_op_or_shutdown(
                    Duration::from_secs(1),
                    std::future::pending::<u8>(),
                    async {},
                )
                .await,
                CasWaitOutcome::Shutdown
            );

            // Scenario A: full CAS day lifecycle:
            // pre-window wait -> CasSubscribe -> 805 refusal -> HaltedRetry #1 replies
            // REASON_ABOVE_CAP -> single adaptive re-trim retry preserves halted_retry_in_flight
            // and drops ack (re-arms!) -> HaltedRetry #2 WireFailed(0) (re-arms!) ->
            // HaltedRetry #3 Applied -> window close -> CasUnsubscribe -> settle ->
            // audit persisted -> shutdown.
            let tuesday = NaiveDate::from_ymd_opt(2026, 12, 8).expect("tuesday");
            publish_live_cas_universe(&[
                inst(ExchangeSegment::IdxI, 13),
                inst(ExchangeSegment::NseEquity, 1333),
            ]);
            set_test_socket0_ready(Some(true));
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST - 10)));
            set_test_planned_shutdown(None);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);

            let (tx_a, mut rx_a) = mpsc::channel(8);
            let sched_a = tokio::spawn(run_cas_scheduler(tx_a, qdb_cfg.clone()));

            // Let scheduler enter pre-window wait once, then advance into CAS window.
            tokio::time::sleep(Duration::from_millis(12)).await;
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 2)));

            // Subscribe #1 -> reply REASON_HALTED_805 (arms HaltedRetry).
            let cmd1 = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("cmd1 timeout")
                .expect("cmd1");
            match cmd1 {
                LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } => {
                    let _ = a.send(CasOutcome::Refused {
                        reason: CasOutcome::REASON_HALTED_805,
                    });
                }
                other => panic!("expected CasSubscribe #1, got {other:?}"),
            }

            // HaltedRetry #1 -> reply REASON_ABOVE_CAP (triggers single adaptive re-trim retry
            // which MUST preserve `halted_retry_in_flight = true`).
            let cmd2 = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("halted retry 1 timeout")
                .expect("halted retry 1");
            match cmd2 {
                LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } => {
                    let _ = a.send(CasOutcome::Refused {
                        reason: CasOutcome::REASON_ABOVE_CAP,
                    });
                }
                other => panic!("expected HaltedRetry #1, got {other:?}"),
            }

            // Re-trim retry -> drop ack sender without replying (proves `halted_retry_in_flight`
            // was preserved across `REASON_ABOVE_CAP` so `TryRecvError::Closed` still re-arms!).
            let cmd2_retrim = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("above_cap retrim timeout")
                .expect("above_cap retrim");
            match cmd2_retrim {
                LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } => {
                    drop(a);
                }
                other => panic!("expected REASON_ABOVE_CAP retrim retry, got {other:?}"),
            }

            // HaltedRetry #2 -> reply WireFailed(sent=0) (tests WireFailed re-arm!).
            let cmd3 = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("halted retry 2 timeout")
                .expect("halted retry 2");
            match cmd3 {
                LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } => {
                    let _ = a.send(CasOutcome::WireFailed {
                        sent: 0,
                        total: 2,
                        timed_out: false,
                    });
                }
                other => panic!("expected HaltedRetry #2, got {other:?}"),
            }

            // HaltedRetry #3 -> reply Applied { subscribed: 2 }!
            let cmd4 = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("halted retry 3 timeout")
                .expect("halted retry 3");
            match cmd4 {
                LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } => {
                    let _ = a.send(CasOutcome::Applied { subscribed: 2 });
                }
                other => panic!("expected HaltedRetry #3, got {other:?}"),
            }

            // Wait deterministically until window loop observes Applied ack, then advance past unsubscribe_sod.
            for _ in 0..200 {
                if cas_live_snapshot().window_active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(cas_live_snapshot().window_active);
            set_test_clock(Some((tuesday, CAS_UNSUBSCRIBE_SOD_IST + 5)));

            // Receive CasUnsubscribe and reply Unsubscribed.
            let unsub = tokio::time::timeout(Duration::from_secs(2), rx_a.recv())
                .await
                .expect("unsub timeout")
                .expect("unsub");
            match unsub {
                LiveSubscriptionCommand::CasUnsubscribe { ack: Some(a), .. } => {
                    let _ = a.send(CasOutcome::Unsubscribed {
                        removed: 2,
                        idx_restored: 1,
                    });
                }
                other => panic!("expected CasUnsubscribe, got {other:?}"),
            }

            // Wait deterministically for the end-of-window audit write, then shut down cleanly.
            for _ in 0..200 {
                if !mock_qdb
                    .writes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            shutdown_cas_scheduler(sched_a).await;
            let writes_a = mock_qdb.take_writes();
            assert!(
                !writes_a.is_empty(),
                "full CAS window lifecycle must persist daily cas_session_audit receipt"
            );

            // Scenario B1: UNEXPECTED `drain_done` mid-window while `SOCKET_STOP == false`.
            // Must wake/exit cleanly via `cas_stop_requested()`, MUST NOT misclassify as
            // `planned_shutdown_mid_window`, and MUST emit `CasCapture01Anomaly` error!.
            set_test_planned_shutdown(None);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let (tx_b1, mut rx_b1) = mpsc::channel(8);
            let sched_b1 = tokio::spawn(run_cas_scheduler(tx_b1, qdb_cfg.clone()));
            let (drain_tx1, drain_rx1) = tokio::sync::oneshot::channel();
            let stopper1 = tokio::spawn(shutdown_cas_scheduler_on_stop(sched_b1, drain_rx1));

            let sub_b1 = tokio::time::timeout(Duration::from_secs(2), rx_b1.recv())
                .await
                .expect("sub_b1 timeout")
                .expect("sub_b1");
            if let LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } = sub_b1 {
                let _ = a.send(CasOutcome::Applied { subscribed: 2 });
            }
            for _ in 0..200 {
                if cas_live_snapshot().window_active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let anomalies_before_b1 = anomaly_counter.load(Ordering::Acquire);
            let _ = drain_tx1.send(());
            tokio::time::timeout(Duration::from_secs(2), stopper1)
                .await
                .expect("unexpected drain_done stop timeout")
                .expect("stopper1 join");
            let writes_b1 = mock_qdb.take_writes();
            assert!(
                writes_b1
                    .iter()
                    .any(|w| w.contains("reason=channel_closed_mid_window")),
                "unexpected drain_done without SOCKET_STOP must record channel_closed_mid_window: {writes_b1:?}"
            );
            assert!(
                !writes_b1.iter().any(|w| w.contains("planned_shutdown")),
                "unexpected drain_done without SOCKET_STOP must NOT misclassify as planned_shutdown_*: {writes_b1:?}"
            );
            assert!(
                anomaly_counter.load(Ordering::Acquire) > anomalies_before_b1,
                "unexpected drain_done without SOCKET_STOP must still log CasCapture01Anomaly error!"
            );

            // Scenario B2: REAL planned graceful shutdown (`SOCKET_STOP == true`) mid-window.
            // Must record `reason=planned_shutdown_mid_window` AND suppress false
            // `CasCapture01Anomaly` error! alerts.
            set_test_planned_shutdown(None);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let (tx_b2, mut rx_b2) = mpsc::channel(8);
            let sched_b2 = tokio::spawn(run_cas_scheduler(tx_b2, qdb_cfg.clone()));
            let (drain_tx2, drain_rx2) = tokio::sync::oneshot::channel();
            let stopper2 = tokio::spawn(shutdown_cas_scheduler_on_stop(sched_b2, drain_rx2));

            let sub_b2 = tokio::time::timeout(Duration::from_secs(2), rx_b2.recv())
                .await
                .expect("sub_b2 timeout")
                .expect("sub_b2");
            if let LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } = sub_b2 {
                let _ = a.send(CasOutcome::Applied { subscribed: 2 });
            }
            for _ in 0..200 {
                if cas_live_snapshot().window_active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let anomalies_before_b2 = anomaly_counter.load(Ordering::Acquire);
            set_test_planned_shutdown(Some(true));
            let _ = drain_tx2.send(());
            tokio::time::timeout(Duration::from_secs(2), stopper2)
                .await
                .expect("planned shutdown stop timeout")
                .expect("stopper2 join");
            let writes_b2 = mock_qdb.take_writes();
            assert!(
                writes_b2
                    .iter()
                    .any(|w| w.contains("reason=planned_shutdown_mid_window")),
                "real planned shutdown must classify as planned_shutdown_mid_window: {writes_b2:?}"
            );
            assert_eq!(
                anomaly_counter.load(Ordering::Acquire),
                anomalies_before_b2,
                "real planned shutdown must suppress false CasCapture01Anomaly error! alerts"
            );
            set_test_planned_shutdown(None);

            // Scenario C: real unexpected channel close mid-window (cas_stop_requested == false).
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let (tx_c, mut rx_c) = mpsc::channel(8);
            let sched_c = tokio::spawn(run_cas_scheduler(tx_c, qdb_cfg.clone()));
            let sub_c = tokio::time::timeout(Duration::from_secs(2), rx_c.recv())
                .await
                .expect("sub_c timeout")
                .expect("sub_c");
            if let LiveSubscriptionCommand::CasSubscribe { ack: Some(a), .. } = sub_c {
                let _ = a.send(CasOutcome::DeferredToReconnect { sent: 0, total: 2 });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(rx_c);
            tokio::time::timeout(Duration::from_secs(2), sched_c)
                .await
                .expect("channel close exit timeout")
                .expect("sched_c join");
            let writes_c = mock_qdb.take_writes();
            assert!(
                writes_c
                    .iter()
                    .any(|w| w.contains("reason=channel_closed_mid_window")),
                "unexpected channel close must classify as channel_closed_mid_window: {writes_c:?}"
            );

            // Scenario D: empty cohort -> pending_skip_day flush on shutdown;
            // weekend (Sunday) sleep -> shutdown; post-window settle_after_restart -> shutdown;
            // mid-boot socket0-not-ready (unexpected vs planned shutdown); and spawn_cas_scheduler paths.
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            LIVE_CAS_UNIVERSE.store(Arc::new(Vec::new()));
            set_cas_cohort_stats(999, 0, 0);
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let (tx_d, _rx_d) = mpsc::channel(4);
            let sched_d = tokio::spawn(run_cas_scheduler(tx_d, qdb_cfg.clone()));
            for _ in 0..200 {
                if cas_live_snapshot().cohort_universe_len == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            shutdown_cas_scheduler(sched_d).await;
            let writes_d = mock_qdb.take_writes();
            assert!(
                writes_d.iter().any(|w| w.contains("verdict=cohort_empty")),
                "empty cohort pending_skip_day must flush on shutdown: {writes_d:?}"
            );

            // Weekend sleep + shutdown.
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            let sunday = NaiveDate::from_ymd_opt(2026, 12, 6).expect("sunday");
            set_test_clock(Some((sunday, 12 * 3_600)));
            let (tx_w, _rx_w) = mpsc::channel(4);
            let sched_w = tokio::spawn(run_cas_scheduler(tx_w, qdb_cfg.clone()));
            tokio::time::sleep(Duration::from_millis(15)).await;
            shutdown_cas_scheduler(sched_w).await;

            // Post-window restart settle_after_restart + shutdown.
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_clock(Some((tuesday, CAS_UNSUBSCRIBE_SOD_IST + 60)));
            let (tx_p, _rx_p) = mpsc::channel(4);
            let sched_p = tokio::spawn(run_cas_scheduler(tx_p, qdb_cfg.clone()));
            tokio::time::sleep(Duration::from_millis(20)).await;
            shutdown_cas_scheduler(sched_p).await;

            // Mid-boot socket0-not-ready: unexpected drain_done (SOCKET_STOP == false)
            // must record `channel_closed_mid_boot` and log CasCapture01Anomaly.
            set_test_planned_shutdown(None);
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_socket0_ready(Some(false));
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let anomalies_before_m1 = anomaly_counter.load(Ordering::Acquire);
            let (tx_m1, _rx_m1) = mpsc::channel(4);
            let sched_m1 = tokio::spawn(run_cas_scheduler(tx_m1, qdb_cfg.clone()));
            tokio::time::sleep(Duration::from_millis(15)).await;
            shutdown_cas_scheduler(sched_m1).await;
            let writes_m1 = mock_qdb.take_writes();
            assert!(
                writes_m1
                    .iter()
                    .any(|w| w.contains("reason=channel_closed_mid_boot")),
                "unexpected mid-boot stop must classify as channel_closed_mid_boot: {writes_m1:?}"
            );
            assert!(
                anomaly_counter.load(Ordering::Acquire) > anomalies_before_m1,
                "unexpected mid-boot stop must log CasCapture01Anomaly"
            );

            // Mid-boot socket0-not-ready: real planned shutdown (SOCKET_STOP == true)
            // must classify as `planned_shutdown_mid_boot` without logging CasCapture01Anomaly.
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_socket0_ready(Some(false));
            set_test_clock(Some((tuesday, CAS_SUBSCRIBE_SOD_IST + 5)));
            let anomalies_before_m2 = anomaly_counter.load(Ordering::Acquire);
            let (tx_m2, _rx_m2) = mpsc::channel(4);
            let sched_m2 = tokio::spawn(run_cas_scheduler(tx_m2, qdb_cfg.clone()));
            tokio::time::sleep(Duration::from_millis(15)).await;
            set_test_planned_shutdown(Some(true));
            shutdown_cas_scheduler(sched_m2).await;
            let writes_m2 = mock_qdb.take_writes();
            assert!(
                writes_m2
                    .iter()
                    .any(|w| w.contains("reason=planned_shutdown_mid_boot")),
                "planned mid-boot shutdown must classify as planned_shutdown_mid_boot: {writes_m2:?}"
            );
            assert_eq!(
                anomaly_counter.load(Ordering::Acquire),
                anomalies_before_m2,
                "planned mid-boot shutdown must suppress false CasCapture01Anomaly"
            );
            set_test_planned_shutdown(None);

            // sleep_until_window_end_or_closed: expires immediately vs shutdown.
            CAS_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
            set_test_clock(Some((tuesday, CAS_UNSUBSCRIBE_SOD_IST + 1)));
            let (tx_s, _rx_s) = mpsc::channel(2);
            assert!(sleep_until_window_end_or_closed(&tx_s, tuesday, CAS_UNSUBSCRIBE_SOD_IST).await);
            notify_cas_shutdown();
            assert!(!sleep_until_window_end_or_closed(&tx_s, tuesday, CAS_UNSUBSCRIBE_SOD_IST).await);

            // spawn_cas_scheduler: disabled, enabled without socket, enabled with socket.
            set_cas_feed_enabled(false);
            let h_off = spawn_cas_scheduler(None, &[], qdb_cfg.clone());
            let _ = h_off.await;
            set_cas_feed_enabled(true);
            let h_nosock = spawn_cas_scheduler(None, &[], qdb_cfg.clone());
            let _ = h_nosock.await;
            set_test_clock(Some((sunday, 12 * 3_600)));
            let (tx_sp, _rx_sp) = mpsc::channel(2);
            let h_on = spawn_cas_scheduler(Some(tx_sp), &[inst(ExchangeSegment::IdxI, 13)], qdb_cfg);
            tokio::time::sleep(Duration::from_millis(15)).await;
            shutdown_cas_scheduler(h_on).await;
        });
    }
}
