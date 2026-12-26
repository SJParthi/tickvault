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
use std::sync::Arc;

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
/// Regular continuous trading opens at 09:15 IST (market-hours rule).
const ORDERS_FROM_SECS_OF_DAY_IST: u32 = 9 * 3600 + 15 * 60;
/// No order is sent at or after 15:30 IST (market-hours rule).
const NO_ORDERS_FROM_SECS_OF_DAY_IST: u32 = 15 * 3600 + 30 * 60;

/// Session-aware order-resend window check: mirrors
/// `TradingCalendar::own_session_secs`.
///
/// When `own_session_secs(date)` is `Some` (holiday/weekend Muhurat, drill, or
/// cut-short day replacing ordinary hours), allows re-sending solely inside
/// `special_window_in_force(date, secs_of_day)` (respecting drill breaks and
/// special close). Otherwise (ordinary trading day, closed day, or dual-session
/// weekday carrying an extra pre-09:15 or evening Muhurat window), allows
/// re-sending when `(is_trading_day(date) && [09:15, 15:30) IST)` OR
/// inside `special_window_in_force(date, secs_of_day)`. O(1).
fn resend_window_open(
    calendar: &tickvault_common::trading_calendar::TradingCalendar,
    now_us: i64,
    secs_of_day: u32,
) -> bool {
    let ist_secs = now_us.div_euclid(MICROS_PER_SEC).saturating_add(i64::from(
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
    ));
    let Some(date) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive()) else {
        return false;
    };
    let in_special = calendar
        .special_window_in_force(date, secs_of_day)
        .is_some_and(|(start, end)| (start..end).contains(&secs_of_day));
    if calendar.own_session_secs(date).is_some() {
        return in_special;
    }
    let in_regular = calendar.is_trading_day(date)
        && (ORDERS_FROM_SECS_OF_DAY_IST..NO_ORDERS_FROM_SECS_OF_DAY_IST).contains(&secs_of_day);
    in_regular || in_special
}
/// Wait before retrying a cancel or a re-send a passing gate refused (rate,
/// budget, order book, circuit), in microseconds.
const RETRY_AFTER_US: i64 = 1_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
/// Sentinel `heap_pos` when a watch has no future due instant (`given_up`).
const NO_HEAP_POS: usize = usize::MAX;

/// Counter: open orders cancelled and sent again as MARKET.
const RESENT_COUNTER: &str = "tv_order_tracker_resent_total";
/// Counter: orders still open after the last re-send (alerted, left open).
const GAVE_UP_COUNTER: &str = "tv_order_tracker_gave_up_total";
/// Counter: remainders cancelled but not sent again (entry blocked, or the
/// re-send refused for good).
const NOT_RESENT_COUNTER: &str = "tv_order_tracker_not_resent_total";

/// One tracked order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// A refusal that clears as time passes (rate, budget, circuit, or the safety
/// file not being writable, which ends with the next good write).
fn refusal_clears_with_time(err: &OmsError) -> bool {
    matches!(
        err,
        OmsError::RateLimited
            | OmsError::OrderBudgetExhausted { .. }
            | OmsError::CircuitBreakerOpen
            | OmsError::OrderPathHalted {
                cause: "SAFETY_STATE_WRITE_FAILED"
            }
    )
}

/// Whether a `side` order reduces the position `net_lots` (an exit).
fn reduces_position(side: TransactionType, net_lots: i32) -> bool {
    match side {
        TransactionType::Sell => net_lots > 0,
        TransactionType::Buy => net_lots < 0,
    }
}

/// Dense slot inside [`OrderTracker`], cross-indexed with `due_heap`.
struct WatchEntry {
    id: Arc<str>,
    watch: Watch,
    heap_pos: usize,
}

/// The order runtime's tracker of open orders (single-owner, C2 indexed min-heap).
///
/// - Idle (`active == 0 && entries.is_empty()`): **O(1)** early-return.
/// - Mark-path due trigger: **O(K_due log W)**, zero heap alloc (`Arc<str>` refcount
///   bumps only; never scans un-due watches or full OMS book).
/// - `next_due_us` is always exact (`due_heap[0]`); `recompute_next_due` is gone.
pub(super) struct OrderTracker {
    entries: Vec<WatchEntry>,
    by_id: HashMap<Arc<str>, usize, ahash::RandomState>,
    /// Binary min-heap of `(next_due_us, entry_slot)`.
    due_heap: Vec<(i64, usize)>,
    /// Earliest instant any watch needs a look (`i64::MAX`: none).
    next_due_us: i64,
    /// Due order ids of one sweep (kept between sweeps; cleared, not shrunk).
    due: Vec<(Arc<str>, StepKind)>,
}

