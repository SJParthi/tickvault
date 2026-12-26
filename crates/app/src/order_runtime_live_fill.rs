//! The order runtime's arm for the live paper fill chain (plan item LF-6b).
//!
//! The chain sends a paper order only once its worst-case fill is worked out
//! (owner rules of 2026-11-12). This arm then, in one go, on the runtime's
//! single-owner books:
//!
//! 1. refuses unless the OMS is dry-run (it always is: `dry_run` is
//!    hard-wired true; this is the belt to that brace);
//! 2. runs the risk engine's pre-trade check for the instrument;
//! 3. places a LIMIT order on the dry-run OMS (no HTTP; a `PAPER-n` id);
//! 4. applies the worked-out fill through the OMS state machine and the risk
//!    engine (`TRADED`, or `PART_TRADED` for part of it);
//! 5. cancels any remainder (owner rule: a partial fill's remainder is
//!    cancelled after the 60 s window); if the OMS cancel is refused by its
//!    rate, budget or circuit gate, the dry-run order is closed with a local
//!    CANCELLED update through the state machine, so no paper remainder stays
//!    open for a mark-driven filler;
//!
//! and writes a `live_order_events` row for each step (Sent, Ack, Fill,
//! Cancel, or Reject with the reason). A 1 s close for an instrument with a
//! paper position marks it to market (owner rule).
//!
//! Cold path: per paper order and per marked second, never per tick.

use tickvault_common::order_types::{
    OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_core::websocket::frame_ring::FrameRingReceiver;
use tickvault_storage::live_order_events_persistence::{LiveOrderEvent, LiveOrderEventKind};
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::oms::{ManagedOrder, OmsError, OrderManagementSystem, PlaceOrderRequest};
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::RiskCheck;
use tokio::sync::MutexGuard;
use tracing::{error, info, warn};

use super::{BookState, LegPnlKind, RuntimeCtx, apply_fill, emit_leg_pnl, synthesize_paper_fill};
use crate::live_fill::chain::{PaperCmd, PaperExecution, PositionReport};
use crate::live_fill::paper_rows::{self, clamp_exit};
use tickvault_common::error_code::ErrorCode;

/// Receives one command while the arm is armed; pends forever without a
/// receiver (the `select!` arm is also disabled then).
pub(super) async fn recv_live_fill(
    rx: &mut Option<MutexGuard<'_, FrameRingReceiver<PaperCmd>>>,
) -> Option<PaperCmd> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// The paper fill update for `traded_qty` shares at `avg`: `TRADED` when it
/// covers the order, `PART_TRADED` otherwise. `None` for a non-positive
/// quantity or price (never fabricated). O(1).
pub(super) fn synthesize_paper_fill_qty(
    order: &ManagedOrder,
    avg: f64,
    segment_code: u8,
    traded_qty: i64,
) -> Option<OrderUpdate> {
    if traded_qty <= 0 {
        return None;
    }
    let mut u = synthesize_paper_fill(order, avg, segment_code)?;
    let traded = traded_qty.min(order.quantity);
    u.traded_qty = traded;
    u.remaining_quantity = order.quantity.saturating_sub(traded);
    u.order_type = "LIMIT".to_owned();
    if traded < order.quantity {
        u.status = "PART_TRADED".to_owned();
    }
    Some(u)
}

/// Closes a DRY-RUN order's open remainder with a local CANCELLED update
/// through the OMS state machine (the same path a broker cancel ack takes),
/// keeping the traded quantity and average already booked. No rate, budget
/// or circuit gate, no HTTP: used only after the OMS cancel was refused (here
/// and in the 15:30 close sweep), and only on a dry-run OMS. `Ok` when the
/// order is terminal afterwards. O(1).
///
/// # Errors
/// The OMS is not dry-run, the order is unknown, or the state machine refused
/// the transition (the reason text).
pub(super) fn close_paper_remainder(
    oms: &mut OrderManagementSystem,
    order_id: &str,
    segment_code: u8,
) -> Result<(), String> {
    if !oms.is_dry_run() {
        return Err("not_dry_run".to_owned());
    }
    let Some(order) = oms.order(order_id).cloned() else {
        return Err("order_not_found".to_owned());
    };
    if order.is_terminal() {
        return Ok(());
    }
    let seed = if order.price.is_finite() && order.price > 0.0 {
        order.price
    } else {
        1.0
    };
    let Some(mut u) = synthesize_paper_fill(&order, seed, segment_code) else {
        return Err("no_update".to_owned());
    };
    u.status = "CANCELLED".to_owned();
    u.order_type = "LIMIT".to_owned();
    u.traded_qty = order.traded_qty;
    u.remaining_quantity = order.quantity.saturating_sub(order.traded_qty);
    u.traded_price = order.avg_traded_price;
    u.avg_traded_price = order.avg_traded_price;
    match oms.handle_order_update(&u) {
        Ok(None) => {}
        Ok(Some(_)) => return Err("unexpected_fill".to_owned()),
        Err(e) => return Err(e.to_string()),
    }
    if oms.order(order_id).is_some_and(ManagedOrder::is_terminal) {
        Ok(())
    } else {
        Err("still_open".to_owned())
    }
}

/// Writes one row derived from the signal's template. Never waits; a full
/// channel is counted (the writer's channel is the same bound the chain uses).
fn emit(
    ctx: &RuntimeCtx,
    base: &LiveOrderEvent,
    kind: LiveOrderEventKind,
    seq: &mut i32,
    fill: impl FnOnce(&mut LiveOrderEvent),
) {
    let Some(tx) = ctx.live_fill_events.as_ref() else {
        return;
    };
    // The row and each step's fields are built by `live_fill::paper_rows`
    // (plan item LF-8), the same builder the offline replay uses.
    let mut row = paper_rows::order_row(base, crate::live_fill::wall_ist_ns(), kind, seq);
    fill(&mut row);
    if tx.try_send(row).is_err() {
        crate::live_fill::event_loss::note_event_row_dropped("live_fill_runtime_event_channel");
    }
}

/// One command from the chain (see the module docs). Returns whether it
/// can have changed the order set or a position, so the caller must republish
/// whether marks are wanted (an O(orders) scan): `false` for a `Mark`, which
/// only moves a price and re-runs the loss halt (LF-9 finding 4; it used to
/// pay the scan once per marked second per traded instrument).
pub(super) async fn handle_live_fill_cmd(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    cmd: PaperCmd,
) -> bool {
    match cmd {
        PaperCmd::Mark {
            security_id,
            segment,
            price,
        } => {
            if price.is_finite()
                && price > 0.0
                && risk.net_lots_for_in_segment(security_id, segment) != 0
            {
                risk.update_market_price_in_segment(security_id, segment, price);
                // One profit line a minute per held option, so the day's
                // deepest loss can be read back later.
                if risk.last_mark_in_segment(security_id, segment) == Some(price)
                    && book.held.note_price(
                        (security_id, segment),
                        chrono::Utc::now().timestamp(),
                        std::time::Instant::now(),
                    )
                {
                    emit_leg_pnl(
                        ctx.leg_pnl_tx.as_ref(),
                        risk,
                        security_id,
                        segment.binary_code(),
                        LegPnlKind::Mark,
                        price,
                    );
                }
                risk.evaluate_daily_loss_halt();
                crate::trade_diary::note_mark(security_id, segment, price);
            }
            false
        }
        PaperCmd::Execute(x) => {
            // Gate C (UTC-SAFETY, §28.7): the backstop for an entry the chain
            // sent before today's feed-time alarm fired. Checked first, so a
            // blocked entry spends no exit-retry round; it is refused with a
            // row and the position report (the chain waits for one on every
            // Execute). Blocked on the day it was decided OR today, so an
            // entry decided at 23:59:59 on the alarm day is still refused
            // after midnight. Exits pass. Cold: one atomic load per Execute,
            // plus the day's marker read once a day.
            if !x.exit && entry_blocked_by_feed_time(ctx.safety, &x) {
                refuse_feed_time_entry(risk, ctx, &x);
                return true;
            }
            // F&O ban list backstop, judged on the same candle end as the
            // chain's check. Exits pass.
            if !x.exit
                && let Some(refusal) = entry_on_ban_list(ctx.ban, &x)
            {
                refuse_banned_entry(risk, ctx, &x, refusal);
                return true;
            }
            // The owner's stop and pause buttons: the same backstop, for an
            // entry the chain sent just before the press. Exits pass.
            if !x.exit
                && let Some(reason) = owner_refusal(ctx.owner, &x)
            {
                refuse_for_owner(risk, ctx, &x, reason);
                return true;
            }
            // An exit arriving while earlier exits wait for the order gates
            // goes to the back of their queue without a place attempt: the
            // gates that refused them are still closed, and every refused
            // attempt costs an order-budget unit and an alert (LF-6b review
            // round 3, findings 3 and 4). Exits keep their order.
            if x.exit && !book.live_fill_exit_retry.is_empty() {
                queue_exit_retry(book, risk, ctx, ExitRetry::waiting(x));
                return true;
            }
            // An entry for an instrument whose exit is waiting must not book
            // before that exit (audit 2026-11-14): placed at once, a reversal
            // entry booked first, the exit's resend was clamped against the
            // position the entry left and refused, and the book ended flat
            // where the decisions meant short. So what waits is sent first,
            // in order, through the gates as they stand now (round 2: the
            // entry is never held, so it takes no slot in the exits' queue
            // and is never booked later at a stale price). If the instrument
            // still has an exit waiting, the shared gate that refused it is
            // closed, and the entry is refused now, as its own attempt would
            // have been.
            if waits_for_same_instrument(&book.live_fill_exit_retry, &x) {
                let refusal = retry_live_fill_exits(oms, risk, book, ctx).await;
                if waits_for_same_instrument(&book.live_fill_exit_retry, &x) {
                    refuse_behind_waiting_exit(risk, ctx, &x, refusal);
                    return true;
                }
            }
            let before = risk.net_lots_for_in_segment(x.security_id, x.segment);
            let late = late_exit(risk, &x);
            let sent = late.as_ref().unwrap_or(&x);
            match execute(oms, risk, book, ctx, sent).await {
                Placed::RetryExit(err) => {
                    // Once per exit: its later resends log nothing.
                    warn!(
                        code = ErrorCode::OmsGapRateLimit.code_str(),
                        source = "live_fill_exit_waits_for_order_limit",
                        security_id = x.security_id,
                        err = %err,
                        "OMS-GAP-04: a paper exit was refused by an order limit; it is sent \
                         again every second, for up to an hour"
                    );
                    queue_exit_retry(book, risk, ctx, ExitRetry::new(x, err));
                }
                Placed::Done => report_booked(risk, ctx, sent, before),
            }
            true
        }
    }
}

/// Exits a time-rolling OMS gate refused, kept for a resend: four times the
/// orders the chain can hold at once, so a burst of finishing windows plus a
/// minute of refusals fits.
pub(super) const LIVE_FILL_EXIT_RETRY_CAPACITY: usize =
    crate::live_fill::fill_window::MAX_PENDING_ORDERS * 4;
/// Resends (one per 1 s housekeeping tick) before an exit is given up with a
/// Reject row: one hour, the per-hour order budget's window.
pub(super) const LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS: u32 = 3_600;
/// Counter of exit resends (local `/metrics` only).
pub(crate) const LIVE_FILL_EXIT_RETRIES_COUNTER: &str = "tv_live_fill_exit_retries_total";

/// What one place attempt came to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Placed {
    /// Placed, or refused for good with a row.
    Done,
    /// An exit a rate, budget, order-book or circuit gate refused: no row
    /// yet, to be sent again (the reason text).
    RetryExit(String),
}

/// One exit waiting for a resend.
#[derive(Debug)]
pub(super) struct ExitRetry {
    x: Box<PaperExecution>,
    attempts: u32,
    last_err: String,
}

impl ExitRetry {
    fn new(x: Box<PaperExecution>, err: String) -> Self {
        Self {
            x,
            attempts: 1,
            last_err: err,
        }
    }

    /// An exit queued behind earlier ones without a place attempt.
    fn waiting(x: Box<PaperExecution>) -> Self {
        Self {
            x,
            attempts: 0,
            last_err: "queued_behind_earlier_exits".to_owned(),
        }
    }
}

/// `x` priced for a late send, judged at each try on the newest mark; `None`
/// when it is in time. The queued exit keeps its first price. One probe, O(1).
fn late_exit(risk: &RiskEngine, x: &PaperExecution) -> Option<PaperExecution> {
    let newest = risk.last_mark_in_segment(x.security_id, x.segment);
    paper_rows::price_late_exit(x, newest, crate::live_fill::wall_ist_ns())
}

