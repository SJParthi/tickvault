//! Which live sockets a widen or a late contract top-up may extend, and how
//! each socket gets its unused room back. O(sockets) per attempt, cold.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::pool_supervisor::live_shed::main_feed_socket_loss_state;
use tickvault_core::websocket::pool_supervisor::{
    ExtendOutcome, LiveSubscriptionCommand, SubscribeInstrument,
};
use tokio::sync::mpsc::Sender;
use tracing::{error, info, warn};

use super::{
    CONTINUOUS_SESSION_START_SECS_OF_DAY_IST, CONTRACT_TOPUP_CUTOFF_IST_SECS,
    DEPTH_ATTACH_HARD_STOP_IST_SECS, DEPTH_ATTACH_PREOPEN_RETRY_SECS, DEPTH_ATTACH_RETRY_SECS,
    DIAL_HALF_MAIN_FEED, DialContext, TOPUP_REFUSED_COUNTER, WidenCtx, build_feed_stack_plan,
    contract_identity, dial_planned_connections, ist_second_of_day_now, preopen_retry_secs,
    remaining_main_feed_capacity, report_dial_shortfall, top_up_late_contracts_acked, widen_delta,
    widen_pool_room,
};
use crate::dhan_contract_universe::ContractSelection;

/// Gauge: selected contracts not sent, or sent and never confirmed, when the
/// late attach finishes. Set once per attach and never before, so an absent
/// series means the attach has not finished (or gave up, which has its own
/// page), not that nothing is missing. Local `/metrics` only.
pub(super) const CONTRACTS_NOT_SUBSCRIBED_GAUGE: &str = "tv_dhan_contracts_not_subscribed";

/// Gauge: contracts the late attach chose, set beside
/// [`CONTRACTS_NOT_SUBSCRIBED_GAUGE`] so the health page can show wanted,
/// confirmed and missing together. Local `/metrics` only.
pub(super) const CONTRACTS_WANTED_GAUGE: &str = "tv_dhan_contracts_wanted";

/// Puts both refusal reasons on `/metrics` at zero, once per lane start.
pub(super) fn register_topup_metrics() {
    for reason in ["price_drift", "no_slot"] {
        metrics::counter!(TOPUP_REFUSED_COUNTER, "reason" => reason).increment(0);
    }
    crate::contract_coverage::pre_register_contract_coverage_metrics();
}

/// Hands the finished attach to the day's by-name record
/// ([`crate::contract_coverage`]). O(selection + sent), once, cold.
pub(super) fn save_contract_names(
    selection: &ContractSelection,
    sent: &HashSet<(u64, u8)>,
    pending: &[PendingTopUp],
) {
    let unanswered: HashSet<(u64, u8)> = pending
        .iter()
        .flat_map(|p| p.offered.iter().map(contract_identity))
        .collect();
    crate::contract_coverage::note_finished(selection, sent, &unanswered);
}

/// Publishes [`CONTRACTS_NOT_SUBSCRIBED_GAUGE`] and returns the count: every
/// selected contract that was never sent, plus those in a top-up whose socket
/// never answered. Also repeats the headroom check, which until 2026-12-24 ran
/// only at the first dial, before the late contracts took most of what was left.
/// `owed` stands in for the first part when this attempt's
/// selection came back empty (an unreadable contract file), so that never
/// reads as "nothing missing". A connection planned but never dialed is not in
/// this figure: `tv_dhan_dial_incomplete_total` reports it. O(selection), once,
/// cold.
pub(super) fn record_contracts_not_subscribed(
    selection: &[SubscribeInstrument],
    sent: &HashSet<(u64, u8)>,
    pending: &[PendingTopUp],
    owed: usize,
) -> usize {
    let unanswered: HashSet<(u64, u8)> = pending
        .iter()
        .flat_map(|p| p.offered.iter().map(contract_identity))
        .collect();
    let missing = if selection.is_empty() {
        owed.saturating_add(unanswered.len())
    } else {
        selection
            .iter()
            .map(contract_identity)
            .filter(|key| !sent.contains(key) || unanswered.contains(key))
            .count()
    };
    // An unreadable contract file leaves no selection: what was sent plus what
    // is owed is then all that is known to be wanted.
    let wanted = if selection.is_empty() {
        sent.len().saturating_add(owed)
    } else {
        selection.len()
    };
    metrics::gauge!(CONTRACTS_WANTED_GAUGE).set(wanted as f64);
    metrics::gauge!(CONTRACTS_NOT_SUBSCRIBED_GAUGE).set(missing as f64);
    crate::dhan_live_universe::report_spots_and_contracts_headroom(
        sent.len(),
        remaining_main_feed_capacity(0),
    );
    missing
}

/// A top-up the connection task has been handed but not yet answered.
///
/// One per `Extend` command sent. `offered` is what this side marked as sent
/// when the command was queued; the ack says how much of that the socket
/// really took, and [`reconcile_pending_topups`] corrects `sent` by the
/// difference. Bounded by the number of live slots per attempt (≤ 5), read
/// once per attempt, never per tick.
pub struct PendingTopUp {
    ack: tokio::sync::oneshot::Receiver<ExtendOutcome>,
    offered: Vec<SubscribeInstrument>,
    /// The socket the command went to, so unused room returns to its owner.
    /// Matched by channel, never by position: the slot order changes.
    tx: Sender<LiveSubscriptionCommand>,
    reconciliation: Option<(
        Arc<crate::subscribe_reconcile::SubscribeReconcile>,
        Sender<LiveSubscriptionCommand>,
    )>,
}

impl PendingTopUp {
    pub(super) fn queued(
        ack: tokio::sync::oneshot::Receiver<ExtendOutcome>,
        offered: Vec<SubscribeInstrument>,
        reconcile: Option<&Arc<crate::subscribe_reconcile::SubscribeReconcile>>,
        tx: &Sender<LiveSubscriptionCommand>,
    ) -> Self {
        let reconciliation = reconcile.map(|book| {
            book.record_subscribed(tx, &offered);
            (Arc::clone(book), tx.clone())
        });
        Self {
            ack,
            offered,
            tx: tx.clone(),
            reconciliation,
        }
    }

    fn forget(&self, instruments: &[SubscribeInstrument]) {
        if let Some((book, tx)) = &self.reconciliation {
            book.forget_on(tx, instruments);
        }
    }
}

/// Fold every answered top-up acknowledgement back into `sent`.
///
/// Non-blocking (`try_recv`), so it can run at the top of each attach attempt
/// without ever waiting on a connection task that is mid-frame. Returns the
/// number of instruments UN-marked, i.e. freed for the next top-up to offer.
///
/// | ack | meaning | action on `sent` |
/// |---|---|---|
/// | `Held` | in the guard; wire or replay delivers it | none |
/// | `Refused` | whole chunk rejected at the cap | un-mark all offered |
/// | `Truncated { not_held }` | budget expired part-way | un-mark exactly `not_held` |
/// | not yet answered | task still sending | keep pending |
/// | sender dropped | the connection task ended | un-mark all offered |
///
/// The last row is the one worth a sentence: a task that died mid-command
/// never sent anything from this chunk, and whichever socket redials replays
/// its OWN guard — which never contained these — so freeing them is the
/// only answer that does not lose contracts. Re-offering can never
/// double-subscribe, because `SubscribeGuard::try_extend` dedups against
/// what the socket already holds.
///
/// Each truncated tail also adds `(socket, count)` to `rooms`: the socket
/// really has those slots free, and [`return_rooms`] gives them back. A
/// `Refused` chunk adds nothing (the socket said it was full, so our figure
/// was the wrong one), and neither does a socket whose task has ended.
pub(super) fn reconcile_pending_topups(
    pending: &mut Vec<PendingTopUp>,
    sent: &mut HashSet<(u64, u8)>,
    rooms: &mut Vec<TopUpSlot>,
    attempts: u32,
) -> usize {
    let mut freed = 0usize;
    pending.retain_mut(|p| match p.ack.try_recv() {
        Ok(ExtendOutcome::Held) => false,
        Ok(ExtendOutcome::Refused) => {
            p.forget(&p.offered);
            for instrument in &p.offered {
                if sent.remove(&contract_identity(instrument)) {
                    freed = freed.saturating_add(1);
                }
            }
            warn!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                attempts,
                offered = p.offered.len(),
                source = "topup_ack_refused",
                "a live connection REFUSED a late top-up it had queued — those contracts \
                 are un-marked and will be offered to a connection with room on the next \
                 attempt"
            );
            false
        }
        Ok(ExtendOutcome::Truncated { not_held }) => {
            p.forget(&not_held);
            rooms.push((p.tx.clone(), not_held.len()));
            for instrument in &not_held {
                if sent.remove(&contract_identity(instrument)) {
                    freed = freed.saturating_add(1);
                }
            }
            warn!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                attempts,
                offered = p.offered.len(),
                not_held = not_held.len(),
                source = "topup_ack_truncated",
                "a live connection ran out of wire budget part-way through a late top-up — \
                 the tail it never sent is un-marked and will be re-offered on the next \
                 attempt (the guard dedups anything it already holds, so this cannot \
                 double-subscribe)"
            );
            false
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => true,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            p.forget(&p.offered);
            for instrument in &p.offered {
                if sent.remove(&contract_identity(instrument)) {
                    freed = freed.saturating_add(1);
                }
            }
            warn!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                attempts,
                offered = p.offered.len(),
                source = "topup_ack_lost",
                "a live connection task ended before answering a late top-up — nothing \
                 from that chunk reached the wire, so it is un-marked for the next attempt"
            );
            false
        }
    });
    freed
}

