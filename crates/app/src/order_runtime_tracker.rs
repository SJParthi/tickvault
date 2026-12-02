//! H4b: follow every order the runtime placed until it is done (Cluster H,
//! owner 28 Nov 2026: "continuously track libe for each and evry tick what
//! sent and whether it got executed"; card "Cancel and re-price").
//!
//! An order Dhan converts from MARKET to LIMIT (market price protection) can
//! stay open when the protected price is not reachable. So every open order
//! is checked at 1, 2, 4, 8 and 10 s after it was placed; one still open at
//! 30 s has its unfilled part cancelled and sent again as a MARKET order, at
//! most twice. One still open after the second re-send raises a coded
//! `OMS-GAP-01` error (log only, no page: noise lock) and is left to the
//! 15:30 close sweep.
//!
//! Where it runs, all on the runtime's single-owner task:
//! - every 1 s housekeeping tick (also finds newly placed orders);
//! - after each mark batch, only when a check is due (one compare when not).
//!
//! Costs: a sweep is O(open orders) (the OMS active set) plus O(tracked)
//! probes; a mark when nothing is due is one compare. A newly tracked order
//! costs one `String` key (per order, never per tick). An action (cancel,
//! re-send) is per order event.
//!
//! In paper mode (`dry_run` is hard-wired true) the check reads the OMS book;
//! a paper MARKET order fills on the next mark for its instrument, so a
//! re-send happens only when no mark arrives for 30 s. Live, the check would
//! read the order-update stream (its spawn is retired until a dated quote).
//!
//! What is sent again is decided at the moment of sending (`plan_send`): an
//! exit is capped at the position the risk engine holds, so a re-send never
//! flips it; an entry is not sent while the feed-time trade-safety switch is
//! on, nor when the risk engine's pre-trade check refuses it (halt, daily
//! loss, position limit). Its remainder is still cancelled. Nothing is sent at
//! or after 15:30 IST (the close sweep cancels what is open). A re-send
//! carries no expiry date: the original passed the expiry gate the same day.
//!
//! Live mode (not reachable: `dry_run` is hard-wired true): an order still
//! open at 30 s is alerted and left open, never re-sent, because a live
//! cancel returns when sent, not when it took effect, and a re-send could
//! fill beside a late fill of the original. A live re-send needs a confirmed
//! cancel from the order-update stream first.
//!
//! Limit: an order of the live paper fill chain is open only when its own
//! remainder close failed (logged there); the tracker would re-send it with
//! no `live_order_events` row. The chain's MARKET change (H4c) ties it in.

use std::collections::HashMap;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::order_types::{OrderType, OrderValidity, TransactionType};
use tickvault_trading::oms::{OmsError, OrderManagementSystem, PlaceOrderRequest};
use tickvault_trading::risk::engine::RiskEngine;
use tracing::{debug, error, info, warn};

use super::{BookState, RuntimeCtx, SelfTestPhase, SelfTestState};

/// Seconds after placement at which an open order's status is checked.
pub(super) const CHECK_AFTER_SECS: [i64; 5] = [1, 2, 4, 8, 10];
/// Seconds after placement after which an open order is cancelled and sent
/// again (owner card "Cancel and re-price").
pub(super) const RESEND_AFTER_SECS: i64 = 30;
/// Re-sends per original order (owner card: "at most twice, then alert").
pub(super) const MAX_RESENDS: u8 = 2;
/// Pre-size of the tracked map (orders open at once; grows past it if ever
/// needed, bounded by the OMS order book ceiling).
const TRACKED_PRESIZE: usize = 64;
/// No order is sent at or after 15:30 IST (market-hours rule).
const NO_ORDERS_FROM_SECS_OF_DAY_IST: u32 = 15 * 3600 + 30 * 60;
/// Wait before retrying a cancel or a re-send a passing gate refused (rate,
/// budget, order book, circuit), in microseconds.
const RETRY_AFTER_US: i64 = 1_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;