/// Whether an exit waiting for a resend is for `x`'s instrument (the
/// composite `(security_id, segment)` key). O(waiting), at most
/// [`LIVE_FILL_EXIT_RETRY_CAPACITY`]; O(1) when nothing waits. Cold.
fn waits_for_same_instrument(waiting: &[ExitRetry], x: &PaperExecution) -> bool {
    waiting
        .iter()
        .any(|r| r.x.security_id == x.security_id && r.x.segment == x.segment)
}

/// Refuses an entry whose instrument still has an exit waiting after the
/// waiting exits were sent: one Reject row naming the gate refusal that
/// ended that round, and the position report. Nothing is booked. Cold.
fn refuse_behind_waiting_exit(
    risk: &RiskEngine,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
    refusal: Option<String>,
) {
    let gate = refusal.unwrap_or_else(|| "queued_behind_earlier_exits".to_owned());
    let mut seq = x.next_seq;
    emit(ctx, &x.base, LiveOrderEventKind::Reject, &mut seq, |row| {
        paper_rows::fill_reject(row, x, format!("{gate};behind_waiting_exit"));
    });
    report_position(risk, ctx, x);
}

/// Whether today's (or the entry's decision day's) feed-time alarm blocks
/// `x` (UTC-SAFETY gate C). Seeds today from the markers once a day, so a
/// day roll is covered even with the drain gone. O(1) after the first call
/// of a day.
fn entry_blocked_by_feed_time(
    safety: &crate::trade_safety::SafetySwitch,
    x: &PaperExecution,
) -> bool {
    let today = crate::trade_safety::ist_day_now();
    crate::trade_safety::ensure_seeded(safety, today);
    let decided = crate::trade_safety::ist_day_of_ist_nanos(x.base.ts_ist_nanos);
    safety.blocked_on(decided).is_some() || safety.blocked_on(today).is_some()
}

/// Refuses an entry while today's feed-time alarm is on: one Reject row
/// (`refused:feed_time_alarm`, a runtime reject in the LF-7 report), the
/// counter, and the position report. Nothing is booked. Cold.
fn refuse_feed_time_entry(risk: &RiskEngine, ctx: &RuntimeCtx, x: &PaperExecution) {
    metrics::counter!(crate::trade_safety::RUNTIME_BLOCKED_COUNTER).increment(1);
    let mut seq = x.next_seq;
    emit(ctx, &x.base, LiveOrderEventKind::Reject, &mut seq, |row| {
        paper_rows::fill_reject(
            row,
            x,
            crate::trade_safety::RUNTIME_REASON_FEED_TIME_ALARM.to_owned(),
        );
    });
    report_position(risk, ctx, x);
}

/// What the F&O ban list says about `x`, on its decision candle's end (its
/// row's time when the candle is not on it). O(1).
fn entry_on_ban_list(
    gate: &crate::fno_ban::BanGate,
    x: &PaperExecution,
) -> Option<crate::fno_ban::BanRefusal> {
    let at = x.base.candle_end_ist_nanos.unwrap_or(x.base.ts_ist_nanos);
    gate.refuses(
        crate::fno_ban::ist_secs_of_nanos(at),
        x.security_id,
        x.segment,
    )
}

/// Refuses an entry the F&O ban list does not allow: one Reject row, the
/// counter and the position report. Nothing is booked. Cold.
fn refuse_banned_entry(
    risk: &RiskEngine,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
    refusal: crate::fno_ban::BanRefusal,
) {
    crate::fno_ban::count_refusal(refusal, "runtime");
    let mut seq = x.next_seq;
    emit(ctx, &x.base, LiveOrderEventKind::Reject, &mut seq, |row| {
        paper_rows::fill_reject(row, x, refusal.runtime_reason().to_owned());
    });
    report_position(risk, ctx, x);
}

/// Why the owner's buttons refuse the entry `x`, judged at the instant it was
/// decided. O(strategy slots), per paper order.
fn owner_refusal(
    owner: &tickvault_common::owner_control::OwnerControl,
    x: &PaperExecution,
) -> Option<&'static str> {
    let decided = x.base.decision_ist_nanos.unwrap_or(x.base.ts_ist_nanos);
    owner
        .entry_block(owner.strategy_slot(&x.base.recipe), decided)
        .map(crate::owner_trading::runtime_reason)
}

/// Refuses an entry for the owner's stop or pause: one Reject row and the
/// position report. Nothing is booked. Cold.
fn refuse_for_owner(risk: &RiskEngine, ctx: &RuntimeCtx, x: &PaperExecution, reason: &'static str) {
    let mut seq = x.next_seq;
    emit(ctx, &x.base, LiveOrderEventKind::Reject, &mut seq, |row| {
        paper_rows::fill_reject(row, x, reason.to_owned());
    });
    report_position(risk, ctx, x);
}

/// A refusal that clears as time passes: the per-second rate limit, the
/// per-minute/hour/day budget, the order-book ceiling (reset daily), the
/// circuit breaker, and (2026-12-24) the halt for a safety file that could
/// not be written, which ends with the next good write. That halt still
/// refuses every order while it is on; an exit it refused is kept and sent
/// again instead of being dropped with the paper position still open. A
/// corrupt-file halt or a field-validation refusal never clears. O(1).
fn place_refusal_rolls_over(err: &OmsError) -> bool {
    matches!(
        err,
        OmsError::RateLimited
            | OmsError::OrderBudgetExhausted { .. }
            | OmsError::OrderBookFull { .. }
            | OmsError::CircuitBreakerOpen
            | OmsError::OrderPathHalted {
                cause: "SAFETY_STATE_WRITE_FAILED"
            }
    )
}

/// Counter: position reports the chain's channel had no room for (local
/// `/metrics` only; LF-9 finding 2).
pub(crate) const POSITION_REPORTS_DROPPED: &str = "tv_live_fill_position_reports_dropped_total";

/// Tells the chain what the paper book holds for `x`'s instrument now that
/// `x` (as the chain sent it) is booked, refused or given up (LF-9 finding
/// 2). Never waits: a full channel is counted, and the chain then keeps the
/// shares it counted for `x` until the daily reset. O(1), one risk probe.
/// For an `x` nothing was booked for; [`report_booked`] is the one after a
/// place attempt.
fn report_position(risk: &RiskEngine, ctx: &RuntimeCtx, x: &PaperExecution) {
    let net = risk.net_lots_for_in_segment(x.security_id, x.segment);
    report_booked(risk, ctx, x, net);
}

/// [`report_position`] with the lots held just before the place attempt
/// (`before_lots`), so the strategies' books read `x`'s own fill as the
/// difference and nothing else (a position lost in a restart is not a fill).
/// O(1), one risk probe.
fn report_booked(risk: &RiskEngine, ctx: &RuntimeCtx, x: &PaperExecution, before_lots: i32) {
    let Some(tx) = ctx.live_fill_positions.as_ref() else {
        return;
    };
    let net = risk.net_lots_for_in_segment(x.security_id, x.segment);
    let report = crate::live_fill::chain::PositionReport {
        runtime_before_shares: Some(
            i64::from(before_lots).saturating_mul(i64::from(x.lot_size.max(1))),
        ),
        ..paper_rows::position_report(x, net)
    };
    if tx.try_send(report).is_err() {
        // Rare: the channel is sized to every Execute that can be in flight.
        // One line per drop, per finished paper order, never per tick.
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "live_fill_position_report_dropped",
            security_id = x.security_id,
            "live paper fill chain: a position report found its channel full; the \
             chain keeps the shares it counted for this instrument until the daily \
             reset (paper only, no order is placed)"
        );
        metrics::counter!(POSITION_REPORTS_DROPPED).increment(1);
    }
}

/// Tells the chain every position read back after a restart, once, before any
/// command: without it the chain thinks it holds nothing, so it sends no
/// prices for them and refuses to sell them. `expected_shares` is 0: no
/// Execute of the chain's stands behind it. O(open positions), cold.
pub(super) fn report_restored_positions(risk: &RiskEngine, ctx: &RuntimeCtx) {
    let Some(tx) = ctx.live_fill_positions.as_ref() else {
        return;
    };
    for (security_id, segment) in risk.open_position_keys() {
        let Some(pos) = risk.position_in_segment(security_id, segment) else {
            continue;
        };
        let report = PositionReport {
            signal_id: None,
            security_id,
            segment: segment.binary_code(),
            expected_shares: 0,
            runtime_net_shares: i64::from(pos.net_lots)
                .saturating_mul(i64::from(pos.lot_size.max(1))),
            runtime_before_shares: None,
            booked_avg_paise: None,
        };
        if tx.try_send(report).is_err() {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_position_report_dropped",
                security_id,
                "live paper fill chain: a restored position could not be reported; the chain \
                 sends no price for it and new paper entries stay refused (paper only)"
            );
            metrics::counter!(POSITION_REPORTS_DROPPED).increment(1);
        }
    }
}

/// How long the shutdown waits for the chain's last commands. The chain
/// thread wakes at least every 5 ms, so this is only reached when it is stuck.
const SHUTDOWN_DRAIN_MS: u64 = 500;

/// A clean stop: books the commands the chain already sent, until its channel
/// closes or [`SHUTDOWN_DRAIN_MS`] passes, then writes a Reject row for every
/// exit still waiting. Nothing to do without a chain. Cold, once.
pub(super) async fn drain_at_shutdown(
    rx: &mut Option<MutexGuard<'_, FrameRingReceiver<PaperCmd>>>,
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
) {
    if rx.is_none() {
        return;
    }
    let drain = async {
        while let Some(cmd) = recv_live_fill(rx).await {
            handle_live_fill_cmd(oms, risk, book, ctx, cmd).await;
        }
    };
    let wait = std::time::Duration::from_millis(SHUTDOWN_DRAIN_MS);
    if tokio::time::timeout(wait, drain).await.is_err() {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "live_fill_shutdown_drain_timeout",
            "live paper fill chain: it had not stopped when the order runtime did; paper \
             commands it sends after this are not booked (paper only)"
        );
    }
    refuse_waiting_exits(book, ctx, crate::restart_holding::PROCESS_SHUTDOWN);
}

/// Writes one Reject row per exit still waiting for the order gates and
/// empties the queue: at the daily reset and at a clean stop, where they
/// would otherwise vanish. O(waiting), cold.
pub(super) fn refuse_waiting_exits(book: &mut BookState, ctx: &RuntimeCtx, why: &str) {
    for r in book.live_fill_exit_retry.drain(..) {
        let mut seq = r.x.next_seq;
        emit(
            ctx,
            &r.x.base,
            LiveOrderEventKind::Reject,
            &mut seq,
            |row| paper_rows::fill_reject(row, &r.x, format!("{};{why}", r.last_err)),
        );
    }
}

/// Keeps `r` for the next housekeeping tick, or gives it up with one Reject
/// row when the queue is full or its attempts are spent (the chain is told
/// nothing was booked). Cold.
fn queue_exit_retry(book: &mut BookState, risk: &RiskEngine, ctx: &RuntimeCtx, r: ExitRetry) {
    if r.attempts < LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS
        && book.live_fill_exit_retry.len() < LIVE_FILL_EXIT_RETRY_CAPACITY
    {
        book.live_fill_exit_retry.push(r);
        return;
    }
    let why = if r.attempts >= LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS {
        "retries_exhausted"
    } else {
        "retry_queue_full"
    };
    error!(
        code = ErrorCode::OrderReady01GateRefused.code_str(),
        source = "live_fill_exit_not_sent",
        security_id = r.x.security_id,
        attempts = r.attempts,
        why,
        "live paper fill: a paper exit the order gates kept refusing was given up; the \
         paper position stays open until the daily reset (paper only, no broker order)"
    );
    let mut seq = r.x.next_seq;
    emit(
        ctx,
        &r.x.base,
        LiveOrderEventKind::Reject,
        &mut seq,
        |row| paper_rows::fill_reject(row, &r.x, format!("{};{why}", r.last_err)),
    );
    report_position(risk, ctx, &r.x);
}