/// A live socket's command channel and the instrument slots free on it.
pub type TopUpSlot = (Sender<LiveSubscriptionCommand>, usize);

/// Gives back the room a truncated top-up did not use. Without it the re-offer
/// met a figure thousands below what the socket really had free.
///
/// The room goes to the `live_topups` entry of the same channel, or to the spot
/// socket's own figure while the overflow has not claimed it; a spot socket the
/// overflow filled exactly has no live entry yet, so one is added.
pub(super) fn return_rooms(
    rooms: Vec<TopUpSlot>,
    spot_topup: &mut Option<TopUpSlot>,
    spot_topup_used: bool,
    live_topups: &mut Vec<TopUpSlot>,
) {
    for (tx, unused) in rooms {
        if let Some((_, room)) = live_topups.iter_mut().find(|(l, _)| l.same_channel(&tx)) {
            *room = room.saturating_add(unused);
        } else if let Some((spot, spare)) = spot_topup.as_mut()
            && spot.same_channel(&tx)
        {
            if spot_topup_used {
                live_topups.push((tx, unused));
            } else {
                *spare = spare.saturating_add(unused);
            }
        }
    }
}

/// The clock the attach judges its fixed times by (09:12, 09:30, 10:00, the
/// close).
///
/// Those times are a regular day's. A Muhurat session can open at 14:05 or
/// 18:00, and until 2026-12-24 the attach had stopped looking for stock prices
/// long before such a session had one, so it subscribed no stock option all
/// day. On such a day this clock is moved so the session's first second reads
/// 09:00:00 and its end reads the hard stop; every rule then keeps its place
/// relative to the open. On any other day it IS the wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachClock {
    /// Start and end of a session that does not open in the regular morning.
    session: Option<(u32, u32)>,
}

impl AttachClock {
    /// `special` is the day's Muhurat or drill session (IST seconds of day),
    /// `trading_day` whether the day also holds a regular one, whose hours the
    /// special session then follows. A session that opens by 09:15 keeps the
    /// regular times.
    pub(crate) fn for_day(special: Option<(u32, u32)>, trading_day: bool, now_ist: u32) -> Self {
        Self {
            session: special.filter(|&(start, end)| {
                u64::from(start) > CONTINUOUS_SESSION_START_SECS_OF_DAY_IST
                    && start < end
                    && (!trading_day || now_ist >= DEPTH_ATTACH_HARD_STOP_IST_SECS)
            }),
        }
    }

    /// Today's clock, by the installed calendar. O(1).
    // TEST-EXEMPT: thin wall-clock wrapper over `AttachClock::for_day`
    pub(crate) fn today() -> Self {
        let day = chrono::Utc::now()
            .with_timezone(&tickvault_common::trading_calendar::ist_offset())
            .date_naive();
        Self::for_day(
            tickvault_common::market_hours::installed_muhurat_session_secs(day),
            tickvault_common::market_hours::installed_calendar_session_day(day)
                .is_some_and(|d| d.trading),
            ist_second_of_day_now(),
        )
    }

    /// [`Self::today`] for an attach that starts now; a moved clock is logged,
    /// because the times in the attach's own lines are then read from it.
    pub(super) fn for_attach() -> Self {
        let clock = Self::today();
        if let Some((session_start_ist, session_end_ist)) = clock.session {
            info!(
                session_start_ist,
                session_end_ist,
                "contract attach follows today's special session: its lines give the time as if \
                 that session opened at 09:00"
            );
        }
        clock
    }

    /// Whether the clock is moved.
    // TEST-EXEMPT: trivial const getter covered by AttachClock tests
    pub(crate) const fn is_special(self) -> bool {
        self.session.is_some()
    }

    /// The attach's reading of wall-clock second `ist`. Never goes backwards.
    pub(super) fn at(self, ist: u32) -> u32 {
        /// The last attempt before the hard stop is the one inside its last
        /// poll, so that much of the session's end is kept in step with it.
        const LAST_POLL_SECS: u32 = DEPTH_ATTACH_RETRY_SECS as u32;
        const OPENS: u32 = tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST;
        let Some((start, end)) = self.session else {
            return ist;
        };
        if ist.saturating_add(LAST_POLL_SECS) >= end {
            return DEPTH_ATTACH_HARD_STOP_IST_SECS
                .saturating_add(ist)
                .saturating_sub(end);
        }
        // Capped so a session longer than a regular day does not stop early.
        ist.saturating_add(OPENS)
            .saturating_sub(start)
            .min(DEPTH_ATTACH_HARD_STOP_IST_SECS - LAST_POLL_SECS - 1)
    }

    /// The attach's reading of the time now.
    // TEST-EXEMPT: thin wall-clock wrapper over `AttachClock::at`
    pub(crate) fn now(self) -> u32 {
        self.at(ist_second_of_day_now())
    }
}

/// Whether today's contract file is on disk with contracts in it. Asked once a
/// minute after the attach gave up on it: the daily job retries all day, and
/// until 2026-12-24 a file that landed after 10:00 was never looked at again,
/// so the day had no option. Cold: one failed open while the file is missing.
pub(super) fn contract_file_landed(date_ist: &str) -> bool {
    let landed = crate::dhan_contract_universe::read_contract_artifact(date_ist)
        .is_ok_and(|rows| !rows.is_empty());
    if landed {
        info!(
            date_ist,
            "today's contract file is here after the attach gave up on it: choosing the option \
             contracts now"
        );
    }
    landed
}

/// Longest the attach keeps running only to settle late contracts: an
/// acknowledgement still to come, or contracts left over while a slot is free.
const LATE_SETTLE_WAIT_SECS: u64 = 180;
const LATE_SETTLE_WAIT: Duration = Duration::from_secs(LATE_SETTLE_WAIT_SECS);

/// How long after its own start an attach keeps looking for late prices. A
/// restart after 09:30 is past the wall-clock cutoff on its first attempt, so
/// one look at missing prices decided the whole day.
const LATE_CHASE_AFTER_START_SECS: u32 = 900;

/// The IST second until which stocks with no price yet are waited for.
pub(super) fn late_chase_until(attach_started_ist: u32) -> u32 {
    CONTRACT_TOPUP_CUTOFF_IST_SECS
        .max(attach_started_ist.saturating_add(LATE_CHASE_AFTER_START_SECS))
}

/// Whether unpriced MCX commodity option underlyings should keep slow-polling
/// for their front-month `FUTCOM` price (Wave 48 C1).
///
/// Decoupled from NSE's `09:30` [`CONTRACT_TOPUP_CUTOFF_IST_SECS`] because MCX
/// trades continuously through `23:30` summer / `23:55` winter IST (or the
/// Muhurat special-session close), so an MCX commodity that first trades after
/// `09:30` still attaches instead of being abandoned at the NSE cutoff.
/// Pure, O(1).
#[must_use]
pub fn should_chase_mcx(
    commodity_without_spot: usize,
    now_ist: u32,
    contract_hard_stop_ist: u32,
) -> bool {
    commodity_without_spot > 0 && !is_last_attempt_before(now_ist, contract_hard_stop_ist)
}

/// Effective contract-pool room (`Sockets 1..4`) for the initial dial that
/// preserves headroom for late-priced MCX `OPTFUT` chains by shifting pure-NSE
/// overflow onto Socket 0's idle `spot_spare` slots (Wave 48 C1).
///
/// Socket 0 is strictly NSE CAS isolated and may never accept
/// `ExchangeSegment::McxComm`. Without headroom, a morning boot with unpriced
/// MCX option underlyings fills Sockets 1..4 to 20,000/20,000 while leaving
/// thousands of idle slots on Socket 0, starving late MCX `OPTFUT` chains when
/// their `FUTCOM` prints arrive.
///
/// Clamped so Socket 0 overflow (`total_contracts - result`) NEVER exceeds
/// `spot_spare`, the result is at least `mcx_contracts.min(pool_room)` so
/// already-priced MCX contracts are NEVER dropped by
/// `partition_contracts_for_pool_and_socket0_overflow`, and the result NEVER
/// exceeds `pool_room`. Pure, O(1).
#[must_use]
pub fn pool_room_with_mcx_headroom(
    pool_room: usize,
    spot_spare: usize,
    total_contracts: usize,
    mcx_contracts: usize,
    mcx_unpriced_underlyings: usize,
) -> usize {
    if mcx_unpriced_underlyings == 0 || spot_spare == 0 {
        return pool_room;
    }
    let mcx_late_headroom =
        mcx_unpriced_underlyings.saturating_mul(super::MAX_CONTRACTS_PER_LATE_UNDERLYING);
    let desired_pool = pool_room.saturating_sub(mcx_late_headroom);
    let min_pool_for_spot_cap = total_contracts.saturating_sub(spot_spare);
    desired_pool
        .max(min_pool_for_spot_cap)
        .max(mcx_contracts)
        .min(pool_room)
}

/// Unused Socket 0 spare slots available for initial pure-NSE overflow. Pure, O(1).
pub(super) fn spot_spare(spot_topup: Option<&TopUpSlot>, spot_topup_used: bool) -> usize {
    if spot_topup_used {
        0
    } else {
        spot_topup.map_or(0, |(_, spare)| *spare)
    }
}