/// Counter: open orders cancelled and sent again as MARKET.
const RESENT_COUNTER: &str = "tv_order_tracker_resent_total";
/// Counter: orders still open after the last re-send (alerted, left open).
const GAVE_UP_COUNTER: &str = "tv_order_tracker_gave_up_total";
/// Counter: remainders cancelled but not sent again (entry blocked, or the
/// re-send refused for good).
const NOT_RESENT_COUNTER: &str = "tv_order_tracker_not_resent_total";

/// One tracked order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Watch {
    /// When the order was placed (epoch micros, the OMS `created_at_us`).
    placed_at_us: i64,
    /// Re-sends already made for the original order (0 for the original).
    resends: u8,
    /// How many of `CHECK_AFTER_SECS` have been checked.
    checks_done: u8,
    /// Still open after the last re-send: alerted once, left open.
    given_up: bool,
    /// A gate refused the last cancel or re-send: not before this instant.
    retry_at_us: i64,
    /// The remainder was cancelled but its re-send was refused by a gate
    /// that clears with time: the quantity still to send.
    resend_pending_qty: i64,
    /// The self-test was waiting on this order when it was cancelled for its
    /// re-send (a pending re-send is dropped once the self-test moved on).
    self_test: bool,
}

impl Watch {
    fn new(placed_at_us: i64, resends: u8) -> Self {
        Self {
            placed_at_us,
            resends,
            checks_done: 0,
            given_up: false,
            retry_at_us: i64::MIN,
            resend_pending_qty: 0,
            self_test: false,
        }
    }

    /// The next instant this watch needs a look, or `None` when it needs
    /// none until its order ends.
    fn next_due_us(&self) -> Option<i64> {
        if self.resend_pending_qty > 0 {
            return Some(self.retry_at_us);
        }
        if let Some(&secs) = CHECK_AFTER_SECS.get(usize::from(self.checks_done)) {
            return Some(self.placed_at_us.saturating_add(secs * MICROS_PER_SEC));
        }
        if self.given_up {
            return None;
        }
        Some(
            self.placed_at_us
                .saturating_add(RESEND_AFTER_SECS * MICROS_PER_SEC)
                .max(self.retry_at_us),
        )
    }
}

/// What a due watch asks for (pure decision, see [`step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    /// Nothing to do yet.
    Wait,
    /// Cancel the open remainder and send it again.
    Resend,
    /// Send again the remainder already cancelled.
    PlacePending,
    /// Still open after the last re-send: alert once.
    GiveUp,
}

/// Advances `w`'s status checks to `now_us` and says what it needs. Pure
/// except for `w.checks_done` and `w.given_up`. Returns the checkpoints
/// passed this call (for the debug log) and the step.
fn step(w: &mut Watch, now_us: i64) -> (u8, StepKind) {
    let age_us = now_us.saturating_sub(w.placed_at_us);
    let mut passed = 0u8;
    while let Some(&secs) = CHECK_AFTER_SECS.get(usize::from(w.checks_done)) {
        if age_us < secs * MICROS_PER_SEC {
            break;
        }
        w.checks_done = w.checks_done.saturating_add(1);
        passed = passed.saturating_add(1);
    }
    if now_us < w.retry_at_us {
        return (passed, StepKind::Wait);
    }
    if w.resend_pending_qty > 0 {
        return (passed, StepKind::PlacePending);
    }
    if w.given_up || age_us < RESEND_AFTER_SECS * MICROS_PER_SEC {
        return (passed, StepKind::Wait);
    }
    if w.resends < MAX_RESENDS {
        (passed, StepKind::Resend)
    } else {
        w.given_up = true;
        (passed, StepKind::GiveUp)
    }
}

/// A refusal that clears as time passes (rate, budget, order book, circuit).
fn refusal_clears_with_time(err: &OmsError) -> bool {
    matches!(
        err,
        OmsError::RateLimited
            | OmsError::OrderBudgetExhausted { .. }
            | OmsError::CircuitBreakerOpen
    )
}

/// Whether a `side` order reduces the position `net_lots` (an exit).
fn reduces_position(side: TransactionType, net_lots: i32) -> bool {
    match side {
        TransactionType::Sell => net_lots > 0,
        TransactionType::Buy => net_lots < 0,
    }
}

