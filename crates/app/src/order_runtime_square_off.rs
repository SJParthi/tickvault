//! The order runtime's half of the square-off (PAPER ONLY).
//!
//! The paper chain closes its positions at the recipe's square-off time, on
//! live prices (`live_fill::chain`, `chain_bells.rs`). Three things can defeat
//! it: a restart (the runtime keeps the positions, the chain forgets them), an
//! option that stops trading, and a frozen feed. So on the runtime's 1 s
//! housekeeping tick:
//!
//! 1. after a start, every open position of the strategy is reported to the
//!    chain once, so the chain marks it and squares it off itself;
//! 2. from the plan's backstop time (after the chain's own first fill window)
//!    every position of the strategy still open is closed in the paper book at
//!    the worst price seen: for a short, the highest 1 s close since the
//!    square-off time, or, when nothing traded since, the higher of the last
//!    close and the entry price; the mirror of that for a long. brutex values
//!    what it could not close in the same spirit (`trade::never_closed_value`:
//!    the highest traded high), but over a longer stretch (to the session end,
//!    and from the entry unless its from-exit switch is on), so brutex can show
//!    a worse price. The last close of the run before a restart counts too:
//!    it comes back with the book;
//! 3. with no price at all nothing is made up: the position stays open and is
//!    reported.
//!
//! And whatever the switch says, a paper position still open when the daily
//! reset wipes the book is written to the log first, with a `square_off` row
//! when the strategy's event channel is there. Before, it vanished.
//!
//! Only the plan's own instruments are ever closed. Every order goes through
//! `live_fill_arm::execute`, which refuses an OMS that is not dry-run.
//!
//! # Complexity
//!
//! Per mark: one hash probe while a plan is loaded, nothing without one. Per
//! second: O(1) before the backstop time, then O(position rows of the day).
//! Never per tick.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::live_order_events_persistence::{
    LIVE_ORDER_EVENTS_FEED_DHAN, LiveOrderEvent, LiveOrderEventKind, LiveOrderMode, LiveOrderSide,
};
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;
use tickvault_trading::oms::OrderManagementSystem;
use tickvault_trading::risk::engine::RiskEngine;
use tracing::error;

use super::live_fill_arm::{POSITION_REPORTS_DROPPED, Placed, execute_with_lead};
use super::{BookState, RuntimeCtx, ist_day_number, ist_secs_of_day};
use crate::live_fill::chain::{
    ContractSpec, PaperCmd, PaperExecution, PositionReport, paise_to_rupees,
};
use crate::live_fill::paper_rows::sod_text;
use crate::live_fill::session_bells::SquareOffPlan;

/// Seconds between two rounds, so an order that is refused every time writes a
/// few rows a minute, not one a second.
const ROUND_SECS: u64 = 15;

type Key = (u64, ExchangeSegment);

/// The 1 s closes seen of one instrument.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    last: f64,
    /// `(highest, lowest)` close since the square-off time.
    since: Option<(f64, f64)>,
}

/// The price a leftover position is closed at (see the module docs), rupees;
/// `None` without any usable price. Pure, O(1).
fn worst_close(net_lots: i32, avg_entry: f64, seen: Option<Seen>) -> Option<f64> {
    let short = net_lots < 0;
    let usable = |p: f64| p.is_finite() && p > 0.0;
    let seen = seen?;
    let price = match seen.since {
        Some((high, low)) => {
            if short {
                high
            } else {
                low
            }
        }
        None if !usable(avg_entry) => seen.last,
        None if short => seen.last.max(avg_entry),
        None => seen.last.min(avg_entry),
    };
    usable(price).then_some(price)
}

/// See the module docs. One per run of the order runtime.
pub(super) struct SquareOffArm {
    plan: Option<Arc<SquareOffPlan>>,
    /// Only instruments the chain marks: bounded by its instrument list.
    seen: HashMap<Key, Seen>,
    reported: bool,
    /// Monotonic earliest instant for the next square-off round (immune to NTP
    /// wall-clock jumps).
    next_round: Option<Instant>,
    /// The left-open line was written for the plan's day.
    logged: bool,
    /// Test-only synthetic monotonic clock anchor for `tick(..., now_utc)`
    /// callers in unit tests.
    #[cfg(test)]
    test_clock_base: Option<(Instant, i64)>,
}