/// Honest free-slot check for settling late owed contracts (Wave 48 C1):
/// Socket 0 (`spot_topup`, whether unused or already moved into `live_topups`
/// via `spot_topup_used`) may NEVER hold `ExchangeSegment::McxComm`, so its
/// spare room counts ONLY when at least one owed contract is non-MCX (or when
/// the current selection is empty because the artifact was unreadable).
/// Pure, O(selection + sockets).
#[must_use]
pub fn has_usable_free_slots(
    selection: &[SubscribeInstrument],
    sent: &HashSet<(u64, u8)>,
    live_topups: &[TopUpSlot],
    spot_topup: Option<&TopUpSlot>,
    spot_topup_used: bool,
    main_feed_connections_used: usize,
) -> bool {
    let is_spot = |tx: &Sender<LiveSubscriptionCommand>| {
        spot_topup.is_some_and(|(spot_tx, _)| tx.same_channel(spot_tx))
    };
    let pool_has_room = live_topups
        .iter()
        .any(|(tx, room)| *room > 0 && !is_spot(tx))
        || widen_pool_room(main_feed_connections_used) > 0;
    if pool_has_room {
        return true;
    }
    let has_non_mcx_owed = selection.is_empty()
        || selection.iter().any(|inst| {
            inst.segment != tickvault_common::types::ExchangeSegment::McxComm
                && !sent.contains(&contract_identity(inst))
        });
    if !has_non_mcx_owed {
        return false;
    }
    if spot_topup_used {
        live_topups
            .iter()
            .any(|(tx, room)| *room > 0 && is_spot(tx))
    } else {
        spot_topup.is_some_and(|(_, spare)| *spare > 0)
    }
}

/// Whether this attempt must finish before `hard_stop_ist` because the next
/// poll would land on or past it. Pure, O(1).
pub(super) fn is_last_attempt_before(now_ist: u32, hard_stop_ist: u32) -> bool {
    u64::from(now_ist).saturating_add(preopen_retry_secs(now_ist)) >= u64::from(hard_stop_ist)
}

/// Whether this attempt must finish because the next one would land on the NSE
/// hard stop, whose arm reports an unfinished attach and skips the normal
/// finish (an app restarted after the close would log a false error every
/// evening).
pub(super) fn is_last_attempt(now_ist: u32) -> bool {
    is_last_attempt_before(now_ist, DEPTH_ATTACH_HARD_STOP_IST_SECS)
}

/// MCX Choice B contract-chase hard stop on `date` (`23:30` summer / `23:55`
/// winter IST; Wave 47 RT2-F4). Pure, O(1).
pub(super) fn mcx_attach_hard_stop_ist_secs(date: chrono::NaiveDate) -> u32 {
    tickvault_common::session_window::mcx_close_secs_of_day_ist(date)
}

/// Effective hard stop for contract attach / late top-up chase (Wave 47 RT2-F4):
/// - Special-session clock (Muhurat/drill) keeps `DEPTH_ATTACH_HARD_STOP_IST_SECS`
///   because [`AttachClock::at`] already maps that session's close to it.
/// - Regular days extend contract chase past NSE's `15:45 IST` depth stop to
///   `mcx_close_secs_of_day_ist(date)` (`23:30` summer / `23:55` winter IST) so
///   an evening restart chases late-priced MCX `OPTFUT` chains cleanly. Pure, O(1).
pub(super) fn effective_contract_hard_stop_ist_secs(
    clock: AttachClock,
    date: chrono::NaiveDate,
) -> u32 {
    if clock.is_special() || !tickvault_common::market_hours::mcx_subscription_enabled() {
        DEPTH_ATTACH_HARD_STOP_IST_SECS
    } else {
        DEPTH_ATTACH_HARD_STOP_IST_SECS.max(mcx_attach_hard_stop_ist_secs(date))
    }
}

/// True after NSE's `15:45 IST` depth hard stop on a non-special day so an
/// evening restart cleanly skips NSE depth (`depth_done = true`, zero false
/// error) while keeping MCX contract attach/top-up active until MCX close
/// (Wave 47 RT2-F4). Pure, O(1).
pub const fn should_skip_nse_depth_after_close(now_ist: u32, is_special_clock: bool) -> bool {
    !is_special_clock && now_ist >= DEPTH_ATTACH_HARD_STOP_IST_SECS
}

/// Lock-free set of non-nearest NIFTY/BANKNIFTY option keys published by the
/// latest contract selection (Wave 53 Quote 73) so `LiveIngest::seed` and
/// `step_seed` mark them `far_expiry` in `TickGapDetector` with strictly zero
/// hot-path allocations (DHAT `dhat_idle_seed_step` verified: empty reads only
/// perform one `AtomicBool::load(Acquire)` and never touch `OnceLock`/`ArcSwap`).
#[cfg(not(test))]
static FAR_EXPIRY_OPTION_KEYS_NON_EMPTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(not(test))]
static FAR_EXPIRY_OPTION_KEYS: std::sync::OnceLock<arc_swap::ArcSwap<HashSet<(u64, u8)>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
thread_local! {
    static FAR_EXPIRY_OPTION_KEYS_NON_EMPTY: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static FAR_EXPIRY_OPTION_KEYS: arc_swap::ArcSwap<HashSet<(u64, u8)>> =
        arc_swap::ArcSwap::from_pointee(HashSet::new());
}

pub(crate) fn set_far_expiry_option_keys(keys: &[SubscribeInstrument]) {
    let non_empty = !keys.is_empty();
    #[cfg(not(test))]
    {
        if non_empty || FAR_EXPIRY_OPTION_KEYS.get().is_some() {
            let set = keys
                .iter()
                .map(|k| (k.security_id, k.segment.binary_code()))
                .collect();
            FAR_EXPIRY_OPTION_KEYS
                .get_or_init(|| arc_swap::ArcSwap::from_pointee(HashSet::new()))
                .store(Arc::new(set));
        }
        FAR_EXPIRY_OPTION_KEYS_NON_EMPTY.store(non_empty, std::sync::atomic::Ordering::Release);
    }
    #[cfg(test)]
    {
        let set: HashSet<(u64, u8)> = keys
            .iter()
            .map(|k| (k.security_id, k.segment.binary_code()))
            .collect();
        FAR_EXPIRY_OPTION_KEYS.with(|slot| slot.store(Arc::new(set)));
        FAR_EXPIRY_OPTION_KEYS_NON_EMPTY.with(|flag| flag.set(non_empty));
    }
}

#[must_use]
pub(crate) fn far_expiry_option_keys() -> Option<arc_swap::Guard<Arc<HashSet<(u64, u8)>>>> {
    #[cfg(not(test))]
    {
        if !FAR_EXPIRY_OPTION_KEYS_NON_EMPTY.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        FAR_EXPIRY_OPTION_KEYS.get().map(arc_swap::ArcSwapAny::load)
    }
    #[cfg(test)]
    {
        if !FAR_EXPIRY_OPTION_KEYS_NON_EMPTY.with(std::cell::Cell::get) {
            return None;
        }
        Some(FAR_EXPIRY_OPTION_KEYS.with(arc_swap::ArcSwapAny::load))
    }
}

#[must_use]
pub(crate) fn is_far_expiry_option_key(security_id: u64, segment_code: u8) -> bool {
    far_expiry_option_keys().is_some_and(|keys| keys.contains(&(security_id, segment_code)))
}

/// Lock-free set of subscribed active MCX `FUTCOM` security IDs whose live
/// `MCX_COMM` ticks feed `SpotPriceStore` for Tier-4 MCX `OPTFUT` ATM ±25
/// selection and option-chain Greeks. `OPTFUT` option legs are strictly
/// excluded so option premiums never price a commodity underlying.
#[cfg(not(test))]
static MCX_FUTCOM_SPOT_IDS: std::sync::LazyLock<
    arc_swap::ArcSwap<std::collections::HashSet<u64, ahash::RandomState>>,
> = std::sync::LazyLock::new(|| {
    arc_swap::ArcSwap::from_pointee(std::collections::HashSet::with_hasher(
        ahash::RandomState::default(),
    ))
});

#[cfg(test)]
thread_local! {
    static MCX_FUTCOM_SPOT_IDS: arc_swap::ArcSwap<
        std::collections::HashSet<u64, ahash::RandomState>,
    > = arc_swap::ArcSwap::from_pointee(std::collections::HashSet::with_hasher(
        ahash::RandomState::default(),
    ));
}

/// Publishes the active subscribed MCX `FUTCOM` security IDs into the
/// lock-free hot-path spot-recording set. Filters out zero IDs. Cold path,
/// O(ids).
pub(crate) fn set_mcx_futcom_spot_ids(ids: &[u64]) {
    let mut set = std::collections::HashSet::with_capacity_and_hasher(
        ids.len(),
        ahash::RandomState::default(),
    );
    for &id in ids {
        if id != 0 {
            set.insert(id);
        }
    }
    #[cfg(not(test))]
    MCX_FUTCOM_SPOT_IDS.store(Arc::new(set));
    #[cfg(test)]
    MCX_FUTCOM_SPOT_IDS.with(|slot| slot.store(Arc::new(set)));
}

/// True iff `security_id` is a subscribed active MCX `FUTCOM` contract whose
/// `MCX_COMM` LTP updates `SpotPriceStore`. Lock-free O(1) lookup, zero heap
/// allocations on the hot tick drain path.
#[inline]
pub(super) fn is_mcx_futcom_spot_id(security_id: u64) -> bool {
    #[cfg(not(test))]
    {
        security_id != 0 && MCX_FUTCOM_SPOT_IDS.load().contains(&security_id)
    }
    #[cfg(test)]
    {
        security_id != 0 && MCX_FUTCOM_SPOT_IDS.with(|slot| slot.load().contains(&security_id))
    }
}