/// The order runtime's tracker of open orders (single-owner).
pub(super) struct OrderTracker {
    watches: HashMap<String, Watch>,
    /// Earliest instant any watch needs a look (`i64::MAX`: none).
    next_due_us: i64,
    /// Due order ids of one sweep (kept between sweeps; cleared, not shrunk).
    due: Vec<(String, StepKind)>,
}

impl OrderTracker {
    pub(super) fn new() -> Self {
        Self {
            watches: HashMap::with_capacity(TRACKED_PRESIZE),
            next_due_us: i64::MAX,
            due: Vec::with_capacity(TRACKED_PRESIZE),
        }
    }

    /// One compare: whether a sweep has work at `now_us` (the mark path).
    pub(super) fn due(&self, now_us: i64) -> bool {
        now_us >= self.next_due_us
    }

    /// Forgets everything (the 16:00 daily reset).
    pub(super) fn clear(&mut self) {
        self.watches.clear();
        self.due.clear();
        self.next_due_us = i64::MAX;
    }

    #[cfg(test)]
    pub(super) fn tracked(&self) -> usize {
        self.watches.len()
    }

    /// Tracks newly open orders, drops ended ones, and collects the due ones
    /// into `self.due`. O(open + tracked).
    fn collect(&mut self, oms: &OrderManagementSystem, now_us: i64) {
        for order in oms.active_orders_iter() {
            if !self.watches.contains_key(order.order_id.as_str()) {
                let placed = if order.created_at_us > 0 && order.created_at_us <= now_us {
                    order.created_at_us
                } else {
                    now_us
                };
                self.watches
                    .insert(order.order_id.clone(), Watch::new(placed, 0));
            }
        }
        // An ended order leaves, unless its cancelled remainder still waits
        // to be sent again.
        self.watches.retain(|id, w| {
            w.resend_pending_qty > 0 || oms.order(id).is_some_and(|o| !o.is_terminal())
        });
        self.due.clear();
        let mut next = i64::MAX;
        for (id, w) in &mut self.watches {
            let (passed, kind) = step(w, now_us);
            if passed > 0
                && let Some(o) = oms.order(id)
            {
                debug!(
                    order_id = %id,
                    status = o.status.as_str(),
                    traded_qty = o.traded_qty,
                    quantity = o.quantity,
                    age_secs = now_us.saturating_sub(w.placed_at_us) / MICROS_PER_SEC,
                    "order tracker: order still open at a status check"
                );
            }
            if kind != StepKind::Wait {
                self.due.push((id.clone(), kind));
            }
            if let Some(at) = w.next_due_us() {
                next = next.min(at);
            }
        }
        self.next_due_us = next;
    }

    /// Recomputes the earliest due instant after the actions of a sweep
    /// changed watches (a watch acted on may now be due later, or never).
    /// O(tracked), only after a sweep that acted, never on the mark path.
    fn recompute_next_due(&mut self) {
        self.next_due_us = self
            .watches
            .values()
            .filter_map(Watch::next_due_us)
            .min()
            .unwrap_or(i64::MAX);
    }
}

/// Swaps the self-test's awaited order id when that order was sent again.
fn follow_in_self_test(self_test: &mut SelfTestState, old_id: &str, new_id: &str) {
    match &mut self_test.phase {
        SelfTestPhase::AwaitingEntryFill { order_id, .. }
        | SelfTestPhase::AwaitingCloseFill { order_id, .. }
            if order_id == old_id =>
        {
            new_id.clone_into(order_id);
        }
        _ => {}
    }
}

/// Self-test bookkeeping of one tracked order.
fn names_order(self_test: &SelfTestState, id: &str) -> bool {
    matches!(
        &self_test.phase,
        SelfTestPhase::AwaitingEntryFill { order_id, .. }
            | SelfTestPhase::AwaitingCloseFill { order_id, .. }
            if order_id == id
    )
}

/// What may be sent again for an open remainder (see [`plan_send`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendPlan {
    /// Send this many units.
    Send(i64),
    /// Send nothing; the reason (a log and counter label).
    Nothing(&'static str),
}