impl SquareOffArm {
    pub(super) fn new(plan: Option<Arc<SquareOffPlan>>) -> Self {
        Self {
            plan,
            seen: HashMap::new(),
            reported: false,
            next_round: None,
            logged: false,
            #[cfg(test)]
            test_clock_base: None,
        }
    }

    /// Keeps the 1 s close of a mark. One branch without a plan. O(1).
    pub(super) fn note_cmd(&mut self, cmd: &PaperCmd, now_utc: i64) {
        let Some(plan) = self.plan.as_ref() else {
            return;
        };
        let PaperCmd::Mark {
            security_id,
            segment,
            price,
        } = cmd
        else {
            return;
        };
        if !(price.is_finite() && *price > 0.0) {
            return;
        }
        // Only marks from the plan's trading day at/after `square_off_sod`
        // populate `since`; marks from another day never poison today's window.
        let since = ist_day_number(now_utc) == plan.trading_day
            && i64::from(ist_secs_of_day(now_utc)) >= plan.square_off_sod;
        let s = self.seen.entry((*security_id, *segment)).or_insert(Seen {
            last: *price,
            since: None,
        });
        s.last = *price;
        if since {
            let (high, low) = s.since.unwrap_or((*price, *price));
            s.since = Some((high.max(*price), low.min(*price)));
        }
    }

    /// Test helper bridging synthetic wall-clock `now_utc` steps into monotonic
    /// `Instant` for existing tests.
    #[cfg(test)]
    pub(super) async fn tick(
        &mut self,
        oms: &mut OrderManagementSystem,
        risk: &mut RiskEngine,
        book: &mut BookState,
        ctx: &RuntimeCtx,
        now_utc: i64,
    ) {
        let (base_mono, base_utc) = *self
            .test_clock_base
            .get_or_insert_with(|| (Instant::now(), now_utc));
        let delta_secs = u64::try_from(now_utc.saturating_sub(base_utc)).unwrap_or(0);
        let now_mono = base_mono
            .checked_add(Duration::from_secs(delta_secs))
            .unwrap_or(base_mono);
        self.tick_at(oms, risk, book, ctx, now_utc, now_mono).await;
    }