/// How long the attach sleeps before its next attempt.
///
/// Until 2026-12-24 the quick check stopped at exactly 09:15:00, when the last
/// stocks get their first price: 28 stocks priced at the open that day waited
/// for the 09:16 look, and their 2,788 options missed the first minute. The
/// quick check now goes on while a stock has no price, until 09:30 or for
/// fifteen minutes after a midday start.
pub(super) fn attach_retry_secs(
    now_ist: u32,
    attach_started_ist: u32,
    stocks_without_price: usize,
) -> u64 {
    let usual = preopen_retry_secs(now_ist);
    let chasing = stocks_without_price > 0
        && now_ist >= tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST
        && now_ist < late_chase_until(attach_started_ist);
    if chasing {
        usual.min(DEPTH_ATTACH_PREOPEN_RETRY_SECS)
    } else {
        usual
    }
}

/// Logs the morning wait for stock prices once when it starts and once when it
/// ends. It is normal every trading day, so it carries no error code: until
/// 2026-12-24 it logged about 60 warnings a morning under the code of the real
/// "contracts are missing" fault.
#[derive(Default)]
pub(super) struct PriceWait {
    waiting: bool,
}

impl PriceWait {
    /// Returns whether a line was logged.
    pub(super) fn note(
        &mut self,
        pending: bool,
        attempts: u32,
        contracts: &ContractSelection,
    ) -> bool {
        if pending == self.waiting {
            return false;
        }
        self.waiting = pending;
        if pending {
            info!(
                attempts,
                contracts = contracts.instruments.len(),
                underlyings_without_spot = contracts.underlyings_without_spot,
                atm_window_reason = contracts.atm_window_reason,
                "contract attach is waiting for stock prices: too few stocks have one yet to \
                 centre their options. It looks again every few seconds and stops waiting at \
                 09:12, when whatever has a price is subscribed"
            );
        } else {
            info!(
                attempts,
                underlyings_without_spot = contracts.underlyings_without_spot,
                "contract attach stopped waiting for stock prices"
            );
        }
        true
    }
}

/// Why late contracts found no socket, as a `source` label and a sentence.
pub(super) fn late_refusal_cause(slots: &[TopUpSlot]) -> (&'static str, &'static str) {
    if slots.is_empty() {
        (
            "late_no_channel",
            "no live connection ever registered a top-up channel — a WIRING failure, not a \
             capacity one: the contract half reported done without leaving a sender behind",
        )
    } else if slots.iter().any(|(_, room)| *room > 0) {
        (
            "late_channel_busy",
            "a live connection with free slots would not take the subscribe (its command \
             channel was full) — NOT a capacity limit; the next attempt offers them again",
        )
    } else {
        (
            "late_no_slot",
            "every main-feed connection is at its cap: either the authorized universe no longer \
             fits the 5 x 5,000 budget, or an 805 or a refused dial left a connection unopened",
        )
    }
}

/// Stock names put on the finish line; the count is always whole.
const MISSING_STOCKS_NAMED: usize = 20;

/// The finish line's names, or `None` when nothing is missing.
pub(super) fn missing_at_finish(
    contracts_missing: usize,
    contracts: &ContractSelection,
) -> Option<String> {
    if contracts_missing == 0 && contracts.stocks_without_spot.is_empty() {
        return None;
    }
    let named = contracts
        .stocks_without_spot
        .len()
        .min(MISSING_STOCKS_NAMED);
    Some(contracts.stocks_without_spot[..named].join(","))
}

/// Says loudly, once, that the attach finished with something missing: a
/// contract that is not subscribed, or a whole stock that never got a price.
/// The second kind is in no count of contracts, so a finish with whole stocks
/// absent read as 0 missing until 2026-12-24. Log only. Quiet outside a trading
/// session, where nothing prices.
pub(super) fn report_missing_at_finish(
    attempts: u32,
    contracts_missing: usize,
    contracts: &ContractSelection,
) {
    let Some(first_stocks) = missing_at_finish(contracts_missing, contracts) else {
        return;
    };
    if AttachClock::today().now() >= DEPTH_ATTACH_HARD_STOP_IST_SECS
        || !crate::dhan_live_universe::market_opens_today()
    {
        return;
    }
    error!(
        code = ErrorCode::WsGapSubscriptionBatching.code_str(),
        source = "late_attach_finished_short",
        attempts,
        contracts_missing,
        stocks_without_price = contracts.stocks_without_spot.len(),
        first_stocks = %first_stocks,
        "the contract subscribe finished SHORT: these contracts, and every option of the stocks \
         that never got a price, are not recorded today"
    );
}

/// Bounds the wait for late contracts to settle, so a socket that never
/// answers cannot keep the attach alive.
#[derive(Default)]
pub(super) struct SettleWait {
    since: Option<Instant>,
}

impl SettleWait {
    /// Whether to run another attempt. The clock starts at the first unsettled
    /// attempt and starts over on `progress` (a socket answered, or a new
    /// top-up went out), so the newest top-up always gets the whole wait.
    pub(super) fn keep_waiting(&mut self, unsettled: bool, progress: bool, now: Instant) -> bool {
        if !unsettled || progress {
            self.since = None;
        }
        if !unsettled {
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.saturating_duration_since(since) < LATE_SETTLE_WAIT
    }
}

/// Opens main-feed connections nobody has dialed yet for late contracts the
/// live sockets could not take. Returns how many contracts were planned.
///
/// The first dial packs, so a dial of 15,000 contracts or fewer (a restart, or
/// a morning when few stocks had a price) leaves whole connections unopened,
/// and until 2026-12-24 nothing in the late path could open one: the rest was
/// refused as "at its cap". Same rules as the spot-list widen: never after an
/// 805, never past five connections, and the slots are charged when planned.
fn open_sockets_for_late_contracts(
    rest: &[SubscribeInstrument],
    ctx: &mut WidenCtx<'_>,
    sent: &mut HashSet<(u64, u8)>,
    pool_dialed: &mut HashSet<(u64, u8)>,
    live: &mut Vec<TopUpSlot>,
    attempts: u32,
) -> usize {
    let room = widen_pool_room(*ctx.main_feed_connections_used);
    let to_pool = &rest[..rest.len().min(room)];
    if to_pool.is_empty() {
        return 0;
    }
    let Some(frame_tx) = ctx.frame_weak.upgrade() else {
        warn!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            attempts,
            waiting = to_pool.len(),
            "late contracts: the frame ring has closed, so no new connection is dialed"
        );
        return 0;
    };
    let plan = match build_feed_stack_plan(&mut *ctx.pool, Instant::now(), to_pool, &[], &[]) {
        Ok(plan) => plan,
        Err(err) => {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                ?err,
                attempts,
                waiting = to_pool.len(),
                "late contracts: planning new connections was refused, retrying next attempt"
            );
            return 0;
        }
    };
    let planned = plan.connections.len();
    let dialed = dial_planned_connections(
        plan,
        DialContext {
            pool: &mut *ctx.pool,
            client_id: ctx.client_id,
            spill: ctx.spill,
            frame_tx: &frame_tx,
            main_feed_budget: ctx.main_feed_budget,
            depth_budget: ctx.depth_budget,
            depth200_budget: ctx.depth200_budget,
            ws_audit_tx: Some(ctx.ws_audit_tx),
            out_topups: Some(live),
            out_depth_commands: None,
            instance_lock_held: ctx.instance_lock_held,
            subscribe_reconcile: ctx.subscribe_reconcile,
        },
    );
    report_dial_shortfall(DIAL_HALF_MAIN_FEED, planned, dialed, attempts);
    // `planned`, not `dialed`: `admit` spent the slots when it planned.
    *ctx.main_feed_connections_used = ctx.main_feed_connections_used.saturating_add(planned);
    for instrument in to_pool {
        sent.insert(contract_identity(instrument));
        pool_dialed.insert(contract_identity(instrument));
    }
    info!(
        attempts,
        contracts = to_pool.len(),
        planned,
        dialed,
        "late contracts opened connections the first dial had left unused"
    );
    to_pool.len()
}

/// One late-contract attempt's figures.
pub struct LateAttempt {
    pub attempts: u32,
    /// The most contracts the attempt may add; more is price drift.
    pub budget: usize,
    /// Slots on main-feed connections not opened yet.
    pub unopened_room: usize,
    /// `live_shed::main_feed_socket_loss_state`: which sockets are down now.
    pub loss_word: u64,
}

/// What one attempt put on the wire, and how many it still owes.
#[derive(Default)]
pub struct LatePlacement {
    pub placed: Vec<SubscribeInstrument>,
    pub owed: usize,
}

/// Takes the sockets that are down now (parked for 805, or between two dials)
/// out of `live`, for the caller to offer last.
///
/// A down socket's task still accepts one command and applies it only when the
/// socket is back, five minutes later at the earliest after an 805, so a
/// contract offered to it first stayed dark while a live socket had room. It
/// is offered last, not never: with no other room, a late subscribe is better
/// than none. Takes nothing when every socket is down and `other_room` (spot
/// socket, unopened connections) is 0: there is nothing to prefer.
fn take_down_sockets(
    live: &mut Vec<TopUpSlot>,
    reconcile: Option<&Arc<crate::subscribe_reconcile::SubscribeReconcile>>,
    loss_word: u64,
    other_room: usize,
) -> Vec<TopUpSlot> {
    let Some(book) = reconcile else {
        return Vec::new();
    };
    let is_down = |slot: &TopUpSlot| book.is_socket_down(&slot.0, loss_word);
    if other_room == 0 && live.iter().all(is_down) {
        return Vec::new();
    }
    let (down, up): (Vec<_>, Vec<_>) = std::mem::take(live).into_iter().partition(is_down);
    *live = up;
    down
}