/// The fields of an order a re-send needs (copied, so the OMS can be borrowed
/// mutably for the cancel and the place).
#[derive(Debug, Clone, Copy)]
struct OrderShape {
    security_id: u64,
    segment: tickvault_common::types::ExchangeSegment,
    side: TransactionType,
    product: tickvault_common::order_types::ProductType,
    lot_size: u32,
}

impl OrderShape {
    fn of(order: &tickvault_trading::oms::ManagedOrder) -> Self {
        Self {
            security_id: order.security_id,
            segment: order.exchange_segment,
            side: order.transaction_type,
            product: order.product_type,
            lot_size: order.lot_size,
        }
    }

    fn market_request(&self, quantity: i64) -> PlaceOrderRequest {
        PlaceOrderRequest {
            security_id: self.security_id,
            exchange_segment: self.segment,
            transaction_type: self.side,
            order_type: OrderType::Market,
            product_type: self.product,
            validity: OrderValidity::Day,
            quantity,
            price: 0.0,
            trigger_price: 0.0,
            lot_size: self.lot_size,
            expiry_date: None,
        }
    }
}

/// Decides, at the moment of sending, what a remainder of `qty` units may
/// send. An exit (it reduces the position the risk engine holds) is capped
/// at the units held, so a re-send never flips the position; the part above
/// is not sent. An entry is not sent while the feed-time trade-safety switch
/// is on, nor when the risk engine's pre-trade check refuses it (a halt, the
/// daily loss, the position limit). O(1).
fn plan_send(shape: &OrderShape, qty: i64, risk: &mut RiskEngine, ctx: &RuntimeCtx) -> SendPlan {
    if qty <= 0 {
        return SendPlan::Nothing("zero_qty");
    }
    let net = risk.net_lots_for_in_segment(shape.security_id, shape.segment);
    let lot = i64::from(shape.lot_size.max(1));
    if reduces_position(shape.side, net) {
        let held_units = i64::from(net.unsigned_abs()).saturating_mul(lot);
        let send = qty.min(held_units);
        return if send > 0 {
            SendPlan::Send(send)
        } else {
            SendPlan::Nothing("no_position")
        };
    }
    if ctx
        .safety
        .blocked_on(crate::trade_safety::ist_day_now())
        .is_some()
    {
        return SendPlan::Nothing("entry_blocked");
    }
    let lots =
        i32::try_from(qty.max(0).unsigned_abs().div_ceil(lot.unsigned_abs())).unwrap_or(i32::MAX);
    let signed = match shape.side {
        TransactionType::Buy => lots,
        TransactionType::Sell => lots.saturating_neg(),
    };
    match risk.check_order_in_segment(shape.security_id, shape.segment, signed) {
        tickvault_trading::risk::types::RiskCheck::Approved => SendPlan::Send(qty),
        tickvault_trading::risk::types::RiskCheck::Rejected { .. } => {
            SendPlan::Nothing("risk_rejected")
        }
    }
}

/// Logs and counts a remainder that is not sent again.
fn report_not_resent(id: &str, qty: i64, reason: &'static str) {
    metrics::counter!(NOT_RESENT_COUNTER).increment(1);
    warn!(
        code = ErrorCode::OmsGapStateMachine.code_str(),
        source = "order_resend_skipped",
        order_id = %id,
        qty,
        reason,
        "order tracker: cancelled remainder not sent again"
    );
}

/// Runs the tracker at `now_us`: tracks new orders, checks the due ones, and
/// cancels and re-sends what has been open 30 s. `secs_of_day` is the IST
/// time of `now_us` (callers derive both from one clock read). Cold path.
// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_order_tracker(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    now_us: i64,
    secs_of_day: u32,
) {
    tracker.collect(oms, now_us);
    if tracker.due.is_empty() {
        return;
    }
    let due = std::mem::take(&mut tracker.due);
    let mut changed = false;
    for (id, kind) in &due {
        match kind {
            StepKind::Wait => {}
            StepKind::GiveUp => {
                let resends = tracker.watches.get(id).map_or(0, |w| w.resends);
                metrics::counter!(GAVE_UP_COUNTER).increment(1);
                error!(
                    code = ErrorCode::OmsGapStateMachine.code_str(),
                    source = "order_still_open_after_resends",
                    order_id = %id,
                    resends,
                    "OMS-GAP-01: order still not filled after its last re-send; \
                     left open for the 15:30 close sweep"
                );
            }
            StepKind::Resend => {
                changed |=
                    resend(tracker, oms, risk, self_test, ctx, id, now_us, secs_of_day).await;
            }
            StepKind::PlacePending => {
                changed |=
                    place_pending(tracker, oms, risk, self_test, ctx, id, now_us, secs_of_day)
                        .await;
            }
        }
    }
    tracker.due = due;
    tracker.due.clear();
    tracker.recompute_next_due();
    if changed {
        book.rebuild_pending_paper(oms);
    }
}