/// Sends every waiting exit again: on the 1 s housekeeping tick, and when an
/// entry arrives for an instrument whose exit waits (audit 2026-11-14). Each
/// exit is clamped afresh against the position held now, so an exit whose
/// position another order already closed is refused `exit_without_position`.
/// Returns the gate refusal that ended the round, `None` when every exit was
/// sent. O(1) when nothing waits; else O(waiting), at most
/// [`LIVE_FILL_EXIT_RETRY_CAPACITY`]. Cold.
///
/// Honest limit: a round run for an arriving entry and refused counts one
/// more attempt on the exit at the head of the queue, so a burst of such
/// entries spends its [`LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS`] sooner than one
/// hour; each such attempt is a real refused place (the entry's own attempt
/// would have cost the same order-budget unit before).
pub(super) async fn retry_live_fill_exits(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
) -> Option<String> {
    if book.live_fill_exit_retry.is_empty() {
        return None;
    }
    let waiting = std::mem::take(&mut book.live_fill_exit_retry);
    // The first refusal ends the round (LF-6b review round 3, findings 3 and
    // 4): every refusal that rolls over is a gate shared by all orders (rate,
    // budget, order book, circuit), so the exits after it would only be
    // refused too, each costing an order-budget unit (the OMS takes it before
    // the rate check) and a High alert. They go back in order, untouched.
    let mut refusal: Option<String> = None;
    let mut sent: u64 = 0;
    for mut r in waiting {
        if refusal.is_some() {
            book.live_fill_exit_retry.push(r);
            continue;
        }
        sent = sent.saturating_add(1);
        let before = risk.net_lots_for_in_segment(r.x.security_id, r.x.segment);
        let late = late_exit(risk, &r.x);
        let sent_now = late.as_ref().unwrap_or(&r.x);
        match execute(oms, risk, book, ctx, sent_now).await {
            Placed::RetryExit(err) => {
                r.attempts = r.attempts.saturating_add(1);
                r.last_err.clone_from(&err);
                refusal = Some(err);
                queue_exit_retry(book, risk, ctx, r);
            }
            Placed::Done => report_booked(risk, ctx, sent_now, before),
        }
    }
    metrics::counter!(LIVE_FILL_EXIT_RETRIES_COUNTER).increment(sent);
    refusal
}

// The exit clamp (`clamp_exit`) moved to `live_fill::paper_rows` unchanged
// (plan item LF-8), shared with the offline replay.

pub(super) async fn execute(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
) -> Placed {
    execute_inner(oms, risk, book, ctx, x, None::<fn()>).await
}

/// Like [`execute`], but invokes `lead` once immediately before the first
/// emitted row (`Sent`/`Ack`/`Fill` or `Reject`) on any non-`RetryExit`
/// outcome, preserving chronological `seq = 0, 1, 2, 3` ordering while
/// emitting nothing on [`Placed::RetryExit`].
pub(super) async fn execute_with_lead<F: FnOnce()>(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
    lead: F,
) -> Placed {
    execute_inner(oms, risk, book, ctx, x, Some(lead)).await
}

async fn execute_inner<F: FnOnce()>(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
    mut lead: Option<F>,
) -> Placed {
    let mut seq = x.next_seq;
    // An exit is reduce-only against the paper position the risk engine
    // actually holds (LF-6b review finding 6): the chain cannot see a
    // refused or part-booked entry, so it may ask for more than is held.
    let clamped;
    let x = if x.exit {
        let Some(c) = clamp_exit(risk.net_lots_for_in_segment(x.security_id, x.segment), x) else {
            if let Some(emit_lead) = lead.take() {
                emit_lead();
            }
            emit(ctx, &x.base, LiveOrderEventKind::Reject, &mut seq, |r| {
                paper_rows::fill_reject(r, x, "exit_without_position".to_owned());
            });
            return Placed::Done;
        };
        clamped = c;
        &clamped
    } else {
        x
    };
    let reject = |lead: &mut Option<F>, seq: &mut i32, reason: String| {
        if let Some(emit_lead) = lead.take() {
            emit_lead();
        }
        emit(ctx, &x.base, LiveOrderEventKind::Reject, seq, |r| {
            paper_rows::fill_reject(r, x, reason);
        });
    };
    // `[freeze_limits]` (off by default): a NEW entry no single order may
    // carry, or one that would take the orders kept for exits, is refused by
    // name. An exit is never asked; a bigger one is cut below.
    if !x.exit
        && let Some(why) =
            crate::freeze_limits::entry_block(oms, x, ctx.config.freeze_limits.exit_reserve_orders)
    {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "live_fill_entry_freeze_refused",
            security_id = x.security_id,
            segment = x.segment.as_str(),
            why = %why,
            "live paper fill: a new paper entry was refused by the exchange freeze limit gate"
        );
        reject(&mut lead, &mut seq, why);
        return Placed::Done;
    }
    if !oms.is_dry_run() {
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            source = "live_fill_not_dry_run",
            security_id = x.security_id,
            "OMS-GAP-06: the live paper fill chain reached an OMS that is NOT dry-run — \
             refused; the chain only ever places paper orders"
        );
        reject(&mut lead, &mut seq, "refused:not_dry_run".to_owned());
        return Placed::Done;
    }
    // `[contract_facts] entry_checks` (off by default): a new entry must match
    // today's contract file; an exit is never refused here.
    let expiry_date = match crate::contract_facts::paper_order_expiry(&ctx.config.contract_facts, x)
    {
        Ok(expiry) => expiry,
        Err(reason) => {
            reject(&mut lead, &mut seq, format!("refused:{reason}"));
            return Placed::Done;
        }
    };
    if x.qty <= 0 {
        reject(&mut lead, &mut seq, "refused:non_positive_qty".to_owned());
        return Placed::Done;
    }
    let lot = i64::from(x.lot_size.max(1));
    // Overflow-safe ceil division for positive `x.qty`: sub-lot positive qty
    // counts as 1 lot instead of truncating to 0 and bypassing risk checks.
    let lots_i64 = (x.qty - 1) / lot + 1;
    let lots = i32::try_from(lots_i64).unwrap_or(i32::MAX);
    let signed = match x.side {
        Side::Buy => lots,
        Side::Sell => lots.saturating_neg(),
    };
    // A clamped exit can only bring the position toward flat, so the halt and
    // the pre-trade limits do not apply to it (LF-6b review round 2, findings
    // 6 and 8): a daily-loss halt stops NEW risk, and refusing the order that
    // removes risk left a losing paper position open and marked until the
    // 16:00 reset. The OMS treats a cancel the same way (no halt gate).
    if !x.exit
        && let RiskCheck::Rejected { breach, .. } =
            risk.check_order_in_segment(x.security_id, x.segment, signed)
    {
        reject(&mut lead, &mut seq, format!("risk:{breach:?}"));
        return Placed::Done;
    }
    let request = PlaceOrderRequest {
        security_id: x.security_id,
        exchange_segment: x.segment,
        transaction_type: match x.side {
            Side::Buy => TransactionType::Buy,
            Side::Sell => TransactionType::Sell,
        },
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: x.qty,
        price: x.limit_price,
        trigger_price: 0.0,
        lot_size: x.lot_size,
        expiry_date,
    };
    let started = std::time::Instant::now();
    let order_ids = match crate::freeze_limits::place_in_pieces(oms, request).await {
        Ok(ids) => ids,
        Err(err) => {
            // An exit a gate that rolls over time refused is kept and sent
            // again on the 1 s housekeeping tick (finding 7): the chain has
            // already counted it, so dropping it would leave the paper
            // position open with nothing to close it.
            if x.exit && place_refusal_rolls_over(&err) {
                return Placed::RetryExit(format!("place_refused:{err}"));
            }
            reject(&mut lead, &mut seq, format!("place_refused:{err}"));
            return Placed::Done;
        }
    };
    let rtt_us = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
    if order_ids.iter().any(|id| !id.starts_with("PAPER-")) {
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            source = "live_fill_non_paper_id",
            "OMS-GAP-06: the live paper fill chain's order came back with a NON-PAPER id — \
             no fill is applied"
        );
        reject(&mut lead, &mut seq, "refused:non_paper_id".to_owned());
        return Placed::Done;
    }
    if let Some(emit_lead) = lead.take() {
        emit_lead();
    }
    if let [order_id] = order_ids.as_slice() {
        book_paper_order(
            oms,
            risk,
            book,
            ctx,
            x,
            (order_id.as_str(), rtt_us),
            &mut seq,
        )
        .await;
        return Placed::Done;
    }
    // A cut exit: each piece books its own share of the fill, earlier pieces
    // first, and cancels its own remainder. The pieces were placed all or
    // nothing, so none is missing here.
    info!(
        security_id = x.security_id,
        qty = x.qty,
        pieces = order_ids.len(),
        "live paper fill: a paper exit above the exchange freeze limit was cut into pieces"
    );
    let mut fill_left = x.filled_qty;
    for (i, order_id) in order_ids.iter().enumerate() {
        let units = oms.order(order_id).map_or(0, |o| o.quantity);
        let piece = crate::freeze_limits::piece_of(x, i, order_ids.len(), units, fill_left);
        fill_left = fill_left.saturating_sub(piece.filled_qty);
        book_paper_order(
            oms,
            risk,
            book,
            ctx,
            &piece,
            (order_id.as_str(), rtt_us),
            &mut seq,
        )
        .await;
    }
    Placed::Done
}