    /// The 1 s housekeeping step (points 1 to 3 of the module docs) with
    /// explicit monotonic `now_mono` for interval/backoff checks.
    // TEST-EXEMPT: exercised by order_runtime_square_off_tests.rs via `SquareOff::tick`
    pub(super) async fn tick_at(
        &mut self,
        oms: &mut OrderManagementSystem,
        risk: &mut RiskEngine,
        book: &mut BookState,
        ctx: &RuntimeCtx,
        now_utc: i64,
        now_mono: Instant,
    ) {
        let Some(plan) = self.plan.clone() else {
            return;
        };
        if !self.reported {
            let mut all_sent = true;
            for (key, net) in open_positions(risk) {
                if let Some(spec) = contract(&plan, key) {
                    if !report_to_chain(ctx, key, net, spec) {
                        all_sent = false;
                    }
                    // A start after the square-off: the chain gets the same
                    // time to close on live prices first (anchored once so a
                    // persistently full channel cannot postpone indefinitely).
                    if self.next_round.is_none()
                        && ist_day_number(now_utc) == plan.trading_day
                        && i64::from(ist_secs_of_day(now_utc)) >= plan.square_off_sod
                    {
                        let wait_secs =
                            u64::try_from(plan.backstop_sod.saturating_sub(plan.square_off_sod))
                                .unwrap_or(0);
                        self.next_round = now_mono.checked_add(Duration::from_secs(wait_secs));
                    }
                }
            }
            self.reported = all_sent;
        }
        if ist_day_number(now_utc) != plan.trading_day
            || i64::from(ist_secs_of_day(now_utc)) < plan.backstop_sod
            || self.next_round.is_some_and(|next| now_mono < next)
        {
            return;
        }
        self.next_round = now_mono.checked_add(Duration::from_secs(ROUND_SECS));
        let mut unpriced = 0u32;
        for (key, net) in open_positions(risk) {
            let Some(spec) = contract(&plan, key) else {
                continue;
            };
            let entry = risk
                .position_in_segment(key.0, key.1)
                .map_or(0.0, |p| p.avg_entry_price);
            // An option that has not traded since this start has no close here;
            // the last one of the run before came back with the book.
            let seen = self.seen.get(&key).copied().or_else(|| {
                risk.last_mark_in_segment(key.0, key.1)
                    .map(|last| Seen { last, since: None })
            });
            let Some(x) = worst_close(net, entry, seen)
                .and_then(|price| closing_order(&plan, key, net, price, spec))
            else {
                unpriced = unpriced.saturating_add(1);
                continue;
            };
            if let Placed::RetryExit(_) = execute_with_lead(oms, risk, book, ctx, &x, || {
                push_row(ctx, x.base.clone());
            })
            .await
            {
                // A shared order gate is closed: do not emit a duplicate
                // SquareOff audit row for a round that did not execute; the
                // next round retries.
                return;
            }
            let _ = report_to_chain(ctx, key, risk.net_lots_for_in_segment(key.0, key.1), spec);
        }
        if unpriced > 0 && !self.logged {
            self.logged = true;
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "square_off_no_price",
                positions = unpriced,
                "paper position still open after the square-off time and no price was ever \
                 seen for it, so it was not closed (paper only, no broker order)"
            );
        }
    }

    /// Writes what the daily reset is about to wipe, then forgets the day.
    /// O(position rows of the day), once a day.
    pub(super) fn before_daily_reset(&mut self, risk: &RiskEngine, ctx: &RuntimeCtx) {
        let open = open_positions(risk);
        if let Some(&((security_id, segment), net_lots)) = open.first() {
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                source = "position_open_at_daily_reset",
                positions = open.len(),
                security_id,
                segment = segment.as_str(),
                net_lots,
                "paper position still open at the daily reset: the reset clears it with no \
                 closing fill, so the day's paper P&L leaves it out (paper only)"
            );
        }
        if let Some(plan) = self.plan.as_ref() {
            for (key, net) in open {
                if let Some(spec) = contract(plan, key) {
                    let mut row = event_row(plan, key, net, spec);
                    row.reason = Some("left_open_at_daily_reset".to_owned());
                    // The daily reset writes no second row for it, so what it
                    // cost and was last worth are here.
                    let paise = |p: f64| rupees_to_paise(p).ok().filter(|p| *p >= 0);
                    row.ltp_paise = risk.last_mark_in_segment(key.0, key.1).and_then(paise);
                    row.avg_price_paise = risk
                        .position_in_segment(key.0, key.1)
                        .and_then(|p| paise(p.avg_entry_price));
                    push_row(ctx, row);
                }
            }
        }
        self.seen.clear();
        self.logged = false;
        self.next_round = None;
    }
}

/// Every open position, `(key, net lots)`, in key order. O(position rows of
/// the day); cold.
fn open_positions(risk: &RiskEngine) -> Vec<(Key, i32)> {
    if risk.open_position_count() == 0 {
        return Vec::new();
    }
    let mut v: Vec<(Key, i32)> = risk
        .position_keys()
        .map(|k| (k, risk.net_lots_for_in_segment(k.0, k.1)))
        .filter(|&(_, net)| net != 0)
        .collect();
    v.sort_unstable_by_key(|&((id, seg), _)| (id, seg.binary_code()));
    v
}

/// Whether the square-off plan writes the row of `key`, so the daily reset
/// must not write a second one. One hash probe, O(1).
pub(super) fn owns(plan: Option<&Arc<SquareOffPlan>>, key: Key) -> bool {
    plan.is_some_and(|p| contract(p, key).is_some())
}

fn contract(plan: &SquareOffPlan, key: Key) -> Option<&ContractSpec> {
    plan.contracts.get(&InstrumentKey {
        security_id: key.0,
        exchange_segment: key.1.binary_code(),
    })
}

/// What the runtime holds for `key`, for the chain; nothing the chain counted
/// itself. Never waits. Returns `true` if delivered (or no channel wired),
/// `false` if dropped on a full channel.
fn report_to_chain(ctx: &RuntimeCtx, key: Key, net_lots: i32, spec: &ContractSpec) -> bool {
    let Some(tx) = ctx.live_fill_positions.as_ref() else {
        return true;
    };
    let r = PositionReport {
        signal_id: None,
        security_id: key.0,
        segment: key.1.binary_code(),
        expected_shares: 0,
        runtime_net_shares: i64::from(net_lots).saturating_mul(i64::from(spec.lot_size.max(1))),
        runtime_before_shares: None,
        booked_avg_paise: None,
    };
    if tx.try_send(r).is_err() {
        metrics::counter!(POSITION_REPORTS_DROPPED).increment(1);
        return false;
    }
    true
}