/// Stops asking for a re-send of `id` (left open, or alerted already).
fn stop_watch(tracker: &mut OrderTracker, id: &str) {
    if let Some(w) = tracker.watches.get_mut(id) {
        w.given_up = true;
    }
}

/// Cancels the open remainder of `id` and sends what [`plan_send`] allows as
/// MARKET. Returns whether the order set changed.
// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
async fn resend(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    id: &str,
    now_us: i64,
    secs_of_day: u32,
) -> bool {
    let Some(order) = oms.order(id) else {
        tracker.watches.remove(id);
        return false;
    };
    let remaining = order.quantity.saturating_sub(order.traded_qty);
    let shape = OrderShape::of(order);
    if remaining <= 0 {
        // Nothing left to send: stop asking (the order ends on its next update).
        stop_watch(tracker, id);
        return false;
    }
    if !oms.is_dry_run() {
        // Live, a cancel returns when the request is sent, not when it has
        // taken effect: a re-send now could fill beside a late fill of the
        // original. Live re-sends wait for a confirmed cancel from the
        // order-update stream (retired until a dated quote).
        stop_watch(tracker, id);
        warn!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            source = "order_resend_live_not_supported",
            order_id = %id,
            "order tracker: live order still open at 30 s; not re-sent without a \
             confirmed cancel"
        );
        return false;
    }
    if secs_of_day >= NO_ORDERS_FROM_SECS_OF_DAY_IST {
        // Never sent at or after 15:30; the close sweep cancels it.
        stop_watch(tracker, id);
        info!(order_id = %id, "order tracker: open order not re-sent after 15:30");
        return false;
    }
    match oms.cancel_order(id).await {
        Ok(()) => {}
        Err(err) if refusal_clears_with_time(&err) => {
            if let Some(w) = tracker.watches.get_mut(id) {
                w.retry_at_us = now_us.saturating_add(RETRY_AFTER_US);
            }
            return false;
        }
        Err(OmsError::OrderTerminal { .. }) => {
            // It ended meanwhile.
            tracker.watches.remove(id);
            return false;
        }
        Err(err) => {
            stop_watch(tracker, id);
            metrics::counter!(NOT_RESENT_COUNTER).increment(1);
            error!(
                code = ErrorCode::OmsGapStateMachine.code_str(),
                source = "order_resend_cancel_refused",
                order_id = %id,
                ?err,
                "OMS-GAP-01: open order could not be cancelled for its re-send; left open"
            );
            return false;
        }
    }
    // The fill state the cancel left (dry-run: exact).
    let remaining = oms
        .order(id)
        .map_or(remaining, |o| o.quantity.saturating_sub(o.traded_qty));
    let waited_on_by_self_test = names_order(self_test, id);
    if let Some(w) = tracker.watches.get_mut(id) {
        w.self_test = waited_on_by_self_test;
    }
    match plan_send(&shape, remaining, risk, ctx) {
        SendPlan::Send(qty) => {
            if qty < remaining {
                report_not_resent(id, remaining.saturating_sub(qty), "above_position");
            }
            let resends = tracker.watches.get(id).map_or(0, |w| w.resends);
            place_again(
                tracker,
                oms,
                self_test,
                id,
                shape.market_request(qty),
                resends,
                now_us,
            )
            .await;
        }
        SendPlan::Nothing(reason) => {
            tracker.watches.remove(id);
            report_not_resent(id, remaining, reason);
            if waited_on_by_self_test && reason == "entry_blocked" {
                self_test.skip_with(
                    crate::trade_safety::ist_day_now(),
                    super::SKIP_OUTCOME_FEED_TIME,
                    super::SKIP_TEXT_FEED_TIME,
                );
            }
        }
    }
    true
}