/// Books one placed paper order: its Sent and Ack rows, the worked-out fill,
/// and the cancel of whatever the fill left. `placed` is the order's id and
/// the placement's round trip in microseconds. Cold.
async fn book_paper_order(
    oms: &mut OrderManagementSystem,
    risk: &mut RiskEngine,
    book: &mut BookState,
    ctx: &RuntimeCtx,
    x: &PaperExecution,
    placed: (&str, i64),
    seq: &mut i32,
) {
    let (order_id, rtt_us) = placed;
    let reject = |seq: &mut i32, reason: String| {
        emit(ctx, &x.base, LiveOrderEventKind::Reject, seq, |r| {
            paper_rows::fill_reject(r, x, reason);
        });
    };
    emit(ctx, &x.base, LiveOrderEventKind::Sent, seq, |r| {
        paper_rows::fill_sent(r, order_id, Some(rtt_us));
        // The chain stamped the template when the order's fill window ended
        // and it was handed over; what passed since is the real delay
        // (2026-12-24: only Built to Sent was kept, which holds the whole
        // simulated window).
        r.queue_wait_us = Some(paper_rows::hand_off_wait_us(
            x.base.ts_ist_nanos,
            r.ts_ist_nanos,
        ));
    });
    emit(ctx, &x.base, LiveOrderEventKind::Ack, seq, |r| {
        paper_rows::fill_ack(r, order_id);
    });
    let segment_code = x.segment.binary_code();
    let mut filled = 0i64;
    let mut oms_filled = 0i64;
    if x.filled_qty > 0
        && let Some(order) = oms.order(order_id).cloned()
        && let Some(update) =
            synthesize_paper_fill_qty(&order, x.avg_price, segment_code, x.filled_qty)
    {
        match oms.handle_order_update(&update) {
            Ok(Some(fill)) => {
                oms_filled = update.traded_qty;
                let booked = apply_fill(risk, book, &fill, ctx.leg_pnl_tx.as_ref());
                if booked {
                    filled = update.traded_qty;
                    let charge = risk.charge_ledger().and_then(|l| l.last_fill_paise());
                    // What the paper book holds after this fill, in shares.
                    let held = i64::from(risk.net_lots_for_in_segment(x.security_id, x.segment))
                        .saturating_mul(i64::from(x.lot_size.max(1)));
                    emit(ctx, &x.base, LiveOrderEventKind::Fill, seq, |r| {
                        paper_rows::fill_fill(r, order_id, x, filled);
                        r.charges_paise = charge;
                        crate::trade_diary::note_fill(r, x.exit, held);
                    });
                } else {
                    reject(seq, "fill_not_booked".to_owned());
                }
            }
            Ok(None) | Err(_) => {
                reject(seq, "fill_not_applied".to_owned());
            }
        }
    }
    if oms_filled < x.qty {
        let remainder = x.qty.saturating_sub(oms_filled);
        let why = paper_rows::remainder_reason(oms_filled);
        // The OMS cancel runs the order book, budget, rate and circuit gates
        // before its dry-run arm, so several paper orders finishing together
        // can have the cancel refused. The remainder must never stay open (a
        // mark-driven paper filler would fill it at the next mark): on a
        // refusal, the dry-run order is closed through the OMS state machine
        // with a local CANCELLED update (no gate, no HTTP; paper only).
        let closed = match oms.cancel_order(order_id).await {
            Ok(()) => Ok(why.to_owned()),
            Err(err) => close_paper_remainder(oms, order_id, segment_code)
                .map(|()| format!("{why};oms_cancel_refused:{err}"))
                .map_err(|local| format!("cancel_refused:{err};local_close_failed:{local}")),
        };
        match closed {
            Ok(reason) => emit(ctx, &x.base, LiveOrderEventKind::Cancel, seq, |r| {
                paper_rows::fill_cancel(r, order_id, remainder, reason);
            }),
            Err(reason) => {
                error!(
                    code = ErrorCode::OmsGapStateMachine.code_str(),
                    source = "live_fill_remainder_not_closed",
                    order_id = %order_id,
                    "OMS-GAP-01: the live paper fill chain could not close a paper order's \
                     remainder; it stays open in the paper book (no broker order exists)"
                );
                reject(seq, reason);
            }
        }
    }
    book.sync_pending_paper_order(oms, order_id, None);
    info!(
        order_id = %order_id,
        security_id = x.security_id,
        qty = x.qty,
        filled,
        "live paper fill: paper order placed, filled and closed (no broker call)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_fill::chain::PaperExecution;
    use secrecy::SecretString;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use tickvault_common::config::ApplicationConfig;
    use tickvault_common::trading_calendar::TradingCalendar;
    use tickvault_common::types::ExchangeSegment;
    use tickvault_core::notification::NotificationService;
    use tickvault_storage::live_order_events_persistence::{LiveOrderMode, LiveOrderSide};
    use tickvault_trading::oms::{OrderApiClient, OrderRateLimiter, TokenProvider};
    use tokio::sync::Notify;
    use tokio::sync::mpsc;

    struct NoToken;
    impl TokenProvider for NoToken {
        fn get_access_token(&self) -> Result<SecretString, OmsError> {
            Ok(SecretString::from("paper"))
        }
    }

    fn oms() -> OrderManagementSystem {
        oms_with_rate(10)
    }

    fn oms_with_rate(per_second: u32) -> OrderManagementSystem {
        OrderManagementSystem::new(
            OrderApiClient::new(
                reqwest::Client::new(),
                "https://api.dhan.co/v2".to_owned(),
                "100".to_owned(),
            ),
            OrderRateLimiter::new(per_second),
            Box::new(NoToken),
            "100".to_owned(),
        )
    }

    fn ctx(events: mpsc::Sender<LiveOrderEvent>) -> RuntimeCtx {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = if std::path::Path::new("config/base.toml").exists() {
            "config/base.toml"
        } else {
            "../../config/base.toml"
        };
        let config: Arc<ApplicationConfig> = Arc::new(
            Figment::new()
                .merge(Toml::file(path))
                .extract()
                .expect("config/base.toml must parse"), // APPROVED: test
        );
        let calendar = Arc::new(
            TradingCalendar::from_config(&config.trading).expect("calendar builds"), // APPROVED: test
        );
        RuntimeCtx {
            config,
            notifier: NotificationService::disabled(),
            calendar,
            marks_wanted: Arc::new(AtomicBool::new(false)),
            marks_dropped: Arc::new(AtomicU64::new(0)),
            token_handle: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            client_id: "100".to_string(),
            auth_notify: Arc::new(Notify::new()),
            leg_pnl_tx: None,
            live_fill_events: Some(events),
            live_fill_positions: None,
            square_off: None,
            safety: crate::trade_safety::default_switch(),
            ban: crate::fno_ban::default_gate(),
            owner: crate::owner_trading::default_control(),
            safety_state_path: None,
        }
    }

    /// LF-9 finding 4: a Mark changes no order and no position, so the
    /// runtime is told not to run its O(orders) republish scan after it; an
    /// Execute (booked or refused) is. The runtime's arm republishes only on
    /// `true`.
    #[tokio::test]
    async fn test_handle_live_fill_cmd_asks_for_the_republish_only_after_an_execute() {
        let (tx, _rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let mark = PaperCmd::Mark {
            security_id: 7,
            segment: ExchangeSegment::NseFno,
            price: 101.5,
        };
        assert!(!handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, mark).await);
        let exec = PaperCmd::Execute(Box::new(execution(10, 10)));
        assert!(handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exec).await);
        // A Mark for a held position still marks it, and still asks for
        // nothing.
        let x = execution(10, 10);
        let mark = PaperCmd::Mark {
            security_id: x.security_id,
            segment: x.segment,
            price: 99.0,
        };
        assert!(!handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, mark).await);
    }

    /// LF-9 review, finding 11: the gate itself, in the runtime's live-fill
    /// arm. The test above checks only the returned flag; an arm that ignored
    /// it and republished after every command (every 1 s Mark of every traded
    /// instrument paying the O(orders) scan again) passed every test. The
    /// arm's only republish must sit inside `if changes_orders {`.
    #[test]
    fn test_regression_live_fill_arm_republishes_only_when_orders_changed() {
        let src = include_str!("order_runtime.rs");
        let prod = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        let start = prod
            .find("// ---- Arm 2b (LF-6b): live paper fill commands")
            .expect("the live-fill arm");
        let end = prod[start..].find("// ---- Arm 3:").expect("the next arm") + start;
        let arm = &prod[start..end];
        let call = "let changes_orders = live_fill_arm::handle_live_fill_cmd(";
        assert_eq!(arm.matches(call).count(), 1, "one command handler call");
        assert_eq!(
            arm.matches("republish_marks_wanted(").count(),
            1,
            "exactly one republish in the arm:\n{arm}"
        );
        let gate = arm.find("if changes_orders {").expect("the gate");
        let republish = arm.find("republish_marks_wanted(").expect("republish");
        let gate_end = gate + arm[gate..].find('}').expect("gate end");
        assert!(
            arm.find(call).expect("call") < gate && gate < republish && republish < gate_end,
            "the republish must sit inside `if changes_orders {{`:\n{arm}"
        );
    }

    fn execution(qty: i64, filled: i64) -> PaperExecution {
        PaperExecution {
            base: crate::live_fill::test_support::event(),
            next_seq: 2,
            security_id: 2885,
            segment: ExchangeSegment::NseEquity,
            side: Side::Buy,
            qty,
            lot_size: 1,
            limit_price: 101.0,
            filled_qty: filled,
            avg_price: 100.25,
            avg_price_paise: Some(10_025),
            exit: false,
        }
    }

    fn drain(
        rx: &mut mpsc::Receiver<LiveOrderEvent>,
    ) -> Vec<(LiveOrderEventKind, i32, Option<String>)> {
        let mut v = Vec::new();
        while let Ok(r) = rx.try_recv() {
            assert_eq!(r.mode, LiveOrderMode::Paper);
            assert_eq!(r.side, LiveOrderSide::Buy);
            v.push((r.event, r.seq, r.reason));
        }
        v
    }

    #[tokio::test]
    async fn test_handle_live_fill_cmd_full_fill_places_paper_and_books_the_position() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        assert!(oms.is_dry_run());
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        let rows = drain(&mut rx);
        assert_eq!(
            rows.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(),
            vec![
                (LiveOrderEventKind::Sent, 2),
                (LiveOrderEventKind::Ack, 3),
                (LiveOrderEventKind::Fill, 4)
            ]
        );
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            10
        );
        // A mark for the open position is applied; one for a flat
        // instrument is ignored.
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Mark {
                security_id: 2885,
                segment: ExchangeSegment::NseEquity,
                price: 101.0,
            },
        )
        .await;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Mark {
                security_id: 9,
                segment: ExchangeSegment::NseEquity,
                price: f64::NAN,
            },
        )
        .await;
    }

    /// Regression (2026-12-24): the Sent row carries the time from the chain's
    /// hand-off to the send, and only that row does.
    #[tokio::test]
    async fn test_regression_sent_row_carries_the_hand_off_wait_us() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let mut x = execution(10, 10);
        x.base.ts_ist_nanos = crate::live_fill::wall_ist_ns() - 5_000_000;
        // Decided 20 s earlier: the simulated fill window, never a delay.
        x.base.decision_ist_nanos = Some(x.base.ts_ist_nanos - 20_000_000_000);
        let cmd = PaperCmd::Execute(Box::new(x));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, cmd).await;
        let mut seen = Vec::new();
        while let Ok(r) = rx.try_recv() {
            if r.event == LiveOrderEventKind::Sent {
                let wait = r.queue_wait_us.expect("the Sent row's wait");
                assert!((5_000..15_000_000).contains(&wait), "wait {wait} us");
            } else {
                assert_eq!(r.queue_wait_us, None, "{:?}", r.event);
            }
            seen.push(r.event);
        }
        assert!(seen.contains(&LiveOrderEventKind::Sent), "{seen:?}");
    }

    /// `[contract_facts] entry_checks`: a new entry on a contract nothing
    /// vouches for is refused with one row and books nothing; the exit of a
    /// position held in the same contract still goes out.
    #[tokio::test]
    async fn test_entry_checks_refuse_an_unknown_contract_and_never_its_exit() {
        let (tx, mut rx) = mpsc::channel(64);
        let unchecked = ctx(tx.clone());
        let mut checked = ctx(tx);
        Arc::get_mut(&mut checked.config)
            .expect("sole owner")
            .contract_facts
            .entry_checks = true;
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let order = |exit: bool| {
            let mut x = execution(10, 10);
            x.security_id = 987_654_321;
            x.segment = ExchangeSegment::NseFno;
            x.exit = exit;
            if exit {
                x.side = Side::Sell;
            }
            PaperCmd::Execute(Box::new(x))
        };
        let net = |r: &RiskEngine| r.net_lots_for_in_segment(987_654_321, ExchangeSegment::NseFno);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &checked, order(false)).await;
        let rows = drain(&mut rx);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, LiveOrderEventKind::Reject);
        let reason = rows[0].2.as_deref().unwrap_or("");
        assert!(reason.starts_with("refused:contract_"), "{reason}");
        assert_eq!(net(&risk), 0);
        // The same entry with the checks off is placed, as before.
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &unchecked, order(false)).await;
        assert_eq!(net(&risk), 10);
        drain(&mut rx);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &checked, order(true)).await;
        assert_eq!(net(&risk), 0, "the exit went out: {:?}", drain(&mut rx));
    }

    /// UTC-SAFETY gate C: with today's feed-time alarm on, an entry is
    /// refused with one `refused:feed_time_alarm` row, nothing is placed or
    /// booked, and the position report still goes back to the chain.
    #[tokio::test]
    async fn test_gate_c_refused_and_reports_position() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut ctx = ctx(tx);
        let (pos_tx, mut pos_rx) = tickvault_core::websocket::frame_ring::frame_ring::<
            crate::live_fill::chain::PositionReport,
        >(8);
        pos_rx.set_busy_polling(true);
        ctx.live_fill_positions = Some(pos_tx);
        ctx.safety.engage(
            crate::trade_safety::ist_day_now(),
            crate::trade_safety::CAUSE_A,
        );
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let changed = handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        assert!(changed);
        let rows = drain(&mut rx);
        assert_eq!(
            rows,
            vec![(
                LiveOrderEventKind::Reject,
                2,
                Some(crate::trade_safety::RUNTIME_REASON_FEED_TIME_ALARM.to_owned())
            )]
        );
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            0,
            "nothing booked"
        );
        assert_eq!(oms.active_order_count(), 0, "nothing placed");
        let r = pos_rx.try_recv().expect("the position report");
        assert_eq!(r.runtime_net_shares, 0);
    }

    /// F&O ban list backstop: an entry in a listed stock is refused with one
    /// row and a position report; the exit of a position opened earlier goes.
    #[tokio::test]
    async fn test_fno_ban_backstop_refuses_the_entry_and_passes_the_exit() {
        use crate::fno_ban::tests::{DAY_START, gate_with, rows};
        let (tx, mut rx) = mpsc::channel(64);
        let mut ctx = ctx(tx);
        let (pos_tx, mut pos_rx) = tickvault_core::websocket::frame_ring::frame_ring::<
            crate::live_fill::chain::PositionReport,
        >(8);
        pos_rx.set_busy_polling(true);
        ctx.live_fill_positions = Some(pos_tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let sail = |exit: bool| {
            let mut x = execution(10, 10);
            x.security_id = 2;
            x.segment = ExchangeSegment::NseFno;
            x.base.candle_end_ist_nanos = Some((DAY_START + 33_360) * 1_000_000_000);
            x.exit = exit;
            if exit {
                x.side = Side::Sell;
            }
            PaperCmd::Execute(Box::new(x))
        };
        // Opened before the stock was on a list.
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, sail(false)).await;
        assert_eq!(risk.net_lots_for_in_segment(2, ExchangeSegment::NseFno), 10);
        let _ = drain(&mut rx);
        let _ = pos_rx.try_recv();
        ctx.ban = gate_with(&rows(), Some(&["SAIL"]));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, sail(false)).await;
        assert_eq!(
            drain(&mut rx),
            vec![(
                LiveOrderEventKind::Reject,
                2,
                Some("refused:fno_ban".to_owned())
            )]
        );
        let r = pos_rx.try_recv().expect("the position report");
        assert_eq!(r.runtime_net_shares, 10, "nothing more was booked");
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, sail(true)).await;
        assert_eq!(
            risk.net_lots_for_in_segment(2, ExchangeSegment::NseFno),
            0,
            "the exit goes through"
        );
    }

    /// Gate C never touches an exit: a long is closed with the switch on.
    #[tokio::test]
    async fn test_gate_c_exit_placed() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            10
        );
        ctx.safety.engage(
            crate::trade_safety::ist_day_now(),
            crate::trade_safety::CAUSE_B,
        );
        let mut exit = execution(10, 10);
        exit.exit = true;
        exit.side = Side::Sell;
        let _ = drain(&mut rx);
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(exit)),
        )
        .await;
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            0,
            "the exit closed the long: {:?}",
            drain(&mut rx)
        );
    }

    /// The owner's stop and pause at the same place: an entry the chain had
    /// already sent is refused with a row and books nothing; an exit closes
    /// the long.
    #[tokio::test]
    async fn test_owner_refusal_refuses_an_entry_and_never_an_exit() {
        use tickvault_common::owner_control::Action;
        for (tag, action, reason) in [
            ("stop", Action::Stop, "refused:owner_stop_all"),
            (
                "pause",
                Action::Pause {
                    recipe: "toy".to_owned(),
                },
                "refused:owner_paused",
            ),
        ] {
            let (tx, mut rx) = mpsc::channel(64);
            let ctx = ctx(tx);
            let mut oms = oms();
            let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
            let mut book = BookState::new();
            let entry = || PaperCmd::Execute(Box::new(execution(10, 10)));
            let held = |r: &RiskEngine| r.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity);
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry()).await;
            assert_eq!(held(&risk), 10, "switched off, nothing changes");
            let dir = std::env::temp_dir().join(format!("tv-owner-c-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            ctx.owner.load(&dir.join("s.json"), 1);
            assert!(ctx.owner.apply(&action, "r1", 1).is_ok());
            let _ = drain(&mut rx);
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry()).await;
            assert_eq!(held(&risk), 10, "{tag}: nothing booked");
            assert_eq!(
                drain(&mut rx),
                vec![(LiveOrderEventKind::Reject, 2, Some(reason.to_owned()))]
            );
            let mut exit = execution(10, 10);
            exit.exit = true;
            exit.side = Side::Sell;
            let exit = PaperCmd::Execute(Box::new(exit));
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
            assert_eq!(held(&risk), 0, "{tag}: the exit closed the long");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Gate C blocks on the day the entry was decided OR today: an entry
    /// decided on the alarm day and executed after midnight is still refused;
    /// another day's alarm blocks nothing.
    #[tokio::test]
    async fn test_gate_c_blocks_on_stamp_day_or_now_day() {
        let x = execution(10, 10);
        let decided = crate::trade_safety::ist_day_of_ist_nanos(x.base.ts_ist_nanos);
        let today = crate::trade_safety::ist_day_now();
        assert_ne!(decided, today, "the fixture event is from another day");
        let s = crate::trade_safety::default_switch();
        assert!(!entry_blocked_by_feed_time(s, &x));
        s.engage(decided, crate::trade_safety::CAUSE_A);
        assert!(
            entry_blocked_by_feed_time(s, &x),
            "the decision day's alarm"
        );
        let s = crate::trade_safety::default_switch();
        s.engage(today, crate::trade_safety::CAUSE_B);
        assert!(entry_blocked_by_feed_time(s, &x), "today's alarm");
        let s = crate::trade_safety::default_switch();
        s.engage(today + 1, crate::trade_safety::CAUSE_B);
        assert!(!entry_blocked_by_feed_time(s, &x), "another day's alarm");
    }

    #[tokio::test]
    async fn test_handle_live_fill_cmd_partial_fill_cancels_the_rest() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 4))),
        )
        .await;
        let rows = drain(&mut rx);
        assert_eq!(
            rows,
            vec![
                (LiveOrderEventKind::Sent, 2, None),
                (LiveOrderEventKind::Ack, 3, None),
                (LiveOrderEventKind::Fill, 4, None),
                (
                    LiveOrderEventKind::Cancel,
                    5,
                    Some("remainder_after_window".to_owned())
                )
            ]
        );
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            4
        );
        // Nothing filled: the whole order is cancelled.
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 0))),
        )
        .await;
        let rows = drain(&mut rx);
        assert_eq!(
            rows.last().cloned(),
            Some((
                LiveOrderEventKind::Cancel,
                4,
                Some("no_fill_in_window".to_owned())
            ))
        );
    }

    /// LF-6b review finding 6: an entry of 10 lots that filled only 4, then
    /// the strategy's full-size exit. The exit is cut to the 4 lots actually
    /// held, leaving the paper book flat, never short 6; an exit with nothing
    /// held is refused.
    #[tokio::test]
    async fn test_exit_is_reduce_only_against_the_booked_paper_position_clamp_exit() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 4))),
        )
        .await;
        assert_eq!(risk.net_lots_for_in_segment(2885, seg), 4);
        let mut exit = execution(10, 10);
        exit.side = Side::Sell;
        exit.exit = true;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(exit.clone())),
        )
        .await;
        assert_eq!(
            risk.net_lots_for_in_segment(2885, seg),
            0,
            "the exit closes the 4 lots held, never opens a short"
        );
        // Flat now: a further exit is refused before anything is placed.
        let orders = oms.active_order_count();
        while rx.try_recv().is_ok() {}
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(exit.clone())),
        )
        .await;
        let last = rx.try_recv().expect("a reject row");
        assert_eq!(last.event, LiveOrderEventKind::Reject);
        assert_eq!(last.reason.as_deref(), Some("exit_without_position"));
        assert_eq!(risk.net_lots_for_in_segment(2885, seg), 0);
        assert_eq!(oms.active_order_count(), orders);
        // The pure clamp: a Buy exit covers a short only.
        let mut cover = execution(10, 10);
        cover.exit = true;
        assert!(clamp_exit(3, &cover).is_none(), "a buy exit on a long");
        let c = clamp_exit(-3, &cover).expect("covers the short");
        assert_eq!((c.qty, c.filled_qty, c.base.qty), (3, 3, 3));
        assert!(clamp_exit(0, &exit).is_none());
    }

    #[tokio::test]
    async fn test_handle_live_fill_cmd_risk_refusal_writes_a_reject_and_places_nothing() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        // Max position 5 lots: a 10-lot order is refused.
        let mut risk = RiskEngine::new(2.0, 5, 1_000_000.0);
        let mut book = BookState::new();
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        let rows = drain(&mut rx);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, LiveOrderEventKind::Reject);
        assert!(rows[0].2.as_deref().is_some_and(|r| r.starts_with("risk:")));
        assert_eq!(oms.active_order_count(), 0);
    }

    /// LF-9 finding 2: every Execute the arm finishes, booked or refused,
    /// sends the chain one position report: the shares the chain counted and
    /// what the paper book now holds. A risk-refused entry reports 0 held; a
    /// booked one its lots. Mark commands report nothing.
    #[tokio::test]
    async fn test_handle_live_fill_cmd_reports_the_booked_position_to_the_chain() {
        let (tx, _rx) = mpsc::channel(64);
        let mut ctx = ctx(tx);
        let (pos_tx, mut pos_rx) = tickvault_core::websocket::frame_ring::frame_ring::<
            crate::live_fill::chain::PositionReport,
        >(8);
        pos_rx.set_busy_polling(true);
        ctx.live_fill_positions = Some(pos_tx);
        let mut oms = oms();
        // Refused by the risk engine (max position 5 lots).
        let mut risk = RiskEngine::new(2.0, 5, 1_000_000.0);
        let mut book = BookState::new();
        let x = execution(10, 10);
        let lot = i64::from(x.lot_size.max(1));
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(x)),
        )
        .await;
        let r = pos_rx.try_recv().expect("a report for the refused entry");
        assert_eq!(r.runtime_net_shares, 0, "nothing booked");
        assert_eq!(r.runtime_before_shares, Some(0));
        assert_ne!(
            r.expected_shares, 0,
            "the chain's count comes back to be taken off"
        );
        // Booked.
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        let r = pos_rx.try_recv().expect("a report for the booked entry");
        let held = i64::from(risk.net_lots_for_in_segment(
            r.security_id,
            ExchangeSegment::from_byte(r.segment).expect("segment"),
        ));
        assert_eq!(r.runtime_net_shares, held * lot);
        assert_ne!(r.runtime_net_shares, 0);
        assert_eq!(
            r.runtime_before_shares,
            Some(0),
            "held before the attempt, so the fill is the difference"
        );
        // A mark reports nothing.
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Mark {
                security_id: r.security_id,
                segment: ExchangeSegment::from_byte(r.segment).expect("segment"),
                price: 100.0,
            },
        )
        .await;
        assert!(pos_rx.try_recv().is_none());
    }

    /// Findings 8 and 10 (LF-6b review): a remainder cancel the OMS refuses
    /// (here its rate limiter, 1 a second, already spent by the place) still
    /// closes the paper order through a local CANCELLED update: nothing stays
    /// open for a mark-driven filler, and the Cancel row says why.
    #[tokio::test]
    async fn test_refused_remainder_cancel_still_closes_the_paper_order_close_paper_remainder() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms_with_rate(1);
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 4))),
        )
        .await;
        let rows = drain(&mut rx);
        let cancel = rows.last().cloned().expect("rows");
        assert_eq!(cancel.0, LiveOrderEventKind::Cancel);
        assert!(
            cancel
                .2
                .as_deref()
                .is_some_and(|r| r.starts_with("remainder_after_window;oms_cancel_refused:")),
            "{cancel:?}"
        );
        assert_eq!(oms.active_order_count(), 0, "the remainder is closed");
        assert!(!book.has_pending_paper(2885, ExchangeSegment::NseEquity));
        let order = oms.all_orders().values().next().cloned().expect("tracked");
        assert_eq!(order.traded_qty, 4, "the booked fill is kept");
        assert!((order.avg_traded_price - 100.25).abs() < 1e-9);
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            4
        );
        // Unknown and already-terminal orders.
        assert_eq!(
            close_paper_remainder(&mut oms, "PAPER-none", 1),
            Err("order_not_found".to_owned())
        );
        let id = order.order_id.clone();
        assert_eq!(close_paper_remainder(&mut oms, &id, 1), Ok(()));
    }

    /// Ten executions in one go on the default 10-a-second limiter: every
    /// order the OMS placed ends terminal, none keeps an open remainder.
    #[tokio::test]
    async fn test_ten_executions_in_one_tick_leave_no_open_paper_order() {
        let (tx, mut rx) = mpsc::channel(256);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        for _ in 0..10 {
            handle_live_fill_cmd(
                &mut oms,
                &mut risk,
                &mut book,
                &ctx,
                PaperCmd::Execute(Box::new(execution(10, 4))),
            )
            .await;
        }
        let _rows = drain(&mut rx);
        assert!(oms.all_orders().len() >= 5);
        assert_eq!(oms.active_order_count(), 0, "no open paper remainder");
        assert!(!book.has_pending_paper(2885, ExchangeSegment::NseEquity));
    }

    /// LF-6b review round 2, findings 6 and 8: the paper position's own marks
    /// trip the daily-loss halt; the strategy's exit for that position still
    /// goes through (a halt stops new risk, never the order that removes it),
    /// and a NEW entry is still refused while halted.
    #[tokio::test]
    async fn test_regression_exit_closes_the_position_after_the_daily_loss_halt() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        // 2% of 10,000 rupees: a 200-rupee loss halts.
        let mut risk = RiskEngine::new(2.0, 100, 10_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        assert_eq!(risk.net_lots_for_in_segment(2885, seg), 10);
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Mark {
                security_id: 2885,
                segment: seg,
                price: 50.0,
            },
        )
        .await;
        assert!(risk.is_halted(), "a 500-rupee paper loss halts the book");
        while rx.try_recv().is_ok() {}
        let mut exit = execution(10, 10);
        exit.side = Side::Sell;
        exit.exit = true;
        exit.avg_price = 50.0;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(exit)),
        )
        .await;
        assert_eq!(
            risk.net_lots_for_in_segment(2885, seg),
            0,
            "the exit closes the losing position although the book is halted"
        );
        let rows = drain(&mut rx);
        assert!(
            rows.iter().all(|r| r.0 != LiveOrderEventKind::Reject),
            "{rows:?}"
        );
        // A new entry is still refused by the halt.
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution(10, 10))),
        )
        .await;
        let rows = drain(&mut rx);
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].2.as_deref().is_some_and(|r| r.starts_with("risk:")),
            "{rows:?}"
        );
        assert_eq!(risk.net_lots_for_in_segment(2885, seg), 0);
    }

    fn execution_for(security_id: u64, side: Side, exit: bool) -> PaperExecution {
        let mut x = execution(1, 1);
        x.security_id = security_id;
        x.side = side;
        x.exit = exit;
        x
    }

    /// LF-6b review round 2, finding 7: twenty paper exits finishing in the
    /// same second against the 10-a-second order limiter. The refused ones
    /// are kept (no row yet) and sent again on the housekeeping tick until
    /// every position is flat; none is lost.
    #[tokio::test]
    async fn test_regression_exits_refused_by_the_rate_limit_are_resent_retry_live_fill_exits() {
        let (tx, mut rx) = mpsc::channel(1_024);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let sids: Vec<u64> = (5_000..5_020).collect();
        for batch in sids.chunks(10) {
            for &sid in batch {
                handle_live_fill_cmd(
                    &mut oms,
                    &mut risk,
                    &mut book,
                    &ctx,
                    PaperCmd::Execute(Box::new(execution_for(sid, Side::Buy, false))),
                )
                .await;
            }
            std::thread::sleep(std::time::Duration::from_millis(1_100));
        }
        for &sid in &sids {
            assert_eq!(risk.net_lots_for_in_segment(sid, seg), 1, "sid {sid} open");
        }
        while rx.try_recv().is_ok() {}
        for &sid in &sids {
            handle_live_fill_cmd(
                &mut oms,
                &mut risk,
                &mut book,
                &ctx,
                PaperCmd::Execute(Box::new(execution_for(sid, Side::Sell, true))),
            )
            .await;
        }
        assert!(
            !book.live_fill_exit_retry.is_empty(),
            "the burst outran the limiter, so some exits wait"
        );
        let mut rounds = 0;
        while !book.live_fill_exit_retry.is_empty() && rounds < 5 {
            std::thread::sleep(std::time::Duration::from_millis(1_100));
            retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
            rounds += 1;
        }
        for &sid in &sids {
            assert_eq!(risk.net_lots_for_in_segment(sid, seg), 0, "sid {sid} flat");
        }
        let rows = drain_any(&mut rx);
        assert!(
            rows.iter().all(|r| r.0 != LiveOrderEventKind::Reject),
            "{rows:?}"
        );
        // An exit whose position closed meanwhile is refused when resent.
        let mut gone = ExitRetry::new(
            Box::new(execution_for(sids[0], Side::Sell, true)),
            "place_refused:x".to_owned(),
        );
        gone.attempts = 2;
        book.live_fill_exit_retry.push(gone);
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert!(book.live_fill_exit_retry.is_empty());
        let last = rx.try_recv().expect("a reject row");
        assert_eq!(last.reason.as_deref(), Some("exit_without_position"));
        // Spent attempts or a full queue: one Reject row, nothing kept.
        let mut spent = ExitRetry::new(
            Box::new(execution_for(1, Side::Sell, true)),
            "place_refused:rate".to_owned(),
        );
        spent.attempts = LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS;
        queue_exit_retry(&mut book, &risk, &ctx, spent);
        assert!(book.live_fill_exit_retry.is_empty());
        let last = rx.try_recv().expect("a reject row");
        assert_eq!(
            last.reason.as_deref(),
            Some("place_refused:rate;retries_exhausted")
        );
        assert!(place_refusal_rolls_over(&OmsError::RateLimited));
        assert!(!place_refusal_rolls_over(&OmsError::OrderNotFound {
            order_id: "x".to_owned()
        }));
        assert!(!place_refusal_rolls_over(&OmsError::OrderPathHalted {
            cause: "CORRUPT_STATE"
        }));
        assert_eq!(
            Placed::RetryExit("a".to_owned()),
            Placed::RetryExit("a".to_owned())
        );
    }

    /// Regression (2026-12-24): a paper position is open, the safety file
    /// cannot be written, and the strategy's exit arrives. The halt still
    /// refuses it, but the exit is kept, a new entry is refused for good, and
    /// once the file is written again the exit closes the position.
    #[tokio::test]
    async fn test_regression_exit_waits_out_a_failed_safety_write_retry_live_fill_exits() {
        let (tx, mut rx) = mpsc::channel(256);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let entry = PaperCmd::Execute(Box::new(execution_for(5_000, Side::Buy, false)));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        assert_eq!(risk.net_lots_for_in_segment(5_000, seg), 1);
        oms.halt_safety_state_write_failed();
        let exit = PaperCmd::Execute(Box::new(execution_for(5_000, Side::Sell, true)));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
        assert_eq!(book.live_fill_exit_retry.len(), 1, "the exit is kept");
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert_eq!(book.live_fill_exit_retry.len(), 1, "still halted");
        assert_eq!(
            risk.net_lots_for_in_segment(5_000, seg),
            1,
            "nothing is booked while the halt is on"
        );
        let entry = PaperCmd::Execute(Box::new(execution_for(6_000, Side::Buy, false)));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        assert_eq!(risk.net_lots_for_in_segment(6_000, seg), 0);
        assert_eq!(book.live_fill_exit_retry.len(), 1, "an entry never waits");
        assert!(oms.clear_safety_state_write_failed());
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert!(book.live_fill_exit_retry.is_empty());
        assert_eq!(risk.net_lots_for_in_segment(5_000, seg), 0, "flat");
        while rx.try_recv().is_ok() {}
    }

    /// Quote 69 row 13 (2026-12-25): an exit asked for at 100 waited out a
    /// failed safety-file write while the price fell to 60, and was booked at
    /// 100. It is booked at 60 now, its rows say how long it waited, and the
    /// chain is told the price. An exit in time keeps its own price, and a
    /// better newest price is never taken.
    #[tokio::test]
    async fn test_regression_a_late_exit_is_booked_at_the_worse_price_late_exit() {
        let (sid, seg) = (5_000, ExchangeSegment::NseEquity);
        // Seconds since the hand-off and the newest price, to the fill, paise.
        for (waited, mark, want) in [
            (2_400, 60.0, 6_000),
            (2_400, 140.0, 10_000),
            (0, 60.0, 10_000),
        ] {
            let (tx, mut rx) = mpsc::channel(64);
            let mut ctx = ctx(tx);
            let (pos_tx, mut pos_rx) =
                tickvault_core::websocket::frame_ring::frame_ring::<PositionReport>(8);
            pos_rx.set_busy_polling(true);
            ctx.live_fill_positions = Some(pos_tx);
            let mut oms = oms();
            let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
            let mut book = BookState::new();
            let priced = |side: Side, exit: bool| {
                let mut x = execution_for(sid, side, exit);
                x.base.ts_ist_nanos =
                    crate::live_fill::wall_ist_ns() - i64::from(waited) * 1_000_000_000;
                (x.avg_price, x.avg_price_paise) = (100.0, Some(10_000));
                PaperCmd::Execute(Box::new(x))
            };
            let entry = priced(Side::Buy, false);
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
            assert!(oms.halt_safety_state_write_failed());
            let exit = priced(Side::Sell, true);
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
            assert_eq!(book.live_fill_exit_retry.len(), 1, "waits for the gate");
            let mark = PaperCmd::Mark {
                security_id: sid,
                segment: seg,
                price: mark,
            };
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, mark).await;
            assert!(oms.clear_safety_state_write_failed());
            while rx.try_recv().is_ok() {}
            while pos_rx.try_recv().is_some() {}
            retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
            assert_eq!(risk.net_lots_for_in_segment(sid, seg), 0, "flat");
            let mut fill = None;
            while let Ok(r) = rx.try_recv() {
                if r.event == LiveOrderEventKind::Fill {
                    fill = Some(r);
                }
            }
            let fill = fill.expect("booked");
            assert_eq!(fill.fill_price_paise, Some(want), "waited {waited}");
            let note = fill.reason.unwrap_or_default();
            assert_eq!(
                note.contains("first_price_paise=10000"),
                waited > 5,
                "{note}"
            );
            let pnl = risk.total_realized_pnl();
            let want_pnl = f64::from(i32::try_from(want).expect("fits")) / 100.0 - 100.0;
            assert!((pnl - want_pnl).abs() < 1e-9, "{pnl}");
            let told = pos_rx.try_recv().expect("the report");
            assert_eq!(told.booked_avg_paise, Some(want));
        }
    }

    /// Audit 2026-12-24: an exit refused while the safety file cannot be
    /// written is kept and sent once the halt ends; it was refused once and
    /// forgotten, leaving the position open until the daily reset. An entry is
    /// still refused, and a corrupt-file halt keeps nothing.
    #[tokio::test]
    async fn test_regression_exit_refused_by_a_failed_safety_write_is_sent_after_it() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let run = |sid: u64, side: Side, exit: bool| {
            PaperCmd::Execute(Box::new(execution_for(sid, side, exit)))
        };
        let entry = run(5_000, Side::Buy, false);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        assert_eq!(risk.net_lots_for_in_segment(5_000, seg), 1);
        while rx.try_recv().is_ok() {}

        assert!(risk.halt_safety_state_write_failed());
        assert!(oms.halt_safety_state_write_failed());
        let exit = run(5_000, Side::Sell, true);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
        assert_eq!(book.live_fill_exit_retry.len(), 1, "kept, not dropped");
        assert!(rx.try_recv().is_err(), "no Reject row while it waits");
        let entry = run(5_001, Side::Buy, false);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        assert_eq!(risk.net_lots_for_in_segment(5_001, seg), 0, "no new entry");

        // Still halted: the gate refuses the resend, the exit stays.
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert_eq!(book.live_fill_exit_retry.len(), 1);
        assert_eq!(risk.net_lots_for_in_segment(5_000, seg), 1);

        assert!(risk.clear_safety_state_write_failed());
        assert!(oms.clear_safety_state_write_failed());
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert!(book.live_fill_exit_retry.is_empty());
        assert_eq!(risk.net_lots_for_in_segment(5_000, seg), 0, "flat");

        assert!(!place_refusal_rolls_over(&OmsError::OrderPathHalted {
            cause: "CORRUPT_STATE"
        }));
    }

    /// LF-9 review: an exit the runtime gives up (attempts spent) and an exit
    /// it books late from the retry queue each send the chain exactly one
    /// position report: the shares the chain counted for that exit and what
    /// the paper book holds now.
    #[tokio::test]
    async fn test_regression_given_up_and_late_booked_exits_report_their_position() {
        let (tx, _rx) = mpsc::channel(1_024);
        let mut ctx = ctx(tx);
        let (pos_tx, mut pos_rx) = tickvault_core::websocket::frame_ring::frame_ring::<
            crate::live_fill::chain::PositionReport,
        >(8);
        pos_rx.set_busy_polling(true);
        ctx.live_fill_positions = Some(pos_tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let sid = 6_100;
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            PaperCmd::Execute(Box::new(execution_for(sid, Side::Buy, false))),
        )
        .await;
        let entry = pos_rx.try_recv().expect("the entry's report");
        assert_eq!(entry.runtime_net_shares, 1);
        // Given up: attempts spent. The chain counted -1; the book still
        // holds the long.
        let mut spent = ExitRetry::new(
            Box::new(execution_for(sid, Side::Sell, true)),
            "place_refused:rate".to_owned(),
        );
        spent.attempts = LIVE_FILL_EXIT_RETRY_MAX_ATTEMPTS;
        queue_exit_retry(&mut book, &risk, &ctx, spent);
        let r = pos_rx.try_recv().expect("one report for the given-up exit");
        assert_eq!((r.security_id, r.expected_shares), (sid, -1));
        assert_eq!(r.runtime_net_shares, 1, "still held");
        assert!(pos_rx.try_recv().is_none(), "exactly one");
        // Booked late from the retry queue: one report, flat.
        book.live_fill_exit_retry.push(ExitRetry::new(
            Box::new(execution_for(sid, Side::Sell, true)),
            "place_refused:rate".to_owned(),
        ));
        retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
        assert!(book.live_fill_exit_retry.is_empty());
        let r = pos_rx.try_recv().expect("one report for the booked exit");
        assert_eq!((r.security_id, r.expected_shares), (sid, -1));
        assert_eq!(r.runtime_net_shares, 0, "flat");
        assert!(pos_rx.try_recv().is_none(), "exactly one");
    }

    /// Counts the OMS's rate-limit and budget alerts. TEST DOUBLE.
    #[derive(Clone, Default)]
    struct CountingSink(Arc<AtomicU64>);
    impl tickvault_trading::oms::engine::OmsAlertSink for CountingSink {
        fn fire(&self, alert: tickvault_trading::oms::engine::OmsAlert) {
            if matches!(
                alert,
                tickvault_trading::oms::engine::OmsAlert::RateLimitExhausted { .. }
            ) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// LF-6b review round 3, findings 3 and 4: thirty paper exits finishing
    /// together against the 10-a-second limiter. An exit arriving while
    /// others wait joins the back of the queue with no place attempt, and a
    /// retry round stops at its first refusal, so the refused attempts (each
    /// one a High alert and an order-budget unit) are one per round, not one
    /// per waiting exit; every position still ends flat and in order.
    #[tokio::test]
    async fn test_regression_exit_burst_makes_one_refused_attempt_per_round() {
        // Exercise the case that failed under load: a pause long enough for the
        // old GCRA to refill two tokens while 30 commands are being delivered.
        // Since 2026-11-28 (Cluster H1) the strict 1-second window holds the
        // cap at 10 until a second after the first admission, so the pause
        // admits nothing more. Every run checks the entire queue.
        check_exit_burst(true).await;
        // Also require the original ten-admitted, twenty-queued scenario.
        // Only elapsed time can disqualify that additional timing assertion.
        for _ in 0..8 {
            if check_exit_burst(false).await {
                return;
            }
        }
        panic!("could not deliver the first eleven exits within one 100 ms refill interval");
    }

    async fn check_exit_burst(pause_after_ten: bool) -> bool {
        let (tx, mut rx) = mpsc::channel(4_096);
        let ctx = ctx(tx);
        let mut oms = oms();
        let alerts = CountingSink::default();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let sids: Vec<u64> = (7_000..7_030).collect();
        for &sid in &sids {
            risk.record_fill_in_segment(sid, seg, 1, 100.0, 1);
            assert_eq!(risk.net_lots_for_in_segment(sid, seg), 1, "sid {sid} open");
        }
        assert!(oms.is_dry_run());
        oms.set_alert_sink(Box::new(alerts.clone()));
        let mut within_one_refill = false;
        let start = std::time::Instant::now();
        for (index, &sid) in sids.iter().enumerate() {
            if index == 10 && pause_after_ten {
                tokio::time::sleep(std::time::Duration::from_millis(220)).await;
            }
            let mut x = execution_for(sid, Side::Sell, true);
            x.base.security_id = i64::try_from(sid).expect("fits");
            handle_live_fill_cmd(
                &mut oms,
                &mut risk,
                &mut book,
                &ctx,
                PaperCmd::Execute(Box::new(x)),
            )
            .await;
            if index == 10 {
                within_one_refill = start.elapsed() < std::time::Duration::from_millis(100);
            }
        }
        // Measured after the last delivery: every admission happened before
        // this instant, and the first no earlier than `start`.
        let within_one_second = start.elapsed() < std::time::Duration::from_secs(1);
        let admitted = usize::try_from(oms.total_placed()).expect("fits");
        assert!((10..=sids.len()).contains(&admitted));
        if within_one_second {
            // The self-trader rule: at most 10 orders in any one second. The
            // old GCRA refilled during the 220 ms pause and let 12 or more
            // through here; the strict window must not.
            assert_eq!(
                admitted, 10,
                "no more than 10 exits may pass inside one second, pause or not"
            );
        }
        if within_one_refill {
            assert_eq!(admitted, 10);
            assert_eq!(book.live_fill_exit_retry.len(), 20);
        }
        assert_eq!(
            alerts.0.load(std::sync::atomic::Ordering::Relaxed),
            u64::from(admitted < sids.len()),
            "only the first refused exit raises an alert"
        );
        assert_eq!(book.live_fill_exit_retry.len(), sids.len() - admitted);
        for (index, &sid) in sids.iter().enumerate() {
            if index < admitted {
                assert_eq!(risk.net_lots_for_in_segment(sid, seg), 0, "sid {sid} flat");
            } else {
                assert_eq!(risk.net_lots_for_in_segment(sid, seg), 1, "sid {sid} open");
                let queued = &book.live_fill_exit_retry[index - admitted];
                assert_eq!(queued.x.security_id, sid);
                assert_eq!(queued.attempts, u32::from(index == admitted));
            }
        }
        let mut rounds = 0u64;
        while !book.live_fill_exit_retry.is_empty() && rounds < 6 {
            tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
            let before = alerts.0.load(std::sync::atomic::Ordering::Relaxed);
            retry_live_fill_exits(&mut oms, &mut risk, &mut book, &ctx).await;
            let after = alerts.0.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                after - before,
                u64::from(!book.live_fill_exit_retry.is_empty())
            );
            rounds += 1;
        }
        for &sid in &sids {
            assert_eq!(risk.net_lots_for_in_segment(sid, seg), 0, "sid {sid} flat");
        }
        assert!(
            alerts.0.load(std::sync::atomic::Ordering::Relaxed) <= 1 + rounds,
            "at most one refused attempt per round: {} alerts in {rounds} rounds",
            alerts.0.load(std::sync::atomic::Ordering::Relaxed)
        );
        // Exits close in the order they finished.
        let mut order = Vec::new();
        while let Ok(r) = rx.try_recv() {
            if r.event == LiveOrderEventKind::Fill {
                order.push(r.security_id);
            }
            assert_ne!(r.event, LiveOrderEventKind::Reject, "{r:?}");
        }
        let want: Vec<i64> = sids
            .iter()
            .map(|s| i64::try_from(*s).expect("fits"))
            .collect();
        assert_eq!(order, want);
        within_one_refill
    }

    /// Audit 2026-11-14 (finding 1): long 100, the exit was refused by the
    /// rate gate and waits, then a reversal entry (sell 100) for the same
    /// instrument arrives while the gate has room. The waiting exit is sent
    /// first, then the entry, and the book ends short 100. Placed at once, the
    /// entry booked first (100 → 0), the exit's resend found nothing held and
    /// was refused `exit_without_position`, and the book ended flat. An entry
    /// for another instrument is placed without touching the queue.
    #[tokio::test]
    async fn test_regression_entry_waits_behind_a_waiting_exit_for_the_same_instrument() {
        let (tx, mut rx) = mpsc::channel(1_024);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let sid = 8_100;
        let order = |side: Side, exit: bool| {
            let mut x = execution(100, 100);
            x.security_id = sid;
            x.side = side;
            x.exit = exit;
            PaperCmd::Execute(Box::new(x))
        };
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            order(Side::Buy, false),
        )
        .await;
        assert_eq!(risk.net_lots_for_in_segment(sid, seg), 100);
        // The exit a rolling gate refused, put in the queue directly so the
        // test does not depend on the limiter refilling within a deadline.
        let mut exit = execution(100, 100);
        exit.security_id = sid;
        exit.side = Side::Sell;
        exit.exit = true;
        book.live_fill_exit_retry.push(ExitRetry::new(
            Box::new(exit),
            "place_refused:rate limited".to_owned(),
        ));
        // Another instrument's entry is placed, and the exit still waits.
        let other = PaperCmd::Execute(Box::new(execution_for(8_300, Side::Buy, false)));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, other).await;
        assert_eq!(risk.net_lots_for_in_segment(8_300, seg), 1);
        assert_eq!(book.live_fill_exit_retry.len(), 1);
        assert_eq!(risk.net_lots_for_in_segment(sid, seg), 100);
        while rx.try_recv().is_ok() {}
        // The reversal entry: the exit is sent first, then the entry.
        handle_live_fill_cmd(
            &mut oms,
            &mut risk,
            &mut book,
            &ctx,
            order(Side::Sell, false),
        )
        .await;
        assert!(book.live_fill_exit_retry.is_empty());
        assert_eq!(risk.net_lots_for_in_segment(sid, seg), -100, "short 100");
        let rows = drain_any(&mut rx);
        assert_eq!(
            rows.iter()
                .filter(|r| r.0 == LiveOrderEventKind::Fill)
                .count(),
            2,
            "{rows:?}"
        );
        assert!(
            rows.iter().all(|r| r.0 != LiveOrderEventKind::Reject),
            "{rows:?}"
        );
    }

    /// A dry-run OMS whose per-minute order budget is spent: every place is
    /// refused `OrderBudgetExhausted` (a refusal that rolls over) until 60 s
    /// after its first order. No other gate can refuse in the meantime (the
    /// rate limit is far above the orders placed).
    async fn oms_with_spent_minute_budget() -> OrderManagementSystem {
        let mut oms = oms_with_rate(100_000);
        let mut spent = false;
        for _ in 0..2_000 {
            let request = PlaceOrderRequest {
                security_id: 1,
                exchange_segment: ExchangeSegment::NseEquity,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 1,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            };
            if let Err(err) = oms.place_order(request).await {
                assert!(
                    matches!(err, OmsError::OrderBudgetExhausted { .. }),
                    "unexpected refusal while spending the budget: {err}"
                );
                spent = true;
                break;
            }
        }
        assert!(spent, "the per-minute order budget never ran out");
        oms
    }

    /// Audit 2026-11-14 (round 2, findings 2 to 4): an entry for an
    /// instrument whose exit waits is never held. With the shared gate still
    /// closed (the minute's order budget spent), the waiting exit is sent
    /// first, refused and kept; the entry is refused at once with a Reject row
    /// naming the gate, as its own attempt would have been, so it takes no
    /// slot in the exits' queue and is never booked later at a stale price.
    /// Before, each entry was queued behind the exit (the queue grew by one
    /// per entry, crowding out later exits) and booked whenever the gate
    /// reopened, up to an hour later. Deterministic: the refusal is the spent
    /// minute budget, which holds for 60 s, not a 1 s rate-limit refill.
    #[tokio::test]
    async fn test_regression_entry_behind_a_waiting_exit_is_refused_when_the_gate_is_closed() {
        let (tx, mut rx) = mpsc::channel(1_024);
        let ctx = ctx(tx);
        let mut risk = RiskEngine::new(2.0, 1_000, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseEquity;
        let (a, b) = (8_400, 8_500);
        let paper = |sid: u64, qty: i64, side: Side, exit: bool| {
            let mut x = execution(qty, qty);
            x.security_id = sid;
            x.side = side;
            x.exit = exit;
            Box::new(x)
        };
        let mut booking = oms();
        let cmd = PaperCmd::Execute(paper(a, 100, Side::Buy, false));
        handle_live_fill_cmd(&mut booking, &mut risk, &mut book, &ctx, cmd).await;
        assert_eq!(risk.net_lots_for_in_segment(a, seg), 100);
        book.live_fill_exit_retry.push(ExitRetry::new(
            paper(a, 100, Side::Sell, true),
            "place_refused:order budget".to_owned(),
        ));
        let mut closed = oms_with_spent_minute_budget().await;
        while rx.try_recv().is_ok() {}
        for _ in 0..3 {
            let entry = PaperCmd::Execute(paper(a, 100, Side::Sell, false));
            handle_live_fill_cmd(&mut closed, &mut risk, &mut book, &ctx, entry).await;
        }
        // An entry for another instrument meets the closed gate itself.
        let other = PaperCmd::Execute(paper(b, 1, Side::Buy, false));
        handle_live_fill_cmd(&mut closed, &mut risk, &mut book, &ctx, other).await;
        assert_eq!(risk.net_lots_for_in_segment(a, seg), 100, "nothing booked");
        assert_eq!(risk.net_lots_for_in_segment(b, seg), 0);
        let left: Vec<(u64, bool, u32)> = book
            .live_fill_exit_retry
            .iter()
            .map(|r| (r.x.security_id, r.x.exit, r.attempts))
            .collect();
        assert_eq!(
            left,
            vec![(a, true, 4)],
            "only the exit waits; each entry's round tried it once"
        );
        let rows = drain_any(&mut rx);
        let rejects: Vec<&str> = rows
            .iter()
            .filter(|r| r.0 == LiveOrderEventKind::Reject)
            .filter_map(|r| r.2.as_deref())
            .collect();
        assert_eq!(rejects.len(), 4, "{rows:?}");
        for reason in &rejects[..3] {
            assert!(
                reason.starts_with("place_refused:") && reason.ends_with(";behind_waiting_exit"),
                "{reason}"
            );
        }
        assert!(rejects[3].starts_with("place_refused:"), "{}", rejects[3]);
        assert!(
            rows.iter().all(|r| r.0 != LiveOrderEventKind::Fill),
            "{rows:?}"
        );
        // With the gate open again, the tick books the exit and nothing else.
        let mut open = oms();
        retry_live_fill_exits(&mut open, &mut risk, &mut book, &ctx).await;
        assert!(book.live_fill_exit_retry.is_empty());
        assert_eq!(risk.net_lots_for_in_segment(a, seg), 0, "flat, not short");
    }

    fn drain_any(
        rx: &mut mpsc::Receiver<LiveOrderEvent>,
    ) -> Vec<(LiveOrderEventKind, i32, Option<String>)> {
        let mut v = Vec::new();
        while let Ok(r) = rx.try_recv() {
            v.push((r.event, r.seq, r.reason));
        }
        v
    }

    /// A restart with a position open: the chain is told what is held, a
    /// price moves its profit, and an exit closes it.
    #[tokio::test]
    async fn test_regression_report_restored_positions_then_a_mark_and_an_exit_work() {
        let seg = ExchangeSegment::NseEquity;
        let mut before = RiskEngine::new(2.0, 100, 1_000_000.0);
        before.record_fill_in_segment(2885, seg, 10, 100.0, 1);
        before.record_fill_in_segment(9, seg, 1, 100.0, 1);
        before.record_fill_in_segment(9, seg, -1, 100.0, 1);
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        risk.restore_safety_state(&before.snapshot_safety_state())
            .expect("restores");

        let (tx, _rx) = mpsc::channel(64);
        let mut ctx = ctx(tx);
        let (pos_tx, mut pos_rx) =
            tickvault_core::websocket::frame_ring::frame_ring::<PositionReport>(8);
        pos_rx.set_busy_polling(true);
        ctx.live_fill_positions = Some(pos_tx);
        report_restored_positions(&risk, &ctx);
        let r = pos_rx.try_recv().expect("the open position is reported");
        assert_eq!((r.security_id, r.segment), (2885, seg.binary_code()));
        assert_eq!((r.expected_shares, r.runtime_net_shares), (0, 10));
        assert!(pos_rx.try_recv().is_none(), "a flat one is not");

        let mut oms = oms();
        let mut book = BookState::new();
        let mark = PaperCmd::Mark {
            security_id: 2885,
            segment: seg,
            price: 95.0,
        };
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, mark).await;
        assert!((risk.total_unrealized_pnl() + 50.0).abs() < 1e-9);
        let mut sell = execution(10, 10);
        sell.side = Side::Sell;
        sell.exit = true;
        let sell = PaperCmd::Execute(Box::new(sell));
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, sell).await;
        assert_eq!(risk.net_lots_for_in_segment(2885, seg), 0);
    }

    /// The price of a held option leaves a profit line, about one a minute
    /// however many prices come.
    #[tokio::test]
    async fn test_regression_a_mark_writes_a_profit_line_at_most_once_a_minute() {
        let (tx, _rx) = mpsc::channel(8);
        let (pnl_tx, mut pnl_rx) = mpsc::channel(64);
        let mut ctx = ctx(tx);
        ctx.leg_pnl_tx = Some(pnl_tx);
        let seg = ExchangeSegment::NseFno;
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        risk.record_fill_in_segment(7, seg, 1, 100.0, 75);
        let mut oms = oms();
        let mut book = BookState::new();
        for i in 0..20 {
            let mark = PaperCmd::Mark {
                security_id: 7,
                segment: seg,
                price: 99.0 - f64::from(i),
            };
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, mark).await;
        }
        let first = pnl_rx.try_recv().expect("one line");
        assert_eq!((first.sid, first.event_kind), (7, LegPnlKind::Mark));
        assert!((first.unrealized_pnl + 75.0).abs() < 1e-9, "{first:?}");
        let mut more = 0;
        while pnl_rx.try_recv().is_ok() {
            more += 1;
        }
        // Zero, or one when the clock's minute turned during the loop.
        assert!(more <= 1, "{more}");
    }

    /// A clean stop books what the chain already sent and writes down every
    /// exit still waiting, instead of losing both.
    #[tokio::test]
    async fn test_regression_drain_at_shutdown_books_and_refuse_waiting_exits_writes_rows() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let mut waiting = execution(5, 5);
        waiting.security_id = 77;
        waiting.exit = true;
        book.live_fill_exit_retry.push(ExitRetry::new(
            Box::new(waiting),
            "place_refused:rate".to_owned(),
        ));
        let (cmd_tx, cmd_rx) = tickvault_core::websocket::frame_ring::frame_ring::<PaperCmd>(4);
        assert!(
            cmd_tx
                .try_send(PaperCmd::Execute(Box::new(execution(10, 10))))
                .is_ok()
        );
        drop(cmd_tx);
        let shared = tokio::sync::Mutex::new(cmd_rx);
        let mut held = Some(shared.lock().await);
        drain_at_shutdown(&mut held, &mut oms, &mut risk, &mut book, &ctx).await;
        assert_eq!(
            risk.net_lots_for_in_segment(2885, ExchangeSegment::NseEquity),
            10
        );
        assert!(book.live_fill_exit_retry.is_empty());
        let rows = drain_any(&mut rx);
        assert!(
            rows.iter().any(|r| r.0 == LiveOrderEventKind::Fill),
            "{rows:?}"
        );
        assert_eq!(
            rows.last().map(|r| (r.0, r.2.as_deref())),
            Some((
                LiveOrderEventKind::Reject,
                Some("place_refused:rate;process_shutdown")
            )),
            "{rows:?}"
        );
        // Without a chain there is nothing to wait for.
        drain_at_shutdown(&mut None, &mut oms, &mut risk, &mut book, &ctx).await;
    }

    /// The freeze book of contract 7 (`NSE_FNO`, lot 65) at a limit of 140:
    /// one order carries 130.
    fn freeze_book() -> Arc<tickvault_trading::oms::freeze::FreezeBook> {
        use tickvault_trading::oms::freeze::{ContractRef, FreezeBook, FreezeRow, FreezeTable};
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 6).expect("test date");
        let table = FreezeTable::from_rows([FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY".to_owned(),
            effective_from: day,
            units: 140,
        }]);
        let contract = ContractRef {
            security_id: 7,
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY",
            lot_size: 65,
        };
        Arc::new(FreezeBook::build(&table, day, [contract]).0)
    }

    fn option_order(side: Side, qty: i64, filled: i64, exit: bool) -> PaperCmd {
        let mut x = execution(qty, filled);
        x.security_id = 7;
        x.segment = ExchangeSegment::NseFno;
        x.lot_size = 65;
        x.side = side;
        x.exit = exit;
        x.base.qty = qty;
        // Handed over now: no late-exit note in front of the piece notes.
        x.base.ts_ist_nanos = crate::live_fill::wall_ist_ns();
        PaperCmd::Execute(Box::new(x))
    }

    /// `[freeze_limits]`: an exit bigger than one order carries is cut into
    /// whole-lot paper orders that close the WHOLE position (the raw cut at
    /// the freeze number booked one lot too few), and an entry that big is
    /// refused by name with nothing placed.
    #[tokio::test]
    async fn test_freeze_limit_cuts_a_big_exit_and_refuses_a_big_entry() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms();
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseFno;
        // Five lots held, from several entries.
        for (qty, filled) in [(130, 130), (195, 195)] {
            let entry = option_order(Side::Buy, qty, filled, false);
            handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        }
        assert_eq!(risk.net_lots_for_in_segment(7, seg), 5);
        oms.set_freeze_book(freeze_book());
        while rx.try_recv().is_ok() {}
        let placed = oms.total_placed();

        let entry = option_order(Side::Buy, 195, 195, false);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        let rows = drain_any(&mut rx);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, LiveOrderEventKind::Reject);
        assert_eq!(
            rows[0].2.as_deref(),
            Some("refused:above_freeze_limit;qty=195;one_order_max=130;freeze=140;lot=65")
        );
        assert_eq!(oms.total_placed(), placed);

        let exit = option_order(Side::Sell, 325, 325, true);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
        assert_eq!(risk.net_lots_for_in_segment(7, seg), 0, "flat");
        assert_eq!(oms.total_placed(), placed + 3);
        assert_eq!(oms.active_order_count(), 0);
        assert!(book.live_fill_exit_retry.is_empty());
        let rows = drain_any(&mut rx);
        let seqs: Vec<i32> = rows.iter().map(|r| r.1).collect();
        assert_eq!(seqs, (2..=10).collect::<Vec<i32>>(), "no row overwrites");
        let fills: Vec<&str> = rows
            .iter()
            .filter(|r| r.0 == LiveOrderEventKind::Fill)
            .filter_map(|r| r.2.as_deref())
            .collect();
        assert_eq!(
            fills,
            vec![
                "piece=1/3;units=130",
                "piece=2/3;units=130",
                "piece=3/3;units=65"
            ]
        );
    }

    /// An exit is never refused by the freeze gate: with no limit known it
    /// goes out as one order, and a part fill leaves no piece open.
    #[tokio::test]
    async fn test_freeze_limit_unknown_or_part_filled_exit_still_goes_out() {
        let (tx, mut rx) = mpsc::channel(64);
        let ctx = ctx(tx);
        let mut oms = oms_with_rate(1_000);
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        let seg = ExchangeSegment::NseFno;
        let entry = option_order(Side::Buy, 325, 325, false);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, entry).await;
        oms.set_freeze_book(freeze_book());
        // Two of the five lots fill: the first piece whole, the rest nothing.
        let exit = option_order(Side::Sell, 325, 130, true);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
        assert_eq!(risk.net_lots_for_in_segment(7, seg), 3);
        assert_eq!(oms.active_order_count(), 0, "every remainder is closed");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 7).expect("test date");
        let empty = tickvault_trading::oms::freeze::FreezeBook::empty(day);
        oms.set_freeze_book(Arc::new(empty));
        while rx.try_recv().is_ok() {}
        let exit = option_order(Side::Sell, 195, 195, true);
        handle_live_fill_cmd(&mut oms, &mut risk, &mut book, &ctx, exit).await;
        assert_eq!(risk.net_lots_for_in_segment(7, seg), 0);
        assert!(
            drain_any(&mut rx)
                .iter()
                .all(|r| r.0 != LiveOrderEventKind::Reject)
        );
    }

    #[test]
    fn test_synthesize_paper_fill_qty_partial_and_full() {
        let mut oms = oms();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let id = rt
            .block_on(oms.place_order(PlaceOrderRequest {
                security_id: 1,
                exchange_segment: ExchangeSegment::NseEquity,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 10,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 1,
                expiry_date: None,
            }))
            .expect("paper place");
        let order = oms.order(&id).cloned().expect("tracked");
        let part = synthesize_paper_fill_qty(&order, 100.0, 1, 4).expect("part");
        assert_eq!(part.status, "PART_TRADED");
        assert_eq!(part.traded_qty, 4);
        assert_eq!(part.remaining_quantity, 6);
        let full = synthesize_paper_fill_qty(&order, 100.0, 1, 99).expect("full");
        assert_eq!(full.status, "TRADED");
        assert_eq!(full.traded_qty, 10);
        assert!(synthesize_paper_fill_qty(&order, 100.0, 1, 0).is_none());
        assert!(synthesize_paper_fill_qty(&order, 0.0, 1, 4).is_none());
    }

    #[tokio::test]
    async fn test_recv_live_fill_reads_a_command() {
        let (tx, rx) = tickvault_core::websocket::frame_ring::frame_ring::<PaperCmd>(1);
        let m = tokio::sync::Mutex::new(rx);
        let mut g = Some(m.lock().await);
        tx.try_send(PaperCmd::Mark {
            security_id: 1,
            segment: ExchangeSegment::NseEquity,
            price: 1.0,
        })
        .expect("room");
        assert!(matches!(
            recv_live_fill(&mut g).await,
            Some(PaperCmd::Mark { .. })
        ));
        drop(tx);
        assert!(recv_live_fill(&mut g).await.is_none());
    }

    #[tokio::test]
    async fn test_execute_with_lead_preserves_seq_order_and_emits_nothing_on_retry_exit() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = ctx(tx.clone());
        let mut oms = oms_with_rate(1);
        let mut risk = RiskEngine::new(50.0, 100, 1_000_000.0);
        let mut book = BookState::new();
        risk.record_fill_in_segment(1, ExchangeSegment::NseEquity, 25, 100.0, 1);

        let mut x = execution(25, 25);
        x.security_id = 1;
        x.segment = ExchangeSegment::NseEquity;
        x.side = Side::Sell;
        x.exit = true;
        x.lot_size = 1;
        x.base.event = LiveOrderEventKind::SquareOff;
        x.base.seq = 0;
        x.next_seq = 1;

        // First call succeeds: lead (seq=0) emitted immediately before Sent(1), Ack(2), Fill(3).
        let lead_row = x.base.clone();
        let lead_tx = tx.clone();
        let outcome = execute_with_lead(&mut oms, &mut risk, &mut book, &ctx, &x, move || {
            let _ = lead_tx.try_send(lead_row);
        })
        .await;
        assert_eq!(outcome, Placed::Done);
        let mut events = Vec::new();
        while let Ok(r) = rx.try_recv() {
            events.push((r.seq, r.event));
        }
        assert_eq!(
            events,
            vec![
                (0, LiveOrderEventKind::SquareOff),
                (1, LiveOrderEventKind::Sent),
                (2, LiveOrderEventKind::Ack),
                (3, LiveOrderEventKind::Fill),
            ]
        );

        // Second call within the 1/sec rate window hits RetryExit: emits NOTHING.
        risk.record_fill_in_segment(1, ExchangeSegment::NseEquity, 25, 100.0, 1);
        let lead_row2 = x.base.clone();
        let lead_tx2 = tx.clone();
        let retry_outcome =
            execute_with_lead(&mut oms, &mut risk, &mut book, &ctx, &x, move || {
                let _ = lead_tx2.try_send(lead_row2);
            })
            .await;
        assert!(matches!(retry_outcome, Placed::RetryExit(_)));
        assert!(
            rx.try_recv().is_err(),
            "RetryExit must emit neither lead SquareOff nor any order row"
        );
    }
}