fn push_row(ctx: &RuntimeCtx, row: LiveOrderEvent) {
    if let Some(tx) = ctx.live_fill_events.as_ref()
        && tx.try_send(row).is_err()
    {
        crate::live_fill::event_loss::note_event_row_dropped("square_off_event_channel");
    }
}

/// The `square_off` row of a position: the side and shares that close it.
fn event_row(plan: &SquareOffPlan, key: Key, net_lots: i32, spec: &ContractSpec) -> LiveOrderEvent {
    let now = crate::live_fill::wall_ist_ns();
    let planned = plan
        .trading_day
        .saturating_mul(86_400)
        .saturating_add(plan.square_off_sod)
        .saturating_mul(1_000_000_000);
    LiveOrderEvent {
        ts_ist_nanos: now,
        event: LiveOrderEventKind::SquareOff,
        // The instant itself: past every id the chain gives (its start instant
        // plus a small count), and each row is built at an instant of its own.
        signal_id: now.max(0),
        seq: 0,
        feed: LIVE_ORDER_EVENTS_FEED_DHAN,
        mode: LiveOrderMode::Paper,
        recipe: plan.recipe.clone(),
        recipe_version: i32::try_from(plan.recipe_version).unwrap_or(i32::MAX),
        security_id: i64::try_from(key.0).unwrap_or(i64::MAX),
        segment: key.1,
        symbol: spec.symbol.clone(),
        side: if net_lots > 0 {
            LiveOrderSide::Sell
        } else {
            LiveOrderSide::Buy
        },
        qty: i64::from(net_lots)
            .saturating_abs()
            .saturating_mul(i64::from(spec.lot_size.max(1))),
        slot_paise: 0,
        candle_start_ist_nanos: None,
        candle_end_ist_nanos: Some(planned),
        last_tick_exchange_ist_nanos: None,
        last_tick_receipt_ist_nanos: None,
        close_by: None,
        decision_ist_nanos: Some(now),
        best_bid_paise: None,
        best_bid_qty: None,
        best_ask_paise: None,
        best_ask_qty: None,
        ltp_paise: None,
        second_volume: None,
        limit_paise: None,
        limit_bound: None,
        queue_wait_us: None,
        feed_lag_us: None,
        api_rtt_us: None,
        order_id: None,
        exchange_order_ist_nanos: None,
        exchange_trade_ist_nanos: None,
        fill_qty: None,
        fill_price_paise: None,
        avg_price_paise: None,
        remainder_qty: None,
        model_price_paise: None,
        worse_than_model: None,
        reason: None,
        charges_paise: None,
        tick_paise: None,
        lot_size: None,
        participation_bps: None,
        max_fill_seconds: None,
    }
}

/// The paper order that closes the whole position at `price`, to the nearest
/// paisa. `None` when that is no price.
fn closing_order(
    plan: &SquareOffPlan,
    key: Key,
    net_lots: i32,
    price: f64,
    spec: &ContractSpec,
) -> Option<Box<PaperExecution>> {
    let paise = rupees_to_paise(price).ok()?;
    let price = paise_to_rupees(paise);
    let mut base = event_row(plan, key, net_lots, spec);
    base.reason = Some(format!(
        "planned={};not_closed_by_fills;valued_at_worst",
        sod_text(plan.square_off_sod)
    ));
    let qty = base.qty;
    Some(Box::new(PaperExecution {
        base,
        next_seq: 1,
        security_id: key.0,
        segment: key.1,
        side: if net_lots > 0 { Side::Sell } else { Side::Buy },
        qty,
        lot_size: spec.lot_size.max(1),
        limit_price: price,
        filled_qty: qty,
        avg_price: price,
        avg_price_paise: Some(paise),
        exit: true,
    }))
}

#[cfg(test)]
#[path = "order_runtime_square_off_tests.rs"]
mod tests;
