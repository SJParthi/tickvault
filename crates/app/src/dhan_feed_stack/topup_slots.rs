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
pub(super) struct PendingTopUp {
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
pub(super) type TopUpSlot = (Sender<LiveSubscriptionCommand>, usize);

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
pub(super) struct AttachClock {
    /// Start and end of a session that does not open in the regular morning.
    session: Option<(u32, u32)>,
}

impl AttachClock {
    /// `special` is the day's Muhurat or drill session (IST seconds of day),
    /// `trading_day` whether the day also holds a regular one, whose hours the
    /// special session then follows. A session that opens by 09:15 keeps the
    /// regular times.
    pub(super) fn for_day(special: Option<(u32, u32)>, trading_day: bool, now_ist: u32) -> Self {
        Self {
            session: special.filter(|&(start, end)| {
                u64::from(start) > CONTINUOUS_SESSION_START_SECS_OF_DAY_IST
                    && start < end
                    && (!trading_day || now_ist >= DEPTH_ATTACH_HARD_STOP_IST_SECS)
            }),
        }
    }

    /// Today's clock, by the installed calendar. O(1).
    pub(super) fn today() -> Self {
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
    pub(super) const fn is_special(self) -> bool {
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
    pub(super) fn now(self) -> u32 {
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

/// Whether this attempt must finish because the next one would land on the hard
/// stop, whose arm reports an unfinished attach and skips the normal finish
/// (an app restarted after the close would log a false error every evening).
pub(super) fn is_last_attempt(now_ist: u32) -> bool {
    u64::from(now_ist).saturating_add(preopen_retry_secs(now_ist))
        >= u64::from(DEPTH_ATTACH_HARD_STOP_IST_SECS)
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
pub(super) struct LateAttempt {
    pub(super) attempts: u32,
    /// The most contracts the attempt may add; more is price drift.
    pub(super) budget: usize,
    /// Slots on main-feed connections not opened yet.
    pub(super) unopened_room: usize,
    /// `live_shed::main_feed_socket_loss_state`: which sockets are down now.
    pub(super) loss_word: u64,
}

/// What one attempt put on the wire, and how many it still owes.
#[derive(Default)]
pub(super) struct LatePlacement {
    pub(super) placed: Vec<SubscribeInstrument>,
    pub(super) owed: usize,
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
/// `open` dials unopened connections for what it is given and marks it `sent`.
/// O(selection), at most four passes, cold.
pub(super) fn place_late_contracts_in_order(
    selection: &[SubscribeInstrument],
    sent: &mut HashSet<(u64, u8)>,
    pending: &mut Vec<PendingTopUp>,
    live: &mut Vec<TopUpSlot>,
    spot: Option<&mut TopUpSlot>,
    at: &LateAttempt,
    reconcile: Option<&Arc<crate::subscribe_reconcile::SubscribeReconcile>>,
    open: impl FnOnce(&[SubscribeInstrument], &mut HashSet<(u64, u8)>, &mut Vec<TopUpSlot>) -> usize,
) -> LatePlacement {
    let wanted = widen_delta(selection, sent);
    if wanted.is_empty() {
        return LatePlacement::default();
    }
    let other_room = at
        .unopened_room
        .saturating_add(spot.as_ref().map_or(0, |(_, room)| *room));
    let mut down = take_down_sockets(live, reconcile, at.loss_word, other_room);
    let down_room = down
        .iter()
        .fold(0usize, |sum, (_, room)| sum.saturating_add(*room));
    let still_ahead = other_room.saturating_add(down_room);
    let over_budget = wanted.len() > at.budget;
    // With every socket down there is nothing to offer here, and an empty
    // list would be reported as a socket that never registered. The passes
    // below report what is left.
    if over_budget || !live.is_empty() || down.is_empty() {
        top_up_late_contracts_acked(
            &wanted,
            sent,
            live,
            pending,
            at.attempts,
            at.budget,
            still_ahead,
            reconcile,
        );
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
        let slot = std::slice::from_mut(slot);
        let budget = rest.len();
        top_up_late_contracts_acked(
            &rest,
            sent,
            slot,
            pending,
            at.attempts,
            budget,
            down_room,
            reconcile,
        );
    }
    if !down.is_empty() {
        let rest = widen_delta(&wanted, sent);
        let budget = rest.len();
        top_up_late_contracts_acked(
            &rest,
            sent,
            &mut down,
            pending,
            at.attempts,
            budget,
            0,
            reconcile,
        );
        live.append(&mut down);
    }
    let (placed, owed): (Vec<_>, Vec<_>) = wanted
        .into_iter()
        .partition(|i| sent.contains(&contract_identity(i)));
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
    let offered_spot = if ctx.spot_topup_used {
        None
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