/// Sends again a remainder already cancelled (an earlier re-send refused by
/// a gate that clears with time), re-deciding with [`plan_send`] each time.
/// Returns whether the order set changed.
// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
async fn place_pending(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    id: &str,
    now_us: i64,
    secs_of_day: u32,
) -> bool {
    let Some(watch) = tracker.watches.get(id).cloned() else {
        return false;
    };
    let qty = watch.resend_pending_qty;
    let shape = match oms.order(id) {
        Some(order) => OrderShape::of(order),
        None => {
            tracker.watches.remove(id);
            return false;
        }
    };
    if watch.self_test && !names_order(self_test, id) {
        // The self-test moved on (its timeout ended the cycle): its order is
        // not sent again.
        tracker.watches.remove(id);
        report_not_resent(id, qty, "self_test_ended");
        return false;
    }
    if secs_of_day >= NO_ORDERS_FROM_SECS_OF_DAY_IST {
        tracker.watches.remove(id);
        metrics::counter!(NOT_RESENT_COUNTER).increment(1);
        error!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            source = "order_resend_too_late",
            order_id = %id,
            qty,
            "OMS-GAP-01: cancelled remainder not sent again before 15:30"
        );
        return false;
    }
    match plan_send(&shape, qty, risk, ctx) {
        SendPlan::Send(send) => {
            if send < qty {
                report_not_resent(id, qty.saturating_sub(send), "above_position");
            }
            place_again(
                tracker,
                oms,
                self_test,
                id,
                shape.market_request(send),
                watch.resends,
                now_us,
            )
            .await;
            true
        }
        SendPlan::Nothing(reason) => {
            tracker.watches.remove(id);
            report_not_resent(id, qty, reason);
            if watch.self_test && reason == "entry_blocked" {
                self_test.skip_with(
                    crate::trade_safety::ist_day_now(),
                    super::SKIP_OUTCOME_FEED_TIME,
                    super::SKIP_TEXT_FEED_TIME,
                );
            }
            false
        }
    }
}