/// Places late contracts: live contract sockets, then connections nobody has
/// opened, then the spot socket, then contract sockets that are down now.
///
/// The spot socket comes after them because the backup copies can go nowhere else
/// (scope lock 2026-10-02: they take only slots contracts do not need). `spot`
/// is `None` once the first overflow used that socket: its remainder is then
/// already in `live`, and offering it twice would double-count the room.
///
/// Wave 48 C1: stable-partitions `wanted` so `ExchangeSegment::McxComm` is
/// offered to `live` (Pass 1) and `open` (Pass 2) BEFORE non-MCX contracts,
/// spilling non-MCX remainder onto NSE-only Socket 0 (`spot`, Pass 3), and
/// explicitly increments `TOPUP_REFUSED_COUNTER{reason="no_slot"}` if any MCX
/// contract still remains unplaced when no earlier pass reported `no_slot`.
///
/// `open` dials unopened connections for what it is given and marks it `sent`.
/// O(selection), at most four passes, cold.
pub fn place_late_contracts_in_order(
    selection: &[SubscribeInstrument],
    sent: &mut HashSet<(u64, u8)>,
    pending: &mut Vec<PendingTopUp>,
    live: &mut Vec<TopUpSlot>,
    spot: Option<&mut TopUpSlot>,
    at: &LateAttempt,
    reconcile: Option<&Arc<crate::subscribe_reconcile::SubscribeReconcile>>,
    open: impl FnOnce(&[SubscribeInstrument], &mut HashSet<(u64, u8)>, &mut Vec<TopUpSlot>) -> usize,
) -> LatePlacement {
    let raw_wanted = widen_delta(selection, sent);
    if raw_wanted.is_empty() {
        return LatePlacement::default();
    }
    // Wave 48 C1: stable-partition so `McxComm` contracts get priority on
    // contract-pool sockets (`live`, Pass 1) and newly-opened pool sockets
    // (`open`, Pass 2), while non-MCX contracts can spill onto Socket 0 (`spot`,
    // Pass 3) which is strictly NSE CAS isolated.
    let (mut wanted, non_mcx_wanted_vec): (Vec<_>, Vec<_>) = raw_wanted
        .into_iter()
        .partition(|inst| inst.segment == tickvault_common::types::ExchangeSegment::McxComm);
    let non_mcx_wanted = non_mcx_wanted_vec.len();
    wanted.extend(non_mcx_wanted_vec);

    // Wave 47 RT2-F4: Socket 0 (`spot`) is strictly NSE CAS isolated and may
    // never accept `ExchangeSegment::McxComm`, so only non-MCX contracts count
    // against Socket 0's usable room ahead of the contract sockets.
    let usable_spot_room = spot
        .as_ref()
        .map_or(0, |(_, room)| (*room).min(non_mcx_wanted));
    let other_room = at.unopened_room.saturating_add(usable_spot_room);
    let mut down = take_down_sockets(live, reconcile, at.loss_word, other_room);
    let down_room = down
        .iter()
        .fold(0usize, |sum, (_, room)| sum.saturating_add(*room));
    let still_ahead = other_room.saturating_add(down_room);
    let over_budget = wanted.len() > at.budget;
    let mut no_slot_reported = false;
    // With every socket down there is nothing to offer here, and an empty
    // list would be reported as a socket that never registered. The passes
    // below report what is left.
    if over_budget || !live.is_empty() || down.is_empty() {
        let placed_live = top_up_late_contracts_acked(
            &wanted,
            sent,
            live,
            pending,
            at.attempts,
            at.budget,
            still_ahead,
            reconcile,
        );
        if !over_budget
            && wanted
                .len()
                .saturating_sub(placed_live)
                .saturating_sub(still_ahead)
                > 0
        {
            no_slot_reported = true;
        }
    }
    if over_budget {
        // Refused whole, and reported, by the call above.
        live.append(&mut down);
        return LatePlacement::default();
    }
    let rest = widen_delta(&wanted, sent);
    if !rest.is_empty() && at.unopened_room > 0 {
        open(&rest, sent, live);
    }
    let rest = widen_delta(&wanted, sent);
    if let Some(slot) = spot {
        // Wave 47 RT2-F4: never place `ExchangeSegment::McxComm` onto Socket 0
        // (`spot_topup`) so Socket 0 stays 100% NSE CAS isolated.
        let non_mcx_rest: Vec<SubscribeInstrument> = rest
            .iter()
            .copied()
            .filter(|inst| inst.segment != tickvault_common::types::ExchangeSegment::McxComm)
            .collect();
        if !non_mcx_rest.is_empty() {
            let slot = std::slice::from_mut(slot);
            let budget = non_mcx_rest.len();
            top_up_late_contracts_acked(
                &non_mcx_rest,
                sent,
                slot,
                pending,
                at.attempts,
                budget,
                down_room,
                reconcile,
            );
        }
    }
    if !down.is_empty() {
        let rest = widen_delta(&wanted, sent);
        let budget = rest.len();
        let placed_down = top_up_late_contracts_acked(
            &rest,
            sent,
            &mut down,
            pending,
            at.attempts,
            budget,
            0,
            reconcile,
        );
        if rest.len().saturating_sub(placed_down) > 0 {
            no_slot_reported = true;
        }
        live.append(&mut down);
    }
    let (placed, owed): (Vec<_>, Vec<_>) = wanted
        .into_iter()
        .partition(|i| sent.contains(&contract_identity(i)));
    let unplaced_mcx = owed
        .iter()
        .filter(|i| i.segment == tickvault_common::types::ExchangeSegment::McxComm)
        .count();
    if unplaced_mcx > 0 && !no_slot_reported && at.unopened_room == 0 {
        metrics::counter!(TOPUP_REFUSED_COUNTER, "reason" => "no_slot").increment(1);
        error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "late_mcx_no_slot",
            attempts = at.attempts,
            unplaced_mcx,
            "late MCX contracts had no eligible contract-pool slot (Socket 0 is NSE-only) \
             — they are NOT subscribed this session"
        );
    }
    LatePlacement {
        placed,
        owed: owed.len(),
    }
}

/// [`place_late_contracts_in_order`] on the attach's own sockets, then makes
/// what was placed visible to the silence detector. Until 2026-12-24 a late
/// contract that never ticked was reported by nothing.
pub(super) fn place_late_contracts(
    selection: &[SubscribeInstrument],
    mut ctx: WidenCtx<'_>,
    sent: &mut HashSet<(u64, u8)>,
    pool_dialed: &mut HashSet<(u64, u8)>,
    pending: &mut Vec<PendingTopUp>,
    attempts: u32,
    budget: usize,
) -> LatePlacement {
    let at = LateAttempt {
        attempts,
        budget,
        unopened_room: widen_pool_room(*ctx.main_feed_connections_used),
        loss_word: main_feed_socket_loss_state(),
    };
    let reconcile = ctx.subscribe_reconcile;
    let mut live = std::mem::take(&mut *ctx.live_topups);
    let mut spot = ctx.spot_topup.take();
    // If Socket 0 overflow already moved Socket 0's leftover room into
    // `live_topups` (`spot_topup_used == true`), temporarily pull Socket 0 out
    // of `live` and offer it through `spot` so `place_late_contracts_in_order`
    // keeps `ExchangeSegment::McxComm` off Socket 0 in both states (RT2-F4).
    let mut extracted_used_spot: Option<(usize, TopUpSlot)> = if ctx.spot_topup_used {
        spot.as_ref().and_then(|(spot_tx, _)| {
            live.iter()
                .position(|(tx, _)| tx.same_channel(spot_tx))
                .map(|idx| (idx, live.remove(idx)))
        })
    } else {
        None
    };
    let offered_spot = if ctx.spot_topup_used {
        extracted_used_spot.as_mut().map(|(_, slot)| slot)
    } else {
        spot.as_mut()
    };
    let result = place_late_contracts_in_order(
        selection,
        sent,
        pending,
        &mut live,
        offered_spot,
        &at,
        reconcile,
        |rest, sent, live| {
            open_sockets_for_late_contracts(rest, &mut ctx, sent, pool_dialed, live, attempts)
        },
    );
    if let Some((idx, slot)) = extracted_used_spot {
        let insert_at = idx.min(live.len());
        live.insert(insert_at, slot);
    }
    *ctx.live_topups = live;
    *ctx.spot_topup = spot;
    if !result.placed.is_empty()
        && let Err(err) = ctx.seed_tx.try_send(result.placed.clone())
    {
        warn!(
            %err,
            count = result.placed.len(),
            "late contracts subscribed but could not be seeded into the silence detector: \
             one that never ticks is not reported"
        );
    }
    result
}

