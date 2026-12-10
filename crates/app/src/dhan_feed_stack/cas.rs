//! Wave-19B / Wave-21: DhanHQ v2.6 Closing Auction Session (CAS) live-feed
//! orchestrator and O(1) frame-drain ingest helpers.
//!
//! Runs zero extra WebSockets (overlays `RequestCode 23/24` on MainFeed
//! Socket 0 with `CAS_RESERVED_SLOTS = 400` carved out of Socket 0's spare
//! top-up budget before late-attach sees it). Every decoded Code 9/10/11
//! packet routes exclusively to `cas_snapshots` via `TickWriter::append_cas_*`
//! — never into `ticks`, `candles_*`, `SpotPriceStore`, `PrevCloseStore`, or
//! `feed_aux_packets`.
//!
//! Wave-21 dynamic runtime hardening:
//! - Lock-free `ArcSwap` `LIVE_CAS_UNIVERSE` updated dynamically whenever
//!   `widen_running_session` widens today's spot universe, so booting with an
//!   empty/stale cache at 08:30 IST still captures the full dynamic CAS cohort
//!   at `15:29:45 IST` on every trading day.
//! - Partial-subscribe (`CasOutcome::WireFailed`) and ack-timeout handling
//!   always sends an idempotent `CasUnsubscribe` at `15:41:00 IST` so Socket 0's
//!   overlay never leaks into the next trading session.
//! - Tear-free `cas_abort_state()` reads + planned-shutdown log suppression.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{Datelike, NaiveDate, Timelike};
use tokio::sync::mpsc;
use tracing::{error, info};

