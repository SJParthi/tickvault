//! Wave-19B: DhanHQ v2.6 Closing Auction Session (CAS) live-feed orchestrator
//! and O(1) frame-drain ingest helpers.
//!
//! Runs zero extra WebSockets (overlays `RequestCode 23/24` on MainFeed
//! Socket 0 with `CAS_RESERVED_SLOTS = 400` carved out of Socket 0's spare
//! top-up budget before late-attach sees it). Every decoded Code 9/10/11
//! packet routes exclusively to `cas_snapshots` via `TickWriter::append_cas_*`
//! — never into `ticks`, `candles_*`, `SpotPriceStore`, `PrevCloseStore`, or
//! `feed_aux_packets`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{Datelike, NaiveDate, Timelike};
use tokio::sync::mpsc;
use tracing::{info, warn};

use tickvault_common::constants::{
    CAS_WINDOW_CLOSE_SECS_OF_DAY_IST, CAS_WINDOW_OPEN_SECS_OF_DAY_IST, IST_UTC_OFFSET_SECONDS_I64,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_hours::{
    SessionDayInfo, installed_calendar_session_day, installed_muhurat_session_secs,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::{CasIndexPacket, CasStockPacket};
use tickvault_core::websocket::pool_supervisor::cas::{CasOutcome, cas_aborted_session_day};
use tickvault_core::websocket::pool_supervisor::{
    LiveSubscriptionCommand, SubscribeInstrument, subscribed_wall_ms,
};
use tickvault_storage::cas_persistence::{
    CasIndexRow, CasStockRow, record_cas_breaker_804_day, set_cas_window_state,
};

use super::{LiveIngest, capture_seq_from_frame_seq, counters};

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

/// Process-wide enable flag populated from `[dhan_universe] cas_feed_enabled`.
static CAS_FEED_ENABLED: AtomicBool = AtomicBool::new(false);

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

/// Spawns the background CAS overlay scheduler for MainFeed Socket 0.
///
/// Exits immediately when `[dhan_universe] cas_feed_enabled` is `false`, no
/// Socket 0 command channel exists, or the CAS cohort is empty.
#[must_use]
// TEST-EXEMPT: async wall-clock scheduler; pure schedule/cohort/split/ingest invariants are unit-tested below
pub fn spawn_cas_scheduler(
    cas_socket: Option<mpsc::Sender<LiveSubscriptionCommand>>,
    main_feed_instruments: &[SubscribeInstrument],
) -> tokio::task::JoinHandle<()> {
    let enabled = cas_feed_enabled();
    let cohort = build_cas_cohort(main_feed_instruments);
    if !enabled || cohort.is_empty() {
        set_cas_window_state(false, 0, 0);
        return tokio::spawn(async {});
    }
    let Some(tx) = cas_socket else {
        set_cas_window_state(false, 0, 0);
        return tokio::spawn(async {});
    };
    tokio::spawn(run_cas_scheduler(tx, cohort))
}

async fn run_cas_scheduler(
    tx: mpsc::Sender<LiveSubscriptionCommand>,
    cohort: Vec<SubscribeInstrument>,
) {
    info!(
        cohort_len = cohort.len(),
        "CAS live-feed scheduler armed on MainFeed Socket 0 (zero extra connections)"
    );
    loop {
        if tx.is_closed() {
            set_cas_window_state(false, 0, 0);
            return;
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

        let aborted = cas_aborted_session_day();
        if aborted != 0 {
            record_cas_breaker_804_day(aborted);
        }
        if aborted == sched.session_day_ist {
            set_cas_window_state(false, 0, sched.session_day_ist);
            let rem = u64::from(sched.unsubscribe_sod.saturating_sub(now_sod).max(1));
            tokio::time::sleep(Duration::from_secs(rem)).await;
            continue;
        }

        let (_, sod_now) = current_ist_date_and_sod();
        let remaining_secs = u64::from(sched.unsubscribe_sod.saturating_sub(sod_now).max(1));
        let expires_at = tokio::time::Instant::now() + Duration::from_secs(remaining_secs);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let cmd = LiveSubscriptionCommand::CasSubscribe {
            instruments: cohort.clone(),
            session_day_ist: sched.session_day_ist,
            expires_at,
            ack: Some(ack_tx),
        };
        match tokio::time::timeout(CAS_CMD_SEND_TIMEOUT, tx.send(cmd)).await {
            Ok(Ok(())) => match tokio::time::timeout(CAS_CMD_ACK_TIMEOUT, ack_rx).await {
                Ok(Ok(CasOutcome::Applied { subscribed })) => {
                    set_cas_window_state(true, subscribed as u64, sched.session_day_ist);
                    info!(
                        session_day_ist = sched.session_day_ist,
                        subscribed, "CAS overlay subscribed on Socket 0 (RequestCode 23)"
                    );
                }
                Ok(Ok(other)) => {
                    let aborted_now = cas_aborted_session_day();
                    if aborted_now != 0 {
                        record_cas_breaker_804_day(aborted_now);
                    }
                    set_cas_window_state(false, 0, sched.session_day_ist);
                    warn!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_subscribe_outcome",
                        outcome = ?other,
                        "CAS-CAPTURE-01: Socket 0 did not apply CAS overlay"
                    );
                }
                Ok(Err(_)) | Err(_) => {
                    set_cas_window_state(false, 0, sched.session_day_ist);
                    warn!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_subscribe_ack_timeout",
                        "CAS-CAPTURE-01: timed out waiting for Socket 0 CAS subscribe ack"
                    );
                }
            },
            Ok(Err(_)) => {
                set_cas_window_state(false, 0, sched.session_day_ist);
                return;
            }
            Err(_) => {
                set_cas_window_state(false, 0, sched.session_day_ist);
                warn!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_subscribe_send_timeout",
                    "CAS-CAPTURE-01: timed out sending CAS subscribe command to Socket 0"
                );
            }
        }

        // Wait until unsubscribe time (re-syncing 804 breaker state if tripped mid-window).
        loop {
            let (_, cur_sod) = current_ist_date_and_sod();
            let aborted_now = cas_aborted_session_day();
            if aborted_now != 0 {
                record_cas_breaker_804_day(aborted_now);
            }
            if cur_sod >= sched.unsubscribe_sod || tx.is_closed() {
                break;
            }
            let step = u64::from(sched.unsubscribe_sod - cur_sod).min(15);
            tokio::time::sleep(Duration::from_secs(step)).await;
        }

        if tx.is_closed() {
            set_cas_window_state(false, 0, sched.session_day_ist);
            return;
        }

        let (unsub_tx, unsub_rx) = tokio::sync::oneshot::channel();
        let unsub_cmd = LiveSubscriptionCommand::CasUnsubscribe {
            session_day_ist: sched.session_day_ist,
            ack: Some(unsub_tx),
        };
        match tokio::time::timeout(CAS_CMD_SEND_TIMEOUT, tx.send(unsub_cmd)).await {
            Ok(Ok(())) => match tokio::time::timeout(CAS_CMD_ACK_TIMEOUT, unsub_rx).await {
                Ok(Ok(outcome)) => {
                    info!(
                        session_day_ist = sched.session_day_ist,
                        ?outcome,
                        "CAS overlay unsubscribed on Socket 0 (RequestCode 24 + IDX_I 18->17 restore)"
                    );
                }
                Ok(Err(_)) | Err(_) => {
                    warn!(
                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                        stage = "cas_unsubscribe_ack_timeout",
                        "CAS-CAPTURE-01: timed out waiting for Socket 0 CAS unsubscribe ack"
                    );
                }
            },
            Ok(Err(_)) => {
                set_cas_window_state(false, 0, sched.session_day_ist);
                return;
            }
            Err(_) => {
                warn!(
                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                    stage = "cas_unsubscribe_send_timeout",
                    "CAS-CAPTURE-01: timed out sending CAS unsubscribe command to Socket 0"
                );
            }
        }
        set_cas_window_state(false, 0, sched.session_day_ist);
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
        assert_eq!(ingest.writer.pending(), 3);
    }
}