/// Pre-registers the three order-tracker counters at 0 at boot so Prometheus
/// scrapes see all three series before the first resend or give-up.
fn register_tracker_metrics() {
    metrics::counter!(RESENT_COUNTER).increment(0);
    metrics::counter!(GAVE_UP_COUNTER).increment(0);
    metrics::counter!(NOT_RESENT_COUNTER).increment(0);
}

impl OrderTracker {
    pub(super) fn new() -> Self {
        register_tracker_metrics();
        Self {
            entries: Vec::with_capacity(TRACKED_PRESIZE),
            by_id: HashMap::with_capacity_and_hasher(TRACKED_PRESIZE, ahash::RandomState::new()),
            due_heap: Vec::with_capacity(TRACKED_PRESIZE),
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
        self.entries.clear();
        self.by_id.clear();
        self.due_heap.clear();
        self.due.clear();
        self.next_due_us = i64::MAX;
    }

    #[cfg(test)]
    pub(super) fn tracked(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn refresh_next_due(&mut self) {
        self.next_due_us = self.due_heap.first().map_or(i64::MAX, |&(at, _)| at);
    }

    #[inline]
    fn heap_swap(&mut self, a: usize, b: usize) {
        self.due_heap.swap(a, b);
        let sa = self.due_heap[a].1;
        let sb = self.due_heap[b].1;
        self.entries[sa].heap_pos = a;
        self.entries[sb].heap_pos = b;
    }

    #[inline]
    fn heap_sift_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if self.due_heap[idx].0 < self.due_heap[parent].0 {
                self.heap_swap(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn heap_sift_down(&mut self, mut idx: usize) {
        let len = self.due_heap.len();
        loop {
            let left = idx * 2 + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let smallest = if right < len && self.due_heap[right].0 < self.due_heap[left].0 {
                right
            } else {
                left
            };
            if self.due_heap[smallest].0 < self.due_heap[idx].0 {
                self.heap_swap(idx, smallest);
                idx = smallest;
            } else {
                break;
            }
        }
    }

    /// Updates `slot`'s position in `due_heap` to match `entries[slot].watch.next_due_us()`.
    /// O(log W), zero allocation.
    fn sync_heap_slot(&mut self, slot: usize) {
        let wanted = self.entries[slot].watch.next_due_us();
        let cur_pos = self.entries[slot].heap_pos;
        match (cur_pos != NO_HEAP_POS, wanted) {
            (false, None) => {}
            (false, Some(at)) => {
                let pos = self.due_heap.len();
                self.due_heap.push((at, slot));
                self.entries[slot].heap_pos = pos;
                self.heap_sift_up(pos);
            }
            (true, None) => {
                self.due_heap.swap_remove(cur_pos);
                self.entries[slot].heap_pos = NO_HEAP_POS;
                if cur_pos < self.due_heap.len() {
                    let moved_slot = self.due_heap[cur_pos].1;
                    self.entries[moved_slot].heap_pos = cur_pos;
                    self.heap_sift_up(cur_pos);
                    self.heap_sift_down(cur_pos);
                }
            }
            (true, Some(at)) => {
                let old = self.due_heap[cur_pos].0;
                self.due_heap[cur_pos].0 = at;
                if at < old {
                    self.heap_sift_up(cur_pos);
                } else if at > old {
                    self.heap_sift_down(cur_pos);
                }
            }
        }
        self.refresh_next_due();
    }

    /// Inserts or replaces a watch for `id`. O(log W).
    fn insert_watch(&mut self, id: Arc<str>, watch: Watch) {
        if let Some(&slot) = self.by_id.get(id.as_ref()) {
            self.entries[slot].watch = watch;
            self.sync_heap_slot(slot);
            return;
        }
        let slot = self.entries.len();
        self.entries.push(WatchEntry {
            id: Arc::clone(&id),
            watch,
            heap_pos: NO_HEAP_POS,
        });
        self.by_id.insert(id, slot);
        self.sync_heap_slot(slot);
    }

    /// Detaches `slot` from `due_heap` if present. O(log W), zero allocation.
    fn detach_heap_slot(&mut self, slot: usize) {
        let heap_pos = self.entries[slot].heap_pos;
        if heap_pos == NO_HEAP_POS {
            return;
        }
        self.due_heap.swap_remove(heap_pos);
        self.entries[slot].heap_pos = NO_HEAP_POS;
        if heap_pos < self.due_heap.len() {
            let moved_slot = self.due_heap[heap_pos].1;
            self.entries[moved_slot].heap_pos = heap_pos;
            self.heap_sift_up(heap_pos);
            self.heap_sift_down(heap_pos);
        }
    }

    /// Removes a watch by order id. O(log W), keeps dense slots + heap exact.
    fn remove_watch(&mut self, id: &str) {
        let Some(slot) = self.by_id.remove(id) else {
            return;
        };
        // Detach from heap first while `slot` is still valid.
        self.detach_heap_slot(slot);
        self.entries.swap_remove(slot);
        if slot < self.entries.len() {
            let moved_id = Arc::clone(&self.entries[slot].id);
            let moved_hp = self.entries[slot].heap_pos;
            self.by_id.insert(moved_id, slot);
            if moved_hp != NO_HEAP_POS {
                self.due_heap[moved_hp].1 = slot;
            }
        }
        self.refresh_next_due();
    }

    fn get_watch(&self, id: &str) -> Option<Watch> {
        self.by_id.get(id).map(|&slot| self.entries[slot].watch)
    }

    fn mutate_watch(&mut self, id: &str, f: impl FnOnce(&mut Watch)) {
        if let Some(&slot) = self.by_id.get(id) {
            f(&mut self.entries[slot].watch);
            self.sync_heap_slot(slot);
        }
    }

    /// Re-attaches a watch to `due_heap` if it survived an action without
    /// calling `mutate_watch` or `remove_watch`. O(log W).
    fn ensure_heap_synced(&mut self, id: &str) {
        if let Some(&slot) = self.by_id.get(id)
            && self.entries[slot].heap_pos == NO_HEAP_POS
        {
            self.sync_heap_slot(slot);
        }
    }

    /// Discovers newly open OMS orders (`Arc<str>` refcount bump, zero `String`
    /// alloc) and prunes ended watches (cold 1s housekeeping only; O(1) when
    /// idle!).
    fn sync_from_oms(&mut self, oms: &OrderManagementSystem, now_us: i64) {
        if oms.active_order_count() == 0 && self.entries.is_empty() {
            self.next_due_us = i64::MAX;
            return;
        }
        if oms.active_order_count() > 0 {
            for (key_arc, order) in oms.active_order_entries() {
                if !self.by_id.contains_key(key_arc.as_ref()) {
                    let placed = if order.created_at_us > 0 && order.created_at_us <= now_us {
                        order.created_at_us
                    } else {
                        now_us
                    };
                    self.insert_watch(Arc::clone(key_arc), Watch::new(placed, 0));
                }
            }
        }
        // Drop ended orders (unless a cancelled remainder still waits to re-send).
        let mut i = 0;
        while i < self.entries.len() {
            let keep = self.entries[i].watch.resend_pending_qty > 0
                || oms
                    .order(&self.entries[i].id)
                    .is_some_and(|o| !o.is_terminal());
            if keep {
                i += 1;
            } else {
                let id = Arc::clone(&self.entries[i].id);
                self.remove_watch(&id);
            }
        }
    }

    /// Pops ONLY watches whose `next_due_us <= now_us` from the binary min-heap
    /// into `self.due`. **O(K_due log W), zero heap allocation** (uses `Arc::clone`).
    fn collect_due(&mut self, oms: &OrderManagementSystem, now_us: i64) {
        self.due.clear();
        while let Some(&(at, slot)) = self.due_heap.first() {
            if at > now_us {
                break;
            }
            let id = Arc::clone(&self.entries[slot].id);
            let keep = self.entries[slot].watch.resend_pending_qty > 0
                || oms.order(&id).is_some_and(|o| !o.is_terminal());
            if !keep {
                self.remove_watch(&id);
                continue;
            }
            let (passed, kind) = step(&mut self.entries[slot].watch, now_us);
            let placed_at_us = self.entries[slot].watch.placed_at_us;
            if passed > 0
                && let Some(o) = oms.order(&id)
            {
                debug!(
                    order_id = %id,
                    status = o.status.as_str(),
                    traded_qty = o.traded_qty,
                    quantity = o.quantity,
                    age_secs = now_us.saturating_sub(placed_at_us) / MICROS_PER_SEC,
                    "order tracker: order still open at a status check"
                );
            }
            if kind != StepKind::Wait {
                // Detach from heap so each due watch is popped at most once;
                // `drive_collected_due` re-syncs if the watch survives with a
                // future retry instant.
                self.detach_heap_slot(slot);
                self.refresh_next_due();
                self.due.push((id, kind));
            } else {
                self.sync_heap_slot(slot);
                // Guard against `i64::MAX` saturating arithmetic ever spinning.
                if self.entries[slot].heap_pos == 0
                    && self
                        .due_heap
                        .first()
                        .is_some_and(|&(next_at, _)| next_at <= now_us)
                {
                    break;
                }
            }
        }
    }

    /// Tracks newly open orders, drops ended ones, and collects due watches
    /// into `self.due`. O(1) when idle; O(open + K_due log W) otherwise.
    fn collect(&mut self, oms: &OrderManagementSystem, now_us: i64) {
        self.sync_from_oms(oms, now_us);
        if self.due_heap.is_empty() || now_us < self.next_due_us {
            self.due.clear();
            return;
        }
        self.collect_due(oms, now_us);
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
/// or the owner's stop is on, nor when the risk engine's pre-trade check
/// refuses it (a halt, the daily loss, the position limit). O(1).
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
        return SendPlan::Nothing(ENTRY_BLOCKED);
    }
    if ctx.owner.is_stopped() {
        return SendPlan::Nothing(ENTRY_OWNER_STOP);
    }
    // F&O ban list: the rest of an entry is a new position like any other.
    let now = crate::fno_ban::ist_secs_of_nanos(crate::live_fill::wall_ist_ns());
    if let Some(refusal) = ctx.ban.refuses(now, shape.security_id, shape.segment) {
        crate::fno_ban::count_refusal(refusal, "resend");
        return SendPlan::Nothing(refusal.as_str());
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

/// Why [`plan_send`] holds an entry back: today's feed-time alarm, or the
/// owner's stop.
const ENTRY_BLOCKED: &str = "entry_blocked";
const ENTRY_OWNER_STOP: &str = "owner_stop";

/// A self-test entry not sent for `reason` is a skipped test, not a failed
/// one: its outcome label and text, each naming the real cause.
fn self_test_skip(reason: &str) -> Option<(&'static str, &'static str)> {
    match reason {
        ENTRY_BLOCKED => Some((super::SKIP_OUTCOME_FEED_TIME, super::SKIP_TEXT_FEED_TIME)),
        ENTRY_OWNER_STOP => Some((super::SKIP_OUTCOME_OWNER_STOP, super::SKIP_TEXT_OWNER_STOP)),
        _ => None,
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
    drive_collected_due(
        tracker,
        oms,
        risk,
        book,
        self_test,
        ctx,
        now_us,
        secs_of_day,
    )
    .await;
}

/// Mark-path C2 fast entry: skips the OMS active-set discovery scan and pops
/// strictly due watches from `due_heap` in **O(K_due log W), zero heap alloc**.
// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_order_tracker_due_only(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    now_us: i64,
    secs_of_day: u32,
) {
    tracker.collect_due(oms, now_us);
    drive_collected_due(
        tracker,
        oms,
        risk,
        book,
        self_test,
        ctx,
        now_us,
        secs_of_day,
    )
    .await;
}

// APPROVED: argument list mirrors the single-owner loop's split borrows
#[allow(clippy::too_many_arguments)]
async fn drive_collected_due(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    self_test: &mut SelfTestState,
    ctx: &RuntimeCtx,
    now_us: i64,
    secs_of_day: u32,
) {
    if tracker.due.is_empty() {
        return;
    }
    let due = std::mem::take(&mut tracker.due);
    for (id, kind) in &due {
        match kind {
            StepKind::Wait => {}
            StepKind::GiveUp => {
                let resends = tracker.get_watch(id).map_or(0, |w| w.resends);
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
                let (cancelled_old, placed_new) =
                    resend(tracker, oms, risk, self_test, ctx, id, now_us, secs_of_day).await;
                tracker.ensure_heap_synced(id);
                if cancelled_old {
                    book.sync_pending_paper_order(oms, id, None);
                }
                for new_id in &placed_new {
                    book.sync_pending_paper_order(oms, new_id, None);
                }
            }
            StepKind::PlacePending => {
                let placed_new =
                    place_pending(tracker, oms, risk, self_test, ctx, id, now_us, secs_of_day)
                        .await;
                for new_id in &placed_new {
                    book.sync_pending_paper_order(oms, new_id, None);
                }
                tracker.ensure_heap_synced(id);
            }
        }
    }
    tracker.due = due;
    tracker.due.clear();
}

/// Stops asking for a re-send of `id` (left open, or alerted already).
fn stop_watch(tracker: &mut OrderTracker, id: &str) {
    tracker.mutate_watch(id, |w| w.given_up = true);
}

/// Cancels the open remainder of `id` and sends what [`plan_send`] allows as
/// MARKET. Returns `(old_cancelled, newly_placed_order_ids)` so the caller can
/// sync `pending_paper` in O(1) without a full book rebuild.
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
) -> (bool, Vec<String>) {
    let Some(order) = oms.order(id) else {
        tracker.remove_watch(id);
        return (false, Vec::new());
    };
    let remaining = order.quantity.saturating_sub(order.traded_qty);
    let shape = OrderShape::of(order);
    if remaining <= 0 {
        // Nothing left to send: stop asking (the order ends on its next update).
        stop_watch(tracker, id);
        return (false, Vec::new());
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
        return (false, Vec::new());
    }
    if !resend_window_open(&ctx.calendar, now_us, secs_of_day) {
        // Never sent outside an active trading session (regular < 15:30 IST,
        // or the active Muhurat / special session window).
        stop_watch(tracker, id);
        info!(
            order_id = %id,
            secs_of_day_ist = secs_of_day,
            "order tracker: open order not re-sent outside active session window"
        );
        return (false, Vec::new());
    }
    match oms.cancel_order(id).await {
        Ok(()) => {}
        Err(err) if refusal_clears_with_time(&err) => {
            tracker.mutate_watch(id, |w| {
                w.retry_at_us = now_us.saturating_add(RETRY_AFTER_US);
            });
            return (false, Vec::new());
        }
        Err(OmsError::OrderTerminal { .. }) => {
            // It ended meanwhile.
            tracker.remove_watch(id);
            return (false, Vec::new());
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
            return (false, Vec::new());
        }
    }
    // The fill state the cancel left (dry-run: exact).
    let remaining = oms
        .order(id)
        .map_or(remaining, |o| o.quantity.saturating_sub(o.traded_qty));
    let waited_on_by_self_test = names_order(self_test, id);
    tracker.mutate_watch(id, |w| w.self_test = waited_on_by_self_test);
    let placed_new = match plan_send(&shape, remaining, risk, ctx) {
        SendPlan::Send(qty) => {
            if qty < remaining {
                report_not_resent(id, remaining.saturating_sub(qty), "above_position");
            }
            let resends = tracker.get_watch(id).map_or(0, |w| w.resends);
            place_again(
                tracker,
                oms,
                self_test,
                id,
                shape.market_request(qty),
                resends,
                now_us,
            )
            .await
        }
        SendPlan::Nothing(reason) => {
            tracker.remove_watch(id);
            report_not_resent(id, remaining, reason);
            if waited_on_by_self_test && let Some((outcome, why)) = self_test_skip(reason) {
                self_test.skip_with(crate::trade_safety::ist_day_now(), outcome, why);
            }
            Vec::new()
        }
    };
    (true, placed_new)
}

/// Sends again a remainder already cancelled (an earlier re-send refused by
/// a gate that clears with time), re-deciding with [`plan_send`] each time.
/// Returns the newly placed order ids (empty when nothing was placed).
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
) -> Vec<String> {
    let Some(watch) = tracker.get_watch(id) else {
        return Vec::new();
    };
    let qty = watch.resend_pending_qty;
    let shape = match oms.order(id) {
        Some(order) => OrderShape::of(order),
        None => {
            tracker.remove_watch(id);
            return Vec::new();
        }
    };
    if watch.self_test && !names_order(self_test, id) {
        // The self-test moved on (its timeout ended the cycle): its order is
        // not sent again.
        tracker.remove_watch(id);
        report_not_resent(id, qty, "self_test_ended");
        return Vec::new();
    }
    if !resend_window_open(&ctx.calendar, now_us, secs_of_day) {
        tracker.remove_watch(id);
        metrics::counter!(NOT_RESENT_COUNTER).increment(1);
        error!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            source = "order_resend_too_late",
            order_id = %id,
            qty,
            secs_of_day_ist = secs_of_day,
            "OMS-GAP-01: cancelled remainder not sent again inside active session window"
        );
        return Vec::new();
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
            .await
        }
        SendPlan::Nothing(reason) => {
            tracker.remove_watch(id);
            report_not_resent(id, qty, reason);
            if watch.self_test
                && let Some((outcome, why)) = self_test_skip(reason)
            {
                self_test.skip_with(crate::trade_safety::ist_day_now(), outcome, why);
            }
            Vec::new()
        }
    }
}

/// Places `request` as the next re-send of `old_id`; on a refusal that
/// clears with time keeps the quantity pending and retries in 1 s.
/// Returns the id of every replacement order the OMS accepted (more than one
/// when a freeze limit cut it), so each is put on the pending paper book.
async fn place_again(
    tracker: &mut OrderTracker,
    oms: &mut OrderManagementSystem,
    self_test: &mut SelfTestState,
    old_id: &str,
    request: PlaceOrderRequest,
    resends: u8,
    now_us: i64,
) -> Vec<String> {
    let qty = request.quantity;
    // One order, or whole-lot pieces when a freeze limit loaded since the
    // first send no longer lets one order carry it (`[freeze_limits]`).
    match crate::freeze_limits::place_in_pieces(oms, request).await {
        Ok(new_ids) => {
            let attempt = resends.saturating_add(1);
            tracker.remove_watch(old_id);
            for id in &new_ids {
                let new_key = oms
                    .order_key_arc(id)
                    .unwrap_or_else(|| Arc::from(id.as_str()));
                tracker.insert_watch(new_key, Watch::new(now_us, attempt));
            }
            // The self-test sends one unit, so its order is never cut.
            if let Some(last) = new_ids.last() {
                follow_in_self_test(self_test, old_id, last);
            }
            metrics::counter!(RESENT_COUNTER).increment(1);
            info!(
                old_order_id = %old_id,
                new_order_ids = ?new_ids,
                qty,
                attempt,
                "order tracker: unfilled order cancelled and sent again as MARKET"
            );
            new_ids
        }
        Err(err) if refusal_clears_with_time(&err) => {
            tracker.mutate_watch(old_id, |w| {
                w.resend_pending_qty = qty;
                w.retry_at_us = now_us.saturating_add(RETRY_AFTER_US);
            });
            Vec::new()
        }
        Err(err) => {
            tracker.remove_watch(old_id);
            metrics::counter!(NOT_RESENT_COUNTER).increment(1);
            error!(
                code = ErrorCode::OmsGapStateMachine.code_str(),
                source = "order_resend_refused",
                order_id = %old_id,
                qty,
                ?err,
                "OMS-GAP-01: cancelled remainder could not be sent again"
            );
            Vec::new()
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
        assert!(refusal_clears_with_time(&OmsError::OrderPathHalted {
            cause: "SAFETY_STATE_WRITE_FAILED"
        }));
        assert!(!refusal_clears_with_time(&OmsError::OrderPathHalted {
            cause: "CORRUPT_STATE"
        }));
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

    /// The rest of a cancelled entry is a new position: with the F&O ban list
    /// blocking and nothing loaded for today it is not sent again. The rest of
    /// an exit is.
    #[test]
    fn test_plan_send_asks_the_ban_list_for_entries_only() {
        let fno = tickvault_common::types::ExchangeSegment::NseFno;
        let shape = |side| OrderShape {
            security_id: 49081,
            segment: fno,
            side,
            product: tickvault_common::order_types::ProductType::Intraday,
            lot_size: 75,
        };
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let ctx = super::super::tests::make_ctx();
        let buy = shape(TransactionType::Buy);
        assert_eq!(plan_send(&buy, 75, &mut risk, &ctx), SendPlan::Send(75));
        ctx.ban.set_blocking(true);
        assert_eq!(
            plan_send(&buy, 75, &mut risk, &ctx),
            SendPlan::Nothing("fno_ban_contract_unknown")
        );
        risk.record_fill_in_segment(49081, fno, 2, 100.0, 75);
        let sell = shape(TransactionType::Sell);
        assert_eq!(plan_send(&sell, 75, &mut risk, &ctx), SendPlan::Send(75));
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

    #[test]
    fn test_min_heap_orders_watches_and_updates_next_due_on_mutate_and_remove() {
        let mut t = OrderTracker::new();
        t.insert_watch(Arc::from("O-LATE"), Watch::new(30 * S, 0));
        t.insert_watch(Arc::from("O-EARLY"), Watch::new(10 * S, 0));
        t.insert_watch(Arc::from("O-MID"), Watch::new(20 * S, 0));
        assert_eq!(t.tracked(), 3);
        assert_eq!(t.next_due_us, 11 * S);
        assert!(!t.due(11 * S - 1));
        assert!(t.due(11 * S));

        // Removing the earliest promotes O-MID (21 s) to heap root in O(log W).
        t.remove_watch("O-EARLY");
        assert_eq!(t.tracked(), 2);
        assert_eq!(t.next_due_us, 21 * S);

        // Mutating O-MID to given_up (after checkpoints) detaches it from heap,
        // promoting O-LATE (31 s).
        t.mutate_watch("O-MID", |w| {
            w.checks_done = 5;
            w.given_up = true;
        });
        assert_eq!(t.next_due_us, 31 * S);

        // Removing O-LATE leaves only given_up O-MID -> next_due_us = i64::MAX.
        t.remove_watch("O-LATE");
        assert_eq!(t.next_due_us, i64::MAX);
        assert_eq!(t.tracked(), 1);
    }

    #[test]
    fn test_wave27_muhurat_no_orders_cutoff_uses_session_end() {
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };
        let cal = tickvault_common::trading_calendar::TradingCalendar::from_config(
            &tickvault_common::config::TradingConfig {
                market_open_time: "09:15:00".to_owned(),
                market_close_time: "15:30:00".to_owned(),
                order_cutoff_time: "15:29:00".to_owned(),
                data_collection_start: "09:00:00".to_owned(),
                data_collection_end: "16:00:00".to_owned(),
                timezone: "Asia/Kolkata".to_owned(),
                max_orders_per_second: 10,
                nse_holidays: vec![tickvault_common::config::NseHolidayEntry {
                    date: "2026-12-25".to_owned(),
                    name: "Christmas".to_owned(),
                }],
                muhurat_trading_dates: vec![
                    // Sunday Muhurat 18:15-19:15 (replaces ordinary hours).
                    tickvault_common::config::MuhuratTradingEntry {
                        date: "2026-11-08".to_owned(),
                        name: "Diwali Muhurat".to_owned(),
                        session_start_ist: "18:15".to_owned(),
                        session_end_ist: "19:15".to_owned(),
                    },
                    // Dual-session regular Wednesday + pre-09:15 special 07:45-08:30.
                    tickvault_common::config::MuhuratTradingEntry {
                        date: "2026-11-18".to_owned(),
                        name: "Early Weekday Special".to_owned(),
                        session_start_ist: "07:45".to_owned(),
                        session_end_ist: "08:30".to_owned(),
                    },
                    // Dual-session regular Thursday + evening Muhurat 18:15-19:15.
                    tickvault_common::config::MuhuratTradingEntry {
                        date: "2026-11-19".to_owned(),
                        name: "Evening Weekday Muhurat".to_owned(),
                        session_start_ist: "18:15".to_owned(),
                        session_end_ist: "19:15".to_owned(),
                    },
                    // Cut-short weekday 09:15-12:30 (replaces ordinary hours).
                    tickvault_common::config::MuhuratTradingEntry {
                        date: "2026-11-20".to_owned(),
                        name: "Shortened Friday".to_owned(),
                        session_start_ist: "09:15".to_owned(),
                        session_end_ist: "12:30".to_owned(),
                    },
                    // Saturday Drill 09:15-12:30 with break 10:00-11:30.
                    tickvault_common::config::MuhuratTradingEntry {
                        date: "2026-05-16".to_owned(),
                        name: "Saturday Drill".to_owned(),
                        session_start_ist: "09:15".to_owned(),
                        session_end_ist: "12:30".to_owned(),
                    },
                ],
                nse_mock_trading_dates: Vec::new(),
            },
        )
        .and_then(|c| {
            c.with_special_days(&SpecialSessionsConfig {
                days: vec![SpecialDayEntry {
                    date: "2026-05-16".to_owned(),
                    kind: SpecialDayKind::Drill,
                    circular: "NSE/DRILL".to_owned(),
                    break_start_ist: "10:00".to_owned(),
                    break_end_ist: "11:30".to_owned(),
                }],
                ..SpecialSessionsConfig::default()
            })
        })
        .expect("calendar");
        let ist_us = |y: i32, mo: u32, d: u32, h: u32, mi: u32| -> (i64, u32) {
            let utc = chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap()
                .and_utc()
                .timestamp()
                - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
            (utc * MICROS_PER_SEC, h * 3600 + mi * 60)
        };

        // Sunday Muhurat 18:15-19:15: open only inside [18:15, 19:15).
        let (u, s) = ist_us(2026, 11, 8, 10, 0);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 8, 18, 14);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 8, 18, 30);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 8, 19, 15);
        assert!(!resend_window_open(&cal, u, s));

        // Ordinary trading Monday: closed before 09:15, open in [09:15, 15:30), closed from 15:30.
        let (u, s) = ist_us(2026, 11, 9, 8, 45);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 9, 9, 14);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 9, 9, 15);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 9, 10, 0);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 9, 15, 30);
        assert!(!resend_window_open(&cal, u, s));

        // Dual-session regular Wednesday + pre-09:15 special 07:45-08:30:
        // open in [07:45, 08:30) and [09:15, 15:30), CLOSED in pre-09:15 gap [08:30, 09:15)!
        let (u, s) = ist_us(2026, 11, 18, 7, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 18, 8, 0);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 18, 8, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 18, 8, 45);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 18, 9, 14);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 18, 9, 15);
        assert!(resend_window_open(&cal, u, s));

        // Dual-session regular Thursday + evening Muhurat: open during regular
        // [09:15, 15:30) AND evening [18:15, 19:15), closed pre-09:15, in gap [15:30, 18:15), and >= 19:15.
        let (u, s) = ist_us(2026, 11, 19, 9, 0);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 19, 10, 0);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 19, 15, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 19, 16, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 19, 18, 30);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 19, 19, 15);
        assert!(!resend_window_open(&cal, u, s));

        // Cut-short Friday 09:15-12:30: open inside [09:15, 12:30), closed at 14:00.
        let (u, s) = ist_us(2026, 11, 20, 10, 0);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 20, 12, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 20, 14, 0);
        assert!(!resend_window_open(&cal, u, s));

        // Saturday Drill 09:15-12:30 with break 10:00-11:30.
        let (u, s) = ist_us(2026, 5, 16, 9, 30);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 5, 16, 10, 30);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 5, 16, 11, 45);
        assert!(resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 5, 16, 12, 30);
        assert!(!resend_window_open(&cal, u, s));

        // Closed holiday and weekend: never open.
        let (u, s) = ist_us(2026, 12, 25, 10, 0);
        assert!(!resend_window_open(&cal, u, s));
        let (u, s) = ist_us(2026, 11, 7, 10, 0);
        assert!(!resend_window_open(&cal, u, s));
    }

    #[test]
    fn test_wave42_order_tracker_metrics_preregistered() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let _tracker = OrderTracker::new();
        });
        let page = handle.render();
        for expected in [
            "tv_order_tracker_resent_total 0",
            "tv_order_tracker_gave_up_total 0",
            "tv_order_tracker_not_resent_total 0",
        ] {
            assert!(
                page.contains(expected),
                "missing pre-registered metric `{expected}` in:\n{page}"
            );
        }
    }
}