/// The live connections a widen may extend, spot connection first.
///
/// The boot spot connection's room is offered only while the contract overflow
/// has not claimed it (`spot_topup_used`); once it has, whatever it left is
/// already in `live_topups`, and offering it twice would double-count the room.
/// Returns the slots and whether slot 0 is the spot connection, so
/// [`write_back_widen_rooms`] can return each room to its owner.
pub(super) fn widen_slots(
    spot_topup: Option<&TopUpSlot>,
    spot_topup_used: bool,
    live_topups: &[TopUpSlot],
) -> (Vec<TopUpSlot>, bool) {
    let mut slots = Vec::with_capacity(live_topups.len().saturating_add(1));
    let spot_first = match spot_topup {
        Some((tx, spare)) if !spot_topup_used => {
            slots.push((tx.clone(), *spare));
            true
        }
        _ => false,
    };
    slots.extend(live_topups.iter().cloned());
    (slots, spot_first)
}

/// Return each slot's remaining room to where it came from, after
/// [`send_extend_chunks`] spent some of it.
pub(super) fn write_back_widen_rooms(
    slots: Vec<TopUpSlot>,
    spot_first: bool,
    spot_topup: &mut Option<TopUpSlot>,
    live_topups: &mut [TopUpSlot],
) {
    let mut rooms = slots.into_iter().map(|(_, room)| room);
    if spot_first && let (Some(room), Some((_, spare))) = (rooms.next(), spot_topup.as_mut()) {
        *spare = room;
    }
    for (room, (_, live_room)) in rooms.zip(live_topups.iter_mut()) {
        *live_room = room;
    }
}

/// Parses `YYYY-MM-DD` (the format returned by `dhan_universe::today_ist_date`),
/// falling back to the wall-clock IST date if malformed. Pure, O(1).
pub(super) fn parse_today_ist_date(today_date: &str) -> chrono::NaiveDate {
    chrono::NaiveDate::parse_from_str(today_date, "%Y-%m-%d").unwrap_or_else(|_| {
        let ist_secs = chrono::Utc::now().timestamp().saturating_add(i64::from(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
        ));
        chrono::DateTime::from_timestamp(ist_secs, 0)
            .map(|dt| dt.date_naive())
            .unwrap_or_else(|| chrono::DateTime::UNIX_EPOCH.date_naive())
    })
}

/// Segment-scoped catch-up seal cutoffs `(cutoff_non_mcx, cutoff_mcx)`
/// (Wave 47 RT1-#1 / RT3-C1).
///
/// Both segments start from the normal watermark-backed cutoff
/// `min(watermark, wall) - CATCHUP_LATENESS_MARGIN_SECS`. Outside WAL replay
/// with a live wall reading, each segment advances independently by
/// [`super::close_seal::ClosePlan::cutoff_for_segment`]:
/// - Non-MCX (`EXCHANGE_SEGMENT_NSE_FNO`) seals at `15:49:05 IST` (`16:45`
///   cutoff, or Muhurat end + longest bucket).
/// - MCX (`EXCHANGE_SEGMENT_MCX_COMM`) stays on `normal` at `15:49:05 IST`
///   (sparing live evening MCX bars) and seals at `23:34:05` summer /
///   `23:59:05` winter IST (`day_start + 86_400`, advancing `CATCHUP_PROGRESS`
///   so `brutex_export_boot` sees MCX finality at `23:36` / `00:01 D+1`).
/// - Past IST midnight (`00:00..00:35 D+1`) while `watermark` is still on Day
///   `D` (`wall_day > watermark_day`), preserves Day `D`'s midnight end
///   `(watermark_day + 1) * 86_400` so winter `00:00:05 D+1` sweeps never
///   rewind `CATCHUP_PROGRESS` before `brutex_export_boot` checks MCX finality
///   at `00:01 D+1`.
///
/// Pure, O(1), zero allocation.
pub(super) fn compute_segment_catch_up_cutoffs(
    close_plan: &super::close_seal::ClosePlan,
    drain_wall_secs: u32,
    watermark: u32,
    replaying_wal: bool,
) -> (u32, u32) {
    let clock = if drain_wall_secs == 0 {
        watermark
    } else {
        watermark.min(drain_wall_secs)
    };
    let normal = clock.saturating_sub(super::CATCHUP_LATENESS_MARGIN_SECS);
    if replaying_wal || drain_wall_secs == 0 {
        return (normal, normal);
    }
    let mut non_mcx = normal.max(close_plan.cutoff_for_segment(
        drain_wall_secs,
        watermark,
        tickvault_common::constants::EXCHANGE_SEGMENT_NSE_FNO,
    ));
    let mut mcx = normal.max(close_plan.cutoff_for_segment(
        drain_wall_secs,
        watermark,
        tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM,
    ));
    let secs_per_day = tickvault_common::constants::SECONDS_PER_DAY;
    let watermark_day = watermark / secs_per_day;
    let wall_day = drain_wall_secs / secs_per_day;
    let wall_day_start = wall_day.saturating_mul(secs_per_day);
    let wall_sod = drain_wall_secs.saturating_sub(wall_day_start);
    let prev_day_start = wall_day_start.saturating_sub(secs_per_day);
    if watermark > 0 && wall_day > watermark_day {
        let prev_day_start_wm = watermark_day.saturating_mul(secs_per_day);
        let prev_day_end = prev_day_start_wm.saturating_add(secs_per_day);
        if watermark
            >= prev_day_start_wm
                .saturating_add(tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST)
        {
            non_mcx = non_mcx.max(prev_day_end);
            mcx = mcx.max(prev_day_end);
        }
    } else if watermark > 0
        && wall_day > 0
        && wall_day == watermark_day
        && wall_sod < tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST
        && watermark
            >= prev_day_start.saturating_add(tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST)
        && normal < wall_day_start
    {
        // Winter MCX arrival-grace spillover (00:00..00:03 D+1) may advance
        // `watermark` into D+1 before any D+1 session opens; keep Day-D's
        // `86_400` (`wall_day_start`) floor intact so post-midnight sweeps
        // never rewind `CatchUpProgress` before the 00:01 D+1 export check.
        non_mcx = non_mcx.max(wall_day_start);
        mcx = mcx.max(wall_day_start);
    }
    (non_mcx, mcx)
}