use tickvault_common::constants::{
    CAS_WINDOW_CLOSE_SECS_OF_DAY_IST, CAS_WINDOW_OPEN_SECS_OF_DAY_IST, IST_UTC_OFFSET_SECONDS_I64,
    SUBSCRIPTION_BATCH_SIZE,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_hours::{
    SessionDayInfo, installed_calendar_session_day, installed_muhurat_session_secs,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::{CasIndexPacket, CasStockPacket};
use tickvault_core::websocket::pool_supervisor::cas::{CasOutcome, cas_abort_state};
use tickvault_core::websocket::pool_supervisor::{
    LiveSubscriptionCommand, SubscribeInstrument, subscribed_wall_ms,
};
use tickvault_storage::cas_persistence::{
    CasIndexRow, CasLiveSnapshot, CasStockRow, cas_live_snapshot, prewarm_cas_counters,
    record_cas_breaker_804_day, set_cas_window_state,
};

use super::{LiveIngest, capture_seq_from_frame_seq, counters, shutdown_requested};

/// Reserved slot headroom on MainFeed Socket 0 so late-attaching spot top-ups
/// never eat into the CAS cohort (~215 F&O equities + ~5 indices + headroom).
pub const CAS_RESERVED_SLOTS: usize = 400;

/// Regular-day CAS subscribe time: `15:29:45 IST` (15 s lead before 15:30 open).
pub const CAS_SUBSCRIBE_SOD_IST: u32 = CAS_WINDOW_OPEN_SECS_OF_DAY_IST - 15;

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

/// Retry pause when mid-CAS boot skips subscribe because Socket 0 is not ready yet.
const CAS_MID_BOOT_RETRY_PAUSE_SECS: u64 = 30;
const CAS_MID_BOOT_RETRY_PAUSE: Duration = Duration::from_secs(CAS_MID_BOOT_RETRY_PAUSE_SECS);

/// Retry pause when dynamic cohort is still empty at subscribe time.
const CAS_EMPTY_COHORT_RETRY_PAUSE_SECS: u64 = 60;
const CAS_EMPTY_COHORT_RETRY_PAUSE: Duration =
    Duration::from_secs(CAS_EMPTY_COHORT_RETRY_PAUSE_SECS);

/// Process-wide enable flag populated from `[dhan_universe] cas_feed_enabled`.
static CAS_FEED_ENABLED: AtomicBool = AtomicBool::new(false);

/// Lock-free, dynamically updated MainFeed instrument snapshot so
/// `widen_running_session` refreshes the CAS cohort at runtime without restart.
static LIVE_CAS_UNIVERSE: LazyLock<ArcSwap<Vec<SubscribeInstrument>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

/// Publishes the latest MainFeed instrument universe for dynamic CAS cohort
/// construction at `15:29:45 IST` (O(1) atomic swap).
pub(crate) fn publish_live_cas_universe(instruments: &[SubscribeInstrument]) {
    if instruments.is_empty() {
        return;
    }
    let cohort = build_cas_cohort(instruments);
    if !cohort.is_empty() {
        LIVE_CAS_UNIVERSE.store(Arc::new(cohort));
    }
}

/// Lock-free O(1) snapshot of the currently published CAS cohort universe.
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

/// Builds the CAS cohort from the MainFeed instrument universe:
/// - Allowlists ONLY `IDX_I` and `NSE_EQ` (DhanHQ v2.6 CAS scope).
/// - Prioritizes `IDX_I` first so core indices (NIFTY, BANKNIFTY, INDIA VIX)
///   are never crowded out if `NSE_EQ` grows near [`CAS_RESERVED_SLOTS`].
/// - Deduplicates by `(segment, security_id)` and caps at [`CAS_RESERVED_SLOTS`].
#[must_use]
pub fn build_cas_cohort(main_feed_instruments: &[SubscribeInstrument]) -> Vec<SubscribeInstrument> {
    let mut seen: HashSet<(ExchangeSegment, u64)> =
        HashSet::with_capacity(CAS_RESERVED_SLOTS.min(main_feed_instruments.len()));
    let mut out = Vec::with_capacity(CAS_RESERVED_SLOTS.min(main_feed_instruments.len()));
    for want_seg in [ExchangeSegment::IdxI, ExchangeSegment::NseEquity] {
        for inst in main_feed_instruments {
            if out.len() >= CAS_RESERVED_SLOTS {
                break;
            }
            if inst.segment == want_seg && seen.insert((inst.segment, inst.security_id)) {
                out.push(*inst);
            }
        }
    }
    out
}

/// Interprets Socket 0's [`CasOutcome`] for `CasSubscribe`, returning
/// `(estimated_live_subscribed, clean_full_apply)`.
///
/// Crucially handles `CasOutcome::WireFailed { sent, total, timed_out }`:
/// when earlier chunks succeeded (`sent > 0`) or a chunk write timed out
/// (`timed_out == true`), Dhan may already hold a partial overlay on Socket 0,
/// so the scheduler MUST mark the window active with the partial/upper-bound
/// count and still send `CasUnsubscribe` at `15:41:00 IST`. Pure, O(1).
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
        CasOutcome::Refused { .. } | CasOutcome::Unsubscribed { .. } => (0, false),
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

/// O(1) per-session CAS delta computed between window subscribe (`15:29:45`)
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
    pub dlq_rescued: u64,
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
    /// Tier-3 DLQ, and WAL-deferred replay. O(1).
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
        dlq_rescued: end.dlq_rescued.saturating_sub(start.dlq_rescued),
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

/// Pure O(1) predicate deciding whether the active CAS window wait loop must
/// exit: either the IST calendar date rolled past `session_date` (e.g. midnight
/// on a late Muhurat session) or `cur_sod >= unsubscribe_sod`.
#[must_use]
pub fn cas_window_wait_expired(
    session_date: NaiveDate,
    cur_date: NaiveDate,
    cur_sod: u32,
    unsubscribe_sod: u32,
) -> bool {
    cur_date != session_date || cur_sod >= unsubscribe_sod
}

/// Encodes a `NaiveDate` as `YYYYMMDD`. Pure, O(1).
#[must_use]
pub fn yyyymmdd(date: NaiveDate) -> u32 {
    let y = u32::try_from(date.year().max(0)).unwrap_or(0);
    y.saturating_mul(10_000)
        .saturating_add(date.month().saturating_mul(100))
        .saturating_add(date.day())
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
///
/// Checks Muhurat FIRST (because Diwali Muhurat often falls on a Sunday where
/// `trading == false`), then falls back to regular NSE trading days.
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
        // Muhurat sessions run ~1 hour; overlay CAS from 10m15s before session
        // end through 60s after session end (clamped inside the same IST day).
        let subscribe_sod = end.saturating_sub(615).max(start);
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
    let ist_secs = chrono::Utc::now()
        .timestamp()
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let dt = chrono::DateTime::from_timestamp(ist_secs, 0).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    let sod = dt.num_seconds_from_midnight();
    (dt.date_naive(), sod)
}

/// Clears `CAS_WINDOW_ACTIVE` on task abort/cancellation so `/dashboard` and
/// `GET /api/debug/cas` never stay stuck on `"capturing"` if the drain exits mid-CAS.
struct CasWindowDropGuard;

impl Drop for CasWindowDropGuard {
    fn drop(&mut self) {
        set_cas_window_state(false, 0, 0);
    }
}

/// Spawns the background CAS overlay scheduler for MainFeed Socket 0.
///
/// Prewarms CAS Prometheus handles idempotently, seeds `LIVE_CAS_UNIVERSE`,
/// and stays armed whenever `[dhan_universe] cas_feed_enabled` is `true` — even
/// if the boot cohort is initially empty — so `widen_running_session` can
/// dynamically supply the cohort before `15:29:45 IST`.
#[must_use]
// TEST-EXEMPT: async wall-clock scheduler; pure schedule/cohort/split/delta/audit/ingest invariants are unit-tested below
pub fn spawn_cas_scheduler(
    cas_socket: Option<mpsc::Sender<LiveSubscriptionCommand>>,
    main_feed_instruments: &[SubscribeInstrument],
) -> tokio::task::JoinHandle<()> {
    prewarm_cas_counters();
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
    tokio::spawn(run_cas_scheduler(tx))
}

async fn run_cas_scheduler(tx: mpsc::Sender<LiveSubscriptionCommand>) {
    let _drop_guard = CasWindowDropGuard;
    info!(
        boot_cohort_len = live_cas_universe().len(),
        "CAS live-feed scheduler armed on MainFeed Socket 0 (dynamic cohort, zero extra connections)"
    );
    loop {
        if tx.is_closed() {
            set_cas_window_state(false, 0, 0);
            return;
        }
        let (aborted_sync, _) = cas_abort_state();
        if aborted_sync != 0 {
            record_cas_breaker_804_day(aborted_sync);
        }
        let (today, now_sod) = current_ist_date_and_sod();
        let Some(sched) = cas_schedule_for_day(today) else {
            set_cas_window_state(false, 0, yyyymmdd(today));
            let sleep_secs = u64::from(86_400_u32.saturating_sub(now_sod).saturating_add(60));
            tokio::time::sleep(Duration::from_secs(sleep_secs.min(3_600))).await;
            continue;
        };

        if now_sod >= sched.unsubscribe_sod {
            set_cas_window_state(false, 0, sched.session_day_ist);
            let sleep_secs = u64::from(86_400_u32.saturating_sub(now_sod).saturating_add(60));
            tokio::time::sleep(Duration::from_secs(sleep_secs.min(3_600))).await;
            continue;
        }

        if now_sod < sched.subscribe_sod {
            let wait_secs = u64::from(sched.subscribe_sod - now_sod);
            set_cas_window_state(false, 0, sched.session_day_ist);
            tokio::time::sleep(Duration::from_secs(wait_secs.min(300))).await;
            continue;
        }

        // Dynamic runtime cohort rebuild right at `15:29:45 IST` every day so
        // late-morning `widen_running_session` additions are always included.
        let cohort = build_cas_cohort(&live_cas_universe());
        if cohort.is_empty() {
            set_cas_window_state(false, 0, sched.session_day_ist);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_cohort_empty",
                session_day_ist = sched.session_day_ist,
                "CAS-CAPTURE-01: dynamic CAS cohort is empty at subscribe time; retrying"
            );
            tokio::time::sleep(CAS_EMPTY_COHORT_RETRY_PAUSE).await;
            continue;
        }

        // Mid-CAS boot guard: wait up to 30s for Socket 0's continuous
        // subscription to land so CAS never races initial connect.
        let wait_deadline = tokio::time::Instant::now() + CAS_MID_BOOT_WAIT_MAX;
        while subscribed_wall_ms(0).is_none() && tokio::time::Instant::now() < wait_deadline {
            if tx.is_closed() {
                set_cas_window_state(false, 0, sched.session_day_ist);
                return;
            }
            tokio::time::sleep(CAS_MID_BOOT_POLL).await;
        }

        let (cur_date_after_wait, sod_now) = current_ist_date_and_sod();
        if subscribed_wall_ms(0).is_none()
            || cas_window_wait_expired(today, cur_date_after_wait, sod_now, sched.unsubscribe_sod)
        {
            set_cas_window_state(false, 0, sched.session_day_ist);
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "cas_mid_boot_skipped",
                session_day_ist = sched.session_day_ist,
                socket0_ready = subscribed_wall_ms(0).is_some(),
                sod_now,
                unsubscribe_sod = sched.unsubscribe_sod,
                "CAS-CAPTURE-01: skipping CAS subscribe — Socket 0 not ready or window already closed"
            );
            tokio::time::sleep(CAS_MID_BOOT_RETRY_PAUSE).await;
            continue;
        }

        let (aborted, _) = cas_abort_state();
        if aborted != 0 {
            record_cas_breaker_804_day(aborted);
        }
        if aborted == sched.session_day_ist {
            set_cas_window_state(false, 0, sched.session_day_ist);
            let rem = u64::from(sched.unsubscribe_sod.saturating_sub(sod_now).max(1));
            tokio::time::sleep(Duration::from_secs(rem)).await;
            continue;
        }

        let start_snap = cas_live_snapshot();
        let remaining_secs = u64::from(sched.unsubscribe_sod.saturating_sub(sod_now).max(1));
        let expires_at = tokio::time::Instant::now() + Duration::from_secs(remaining_secs);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let cmd = LiveSubscriptionCommand::CasSubscribe {
            instruments: cohort,
            session_day_ist: sched.session_day_ist,
            expires_at,
            ack: Some(ack_tx),
        };
        let mut applied_subscribed: usize = 0;
        let mut sent_subscribe = false;
        match tokio::time::timeout(CAS_CMD_SEND_TIMEOUT, tx.send(cmd)).await {
            Ok(Ok(())) => {
                sent_subscribe = true;
                match tokio::time::timeout(CAS_CMD_ACK_TIMEOUT, ack_rx).await {
                    Ok(Ok(outcome)) => {
                        let (aborted_now, _) = cas_abort_state();
                        if aborted_now != 0 {
                            record_cas_breaker_804_day(aborted_now);
                        }
                        let (subscribed, full_ok) = cas_subscribe_applied_from_outcome(&outcome);
                        if full_ok {
                            applied_subscribed = subscribed;
                            set_cas_window_state(true, subscribed as u64, sched.session_day_ist);
                            info!(
                                session_day_ist = sched.session_day_ist,
                                subscribed, "CAS overlay subscribed on Socket 0 (RequestCode 23)"
                            );
                        } else {
                            if subscribed > 0 && aborted_now != sched.session_day_ist {
                                applied_subscribed = subscribed;
                                set_cas_window_state(
                                    true,
                                    subscribed as u64,
                                    sched.session_day_ist,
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
                    Ok(Err(_)) | Err(_) => {
                        set_cas_window_state(false, 0, sched.session_day_ist);
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_subscribe_ack_timeout",
                            "CAS-CAPTURE-01: timed out waiting for Socket 0 CAS subscribe ack"
                        );
                    }
                }
            }
            Ok(Err(_)) => {
                set_cas_window_state(false, 0, sched.session_day_ist);
                return;
            }
            Err(_) => {
                set_cas_window_state(false, 0, sched.session_day_ist);
                error!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_subscribe_send_timeout",
                    "CAS-CAPTURE-01: timed out sending CAS subscribe command to Socket 0"
                );
            }
        }

        // Wait until unsubscribe time (watching midnight rollover, 804/805/806 abort, and channel close).
        let mut aborted_mid_window = false;
        loop {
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
            if tx.is_closed() {
                set_cas_window_state(false, 0, sched.session_day_ist);
                if applied_subscribed > 0 {
                    if shutdown_requested() {
                        info!(
                            session_day_ist = sched.session_day_ist,
                            "Socket 0 command channel closed during planned shutdown while CAS overlay active"
                        );
                    } else {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "socket0_closed_mid_window",
                            session_day_ist = sched.session_day_ist,
                            abort_code = abort_code_now,
                            "CAS-CAPTURE-01: Socket 0 command channel closed mid-CAS window"
                        );
                    }
                }
                return;
            }
            if cas_window_wait_expired(today, cur_date, cur_sod, sched.unsubscribe_sod) {
                break;
            }
            let step = u64::from(sched.unsubscribe_sod.saturating_sub(cur_sod).max(1)).min(15);
            tokio::time::sleep(Duration::from_secs(step)).await;
        }

        // Always send idempotent CasUnsubscribe whenever CasSubscribe reached Socket 0
        // (covers partial WireFailed AND ack-timeout so the overlay never leaks).
        if !aborted_mid_window && sent_subscribe {
            let (unsub_tx, unsub_rx) = tokio::sync::oneshot::channel();
            let unsub_cmd = LiveSubscriptionCommand::CasUnsubscribe {
                session_day_ist: sched.session_day_ist,
                ack: Some(unsub_tx),
            };
            match tokio::time::timeout(CAS_CMD_SEND_TIMEOUT, tx.send(unsub_cmd)).await {
                Ok(Ok(())) => match tokio::time::timeout(CAS_CMD_ACK_TIMEOUT, unsub_rx).await {
                    Ok(Ok(CasOutcome::Unsubscribed {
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
                    Ok(Ok(other)) => {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_unsubscribe_outcome",
                            session_day_ist = sched.session_day_ist,
                            outcome = ?other,
                            "CAS-CAPTURE-01: Socket 0 CAS unsubscribe did not complete cleanly"
                        );
                    }
                    Ok(Err(_)) | Err(_) => {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_unsubscribe_ack_timeout",
                            session_day_ist = sched.session_day_ist,
                            "CAS-CAPTURE-01: timed out waiting for Socket 0 CAS unsubscribe ack"
                        );
                    }
                },
                Ok(Err(_)) => {
                    set_cas_window_state(false, 0, sched.session_day_ist);
                    return;
                }
                Err(_) => {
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
        let (aborted_final, abort_code_final) = cas_abort_state();
        if aborted_final != 0 {
            record_cas_breaker_804_day(aborted_final);
        }

        // End-of-window O(1) structured daily conservation & silent-entitlement audit.
        if applied_subscribed > 0 {
            tokio::time::sleep(CAS_AUDIT_SETTLE).await;
            let end_snap = cas_live_snapshot();
            let delta = compute_cas_session_delta(start_snap, end_snap);
            let aborted_today = aborted_mid_window || aborted_final == sched.session_day_ist;
            info!(
                stage = "cas_session_summary",
                session_day_ist = sched.session_day_ist,
                subscribed = applied_subscribed,
                aborted_today,
                abort_code = abort_code_final,
                stock_packets = delta.stock_packets,
                index_id_packets = delta.index_id_packets,
                index_name_packets = delta.index_name_packets,
                ato_packets = delta.ato_market_order_packets,
                rows_staged = delta.rows_staged,
                rows_encoded = delta.rows_encoded,
                rows_spilled = delta.rows_spilled,
                rows_wal_deferred = delta.rows_wal_deferred,
                rows_dropped = delta.rows_dropped,
                dlq_rescued = delta.dlq_rescued,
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
                    "CAS-CAPTURE-01: end-of-window CAS conservation mismatch \
                     (staged rows exceed QuestDB + spill + DLQ + WAL-deferred accounted rows)"
                );
            }
        }

        // If aborted mid-window, sleep past unsubscribe_sod before looping so we don't re-enter today.
        if aborted_mid_window {
            let (cur_date, cur_sod) = current_ist_date_and_sod();
            if !cas_window_wait_expired(today, cur_date, cur_sod, sched.unsubscribe_sod) {
                let rem = u64::from(sched.unsubscribe_sod.saturating_sub(cur_sod).max(1));
                tokio::time::sleep(Duration::from_secs(rem)).await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// O(1) frame-drain & WAL-refold CAS ingest helpers (zero allocation)
// ---------------------------------------------------------------------------

/// Routes one decoded Code 9 stock CAS packet into `cas_snapshots`.
///
/// O(1), zero heap allocation inside the staged batch's pre-size. Never touches
/// `ticks`, `candles_*`, `SpotPriceStore`, `PrevCloseStore`, or `feed_aux_packets`.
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
    let Some(row) = CasStockRow::from_wire(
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
    ) else {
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
/// O(1), zero heap allocation inside the staged batch's pre-size.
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
        } => CasIndexRow::from_by_id(
            security_id,
            exchange_segment_code,
            received_at_nanos,
            capture_seq,
            indicative_value,
        ),
        CasIndexPacket::ByName {
            exchange_segment_code,
            index_name,
            index_name_len,
            indicative_close,
            ..
        } => CasIndexRow::from_by_name(
            exchange_segment_code,
            received_at_nanos,
            capture_seq,
            index_name,
            index_name_len,
            indicative_close,
        ),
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

    fn inst(seg: ExchangeSegment, id: u64) -> SubscribeInstrument {
        SubscribeInstrument {
            segment: seg,
            security_id: id,
        }
    }

    #[test]
    fn test_set_cas_feed_enabled_and_cas_feed_enabled_and_yyyymmdd() {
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
    fn test_publish_live_cas_universe_and_live_cas_universe_and_cas_subscribe_applied_from_outcome()
    {
        let prev = live_cas_universe();
        let fresh = vec![
            inst(ExchangeSegment::NseFno, 99_999),
            inst(ExchangeSegment::NseEquity, 1333),
            inst(ExchangeSegment::IdxI, 13),
        ];
        publish_live_cas_universe(&fresh);
        let snap = live_cas_universe();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0], inst(ExchangeSegment::IdxI, 13));
        assert_eq!(snap[1], inst(ExchangeSegment::NseEquity, 1333));
        // Empty refresh must NOT wipe out an existing dynamic cohort.
        publish_live_cas_universe(&[]);
        assert_eq!(live_cas_universe().len(), 2);
        LIVE_CAS_UNIVERSE.store(prev);

        // CasOutcome mapping: Applied, partial WireFailed, timed-out WireFailed, 0-sent WireFailed, Refused.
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

        // Disabled: Socket 0 keeps full spare (600) and wins max_by_key.
        let (cas_off, spot_off) =
            split_socket0_for_cas_with_flag(vec![(tx0.clone(), 600), (tx1.clone(), 500)], false);
        assert!(cas_off.is_some());
        assert_eq!(spot_off.map(|(_, s)| s), Some(600));

        // Enabled: Socket 0 spare 600 - 400 = 200, so Socket 1 (500) wins spot_topup,
        // while cas_socket still points to Socket 0.
        let (cas_on, spot_on) =
            split_socket0_for_cas_with_flag(vec![(tx0.clone(), 600), (tx1.clone(), 500)], true);
        assert!(cas_on.is_some());
        assert_eq!(spot_on.map(|(_, s)| s), Some(500));

        // Enabled with spare <= 400 on single socket: spot_topup becomes None,
        // cas_socket is STILL captured!
        let (cas_tight, spot_tight) = split_socket0_for_cas_with_flag(vec![(tx0, 350)], true);
        assert!(cas_tight.is_some());
        assert!(spot_tight.is_none());

        // Empty list returns (None, None).
        let (cas_empty, spot_empty) = split_socket0_for_cas_with_flag(vec![], true);
        assert!(cas_empty.is_none());
        assert!(spot_empty.is_none());
    }

    #[test]
    fn test_build_cas_cohort_filters_prioritizes_idx_dedups_and_caps() {
        let mut universe = vec![
            inst(ExchangeSegment::NseFno, 50_001),
            inst(ExchangeSegment::BseEquity, 532_540),
            inst(ExchangeSegment::NseEquity, 1333),
            inst(ExchangeSegment::NseEquity, 1333), // duplicate
            inst(ExchangeSegment::IdxI, 13),
            inst(ExchangeSegment::IdxI, 25),
            inst(ExchangeSegment::IdxI, 13), // duplicate
        ];
        for id in 2_000..2_500 {
            universe.push(inst(ExchangeSegment::NseEquity, id));
        }
        let cohort = build_cas_cohort(&universe);
        assert_eq!(cohort.len(), CAS_RESERVED_SLOTS);
        assert_eq!(cohort[0], inst(ExchangeSegment::IdxI, 13));
        assert_eq!(cohort[1], inst(ExchangeSegment::IdxI, 25));
        assert_eq!(cohort[2], inst(ExchangeSegment::NseEquity, 1333));
        assert!(cohort.iter().all(|i| matches!(
            i.segment,
            ExchangeSegment::IdxI | ExchangeSegment::NseEquity
        )));
    }

    #[test]
    fn test_cas_schedule_for_info_checks_muhurat_before_regular_trading_day() {
        // Sunday Diwali Muhurat: trading == false, muhurat_secs == Some((18:00, 19:00)).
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
        assert_eq!(muhurat.subscribe_sod, 19 * 3600 - 615);
        assert_eq!(muhurat.unsubscribe_sod, 19 * 3600 + 60);

        // Regular weekday trading day.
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
        assert_eq!(reg.subscribe_sod, 15 * 3600 + 29 * 60 + 45);
        assert_eq!(reg.unsubscribe_sod, 15 * 3600 + 41 * 60);

        // Regular holiday.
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

        // Weekend with no calendar installed.
        assert_eq!(cas_schedule_for_info(sunday, None, None), None);
    }

    #[test]
    fn test_ingest_stock_and_ingest_index_isolate_ticks_candles_and_aux() {
        let mut ingest = LiveIngest::new(
            tickvault_storage::tick_persistence::TickWriter::for_test(
                tickvault_common::feed::Feed::Dhan,
            ),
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

        // All 3 rows staged as pending CAS rows, with ZERO ticks or aux contamination.
        assert_eq!(ingest.pending_rows, 3);
        assert_eq!(ingest.writer.tick_rows_appended(), 0);
        assert_eq!(ingest.writer.quote_rows_appended(), 0);
        assert_eq!(ingest.writer.aux_rows_appended(), 0);
        assert_eq!(ingest.writer.cas_rows_appended(), 3);
        assert_eq!(ingest.writer.pending(), 3);
    }

    #[test]
    fn test_compute_cas_session_delta_evaluate_cas_session_audit_cas_window_wait_expired_and_drop_guard()
     {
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
            ..CasLiveSnapshot::default()
        };
        let delta = compute_cas_session_delta(start, end_clean);
        assert_eq!(delta.total_packets(), 530);
        assert_eq!(delta.rows_staged, 530);
        assert_eq!(delta.rows_wal_deferred, 3);
        assert_eq!(delta.rows_dropped, 2);
        assert_eq!(delta.total_accounted_rows(), 530);
        assert!(!delta.has_conservation_mismatch());
        assert_eq!(
            evaluate_cas_session_audit(215, false, delta),
            (false, false)
        );

        // Silent entitlement zero-packet session triggers alert iff not aborted.
        let zero_delta = compute_cas_session_delta(start, start);
        assert_eq!(
            evaluate_cas_session_audit(215, false, zero_delta),
            (true, false)
        );
        assert_eq!(
            evaluate_cas_session_audit(215, true, zero_delta),
            (false, false)
        );

        // Unaccounted staged rows trigger conservation_mismatch.
        let mut end_loss = end_clean;
        end_loss.rows_encoded -= 5;
        let loss_delta = compute_cas_session_delta(start, end_loss);
        assert!(loss_delta.has_conservation_mismatch());
        assert_eq!(
            evaluate_cas_session_audit(215, false, loss_delta),
            (false, true)
        );

        // Midnight rollover predicate exits immediately when date changes past session_date.
        let d1 = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let d2 = NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
        assert!(!cas_window_wait_expired(d1, d1, 86_395, 86_399));
        assert!(cas_window_wait_expired(d1, d1, 86_399, 86_399));
        assert!(cas_window_wait_expired(d1, d2, 2, 86_399));

        // Drop guard clears active window state cleanly on abort/exit.
        let before = cas_live_snapshot();
        {
            let _guard = CasWindowDropGuard;
            set_cas_window_state(true, 100, 20_261_209);
            assert!(cas_live_snapshot().window_active);
        }
        assert!(!cas_live_snapshot().window_active);
        set_cas_window_state(
            before.window_active,
            before.overlay_subscribed,
            before.session_day_ist,
        );
    }
}