/// Places `request` as the next re-send of `old_id`; on a refusal that
/// clears with time keeps the quantity pending and retries in 1 s.
async fn place_again(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    self_test: &mut SelfTestState,
    old_id: &str,
    request: PlaceOrderRequest,
    resends: u8,
    now_us: i64,
) {
    let qty = request.quantity;
    match oms.place_order(request).await {
        Ok(new_id) => {
            let attempt = resends.saturating_add(1);
            tracker.watches.remove(old_id);
            tracker
                .watches
                .insert(new_id.clone(), Watch::new(now_us, attempt));
            follow_in_self_test(self_test, old_id, &new_id);
            metrics::counter!(RESENT_COUNTER).increment(1);
            info!(
                old_order_id = %old_id,
                new_order_id = %new_id,
                qty,
                attempt,
                "order tracker: unfilled order cancelled and sent again as MARKET"
            );
        }
        Err(err) if refusal_clears_with_time(&err) => {
            if let Some(w) = tracker.watches.get_mut(old_id) {
                w.resend_pending_qty = qty;
                w.retry_at_us = now_us.saturating_add(RETRY_AFTER_US);
            }
        }
        Err(err) => {
            tracker.watches.remove(old_id);
            metrics::counter!(NOT_RESENT_COUNTER).increment(1);
            error!(
                code = ErrorCode::OmsGapStateMachine.code_str(),
                source = "order_resend_refused",
                order_id = %old_id,
                qty,
                ?err,
                "OMS-GAP-01: cancelled remainder could not be sent again"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = MICROS_PER_SEC;

    #[test]
    fn test_step_checks_at_each_checkpoint_then_resends_at_30_s() {
        let mut w = Watch::new(0, 0);
        assert_eq!(step(&mut w, 0), (0, StepKind::Wait));
        assert_eq!(step(&mut w, S), (1, StepKind::Wait));
        assert_eq!(step(&mut w, 3 * S), (1, StepKind::Wait), "the 2 s check");
        assert_eq!(step(&mut w, 10 * S), (3, StepKind::Wait), "4, 8 and 10 s");
        assert_eq!(w.checks_done, 5);
        assert_eq!(step(&mut w, 30 * S - 1), (0, StepKind::Wait));
        assert_eq!(step(&mut w, 30 * S), (0, StepKind::Resend));
    }

    #[test]
    fn test_step_gives_up_once_after_the_last_resend() {
        let mut w = Watch::new(0, MAX_RESENDS);
        assert_eq!(step(&mut w, 30 * S).1, StepKind::GiveUp);
        assert!(w.given_up);
        assert_eq!(step(&mut w, 60 * S).1, StepKind::Wait, "alerted once");
        assert_eq!(w.next_due_us(), None);
    }

    #[test]
    fn test_step_respects_retry_and_pending_quantity() {
        let mut w = Watch::new(0, 0);
        w.retry_at_us = 31 * S;
        assert_eq!(step(&mut w, 30 * S).1, StepKind::Wait);
        assert_eq!(step(&mut w, 31 * S).1, StepKind::Resend);
        w.resend_pending_qty = 3;
        w.retry_at_us = 40 * S;
        assert_eq!(w.next_due_us(), Some(40 * S));
        assert_eq!(step(&mut w, 39 * S).1, StepKind::Wait);
        assert_eq!(step(&mut w, 40 * S).1, StepKind::PlacePending);
    }

    #[test]
    fn test_next_due_follows_checkpoints_then_the_resend() {
        let mut w = Watch::new(100 * S, 0);
        assert_eq!(w.next_due_us(), Some(101 * S));
        w.checks_done = 5;
        assert_eq!(w.next_due_us(), Some(130 * S));
    }

    #[test]
    fn test_reduces_position_buy_and_sell() {
        assert!(reduces_position(TransactionType::Sell, 2));
        assert!(!reduces_position(TransactionType::Sell, 0));
        assert!(!reduces_position(TransactionType::Sell, -1));
        assert!(reduces_position(TransactionType::Buy, -1));
        assert!(!reduces_position(TransactionType::Buy, 0));
        assert!(!reduces_position(TransactionType::Buy, 1));
    }

    #[test]
    fn test_refusal_clears_with_time_only_for_passing_gates() {
        assert!(refusal_clears_with_time(&OmsError::RateLimited));
        assert!(refusal_clears_with_time(&OmsError::CircuitBreakerOpen));
        assert!(!refusal_clears_with_time(&OmsError::OrderBookFull {
            tracked: 25_000,
            max: 25_000,
        }));
        assert!(!refusal_clears_with_time(&OmsError::RiskRejected {
            reason: "x".to_owned()
        }));
    }

    #[test]
    fn test_plan_send_rounds_up_off_lot_entry_quantity() {
        let shape = OrderShape {
            security_id: 49081,
            segment: tickvault_common::types::ExchangeSegment::NseFno,
            side: TransactionType::Buy,
            product: tickvault_common::order_types::ProductType::Intraday,
            lot_size: 75,
        };
        let mut risk = RiskEngine::new(2.0, 0, 1_000_000.0);
        let ctx = super::super::tests::make_ctx();
        // Off-lot qty=1 with lot_size=75 must round up to 1 lot (not truncate
        // to 0 lots), so max_position_lots=0 rejects it.
        assert_eq!(
            plan_send(&shape, 1, &mut risk, &ctx),
            SendPlan::Nothing("risk_rejected")
        );
    }

    #[test]
    fn test_due_is_one_compare_and_clear_forgets() {
        let mut t = OrderTracker::new();
        assert!(!t.due(i64::MAX - 1));
        t.next_due_us = 5;
        assert!(!t.due(4));
        assert!(t.due(5));
        t.clear();
        assert!(!t.due(i64::MAX - 1));
        assert_eq!(t.tracked(), 0);
    }
}