impl super::LiveIngest {
    /// Segment-scoped lane-exit seal (Wave 47 RT3-C2):
    /// - When a segment's flag is `false` (still inside its live ingest
    ///   window), already-complete buckets are emitted via
    ///   [`Self::catch_up_seal`] and any still-open buckets for that segment
    ///   are withheld (never written truncated).
    /// - When a segment's flag is `true` (past that segment's session close),
    ///   all open buckets for that segment are force-sealed via
    ///   [`tickvault_trading::candles::MultiTfAggregator::force_seal_for_segments`]
    ///   through the same zero-drop [`super::route_catch_up_seal`] path.
    ///
    /// Restarting between `15:45` and `23:34/23:59 IST` passes
    /// `(seal_non_mcx = true, seal_mcx = false)` so closed NSE/BSE bars seal
    /// while live MCX bars are never force-sealed truncated.
    ///
    /// # Complexity
    /// O(slots × TF). COLD — once per lane exit, never per tick.
    pub fn seal_open_buckets_for_segments(
        &mut self,
        seal_non_mcx: bool,
        seal_mcx: bool,
    ) -> (u64, u64) {
        let mut total_emitted = 0u64;
        let mut total_dropped = 0u64;
        if !seal_non_mcx || !seal_mcx {
            let (catch_emitted, catch_dropped) = self.catch_up_seal();
            total_emitted = total_emitted.saturating_add(catch_emitted);
            total_dropped = total_dropped.saturating_add(catch_dropped);
        }
        if seal_non_mcx || seal_mcx {
            let sender = tickvault_storage::seal_writer_runner::global_seal_sender();
            let mut tally = super::SealTally::default();
            let bars = self.aggregator.force_seal_for_segments(
                seal_non_mcx,
                seal_mcx,
                |feed, security_id, segment_code, tf, state| {
                    super::route_catch_up_seal(
                        sender,
                        feed,
                        security_id,
                        segment_code,
                        tf,
                        state,
                        &mut tally,
                    );
                },
            );
            debug_assert!(
                tally.accounts_for(bars as u64),
                "every bar force_seal_for_segments produced must be accounted as emitted, rescued or dropped"
            );
            total_emitted = total_emitted.saturating_add(tally.emitted);
            total_dropped = total_dropped.saturating_add(tally.dropped);
            self.apply_seal_tally(tally);
        }
        if !seal_non_mcx || !seal_mcx {
            let (withheld, carries) = self.aggregator.withhold_open_buckets();
            if withheld > 0 || carries > 0 {
                warn!(
                    code = ErrorCode::WsGapConnectionState.code_str(),
                    seal_non_mcx,
                    seal_mcx,
                    withheld,
                    carries,
                    "candle fold: exiting during a live segment session, so {withheld} open \
                     bar(s) were not written and {carries} late-trade carr(ies) were dropped. \
                     Each bar is missing the trades after the exit, so it is left missing \
                     rather than written short."
                );
            }
        }
        (total_emitted, total_dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::types::ExchangeSegment;

    #[test]
    fn test_mcx_attach_hard_stop_and_depth_skip_decouple_evening_restart() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        let regular_clock = AttachClock::for_day(None, true, 17 * 3_600);
        assert!(!regular_clock.is_special());

        let summer_stop = effective_contract_hard_stop_ist_secs(regular_clock, summer);
        let winter_stop = effective_contract_hard_stop_ist_secs(regular_clock, winter);
        assert_eq!(summer_stop, 23 * 3_600 + 30 * 60);
        assert_eq!(winter_stop, 23 * 3_600 + 55 * 60);

        // At 17:00 IST on an evening restart: NSE depth skips cleanly while MCX chase stays alive.
        let at_1700 = 17 * 3_600;
        assert!(should_skip_nse_depth_after_close(at_1700, false));
        assert!(is_last_attempt(at_1700));
        assert!(!is_last_attempt_before(at_1700, summer_stop));
        assert!(!is_last_attempt_before(at_1700, winter_stop));

        // Before 15:45 IST, NSE depth is NOT skipped.
        assert!(!should_skip_nse_depth_after_close(
            DEPTH_ATTACH_HARD_STOP_IST_SECS - 1,
            false
        ));

        // Last attempt before MCX close terminates cleanly without false hard-stop error.
        let poll = u32::try_from(preopen_retry_secs(summer_stop)).expect("fits");
        assert!(!is_last_attempt_before(summer_stop - poll - 1, summer_stop));
        assert!(is_last_attempt_before(summer_stop - poll, summer_stop));
        assert!(is_last_attempt_before(winter_stop, winter_stop));

        // Muhurat special clock keeps DEPTH_ATTACH_HARD_STOP_IST_SECS and never skips special depth.
        let muhurat = AttachClock::for_day(Some((18 * 3_600, 19 * 3_600)), false, 17 * 3_600);
        assert!(muhurat.is_special());
        assert_eq!(
            effective_contract_hard_stop_ist_secs(muhurat, winter),
            DEPTH_ATTACH_HARD_STOP_IST_SECS
        );
        assert!(!should_skip_nse_depth_after_close(at_1700, true));
    }

    #[test]
    fn test_place_late_contracts_in_order_never_places_mcx_on_socket0() {
        let (live_tx, mut live_rx) = tokio::sync::mpsc::channel(8);
        let (spot_tx, mut spot_rx) = tokio::sync::mpsc::channel(8);

        // Contract socket (`live`) has 0 room; Socket 0 (`spot`) has 500 free slots.
        let mut live = vec![(live_tx, 0usize)];
        let mut spot = (spot_tx, 500usize);
        let selection = vec![
            SubscribeInstrument {
                security_id: 70_001,
                segment: ExchangeSegment::McxComm,
            },
            SubscribeInstrument {
                security_id: 70_002,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 70_003,
                segment: ExchangeSegment::McxComm,
            },
        ];
        let mut sent = HashSet::new();
        let mut pending = Vec::new();
        let at = LateAttempt {
            attempts: 1,
            budget: 100,
            unopened_room: 0,
            loss_word: 0,
        };
        let result = place_late_contracts_in_order(
            &selection,
            &mut sent,
            &mut pending,
            &mut live,
            Some(&mut spot),
            &at,
            None,
            |_, _, _| 0,
        );
        // Only the NSE contract may land on Socket 0; both MCX contracts stay off Socket 0.
        assert_eq!(result.placed.len(), 1);
        assert_eq!(result.placed[0].security_id, 70_002);
        assert_eq!(result.placed[0].segment, ExchangeSegment::NseFno);
        assert_eq!(result.owed, 2);
        assert_eq!(spot.1, 499);
        assert!(live_rx.try_recv().is_err());

        let cmd = spot_rx.try_recv().expect("Socket 0 received NSE top-up");
        let LiveSubscriptionCommand::Extend { more, .. } = cmd else {
            panic!("expected Extend command on Socket 0");
        };
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].segment, ExchangeSegment::NseFno);
        assert!(spot_rx.try_recv().is_err());

        // When a contract socket (`live`) DOES have room, MCX contracts place cleanly onto it.
        live[0].1 = 10;
        let second = place_late_contracts_in_order(
            &selection,
            &mut sent,
            &mut pending,
            &mut live,
            Some(&mut spot),
            &at,
            None,
            |_, _, _| 0,
        );
        assert_eq!(second.placed.len(), 2);
        assert_eq!(second.owed, 0);
        assert!(
            second
                .placed
                .iter()
                .all(|i| i.segment == ExchangeSegment::McxComm)
        );
        assert_eq!(live[0].1, 8);
        assert_eq!(spot.1, 499, "Socket 0 room untouched by MCX placement");
        assert!(spot_rx.try_recv().is_err());
        assert!(live_rx.try_recv().is_ok());
    }

    fn ticker_packet(security_id: u32, segment_code: u8, ltp: f32, ltt: u32) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[0] = 2;
        p[1] = 16;
        p[3] = segment_code;
        p[4..8].copy_from_slice(&security_id.to_le_bytes());
        p[8..12].copy_from_slice(&ltp.to_le_bytes());
        p[12..16].copy_from_slice(&ltt.to_le_bytes());
        p
    }

    fn fold_seg(
        ingest: &mut super::super::LiveIngest,
        security_id: u32,
        segment_code: u8,
        ltp: f32,
        ltt: u32,
        received_ist: u32,
    ) {
        let packet = ticker_packet(security_id, segment_code, ltp, ltt);
        let received_utc_secs =
            i64::from(received_ist) - tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
        let parsed = tickvault_core::parser::dispatcher::dispatch_frame(
            &packet,
            received_utc_secs * 1_000_000_000,
        )
        .expect("parse");
        let tickvault_core::parser::ParsedFrame::Tick(tick) = parsed else {
            panic!("expected tick");
        };
        let _ = ingest.ingest_tick(
            &tick,
            u64::from(received_ist),
            u64::from(received_ist) * 1_000,
        );
    }

    fn total_sealed(ingest: &super::super::LiveIngest) -> u64 {
        ingest.seals_emitted() + ingest.seals_dropped() + ingest.seals_rescued()
    }

    fn run_catch_up_sweep(ingest: &mut super::super::LiveIngest) {
        ingest.begin_catch_up_seal();
        while ingest.catch_up.is_some() {
            let _ = ingest.step_idle_work();
        }
    }

    /// Wave 47 RT3-C2: restarting between `15:45` and `23:34/23:59 IST` passes
    /// `(seal_non_mcx = true, seal_mcx = false)` so closed NSE bars force-seal
    /// while live MCX open buckets are withheld (never written truncated).
    #[test]
    fn test_seal_open_buckets_for_segments() {
        use tickvault_common::constants::{EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO};
        use tickvault_common::feed::Feed;
        use tickvault_storage::tick_persistence::TickWriter;
        use tickvault_trading::candles::TF_COUNT;

        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let day = tickvault_storage::ltt_correction::date_ist_day(summer);
        let day_start = u32::try_from(day * 86_400).expect("fits");
        let at = |h: u32, m: u32, s: u32| day_start + h * 3_600 + m * 60 + s;

        let make_pair = || {
            let mut ingest = super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
            ingest.close_plan = super::super::close_seal::ClosePlan::build(day, true, None);
            // Open NSE bar at 15:44:50 + open MCX bar at 15:45:50; wall at 15:46:00
            // (past NSE close 15:45, before 15:49:05 close seal, while MCX is live).
            fold_seg(
                &mut ingest,
                10_001,
                EXCHANGE_SEGMENT_NSE_FNO,
                100.0,
                at(15, 44, 50),
                at(15, 44, 50),
            );
            fold_seg(
                &mut ingest,
                20_001,
                EXCHANGE_SEGMENT_MCX_COMM,
                75_000.0,
                at(15, 45, 50),
                at(15, 45, 50),
            );
            ingest.note_wall_clock(i64::from(at(15, 46, 0)) * 1_000_000_000);
            ingest
        };

        // Case 1: evening restart `(true, false)` -> NSE sealed, MCX withheld.
        let mut evening = make_pair();
        let _ = evening.seal_open_buckets_for_segments(true, false);
        assert_eq!(
            total_sealed(&evening),
            TF_COUNT as u64,
            "closed NSE open buckets must force-seal while live MCX open buckets are withheld"
        );
        assert_eq!(
            evening.aggregator.force_seal_all(|_, _, _, _, _| {}),
            0,
            "withheld live MCX buckets must not remain open"
        );

        // Case 2: full close `(true, true)` -> both NSE and MCX sealed.
        let mut full_close = make_pair();
        let _ = full_close.seal_open_buckets_for_segments(true, true);
        assert_eq!(
            total_sealed(&full_close),
            (2 * TF_COUNT) as u64,
            "post-MCX exit must seal both NSE and MCX"
        );

        // Case 3: mid-day restart `(false, false)` -> neither open bar force-sealed.
        let mut midday = make_pair();
        let _ = midday.seal_open_buckets_for_segments(false, false);
        assert_eq!(
            total_sealed(&midday),
            0,
            "mid-session exit must withhold both open NSE and MCX bars"
        );
    }

    /// Wave 47 RT1-#1 / RT3-C1: per-segment close seal seals NSE at `15:49:05 IST`
    /// while sparing live MCX bars, then seals MCX at Choice B close (`23:34:05`
    /// summer / `23:59:05` winter) and keeps published `CATCHUP_PROGRESS` at
    /// `day_start + 86_400` even across IST midnight (`00:00:05 D+1`) so
    /// `brutex_export_boot` sees MCX finality at `23:36` / `00:01 D+1`.
    #[test]
    fn test_per_segment_close_seal_spares_mcx_at_154905_and_seals_at_choice_b_close() {
        use tickvault_common::constants::{EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO};
        use tickvault_common::feed::Feed;
        use tickvault_storage::tick_persistence::TickWriter;
        use tickvault_trading::candles::TF_COUNT;

        // 1. Summer day (`2026-07-15`, MCX closes 23:30, close seal 23:34:05).
        static SUMMER_PROGRESS: super::super::CatchUpProgress =
            super::super::CatchUpProgress::new();
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let s_day = tickvault_storage::ltt_correction::date_ist_day(summer);
        let s_start = u32::try_from(s_day * 86_400).expect("fits");
        let s_at = |h: u32, m: u32, s: u32| s_start + h * 3_600 + m * 60 + s;

        let mut ingest = super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
        ingest.catch_up_progress = &SUMMER_PROGRESS;
        ingest.close_plan = super::super::close_seal::ClosePlan::build(s_day, true, None);
        fold_seg(
            &mut ingest,
            11_001,
            EXCHANGE_SEGMENT_NSE_FNO,
            100.0,
            s_at(15, 44, 50),
            s_at(15, 44, 50),
        );
        fold_seg(
            &mut ingest,
            21_001,
            EXCHANGE_SEGMENT_MCX_COMM,
            75_000.0,
            s_at(15, 48, 50),
            s_at(15, 48, 50),
        );

        // At 15:49:05 IST: NSE seals (`16:45`), MCX stays open (`15:44:50`),
        // published floor = `16:45` (>= 16:15 NSE target, < 24:00 MCX target).
        ingest.note_wall_clock(i64::from(s_at(15, 49, 5)) * 1_000_000_000);
        let (c_nse, c_mcx) = ingest.catch_up_cutoffs();
        assert_eq!(c_nse, s_at(16, 45, 0));
        assert!(c_mcx < s_at(15, 48, 0), "MCX cutoff stays on live normal");
        run_catch_up_sweep(&mut ingest);
        assert_eq!(
            total_sealed(&ingest),
            TF_COUNT as u64,
            "only NSE sealed at 15:49:05; live MCX bar spared"
        );
        assert_eq!(
            SUMMER_PROGRESS.load().map(|(f, _)| f),
            Some(s_at(16, 45, 0))
        );

        // Evening MCX tick at 23:29:50, then summer close seal at 23:34:05 IST.
        fold_seg(
            &mut ingest,
            21_001,
            EXCHANGE_SEGMENT_MCX_COMM,
            75_200.0,
            s_at(23, 29, 50),
            s_at(23, 29, 50),
        );
        ingest.note_wall_clock(i64::from(s_at(23, 34, 5)) * 1_000_000_000);
        let (_, c_mcx_close) = ingest.catch_up_cutoffs();
        assert_eq!(c_mcx_close, s_start + 86_400);
        run_catch_up_sweep(&mut ingest);
        assert_eq!(
            SUMMER_PROGRESS.load().map(|(f, _)| f),
            Some(s_start + 86_400),
            "published floor advances to 86_400 so brutex_export_boot sees summer MCX finality at 23:36"
        );
        assert_eq!(
            ingest.aggregator.force_seal_all(|_, _, _, _, _| {}),
            0,
            "every MCX bucket sealed cleanly at 23:34:05"
        );

        // 2. Winter day (`2026-12-16`, MCX closes 23:55, close seal 23:59:05,
        //    brutex export checks finality at `00:01 D+1` after midnight).
        static WINTER_PROGRESS: super::super::CatchUpProgress =
            super::super::CatchUpProgress::new();
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        let w_day = tickvault_storage::ltt_correction::date_ist_day(winter);
        let w_start = u32::try_from(w_day * 86_400).expect("fits");
        let w_at = |h: u32, m: u32, s: u32| w_start + h * 3_600 + m * 60 + s;

        let mut w_ingest = super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
        w_ingest.catch_up_progress = &WINTER_PROGRESS;
        w_ingest.close_plan = super::super::close_seal::ClosePlan::build(w_day, true, None);
        fold_seg(
            &mut w_ingest,
            22_001,
            EXCHANGE_SEGMENT_MCX_COMM,
            76_000.0,
            w_at(23, 54, 50),
            w_at(23, 54, 50),
        );
        // 23:59:04 is still 1s before winter close seal.
        w_ingest.note_wall_clock(i64::from(w_at(23, 59, 4)) * 1_000_000_000);
        assert!(w_ingest.catch_up_cutoffs().1 < w_start + 86_400);
        // 23:59:05 fires winter MCX close seal -> floor = w_start + 86_400.
        w_ingest.note_wall_clock(i64::from(w_at(23, 59, 5)) * 1_000_000_000);
        run_catch_up_sweep(&mut w_ingest);
        assert_eq!(
            WINTER_PROGRESS.load().map(|(f, _)| f),
            Some(w_start + 86_400)
        );
        assert_eq!(w_ingest.aggregator.force_seal_all(|_, _, _, _, _| {}), 0);

        // 00:00:05 D+1 (after midnight, before 00:01 D+1 brutex export):
        // floor MUST NOT rewind below `w_start + 86_400`!
        w_ingest.note_wall_clock(i64::from(w_start + 86_405) * 1_000_000_000);
        run_catch_up_sweep(&mut w_ingest);
        assert_eq!(
            WINTER_PROGRESS.load().map(|(f, _)| f),
            Some(w_start + 86_400),
            "post-midnight 00:00:05 D+1 sweep must preserve Day-D 86_400 floor for 00:01 D+1 export"
        );
    }

    /// Wave 47 RT2-F6: `reset_ranking_daily` clears `MCX_FUTCOM_SPOT_IDS` so
    /// expired Day-T MCX `FUTCOM` IDs never bleed across IST midnight.
    #[test]
    fn test_reset_ranking_daily_clears_mcx_futcom_spot_ids() {
        use tickvault_common::feed::Feed;
        use tickvault_storage::tick_persistence::TickWriter;

        super::super::set_mcx_futcom_spot_ids(&[987_654]);
        assert!(super::super::is_mcx_futcom_spot_id(987_654));
        let mut ingest = super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
        ingest.reset_ranking_daily();
        assert!(
            !super::super::is_mcx_futcom_spot_id(987_654),
            "daily midnight reset must clear expired MCX FUTCOM spot IDs"
        );
    }

    #[test]
    fn test_place_late_contracts_no_slot_metric_gated_by_unopened_room() {
        let render_no_slot = |unopened_room: usize| -> String {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                register_topup_metrics();
                let (live_tx, _live_rx) = tokio::sync::mpsc::channel(4);
                let (spot_tx, _spot_rx) = tokio::sync::mpsc::channel(4);
                let mut live = vec![(live_tx, 0usize)];
                let mut spot = (spot_tx, 500usize);
                let selection = vec![SubscribeInstrument {
                    security_id: 71_001,
                    segment: ExchangeSegment::McxComm,
                }];
                let mut sent = HashSet::new();
                let mut pending = Vec::new();
                let at = LateAttempt {
                    attempts: 1,
                    budget: 100,
                    unopened_room,
                    loss_word: 0,
                };
                // Simulate a transient dial refusal: `open` places 0 contracts.
                let placed = place_late_contracts_in_order(
                    &selection,
                    &mut sent,
                    &mut pending,
                    &mut live,
                    Some(&mut spot),
                    &at,
                    None,
                    |_, _, _| 0,
                );
                assert_eq!(placed.owed, 1);
            });
            handle.render()
        };

        let with_unopened = render_no_slot(5_000);
        let zero_line = format!("{TOPUP_REFUSED_COUNTER}{{reason=\"no_slot\"}} 0");
        assert!(
            with_unopened.lines().any(|l| l == zero_line),
            "transient dial failure with unopened_room > 0 must NOT increment no_slot:\n{with_unopened}"
        );

        let without_unopened = render_no_slot(0);
        let one_line = format!("{TOPUP_REFUSED_COUNTER}{{reason=\"no_slot\"}} 1");
        assert!(
            without_unopened.lines().any(|l| l == one_line),
            "true contract-pool exhaustion (unopened_room == 0) MUST increment no_slot:\n{without_unopened}"
        );
    }

    #[test]
    fn test_set_far_expiry_option_keys_and_is_far_expiry_option_key() {
        struct ClearGuard;
        impl Drop for ClearGuard {
            fn drop(&mut self) {
                set_far_expiry_option_keys(&[]);
            }
        }
        let _clear = ClearGuard;
        let far_key = SubscribeInstrument {
            security_id: 9_999_001,
            segment: ExchangeSegment::NseFno,
        };
        let near_key = SubscribeInstrument {
            security_id: 9_999_002,
            segment: ExchangeSegment::NseFno,
        };
        set_far_expiry_option_keys(&[far_key]);
        assert!(is_far_expiry_option_key(
            far_key.security_id,
            far_key.segment.binary_code()
        ));
        assert!(!is_far_expiry_option_key(
            near_key.security_id,
            near_key.segment.binary_code()
        ));
        // Composite key check: same security_id on a different segment does not match.
        assert!(!is_far_expiry_option_key(
            far_key.security_id,
            ExchangeSegment::BseFno.binary_code()
        ));
        let guard = far_expiry_option_keys().expect("non-empty far-expiry set must load guard");
        assert!(guard.contains(&(far_key.security_id, far_key.segment.binary_code())));
        assert!(!guard.contains(&(near_key.security_id, near_key.segment.binary_code())));
        set_far_expiry_option_keys(&[]);
        assert!(far_expiry_option_keys().is_none());
        assert!(!is_far_expiry_option_key(
            far_key.security_id,
            far_key.segment.binary_code()
        ));
    }
}
