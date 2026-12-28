//! Cold-path OMS request validation helpers extracted from `engine.rs` to keep
//! `engine.rs` beneath the source-size ratchet ceiling.

use metrics::counter;
use tracing::{error, warn};

use tickvault_common::error_code::ErrorCode;
use tickvault_common::order_types::OrderStatus;

use crate::oms::exit_rules;
use crate::oms::order_readiness::ReadinessRefusal;
use crate::oms::reconciliation::ReconciliationUpdate;
use crate::oms::state_machine::is_valid_transition;
use crate::oms::types::OmsError;

/// Zero-alloc static-literal counter emission for `tv_oms_halt_engaged_total`.
pub(super) fn record_halt_engaged_metric(cause: &'static str) {
    match cause {
        "DH-901" => counter!("tv_oms_halt_engaged_total", "cause" => "dh901").increment(1),
        "DH-902" => counter!("tv_oms_halt_engaged_total", "cause" => "dh902").increment(1),
        "DH-903" => counter!("tv_oms_halt_engaged_total", "cause" => "dh903").increment(1),
        "DATA-810" => counter!("tv_oms_halt_engaged_total", "cause" => "data810").increment(1),
        _ => counter!("tv_oms_halt_engaged_total", "cause" => "other").increment(1),
    }
}

/// Zero-alloc static-literal counter emission for `tv_order_readiness_refusals_total`.
pub(super) fn record_readiness_refusal_metric(refusal: &ReadinessRefusal) {
    match refusal {
        ReadinessRefusal::NeverProbed => {
            counter!("tv_order_readiness_refusals_total", "reason" => "no_probe").increment(1);
        }
        ReadinessRefusal::Stale { .. } => {
            counter!("tv_order_readiness_refusals_total", "reason" => "stale").increment(1);
        }
        ReadinessRefusal::ProfileInvalid => {
            counter!("tv_order_readiness_refusals_total", "reason" => "profile_invalid")
                .increment(1);
        }
        ReadinessRefusal::TokenHeadroomLow { .. } => {
            counter!("tv_order_readiness_refusals_total", "reason" => "token_headroom")
                .increment(1);
        }
    }
}

/// Zero-alloc static-literal counter emission for `tv_exit_verify_probes_total`.
pub(super) fn record_verify_probe_metric(label: &'static str) {
    match label {
        "filled" => counter!("tv_exit_verify_probes_total", "outcome" => "filled").increment(1),
        "partially_filled" => {
            counter!("tv_exit_verify_probes_total", "outcome" => "partially_filled").increment(1);
        }
        "pending" => counter!("tv_exit_verify_probes_total", "outcome" => "pending").increment(1),
        "pending_at_limit" => {
            counter!("tv_exit_verify_probes_total", "outcome" => "pending_at_limit").increment(1);
        }
        "terminal" => counter!("tv_exit_verify_probes_total", "outcome" => "terminal").increment(1),
        "simulated_filled" => {
            counter!("tv_exit_verify_probes_total", "outcome" => "simulated_filled").increment(1);
        }
        _ => counter!("tv_exit_verify_probes_total", "outcome" => "unknown").increment(1),
    }
}

const fn is_terminal_status(status: OrderStatus) -> bool {
    matches!(
        status,
        OrderStatus::Traded
            | OrderStatus::Cancelled
            | OrderStatus::Rejected
            | OrderStatus::Expired
            | OrderStatus::Closed
    )
}

/// Returns `true` when `price` is finite, strictly positive, and at or below
/// [`crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`] — matching
/// `RiskEngine::record_fill_in_segment`, `RiskEngine::restore_safety_state`,
/// and `safety_state::validate_state_semantics`.
pub(super) fn is_plausible_fill_price(price: f64) -> bool {
    price.is_finite()
        && price > 0.0
        && price <= crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
}

/// Returns `true` when an upward `traded_qty` update failed fill extraction
/// because either `wire_avg_price` or the computed incremental `delta_price`
/// was invalid (`NaN`, `<= 0.0`, or `> RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`).
pub(super) fn fill_delta_rejected_for_price(
    order: &super::ManagedOrder,
    new_traded_qty: i64,
    wire_avg_price: f64,
    emitted_fill_is_none: bool,
) -> bool {
    if new_traded_qty <= order.traded_qty || !emitted_fill_is_none {
        return false;
    }
    if !is_plausible_fill_price(wire_avg_price) {
        return true;
    }
    let lot_i64 = i64::from(order.lot_size.max(1));
    (new_traded_qty / lot_i64) > (order.traded_qty.max(0) / lot_i64)
}

/// Compact WebSocket wrapper around [`fill_delta_rejected_for_price`].
pub(super) fn ws_fill_delta_rejected_for_price(
    order: &super::ManagedOrder,
    update: &tickvault_common::order_types::OrderUpdate,
    emitted_fill_is_none: bool,
) -> bool {
    fill_delta_rejected_for_price(
        order,
        update.traded_qty,
        update.avg_traded_price,
        emitted_fill_is_none,
    )
}

/// Returns `true` when `qty` is positive and carries an unbooked sub-lot
/// remainder against `lot_i64` (`lot_i64 >= 1`). Note `qty > 0` and `qty >= 0`
/// are equivalent when `qty % lot_i64 != 0` because `0 % lot_i64 == 0`.
#[inline]
fn has_sublot_remainder(qty: i64, lot_i64: i64) -> bool {
    qty > 0 && qty % lot_i64 != 0
}

/// Flags `order.needs_reconciliation` and emits a coded `OMS-GAP-01` error
/// when a WebSocket update seals a terminal order with an unbooked sub-lot
/// `traded_qty` remainder, matching the REST reconcile and verify-probe paths.
pub(super) fn flag_ws_terminal_sublot_remainder(order: &mut super::order_book::OrderMut<'_, '_>) {
    let lot_i64 = i64::from(order.lot_size.max(1));
    if order.is_terminal() && has_sublot_remainder(order.traded_qty, lot_i64) {
        order.needs_reconciliation = true;
        error!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            order_id = %order.order_id,
            status = %order.status.as_str(),
            traded_qty = order.traded_qty,
            lot_size = lot_i64,
            unbooked_remainder = order.traded_qty % lot_i64,
            "OMS-GAP-01: WS sealed terminal order with unbooked sub-lot remainder — \
             flagging needs_reconciliation=true"
        );
    }
}

/// Applies one REST reconciliation update to `order`, validating
/// `avg_traded_price` BEFORE mutating `order.status` or `order.traded_qty` so
/// an invalid broker fill price never swallows fills, latches terminal state
/// prematurely, or poisons subsequent VWAP delta math.
///
/// `prior_invalid_broker_status` is `true` when another row for this same
/// canonical order in the current `GET /v2/orders` snapshot carried an
/// unparsable or invalidly-regressed broker status, keeping
/// `order.needs_reconciliation` sticky `true`.
///
/// Returns `true` when a status correction was suppressed because the local
/// order was already terminal (caller counts & logs the coalesced warning).
pub(super) fn apply_reconcile_update(
    order: &mut super::order_book::OrderMut<'_, '_>,
    update: &ReconciliationUpdate,
    now_us: i64,
    prior_invalid_broker_status: bool,
    pending_fills: &mut Vec<super::FillEvent>,
) -> bool {
    let has_positive_fill_delta = update.traded_qty > order.traded_qty;
    let price_valid = is_plausible_fill_price(update.avg_traded_price)
        || (update.traded_qty == 0 && update.avg_traded_price == 0.0);

    let lot_i64 = i64::from(order.lot_size.max(1));

    if order.is_terminal() {
        let status_suppressed = order.status != update.status;
        let fill_rejected = if has_positive_fill_delta {
            if price_valid {
                let prev_booked = order.booked_baseline();
                let emitted = extract_verify_fill_event(
                    order,
                    prev_booked,
                    update.traded_qty,
                    update.avg_traded_price,
                );
                if fill_delta_rejected_for_price(
                    order,
                    update.traded_qty,
                    update.avg_traded_price,
                    emitted.is_none(),
                ) {
                    warn!(
                        code = ErrorCode::OmsGapReconciliation.code_str(),
                        order_id = %update.order_id,
                        broker_qty = update.traded_qty,
                        broker_avg_price = update.avg_traded_price,
                        local_avg_price = order.avg_traded_price,
                        "OMS-GAP-02: broker reconcile computed delta fill price exceeded \
                         MAX_PLAUSIBLE_MARK_PRICE on terminal order — refusing traded_qty \
                         advance and keeping needs_reconciliation=true"
                    );
                    true
                } else {
                    let prev_qty = order.traded_qty;
                    order.traded_qty = update.traded_qty;
                    order.avg_traded_price = update.avg_traded_price;
                    order.record_booked_baseline(emitted.as_ref(), prev_booked);
                    let emitted_lots = emitted.as_ref().map_or(0, |f| f.fill_lots);
                    if let Some(fill) = emitted {
                        pending_fills.push(fill);
                    }
                    warn!(
                        code = ErrorCode::OmsGapReconciliation.code_str(),
                        order_id = %update.order_id,
                        local_qty = prev_qty,
                        broker_qty = update.traded_qty,
                        emitted_lots,
                        "OMS-GAP-02: reconcile corrected traded_qty UPWARD on terminal order — \
                         recovered missed fill delta into pending_fills"
                    );
                    if update.traded_qty % lot_i64 != 0 {
                        error!(
                            code = ErrorCode::OmsGapReconciliation.code_str(),
                            order_id = %update.order_id,
                            broker_qty = update.traded_qty,
                            lot_size = lot_i64,
                            unbooked_remainder = update.traded_qty % lot_i64,
                            "OMS-GAP-02: reconcile upward fill on terminal order left unbooked \
                             sub-lot remainder — keeping needs_reconciliation=true"
                        );
                        true
                    } else {
                        false
                    }
                }
            } else {
                warn!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    order_id = %update.order_id,
                    broker_qty = update.traded_qty,
                    broker_avg_price = update.avg_traded_price,
                    local_avg_price = order.avg_traded_price,
                    "OMS-GAP-02: broker reconcile snapshot reported invalid \
                     avg_traded_price for upward fill on terminal order — refusing \
                     traded_qty advance and keeping needs_reconciliation=true"
                );
                true
            }
        } else if update.traded_qty < order.traded_qty {
            // Stale downward qty on terminal order: never regress traded_qty.
            true
        } else if update.traded_qty == order.traded_qty
            && is_plausible_fill_price(update.avg_traded_price)
        {
            order.avg_traded_price = update.avg_traded_price;
            if update.traded_qty <= 0 || update.traded_qty % lot_i64 == 0 {
                order.clear_booked_baseline();
            }
            update.traded_qty > 0 && update.traded_qty % lot_i64 != 0
        } else {
            !price_valid
        };
        order.updated_at_us = now_us;
        if status_suppressed {
            counter!(
                "tv_oms_reconcile_corrections_skipped_total",
                "reason" => "local_terminal"
            )
            .increment(1);
            order.needs_reconciliation = true;
            return true;
        }
        // Statuses agree: clear needs_reconciliation only when the fill
        // correction was fully consumed and no invalid broker status appeared
        // for this order in the same reconcile pass.
        order.needs_reconciliation = fill_rejected || prior_invalid_broker_status;
        return false;
    }

    // Downward-copy guard (2026-07-18 — direction (a) of the
    // order-runtime-dryrun.md §3 third landmine): a stale broker GET snapshot
    // reporting traded_qty BELOW the locally-recorded cumulative must NOT lower
    // the fill-delta baseline or mutate status / evict from `OrderBook::active`.
    if update.traded_qty < order.traded_qty {
        error!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_qty = order.traded_qty,
            broker_qty = update.traded_qty,
            local_status = ?order.status,
            broker_status = ?update.status,
            "OMS-GAP-02: stale broker snapshot reported traded_qty \
             below the locally-recorded cumulative — downward copy \
             refused on non-terminal order; status and fill-delta \
             baseline preserved (a lowered baseline would double-emit \
             a FillEvent on the next WS redelivery)"
        );
        order.needs_reconciliation = true;
        order.updated_at_us = now_us;
        return false;
    }

    // Validate `price_valid` BEFORE mutating `order.status` or `order.traded_qty`:
    // on an invalid price with a positive fill delta, refuse advancing
    // `traded_qty` AND refuse latching terminal status so the unpriced fill is
    // not swallowed and a later valid fill computes the true VWAP.
    if !price_valid {
        warn!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_qty = order.traded_qty,
            broker_qty = update.traded_qty,
            broker_avg_price = update.avg_traded_price,
            local_avg_price = order.avg_traded_price,
            broker_status = ?update.status,
            "OMS-GAP-02: broker reconcile snapshot reported invalid \
             avg_traded_price for filled order — refusing traded_qty \
             advance and terminal latch; preserving local avg_traded_price \
             and keeping needs_reconciliation=true"
        );
        let status_valid =
            order.status == update.status || is_valid_transition(order.status, update.status);
        if !has_positive_fill_delta && status_valid && !is_terminal_status(update.status) {
            order.status = update.status;
        }
        order.needs_reconciliation = true;
        order.updated_at_us = now_us;
        return false;
    }

    // Compute fill delta BEFORE mutating `order.status` so an implausible
    // computed incremental `delta_price > MAX_PLAUSIBLE_MARK_PRICE` also
    // refuses advancing `traded_qty` and latching terminal status.
    let prev_booked = order.booked_baseline();
    let emitted = if has_positive_fill_delta {
        extract_verify_fill_event(
            order,
            prev_booked,
            update.traded_qty,
            update.avg_traded_price,
        )
    } else {
        None
    };
    if fill_delta_rejected_for_price(
        order,
        update.traded_qty,
        update.avg_traded_price,
        emitted.is_none(),
    ) {
        warn!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_qty = order.traded_qty,
            broker_qty = update.traded_qty,
            broker_avg_price = update.avg_traded_price,
            local_avg_price = order.avg_traded_price,
            broker_status = ?update.status,
            "OMS-GAP-02: broker reconcile computed delta fill price exceeded \
             MAX_PLAUSIBLE_MARK_PRICE — refusing traded_qty advance and \
             terminal latch; keeping needs_reconciliation=true"
        );
        order.needs_reconciliation = true;
        order.updated_at_us = now_us;
        return false;
    }

    let status_valid =
        order.status == update.status || is_valid_transition(order.status, update.status);
    if status_valid {
        order.status = update.status;
    } else {
        warn!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_status = ?order.status,
            broker_status = ?update.status,
            "OMS-GAP-02: reconcile rejected invalid status regression \
             on non-terminal order — preserving local status and \
             keeping needs_reconciliation=true"
        );
    }
    let terminal_unbooked_remainder = if has_positive_fill_delta {
        let prev_qty = order.traded_qty;
        order.traded_qty = update.traded_qty;
        order.avg_traded_price = update.avg_traded_price;
        order.record_booked_baseline(emitted.as_ref(), prev_booked);
        let emitted_lots = emitted.as_ref().map_or(0, |f| f.fill_lots);
        if let Some(fill) = emitted {
            pending_fills.push(fill);
        }
        warn!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_qty = prev_qty,
            broker_qty = update.traded_qty,
            emitted_lots,
            "OMS-GAP-02: reconcile corrected traded_qty UPWARD — recovered \
             missed fill delta into pending_fills"
        );
        if order.is_terminal() && update.traded_qty % lot_i64 != 0 {
            error!(
                code = ErrorCode::OmsGapReconciliation.code_str(),
                order_id = %update.order_id,
                broker_qty = update.traded_qty,
                lot_size = lot_i64,
                unbooked_remainder = update.traded_qty % lot_i64,
                "OMS-GAP-02: reconcile sealed terminal order with unbooked \
                 sub-lot remainder — keeping needs_reconciliation=true"
            );
            true
        } else {
            false
        }
    } else {
        order.traded_qty = update.traded_qty;
        order.avg_traded_price = update.avg_traded_price;
        if update.traded_qty <= 0 || update.traded_qty % lot_i64 == 0 {
            order.clear_booked_baseline();
        }
        order.is_terminal() && update.traded_qty > 0 && update.traded_qty % lot_i64 != 0
    };
    order.needs_reconciliation =
        !status_valid || prior_invalid_broker_status || terminal_unbooked_remainder;
    order.updated_at_us = now_us;
    false
}

/// Identifies tracked orders that appeared in the raw broker snapshot with
/// an unparsable status, an invalid status regression relative to their
/// pre-reconcile local status, or contradictory duplicate terminal statuses
/// across rows for the same canonical order, so `needs_reconciliation` stays
/// sticky even when another duplicate row carried a valid status.
pub(super) fn collect_invalid_reconcile_status_ids(
    orders: &super::order_book::OrderBook,
    order_no_aliases: &std::collections::HashMap<String, String, ahash::RandomState>,
    dhan_orders: &[crate::oms::types::DhanOrderResponse],
) -> std::collections::HashSet<String> {
    let mut invalid = std::collections::HashSet::new();
    let mut seen_terminal: std::collections::HashMap<&str, OrderStatus> =
        std::collections::HashMap::new();
    for dhan in dhan_orders {
        let mut canonical = dhan.order_id.as_str();
        for _ in 0..4 {
            if orders.contains_key(canonical) {
                break;
            }
            match order_no_aliases.get(canonical) {
                Some(next) if next.as_str() != canonical => canonical = next.as_str(),
                _ => break,
            }
        }
        let Some(local) = orders.get(canonical) else {
            continue;
        };
        let status_invalid = match crate::oms::state_machine::parse_order_status(&dhan.order_status)
        {
            None => true,
            Some(broker_status) => {
                let contradicted_terminal = is_terminal_status(broker_status)
                    && *seen_terminal.entry(canonical).or_insert(broker_status) != broker_status;
                contradicted_terminal
                    || (local.status != broker_status
                        && !is_valid_transition(local.status, broker_status))
            }
        };
        if status_invalid {
            invalid.insert(canonical.to_owned());
        }
    }
    invalid
}

/// Reject URL-embedded order IDs outside `[A-Za-z0-9_-]{1,64}` before any
/// lookup or REST call (`PUT/DELETE /v2/orders/{id}`), preventing path
/// traversal such as `../positions`.
pub(super) fn validate_url_order_id(order_id: &str, action: &str) -> Result<(), OmsError> {
    if !exit_rules::is_valid_order_id(order_id) {
        return Err(OmsError::RiskRejected {
            reason: format!(
                "order {action} refused: malformed order id (charset [A-Za-z0-9_-]{{1,64}})"
            ),
        });
    }
    Ok(())
}

/// Ensure all planned slices fit within `max_tracked` so a multi-slice call
/// near the order-book ceiling cannot overshoot by up to `MAX_ORDER_SLICES - 1`.
pub(super) fn check_sliced_book_capacity(
    tracked: usize,
    slices: usize,
    max_tracked: usize,
) -> Result<(), OmsError> {
    if tracked.saturating_add(slices) > max_tracked {
        counter!("tv_oms_order_book_full_total").increment(1);
        error!(
            code = ErrorCode::OmsGapRateLimit.code_str(),
            tracked,
            slices,
            max = max_tracked,
            "OMS order book cannot fit all planned slices — refusing sliced placement"
        );
        return Err(OmsError::OrderBookFull {
            tracked,
            max: max_tracked,
        });
    }
    Ok(())
}

/// Fail closed on ALL order paths (dry-run AND live) when a corrupt on-disk
/// safety checkpoint OR a runtime safety-state write failure (ENOSPC/EIO)
/// halted the engine.
pub(super) fn refuse_corrupt_state_halt(cause: Option<&'static str>) -> Result<(), OmsError> {
    if let Some(c @ ("CORRUPT_STATE" | "SAFETY_STATE_WRITE_FAILED")) = cause {
        return Err(OmsError::OrderPathHalted { cause: c });
    }
    Ok(())
}

/// Validate server-returned `order_id` on live `place_order` responses before
/// tracking so a corrupt/traversal broker ID is never stored or interpolated.
pub(super) fn validate_live_response_order_id(order_id: &str) -> Result<(), OmsError> {
    if !exit_rules::is_valid_order_id(order_id) {
        error!(
            code = ErrorCode::OmsGapStateMachine.code_str(),
            id_len = order_id.len(),
            "live place_order response carried a malformed orderId — refusing to track"
        );
        return Err(OmsError::DhanApiError {
            status_code: 200,
            message: "live place_order response carried a malformed orderId".to_owned(),
        });
    }
    Ok(())
}

/// Returns `true` when verify-probe fill numbers are monotone, non-negative,
/// finite, and within [`crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`];
/// malformed broker values (including `0.0` avg price on a real fill or
/// `> MAX_PLAUSIBLE_MARK_PRICE`) trigger `needs_reconciliation` instead of
/// corrupting tracked state.
pub(super) fn verify_fill_is_sane(
    current_traded_qty: i64,
    new_traded_qty: i64,
    avg_price: Option<f64>,
) -> bool {
    new_traded_qty >= 0
        && new_traded_qty >= current_traded_qty
        && avg_price.is_none_or(|p| is_plausible_fill_price(p) || (new_traded_qty == 0 && p == 0.0))
}

/// Computes a conservative positive placeholder quantity (`>= 1`) for sliced
/// broker responses whose returned slice count diverges from our planned
/// slices so `SafetyStateWriter` checkpoints (`quantity > 0`) are never
/// poisoned while waiting for REST `reconcile()`.
pub(super) fn resolve_sliced_order_qty(
    request_qty: i64,
    lot_size: u32,
    slices: &[i64],
    idx: usize,
    counts_match: bool,
    single_object: bool,
    returned_count: usize,
) -> i64 {
    if counts_match {
        slices.get(idx).copied().unwrap_or(request_qty).max(1)
    } else if single_object {
        request_qty.max(1)
    } else {
        let count = i64::try_from(returned_count.max(1)).unwrap_or(i64::MAX);
        (request_qty / count)
            .max(i64::from(lot_size.max(1)).min(request_qty.max(1)))
            .max(1)
    }
}

/// Builds a [`super::FillEvent`] for an upward `traded_qty` transition observed
/// by REST `verify_order_execution` (`apply_verify_verdict`) so `RiskEngine`
/// never misses fills detected via REST verification.
pub(super) fn extract_verify_fill_event(
    order: &super::ManagedOrder,
    booked_baseline: (i64, f64),
    new_traded_qty: i64,
    wire_avg_price: f64,
) -> Option<super::FillEvent> {
    let old_qty = order.traded_qty.max(0);
    if new_traded_qty.saturating_sub(old_qty) <= 0 {
        return None;
    }
    let lot_size = order.lot_size.max(1);
    let lot_i64 = i64::from(lot_size);
    let old_booked_lots = old_qty / lot_i64;
    let new_booked_lots = new_traded_qty / lot_i64;
    let lots_abs = new_booked_lots.saturating_sub(old_booked_lots);
    if lots_abs <= 0 {
        return None;
    }
    let (old_booked_qty, old_booked_avg) = booked_baseline;
    let booked_qty_delta = new_traded_qty.saturating_sub(old_booked_qty);
    let (delta_price, _) = resolve_fill_delta_price(
        old_booked_qty,
        old_booked_avg,
        new_traded_qty,
        wire_avg_price,
        booked_qty_delta,
    )?;
    let lots = i32::try_from(lots_abs).unwrap_or(i32::MAX);
    let fill_lots = match order.transaction_type {
        tickvault_common::order_types::TransactionType::Buy => lots,
        tickvault_common::order_types::TransactionType::Sell => lots.saturating_neg(),
    };
    Some(super::FillEvent {
        security_id: order.security_id,
        segment_code: order.exchange_segment.binary_code(),
        fill_lots,
        avg_price: delta_price,
        lot_size,
        order_id: order.order_id.clone(),
        opens_order: old_booked_lots == 0,
    })
}

/// Applies a verify-probe fill update to `order`, pushing any newly observed
/// [`super::FillEvent`] to `pending_fills` BEFORE advancing `order.traded_qty`
/// or sealing a terminal verdict so `RiskEngine` never misses partial fills on
/// `Filled`, `PartiallyFilled`, or `Terminal` (`Cancelled` / `Expired` /
/// `Closed`) probes, and probes without a valid `probe_avg_price` never poison
/// subsequent VWAP delta math.
///
/// Returns `(mutated, flagged_reconcile)` where `mutated` is `true` if
/// `order.traded_qty` or `order.avg_traded_price` changed, and
/// `flagged_reconcile` is `true` if this call rejected the fill and flagged
/// `order.needs_reconciliation` (caller MUST refuse latching terminal status).
pub(super) fn apply_verify_fill_mutation(
    order: &mut super::order_book::OrderMut<'_, '_>,
    verdict: &super::ExecutionVerdict,
    probe_traded_qty: Option<i64>,
    probe_avg_price: Option<f64>,
    pending_fills: &mut Vec<super::FillEvent>,
) -> (bool, bool) {
    match verdict {
        super::ExecutionVerdict::Filled {
            traded_qty,
            avg_price,
        } => {
            if *traded_qty <= 0 && order.traded_qty == 0 {
                order.needs_reconciliation = true;
                return (false, true);
            }
            if !verify_fill_is_sane(order.traded_qty, *traded_qty, Some(*avg_price)) {
                order.needs_reconciliation = true;
                return (false, true);
            }
            let lot_i64 = i64::from(order.lot_size.max(1));
            let mutated = if *traded_qty > order.traded_qty {
                let prev_booked = order.booked_baseline();
                let Some(fill) =
                    extract_verify_fill_event(order, prev_booked, *traded_qty, *avg_price)
                else {
                    error!(
                        code = ErrorCode::OmsGapReconciliation.code_str(),
                        order_id = %order.order_id,
                        traded_qty,
                        avg_price,
                        "OMS-GAP-02: verify probe Filled could not derive FillEvent — leaving baseline for reconcile"
                    );
                    order.needs_reconciliation = true;
                    return (false, true);
                };
                order.traded_qty = *traded_qty;
                order.avg_traded_price = *avg_price;
                order.record_booked_baseline(Some(&fill), prev_booked);
                pending_fills.push(fill);
                true
            } else if is_plausible_fill_price(*avg_price)
                && !crate::oms::reconciliation::prices_equal_within_paise(
                    order.avg_traded_price,
                    *avg_price,
                )
            {
                order.avg_traded_price = *avg_price;
                if order.traded_qty <= 0 || order.traded_qty % lot_i64 == 0 {
                    order.clear_booked_baseline();
                }
                true
            } else {
                false
            };
            if has_sublot_remainder(order.traded_qty, lot_i64) {
                error!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    order_id = %order.order_id,
                    traded_qty = order.traded_qty,
                    lot_size = lot_i64,
                    unbooked_remainder = order.traded_qty % lot_i64,
                    "OMS-GAP-02: verify probe Filled carries unbooked sub-lot remainder — \
                     refusing terminal latch and flagging reconciliation"
                );
                order.needs_reconciliation = true;
                return (mutated, true);
            }
            (mutated, false)
        }
        super::ExecutionVerdict::PartiallyFilled { traded_qty, .. } => {
            if *traded_qty > order.traded_qty {
                let prev_booked = order.booked_baseline();
                let valid_price = probe_avg_price.filter(|p| is_plausible_fill_price(*p));
                if let Some(p) = valid_price
                    && verify_fill_is_sane(order.traded_qty, *traded_qty, Some(p))
                    && let Some(fill) =
                        extract_verify_fill_event(order, prev_booked, *traded_qty, p)
                {
                    order.traded_qty = *traded_qty;
                    order.avg_traded_price = p;
                    order.record_booked_baseline(Some(&fill), prev_booked);
                    pending_fills.push(fill);
                    return (true, false);
                }
                // Missing or invalid avg price on a partial probe: keep
                // `order.traded_qty` untouched so a later WS fill computes the
                // true VWAP instead of a 2x-corrupted delta, and flag reconcile.
                order.needs_reconciliation = true;
                (false, true)
            } else if !verify_fill_is_sane(order.traded_qty, *traded_qty, None) {
                order.needs_reconciliation = true;
                (false, true)
            } else {
                (false, false)
            }
        }
        super::ExecutionVerdict::Terminal { status } => {
            let lot_i64 = i64::from(order.lot_size.max(1));
            let Some(new_qty) = probe_traded_qty else {
                if has_sublot_remainder(order.traded_qty, lot_i64) {
                    error!(
                        code = ErrorCode::OmsGapReconciliation.code_str(),
                        order_id = %order.order_id,
                        local_qty = order.traded_qty,
                        lot_size = lot_i64,
                        unbooked_remainder = order.traded_qty % lot_i64,
                        terminal_status = ?status,
                        "OMS-GAP-02: verify probe Terminal sealed order with carried \
                         unbooked sub-lot remainder — flagging reconciliation"
                    );
                    order.needs_reconciliation = true;
                }
                return (false, false);
            };
            if new_qty < 0 {
                order.needs_reconciliation = true;
                return (false, true);
            }
            if new_qty < order.traded_qty {
                // Super-order top-level CLOSED payloads can omit `filledQty`
                // after the entry already sealed terminal; do not false-flag.
                if *status == OrderStatus::Closed && order.is_terminal() {
                    return (false, false);
                }
                order.needs_reconciliation = true;
                return (false, true);
            }
            if new_qty > order.traded_qty {
                let prev_booked = order.booked_baseline();
                let valid_price = probe_avg_price.filter(|p| is_plausible_fill_price(*p));
                if let Some(p) = valid_price
                    && verify_fill_is_sane(order.traded_qty, new_qty, Some(p))
                    && let Some(fill) = extract_verify_fill_event(order, prev_booked, new_qty, p)
                {
                    order.traded_qty = new_qty;
                    order.avg_traded_price = p;
                    order.record_booked_baseline(Some(&fill), prev_booked);
                    pending_fills.push(fill);
                    if new_qty % lot_i64 != 0 {
                        error!(
                            code = ErrorCode::OmsGapReconciliation.code_str(),
                            order_id = %order.order_id,
                            probe_traded_qty = new_qty,
                            lot_size = lot_i64,
                            unbooked_remainder = new_qty % lot_i64,
                            terminal_status = ?status,
                            "OMS-GAP-02: verify probe Terminal booked whole-lot fill \
                             but left unbooked sub-lot remainder — flagging reconciliation"
                        );
                        order.needs_reconciliation = true;
                    }
                    return (true, false);
                }
                error!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    order_id = %order.order_id,
                    local_qty = order.traded_qty,
                    probe_traded_qty = new_qty,
                    probe_avg_price = ?probe_avg_price,
                    terminal_status = ?status,
                    "OMS-GAP-02: verify probe Terminal carried unbooked fill delta \
                     with missing/invalid price or sub-lot remainder — refusing \
                     terminal latch and flagging reconciliation"
                );
                order.needs_reconciliation = true;
                return (false, true);
            }
            if has_sublot_remainder(new_qty, lot_i64) {
                error!(
                    code = ErrorCode::OmsGapReconciliation.code_str(),
                    order_id = %order.order_id,
                    local_qty = order.traded_qty,
                    probe_traded_qty = new_qty,
                    lot_size = lot_i64,
                    unbooked_remainder = new_qty % lot_i64,
                    terminal_status = ?status,
                    "OMS-GAP-02: verify probe Terminal sealed order with carried \
                     unbooked sub-lot remainder — flagging reconciliation"
                );
                order.needs_reconciliation = true;
            }
            (false, false)
        }
        _ => (false, false),
    }
}

/// Keeps the OMS snapshot mirror `booked_baselines` aligned with `OrderBook`'s
/// sparse booked-fill baseline. Zero heap allocations on lot-aligned fills.
pub(super) fn sync_booked_baseline(
    mirror: &mut std::collections::HashMap<String, (i64, f64), ahash::RandomState>,
    order: &super::order_book::OrderMut<'_, '_>,
) {
    let lot_i64 = i64::from(order.lot_size.max(1));
    if order.is_terminal() || order.traded_qty <= 0 || order.traded_qty % lot_i64 == 0 {
        mirror.remove(order.order_id.as_str());
    } else {
        let baseline = order.booked_baseline();
        if let Some(entry) = mirror.get_mut(order.order_id.as_str()) {
            *entry = baseline;
        } else {
            mirror.insert(order.order_id.clone(), baseline);
        }
    }
}

/// Computes the incremental slice fill price from cumulative broker VWAPs.
///
/// Rejects non-finite, non-positive, or implausibly high
/// (`> RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`) `wire_avg_price` outright (`None`).
/// Short-circuits first fills (`old_qty <= 0`) directly to `wire_avg_price`.
/// When prior fills exist (`old_qty > 0`) but `old_avg` is missing, `<= 0.0`,
/// non-finite, or `> RiskEngine::MAX_PLAUSIBLE_MARK_PRICE` (e.g. after
/// safety-snapshot restore), falls back directly to `wire_avg_price`
/// (`used_fallback = true`) instead of substituting `0.0` (which would
/// fabricate an inflated `(new_qty / qty_delta)x` slice price).
/// When 2-decimal-place broker VWAP rounding makes
/// `(new_qty * wire_avg - old_qty * old_avg) <= 0.0` on a subsequent partial
/// slice despite a valid `wire_avg_price`, falls back to `wire_avg_price` so
/// valid partial fills are never silently dropped. When the computed
/// `delta_price` itself is non-finite or exceeds
/// `RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`, rejects outright (`None`).
pub(super) fn resolve_fill_delta_price(
    old_qty: i64,
    old_avg: f64,
    new_qty: i64,
    wire_avg_price: f64,
    qty_delta: i64,
) -> Option<(f64, bool)> {
    if !is_plausible_fill_price(wire_avg_price) || qty_delta <= 0 {
        return None;
    }
    if old_qty <= 0 {
        return Some((wire_avg_price, false));
    }
    if !is_plausible_fill_price(old_avg) {
        return Some((wire_avg_price, true));
    }
    let delta_value = (new_qty as f64) * wire_avg_price - (old_qty as f64) * old_avg;
    let delta_price = delta_value / (qty_delta as f64);
    if is_plausible_fill_price(delta_price) {
        Some((delta_price, false))
    } else if delta_price.is_finite() && delta_price <= 0.0 {
        Some((wire_avg_price, true))
    } else {
        None
    }
}

/// Resolves the effective average fill price from a Dhan REST order payload,
/// falling back to a plausible positive `traded_price` when
/// `average_traded_price` is non-finite, `<= 0.0`, or
/// `> RiskEngine::MAX_PLAUSIBLE_MARK_PRICE`.
pub(super) fn resolve_dhan_avg_price(average_traded_price: f64, traded_price: f64) -> f64 {
    if is_plausible_fill_price(average_traded_price) {
        average_traded_price
    } else if is_plausible_fill_price(traded_price) {
        traded_price
    } else {
        average_traded_price
    }
}

/// Rejects `lot_size == 0` (prevents SafetyStateWriter checkpoint poisoning),
/// non-multiple order quantities when `lot_size > 1`, and expired derivative
/// contracts against IST date.
pub(super) fn validate_place_lot_size_and_expiry(
    security_id: u64,
    quantity: i64,
    lot_size: u32,
    expiry_date: Option<chrono::NaiveDate>,
) -> Result<(), OmsError> {
    if lot_size == 0 {
        return Err(OmsError::RiskRejected {
            reason: "order lot_size must be positive, got 0".to_owned(),
        });
    }
    if quantity % i64::from(lot_size) != 0 {
        return Err(OmsError::RiskRejected {
            reason: format!(
                "order quantity ({quantity}) is not a multiple of lot size ({lot_size})"
            ),
        });
    }
    if let Some(expiry) = expiry_date {
        let ist_today = (chrono::Utc::now()
            + chrono::Duration::seconds(i64::from(
                tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
            )))
        .date_naive();
        if expiry < ist_today {
            return Err(OmsError::ExpiredContract {
                security_id,
                expiry_date: expiry.to_string(),
            });
        }
    }
    Ok(())
}

/// Validates modified total quantity against already-traded quantity and lot
/// size (even when lowering quantity).
pub(super) fn validate_modify_qty_against_order(
    quantity: i64,
    traded_qty: i64,
    lot_size: u32,
) -> Result<(), OmsError> {
    if quantity <= traded_qty {
        return Err(OmsError::RiskRejected {
            reason: format!(
                "modify order quantity ({quantity}) must exceed already-traded quantity ({traded_qty})"
            ),
        });
    }
    if lot_size > 1 && quantity % i64::from(lot_size) != 0 {
        return Err(OmsError::RiskRejected {
            reason: format!(
                "modify order quantity ({quantity}) is not a multiple of lot size ({lot_size})"
            ),
        });
    }
    Ok(())
}

/// Validates a super-order leg modify against the stored super-order and
/// tracked entry state: `quantity > traded_qty`, lot-size multiple, finite
/// prices/spans (rejecting `NaN`/`±Inf`/above `MAX_PLAUSIBLE_MARK_PRICE`),
/// `trailing_jump < trail_span`, and cross-leg target/SL price ordering vs
/// stored `entry_price` and sibling leg price.
// APPROVED: explicit scalar arguments avoid allocating a wrapper struct on validation path.
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_super_leg_modify_against_state(
    modify: &super::ModifySuperOrderLeg,
    transaction_type: tickvault_common::order_types::TransactionType,
    stored_entry_price: f64,
    stored_target_price: f64,
    stored_stop_loss_price: f64,
    stored_trailing_jump: f64,
    tracked_traded_qty: i64,
    tracked_lot_size: u32,
) -> Result<(), OmsError> {
    use tickvault_common::order_types::{OrderType, TransactionType};
    let require_positive_finite = |label: &str, v: f64| -> Result<(), OmsError> {
        if !is_plausible_fill_price(v) {
            return Err(OmsError::RiskRejected {
                reason: format!(
                    "super order {label} must be finite, positive, and <= MAX_PLAUSIBLE_MARK_PRICE, got {v}"
                ),
            });
        }
        Ok(())
    };
    let check_trail = |trailing_jump: f64, span: f64| -> Result<(), OmsError> {
        if !trailing_jump.is_finite()
            || trailing_jump.is_sign_negative()
            || trailing_jump > crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
            || !span.is_finite()
        {
            return Err(OmsError::RiskRejected {
                reason: format!(
                    "super order modify trailingJump ({trailing_jump}) and span ({span}) must be finite and plausible"
                ),
            });
        }
        if trailing_jump != 0.0 && trailing_jump >= span {
            return Err(OmsError::RiskRejected {
                reason: format!(
                    "super order modify trailingJump ({trailing_jump}) must be below span ({span})"
                ),
            });
        }
        Ok(())
    };
    if !stored_entry_price.is_finite() || stored_entry_price < 0.0 {
        return Err(OmsError::RiskRejected {
            reason: format!(
                "stored super order entry price must be finite and non-negative, got {stored_entry_price}"
            ),
        });
    }
    match modify {
        super::ModifySuperOrderLeg::Entry {
            order_type,
            quantity,
            price,
            target_price,
            stop_loss_price,
            trailing_jump,
        } => {
            if !price.is_finite()
                || price.is_sign_negative()
                || *price > crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
            {
                return Err(OmsError::RiskRejected {
                    reason: format!(
                        "super order entry price must be finite, non-negative, and <= MAX_PLAUSIBLE_MARK_PRICE, got {price}"
                    ),
                });
            }
            require_positive_finite("targetPrice", *target_price)?;
            require_positive_finite("stopLossPrice", *stop_loss_price)?;
            validate_modify_qty_against_order(*quantity, tracked_traded_qty, tracked_lot_size)?;
            match order_type {
                OrderType::Limit => {
                    super::validate_super_order_prices(
                        transaction_type.as_str(),
                        *price,
                        *target_price,
                        *stop_loss_price,
                    )?;
                }
                OrderType::Market => match transaction_type {
                    TransactionType::Buy if target_price <= stop_loss_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "BUY MARKET super order modify requires targetPrice ({target_price}) > stopLossPrice ({stop_loss_price})"
                            ),
                        });
                    }
                    TransactionType::Sell if target_price >= stop_loss_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "SELL MARKET super order modify requires targetPrice ({target_price}) < stopLossPrice ({stop_loss_price})"
                            ),
                        });
                    }
                    _ => {}
                },
                _ => {}
            }
            let trail_span = if *order_type == OrderType::Market {
                (*target_price - *stop_loss_price).abs()
            } else {
                (*price - *stop_loss_price).abs()
            };
            check_trail(*trailing_jump, trail_span)
        }
        super::ModifySuperOrderLeg::Target { target_price } => {
            require_positive_finite("targetPrice", *target_price)?;
            require_positive_finite("storedStopLossPrice", stored_stop_loss_price)?;
            if stored_entry_price > 0.0 {
                super::validate_super_order_prices(
                    transaction_type.as_str(),
                    stored_entry_price,
                    *target_price,
                    stored_stop_loss_price,
                )?;
            } else {
                match transaction_type {
                    TransactionType::Buy if *target_price <= stored_stop_loss_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "BUY super order target ({target_price}) must exceed stop loss ({stored_stop_loss_price})"
                            ),
                        });
                    }
                    TransactionType::Sell if *target_price >= stored_stop_loss_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "SELL super order target ({target_price}) must be below stop loss ({stored_stop_loss_price})"
                            ),
                        });
                    }
                    _ => {}
                }
                check_trail(
                    stored_trailing_jump,
                    (*target_price - stored_stop_loss_price).abs(),
                )?;
            }
            Ok(())
        }
        super::ModifySuperOrderLeg::StopLoss {
            stop_loss_price,
            trailing_jump,
        } => {
            require_positive_finite("stopLossPrice", *stop_loss_price)?;
            require_positive_finite("storedTargetPrice", stored_target_price)?;
            if stored_entry_price > 0.0 {
                super::validate_super_order_prices(
                    transaction_type.as_str(),
                    stored_entry_price,
                    stored_target_price,
                    *stop_loss_price,
                )?;
            } else {
                match transaction_type {
                    TransactionType::Buy if *stop_loss_price >= stored_target_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "BUY super order stop loss ({stop_loss_price}) must be below target ({stored_target_price})"
                            ),
                        });
                    }
                    TransactionType::Sell if *stop_loss_price <= stored_target_price => {
                        return Err(OmsError::RiskRejected {
                            reason: format!(
                                "SELL super order stop loss ({stop_loss_price}) must exceed target ({stored_target_price})"
                            ),
                        });
                    }
                    _ => {}
                }
            }
            let trail_span = if stored_entry_price > 0.0 {
                (stored_entry_price - *stop_loss_price).abs()
            } else {
                (stored_target_price - *stop_loss_price).abs()
            };
            check_trail(*trailing_jump, trail_span)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_sliced_book_capacity_allows_exact_ceiling_and_rejects_one_over() {
        assert!(check_sliced_book_capacity(95, 5, 100).is_ok());
        assert!(matches!(
            check_sliced_book_capacity(96, 5, 100),
            Err(OmsError::OrderBookFull {
                tracked: 96,
                max: 100
            })
        ));
        assert!(matches!(
            check_sliced_book_capacity(usize::MAX, 1, usize::MAX),
            Ok(())
        ));
    }

    #[test]
    fn validate_url_order_id_rejects_traversal_and_accepts_valid() {
        assert!(validate_url_order_id("ORD-123_abc", "cancel").is_ok());
        assert!(validate_url_order_id("../positions", "modify").is_err());
        assert!(validate_url_order_id("", "cancel").is_err());
    }

    #[test]
    fn refuse_corrupt_state_halt_blocks_only_corrupt_state() {
        assert!(refuse_corrupt_state_halt(None).is_ok());
        assert!(refuse_corrupt_state_halt(Some("DH-904")).is_ok());
        assert!(matches!(
            refuse_corrupt_state_halt(Some("CORRUPT_STATE")),
            Err(OmsError::OrderPathHalted {
                cause: "CORRUPT_STATE"
            })
        ));
        assert!(matches!(
            refuse_corrupt_state_halt(Some("SAFETY_STATE_WRITE_FAILED")),
            Err(OmsError::OrderPathHalted {
                cause: "SAFETY_STATE_WRITE_FAILED"
            })
        ));
    }

    #[test]
    fn resolve_sliced_order_qty_is_always_positive() {
        assert_eq!(
            resolve_sliced_order_qty(500, 25, &[250, 250], 1, true, false, 2),
            250
        );
        assert_eq!(
            resolve_sliced_order_qty(500, 25, &[250, 250], 0, false, true, 1),
            500
        );
        assert!(resolve_sliced_order_qty(500, 25, &[250, 250], 0, false, false, 5) >= 25);
        assert_eq!(resolve_sliced_order_qty(1, 0, &[], 0, false, false, 10), 1);
    }

    #[test]
    fn validate_live_response_order_id_and_verify_fill_sanity() {
        assert!(validate_live_response_order_id("11223344").is_ok());
        assert!(validate_live_response_order_id("../bad").is_err());
        assert!(verify_fill_is_sane(10, 20, Some(100.5)));
        assert!(!verify_fill_is_sane(20, 10, Some(100.5)));
        assert!(!verify_fill_is_sane(0, -1, Some(100.5)));
        assert!(!verify_fill_is_sane(0, 10, Some(f64::NAN)));
        assert!(!verify_fill_is_sane(0, 10, Some(-1.0)));
        assert!(!verify_fill_is_sane(0, 10, Some(0.0)));
        assert!(verify_fill_is_sane(0, 0, Some(0.0)));
    }

    #[test]
    fn resolve_fill_delta_price_handles_exact_and_2dp_rounding_fallback() {
        // Exact two-slice calculation: 25@100 + 25@110 => cum 50@105 => delta 110.
        let (p, used_fb) = resolve_fill_delta_price(25, 100.0, 50, 105.0, 25).unwrap();
        assert!((p - 110.0).abs() < 1e-9);
        assert!(!used_fb);

        // 2-dp broker VWAP rounding makes delta_value <= 0 on a large partial fill:
        // 100_000 @ 100.01 -> 100_001 @ 100.00 => delta_value = -900 <= 0.
        let (p_fb, used_fb2) =
            resolve_fill_delta_price(100_000, 100.01, 100_001, 100.00, 1).unwrap();
        assert!((p_fb - 100.00).abs() < 1e-9);
        assert!(used_fb2);

        // Non-finite / <= 0 wire avg price is still rejected outright.
        assert!(resolve_fill_delta_price(0, 0.0, 25, 0.0, 25).is_none());
        assert!(resolve_fill_delta_price(25, 100.0, 50, f64::NAN, 25).is_none());
        assert!(resolve_fill_delta_price(25, 100.0, 50, -10.0, 25).is_none());

        // Wave-33 regression: when old_qty > 0 and old_avg is missing (0.0),
        // negative, or non-finite (e.g. post-restore), must fall back directly
        // to wire_avg_price instead of substituting 0.0 and fabricating a 20x
        // delta price ((1000*100 - 950*0) / 50 = 2000.0).
        for bad_old_avg in [0.0, -1.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (p, used_fb) = resolve_fill_delta_price(950, bad_old_avg, 1000, 100.0, 50).unwrap();
            assert!(
                (p - 100.0).abs() < 1e-9,
                "bad old_avg={bad_old_avg} must fall back to wire_avg=100.0, got {p}"
            );
            assert!(used_fb);
            assert!(resolve_fill_delta_price(950, bad_old_avg, 1000, 0.0, 50).is_none());
            assert!(resolve_fill_delta_price(950, bad_old_avg, 1000, f64::NAN, 50).is_none());
        }
    }

    #[test]
    fn static_literal_metric_helpers_cover_all_arms() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct LabelCapture(Mutex<Vec<String>>);

        impl metrics::Recorder for LabelCapture {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let mut entry = key.name().to_owned();
                for label in key.labels() {
                    entry.push('|');
                    entry.push_str(label.key());
                    entry.push('=');
                    entry.push_str(label.value());
                }
                self.0.lock().unwrap_or_else(|p| p.into_inner()).push(entry);
                metrics::Counter::noop()
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let recorder = LabelCapture::default();
        metrics::with_local_recorder(&recorder, || {
            for cause in ["DH-901", "DH-902", "DH-903", "DATA-810", "CORRUPT_STATE"] {
                record_halt_engaged_metric(cause);
            }
            for refusal in [
                ReadinessRefusal::NeverProbed,
                ReadinessRefusal::Stale { age_secs: 99 },
                ReadinessRefusal::ProfileInvalid,
                ReadinessRefusal::TokenHeadroomLow { effective_secs: 10 },
            ] {
                record_readiness_refusal_metric(&refusal);
            }
            for label in [
                "filled",
                "partially_filled",
                "pending",
                "pending_at_limit",
                "terminal",
                "simulated_filled",
                "unknown",
            ] {
                record_verify_probe_metric(label);
            }
        });

        let captured = recorder.0.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(
            captured,
            vec![
                "tv_oms_halt_engaged_total|cause=dh901",
                "tv_oms_halt_engaged_total|cause=dh902",
                "tv_oms_halt_engaged_total|cause=dh903",
                "tv_oms_halt_engaged_total|cause=data810",
                "tv_oms_halt_engaged_total|cause=other",
                "tv_order_readiness_refusals_total|reason=no_probe",
                "tv_order_readiness_refusals_total|reason=stale",
                "tv_order_readiness_refusals_total|reason=profile_invalid",
                "tv_order_readiness_refusals_total|reason=token_headroom",
                "tv_exit_verify_probes_total|outcome=filled",
                "tv_exit_verify_probes_total|outcome=partially_filled",
                "tv_exit_verify_probes_total|outcome=pending",
                "tv_exit_verify_probes_total|outcome=pending_at_limit",
                "tv_exit_verify_probes_total|outcome=terminal",
                "tv_exit_verify_probes_total|outcome=simulated_filled",
                "tv_exit_verify_probes_total|outcome=unknown",
            ]
        );
    }

    #[test]
    fn validate_place_lot_size_and_expiry_rejects_zero_lot_size() {
        assert!(matches!(
            validate_place_lot_size_and_expiry(13, 25, 0, None),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            validate_place_lot_size_and_expiry(13, 30, 25, None),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(validate_place_lot_size_and_expiry(13, 50, 25, None).is_ok());
        assert!(validate_place_lot_size_and_expiry(13, 7, 1, None).is_ok());
    }

    fn make_test_order(
        order_id: &str,
        status: OrderStatus,
        lot_size: u32,
    ) -> crate::oms::types::ManagedOrder {
        crate::oms::types::ManagedOrder {
            order_id: order_id.to_owned(),
            correlation_id: format!("corr-{order_id}"),
            security_id: 49_081,
            exchange_segment: tickvault_common::types::ExchangeSegment::NseFno,
            transaction_type: tickvault_common::order_types::TransactionType::Buy,
            order_type: tickvault_common::order_types::OrderType::Limit,
            product_type: tickvault_common::order_types::ProductType::Intraday,
            validity: tickvault_common::order_types::OrderValidity::Day,
            quantity: 100,
            price: 100.0,
            trigger_price: 0.0,
            status,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size,
            created_at_us: 0,
            updated_at_us: 0,
            needs_reconciliation: false,
            modification_count: 0,
        }
    }

    fn make_dhan_row(
        order_id: &str,
        status: &str,
        filled_qty: i64,
        avg_price: f64,
    ) -> crate::oms::types::DhanOrderResponse {
        let mut row: crate::oms::types::DhanOrderResponse =
            serde_json::from_str("{}").expect("default DhanOrderResponse");
        row.order_id = order_id.to_owned();
        row.order_status = status.to_owned();
        row.filled_qty = filled_qty;
        row.traded_quantity = filled_qty;
        row.average_traded_price = avg_price;
        row.traded_price = avg_price;
        row
    }

    #[test]
    fn apply_reconcile_update_refuses_terminal_latch_on_invalid_price() {
        for terminal in [
            OrderStatus::Traded,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
            OrderStatus::Expired,
            OrderStatus::Closed,
        ] {
            assert!(is_terminal_status(terminal));
        }
        for active in [
            OrderStatus::Transit,
            OrderStatus::Pending,
            OrderStatus::Confirmed,
            OrderStatus::PartTraded,
            OrderStatus::Triggered,
        ] {
            assert!(!is_terminal_status(active));
        }

        let mut book = super::super::order_book::OrderBook::with_capacity(2);
        book.insert("ORD-1", make_test_order("ORD-1", OrderStatus::Pending, 25));

        let bad_terminal = ReconciliationUpdate {
            order_id: "ORD-1".to_owned(),
            status: OrderStatus::Cancelled,
            traded_qty: 0,
            avg_traded_price: -5.0,
        };
        {
            let mut guard = book.get_mut("ORD-1").expect("order tracked");
            let mut fills = Vec::new();
            let skipped = apply_reconcile_update(&mut guard, &bad_terminal, 100, false, &mut fills);
            assert!(!skipped);
            assert!(fills.is_empty());
            assert_eq!(
                guard.status,
                OrderStatus::Pending,
                "invalid avg_traded_price must refuse latching terminal status"
            );
            assert!(guard.needs_reconciliation);
        }

        let bad_non_terminal = ReconciliationUpdate {
            order_id: "ORD-1".to_owned(),
            status: OrderStatus::Confirmed,
            traded_qty: 0,
            avg_traded_price: f64::NAN,
        };
        {
            let mut guard = book.get_mut("ORD-1").expect("order tracked");
            let mut fills = Vec::new();
            let skipped =
                apply_reconcile_update(&mut guard, &bad_non_terminal, 200, false, &mut fills);
            assert!(!skipped);
            assert!(fills.is_empty());
            assert_eq!(guard.status, OrderStatus::Confirmed);
            assert!(guard.needs_reconciliation);
        }
    }

    #[test]
    fn contradictory_terminal_duplicates_keep_traded_and_flag_needs_reconciliation() {
        let cases = [
            vec![
                make_dhan_row("ORD-C", "TRADED", 50, 102.5),
                make_dhan_row("ALIAS-C", "CANCELLED", 50, 102.5),
            ],
            vec![
                make_dhan_row("ALIAS-C", "CANCELLED", 50, 102.5),
                make_dhan_row("ORD-C", "TRADED", 50, 102.5),
            ],
            vec![
                make_dhan_row("ORD-C", "TRADED", 0, 0.0),
                make_dhan_row("ALIAS-C", "CANCELLED", 0, 0.0),
            ],
            vec![
                make_dhan_row("ALIAS-C", "CANCELLED", 0, 0.0),
                make_dhan_row("ORD-C", "TRADED", 0, 0.0),
            ],
        ];

        for rows in cases {
            let mut book = super::super::order_book::OrderBook::with_capacity(2);
            book.insert("ORD-C", make_test_order("ORD-C", OrderStatus::Pending, 25));
            let mut aliases: std::collections::HashMap<String, String, ahash::RandomState> =
                std::collections::HashMap::with_hasher(ahash::RandomState::new());
            aliases.insert("ALIAS-C".to_owned(), "ORD-C".to_owned());

            let (report, updates) = crate::oms::reconciliation::reconcile_orders_with_aliases(
                book.map(),
                &aliases,
                &rows,
            );
            assert_eq!(report.total_checked, 1);
            assert_eq!(updates.len(), 1);
            assert_eq!(
                updates[0].status,
                OrderStatus::Traded,
                "Traded must outrank Cancelled regardless of duplicate row order"
            );

            let invalid = collect_invalid_reconcile_status_ids(&book, &aliases, &rows);
            assert!(
                invalid.contains("ORD-C"),
                "contradictory duplicate terminal rows must flag canonical ID for reconciliation"
            );

            let mut guard = book.get_mut("ORD-C").expect("order tracked");
            let mut fills = Vec::new();
            let skipped = apply_reconcile_update(
                &mut guard,
                &updates[0],
                1_000,
                invalid.contains("ORD-C"),
                &mut fills,
            );
            assert!(!skipped);
            assert_eq!(guard.status, OrderStatus::Traded);
            assert!(
                guard.needs_reconciliation,
                "needs_reconciliation must stay sticky true on contradictory terminal duplicates"
            );
        }

        // Agreeing duplicate terminal rows must NOT falsely flag needs_reconciliation.
        let agreeing = vec![
            make_dhan_row("ORD-OK", "TRADED", 50, 102.5),
            make_dhan_row("ALIAS-OK", "TRADED", 50, 102.5),
        ];
        let mut book = super::super::order_book::OrderBook::with_capacity(2);
        book.insert(
            "ORD-OK",
            make_test_order("ORD-OK", OrderStatus::Pending, 25),
        );
        let mut aliases: std::collections::HashMap<String, String, ahash::RandomState> =
            std::collections::HashMap::with_hasher(ahash::RandomState::new());
        aliases.insert("ALIAS-OK".to_owned(), "ORD-OK".to_owned());
        let invalid = collect_invalid_reconcile_status_ids(&book, &aliases, &agreeing);
        assert!(!invalid.contains("ORD-OK"));
    }

    #[test]
    fn apply_verify_fill_mutation_terminal_sub_lot_remainders_flag_reconciliation() {
        let verdict = crate::oms::types::ExecutionVerdict::Terminal {
            status: OrderStatus::Cancelled,
        };

        // Case 1: new_qty = 35 with lot_size = 25 books 1 whole lot AND flags needs_reconciliation.
        let mut book1 = super::super::order_book::OrderBook::with_capacity(2);
        book1.insert(
            "TERM-1",
            make_test_order("TERM-1", OrderStatus::Pending, 25),
        );
        let mut fills1 = Vec::new();
        {
            let mut guard = book1.get_mut("TERM-1").expect("order tracked");
            let (mutated, flagged_reconcile) = apply_verify_fill_mutation(
                &mut guard,
                &verdict,
                Some(35),
                Some(105.0),
                &mut fills1,
            );
            assert!(mutated);
            assert!(
                !flagged_reconcile,
                "caller must still latch terminal status while whole-lot fill is booked"
            );
            assert_eq!(fills1.len(), 1);
            assert_eq!(fills1[0].fill_lots, 1);
            assert!((fills1[0].avg_price - 105.0).abs() < 1e-9);
            assert_eq!(guard.traded_qty, 35);
            assert!(
                guard.needs_reconciliation,
                "unbooked 10-qty sub-lot remainder on Terminal must flag needs_reconciliation"
            );
        }

        // Case 2: pre-existing carried traded_qty = 10 on Terminal (same qty) flags reconciliation.
        let mut book2 = super::super::order_book::OrderBook::with_capacity(2);
        let mut carried = make_test_order("TERM-2", OrderStatus::PartTraded, 25);
        carried.traded_qty = 10;
        carried.avg_traded_price = 105.0;
        carried.needs_reconciliation = false;
        book2.insert("TERM-2", carried);
        let mut fills2 = Vec::new();
        {
            let mut guard = book2.get_mut("TERM-2").expect("order tracked");
            let (mutated, flagged_reconcile) = apply_verify_fill_mutation(
                &mut guard,
                &verdict,
                Some(10),
                Some(105.0),
                &mut fills2,
            );
            assert!(!mutated);
            assert!(!flagged_reconcile);
            assert!(fills2.is_empty());
            assert!(
                guard.needs_reconciliation,
                "pre-existing carried sub-lot remainder must flag needs_reconciliation when sealing terminal"
            );
        }

        // Case 3: pre-existing carried traded_qty = 10 with probe_traded_qty = None also flags.
        let mut book3 = super::super::order_book::OrderBook::with_capacity(2);
        let mut carried_none = make_test_order("TERM-3", OrderStatus::PartTraded, 25);
        carried_none.traded_qty = 10;
        carried_none.avg_traded_price = 105.0;
        carried_none.needs_reconciliation = false;
        book3.insert("TERM-3", carried_none);
        let mut fills3 = Vec::new();
        {
            let mut guard = book3.get_mut("TERM-3").expect("order tracked");
            let (mutated, flagged_reconcile) =
                apply_verify_fill_mutation(&mut guard, &verdict, None, None, &mut fills3);
            assert!(!mutated);
            assert!(!flagged_reconcile);
            assert!(fills3.is_empty());
            assert!(guard.needs_reconciliation);
        }

        // Negative control: exact whole-lot fill (25 with lot_size = 25) stays clean.
        let mut book4 = super::super::order_book::OrderBook::with_capacity(2);
        book4.insert(
            "TERM-4",
            make_test_order("TERM-4", OrderStatus::Pending, 25),
        );
        let mut fills4 = Vec::new();
        {
            let mut guard = book4.get_mut("TERM-4").expect("order tracked");
            let (mutated, flagged_reconcile) = apply_verify_fill_mutation(
                &mut guard,
                &verdict,
                Some(25),
                Some(105.0),
                &mut fills4,
            );
            assert!(mutated);
            assert!(!flagged_reconcile);
            assert_eq!(fills4.len(), 1);
            assert_eq!(fills4[0].fill_lots, 1);
            assert!(!guard.needs_reconciliation);
        }
    }

    struct Wave42TokenProvider;
    impl crate::oms::TokenProvider for Wave42TokenProvider {
        fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
            Ok(secrecy::SecretString::from("wave42-test-token".to_owned()))
        }
    }

    fn make_wave42_dry_oms(rate_per_sec: u32) -> crate::oms::OrderManagementSystem {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .expect("http client");
        let api_client = crate::oms::OrderApiClient::new(
            http,
            "http://127.0.0.1:9".to_owned(),
            "100".to_owned(),
        );
        let rate_limiter = crate::oms::OrderRateLimiter::new(rate_per_sec);
        crate::oms::OrderManagementSystem::new(
            api_client,
            rate_limiter,
            Box::new(Wave42TokenProvider),
            "100".to_owned(),
        )
    }

    fn make_wave42_broker_order(
        order_id: &str,
        status: &str,
        traded_qty: i64,
        avg_price: f64,
    ) -> crate::oms::types::DhanOrderResponse {
        crate::oms::types::DhanOrderResponse {
            order_id: order_id.to_owned(),
            order_status: status.to_owned(),
            correlation_id: String::new(),
            transaction_type: String::new(),
            exchange_segment: String::new(),
            product_type: String::new(),
            order_type: String::new(),
            validity: String::new(),
            security_id: String::new(),
            quantity: 0,
            price: 0.0,
            trigger_price: 0.0,
            traded_quantity: traded_qty,
            traded_price: avg_price,
            remaining_quantity: 0,
            filled_qty: traded_qty,
            average_traded_price: avg_price,
            exchange_order_id: String::new(),
            exchange_time: String::new(),
            create_time: String::new(),
            update_time: String::new(),
            rejection_reason: String::new(),
            tag: String::new(),
            oms_error_code: String::new(),
            oms_error_description: String::new(),
            trading_symbol: String::new(),
            drv_expiry_date: String::new(),
            drv_option_type: String::new(),
            drv_strike_price: 0.0,
        }
    }

    #[test]
    fn test_wave42_reconcile_emits_missed_fill_and_reports_fill_mismatch() {
        use crate::oms::reconciliation::{
            ReconciliationUpdate, reconcile_orders_with_active_aliases,
        };
        use std::collections::HashMap;

        // Part A: reconcile_orders_with_active_aliases reports fill-only mismatch (qty or half-paise price).
        let mut local = HashMap::new();
        let mut o1 = make_test_order("1", OrderStatus::PartTraded, 25);
        o1.traded_qty = 25;
        o1.avg_traded_price = 100.0;
        local.insert("1".to_owned(), o1);
        let aliases: HashMap<String, String> = HashMap::new();

        let broker_qty_drift = vec![make_wave42_broker_order("1", "PART_TRADED", 50, 100.0)];
        let (rep_qty, upd_qty) = reconcile_orders_with_active_aliases(
            &local,
            local.iter().map(|(k, v)| (k.as_str(), v)),
            &aliases,
            &broker_qty_drift,
        );
        assert_eq!(rep_qty.mismatches_found, 1);
        assert_eq!(rep_qty.mismatched_order_ids, vec!["1"]);
        assert_eq!(upd_qty.len(), 1);

        // Price-only divergence (>= 0.005 rupee = half paise) also counts as a mismatch.
        let broker_price_drift = vec![make_wave42_broker_order("1", "PART_TRADED", 25, 100.02)];
        let (rep_px, upd_px) = reconcile_orders_with_active_aliases(
            &local,
            local.iter().map(|(k, v)| (k.as_str(), v)),
            &aliases,
            &broker_price_drift,
        );
        assert_eq!(rep_px.mismatches_found, 1);
        assert_eq!(rep_px.mismatched_order_ids, vec!["1"]);
        assert_eq!(upd_px.len(), 1);

        // Sub-half-paise float jitter (< 0.005 rupee) does NOT false-alarm.
        let broker_jitter = vec![make_wave42_broker_order("1", "PART_TRADED", 25, 100.001)];
        let (rep_jit, upd_jit) = reconcile_orders_with_active_aliases(
            &local,
            local.iter().map(|(k, v)| (k.as_str(), v)),
            &aliases,
            &broker_jitter,
        );
        assert_eq!(rep_jit.mismatches_found, 0);
        assert!(upd_jit.is_empty());

        // Part B: apply_reconcile_update emits missed FillEvent for BOTH non-terminal and terminal orders,
        // updates booked_baseline across sub-lot carry, and never double-emits on repeat reconcile.
        let mut book = super::super::order_book::OrderBook::with_capacity(4);
        let mut non_term = make_test_order("NT-1", OrderStatus::Pending, 25);
        non_term.quantity = 100;
        book.insert("NT-1", non_term);

        let mut pending = Vec::new();
        {
            let mut guard = book.get_mut("NT-1").expect("tracked");
            let u1 = ReconciliationUpdate {
                order_id: "NT-1".to_owned(),
                status: OrderStatus::PartTraded,
                traded_qty: 35, // 1 full lot (25) + 10 sub-lot carry
                avg_traded_price: 120.0,
            };
            assert!(!apply_reconcile_update(
                &mut guard,
                &u1,
                100,
                false,
                &mut pending
            ));
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].fill_lots, 1);
            assert!((pending[0].avg_price - 120.0).abs() < 1e-9);
            assert_eq!(guard.booked_baseline(), (25, 120.0));

            // Subsequent reconcile completes to 50 @ 130.0 -> incremental lot at 140.0!
            let u2 = ReconciliationUpdate {
                order_id: "NT-1".to_owned(),
                status: OrderStatus::Traded,
                traded_qty: 50,
                avg_traded_price: 130.0,
            };
            assert!(!apply_reconcile_update(
                &mut guard,
                &u2,
                200,
                false,
                &mut pending
            ));
            assert_eq!(pending.len(), 2);
            assert_eq!(pending[1].fill_lots, 1);
            assert!(
                (pending[1].avg_price - 140.0).abs() < 1e-6,
                "incremental VWAP from carried baseline must be 140.0, got {}",
                pending[1].avg_price
            );
            // Repeat identical reconcile emits zero duplicate fills.
            let _ = apply_reconcile_update(&mut guard, &u2, 300, false, &mut pending);
            assert_eq!(pending.len(), 2);
        }

        // Terminal order (Cancelled locally with 0 qty) recovering missed broker fill of 25 @ 210.5.
        let mut term = make_test_order("TERM-REC-1", OrderStatus::Cancelled, 25);
        term.quantity = 50;
        book.insert("TERM-REC-1", term);
        {
            let mut guard = book.get_mut("TERM-REC-1").expect("tracked");
            let u_term = ReconciliationUpdate {
                order_id: "TERM-REC-1".to_owned(),
                status: OrderStatus::Cancelled,
                traded_qty: 25,
                avg_traded_price: 210.5,
            };
            assert!(!apply_reconcile_update(
                &mut guard,
                &u_term,
                400,
                false,
                &mut pending
            ));
            assert_eq!(pending.len(), 3);
            assert_eq!(pending[2].fill_lots, 1);
            assert!((pending[2].avg_price - 210.5).abs() < 1e-9);
            assert!(!guard.needs_reconciliation);
        }
    }

    #[test]
    fn test_wave42_verify_fill_mutation_half_paise_and_clears_baseline() {
        use crate::oms::ExecutionVerdict;

        let mut book = super::super::order_book::OrderBook::with_capacity(2);
        let mut o = make_test_order("VF-1", OrderStatus::PartTraded, 50);
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("VF-1", o);

        let mut fills = Vec::new();
        {
            let mut g = book.get_mut("VF-1").expect("tracked");
            let prev = g.booked_baseline();
            g.traded_qty = 80;
            g.avg_traded_price = 120.0;
            g.record_booked_baseline(None, prev);
            assert_eq!(g.booked_baseline(), (50, 100.0));

            // Sub-half-paise price drift (120.001 vs 120.0) on same qty must NOT mutate,
            // while carrying a sub-lot remainder (80 % 50 != 0) flags reconciliation so
            // the caller refuses latching terminal Traded and preserves booked_baseline.
            let verdict = ExecutionVerdict::Filled {
                traded_qty: 80,
                avg_price: 120.001,
            };
            let (mutated, flagged) =
                apply_verify_fill_mutation(&mut g, &verdict, Some(80), Some(120.001), &mut fills);
            assert!(!mutated);
            assert!(flagged);
            assert!(g.needs_reconciliation);
            assert_eq!(g.booked_baseline(), (50, 100.0));

            // Half-paise+ price revision (120.05) on a sub-lot remainder (80 % 50 != 0)
            // mutates avg_traded_price while PRESERVING booked_baseline (50, 100.0) and
            // flagging reconciliation so subsequent lot completion still prices the
            // carried 30-share sub-lot cleanly.
            g.needs_reconciliation = false;
            let verdict2 = ExecutionVerdict::Filled {
                traded_qty: 80,
                avg_price: 120.05,
            };
            let (mutated2, flagged2) =
                apply_verify_fill_mutation(&mut g, &verdict2, Some(80), Some(120.05), &mut fills);
            assert!(mutated2);
            assert!(flagged2);
            assert!(g.needs_reconciliation);
            assert!((g.avg_traded_price - 120.05).abs() < 1e-9);
            assert_eq!(g.booked_baseline(), (50, 100.0));

            // Once lot-aligned (100 % 50 == 0), a half-paise+ revision DOES clear booked_baseline
            // and does not flag reconciliation.
            g.needs_reconciliation = false;
            g.traded_qty = 100;
            g.avg_traded_price = 120.05;
            let verdict3 = ExecutionVerdict::Filled {
                traded_qty: 100,
                avg_price: 120.20,
            };
            let (mutated3, flagged3) =
                apply_verify_fill_mutation(&mut g, &verdict3, Some(100), Some(120.20), &mut fills);
            assert!(mutated3);
            assert!(!flagged3);
            assert!(!g.needs_reconciliation);
            assert!((g.avg_traded_price - 120.20).abs() < 1e-9);
            assert_eq!(g.booked_baseline(), (100, 120.20));
        }
    }

    #[test]
    fn test_wave42_redteam_equal_qty_reconcile_preserves_open_sublot_baseline() {
        use crate::oms::reconciliation::ReconciliationUpdate;

        // Order has lot_size=50, 1 full lot booked at 100.0, plus 30 carried sub-lot -> 80 @ 137.5.
        // Sparse booked_baseline MUST stay (50, 100.0).
        let mut book = super::super::order_book::OrderBook::with_capacity(2);
        let mut o = make_test_order("RT4-1", OrderStatus::PartTraded, 50);
        o.quantity = 100;
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("RT4-1", o);

        let mut pending = Vec::new();
        {
            let mut g = book.get_mut("RT4-1").expect("tracked");
            let prev = g.booked_baseline();
            g.traded_qty = 80;
            g.avg_traded_price = 137.5;
            g.record_booked_baseline(None, prev);
            assert_eq!(g.booked_baseline(), (50, 100.0));

            // Equal-qty REST reconcile on an OPEN sub-lot order (status stays PartTraded, qty=80)
            // must NOT wipe sparse booked_baselines!
            let eq_upd = ReconciliationUpdate {
                order_id: "RT4-1".to_owned(),
                status: OrderStatus::PartTraded,
                traded_qty: 80,
                avg_traded_price: 137.55,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &eq_upd,
                100,
                false,
                &mut pending
            ));
            assert!(pending.is_empty());
            assert_eq!(
                g.booked_baseline(),
                (50, 100.0),
                "equal-qty reconcile on open sub-lot fill must preserve sparse booked_baseline"
            );

            // When lot 2 completes to 100 @ 150.0, incremental lot 2 price must still be 200.0!
            let fin_upd = ReconciliationUpdate {
                order_id: "RT4-1".to_owned(),
                status: OrderStatus::Traded,
                traded_qty: 100,
                avg_traded_price: 150.0,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &fin_upd,
                200,
                false,
                &mut pending
            ));
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].fill_lots, 1);
            assert!(
                (pending[0].avg_price - 200.0).abs() < 1e-6,
                "preserved baseline (50, 100.0) must price lot 2 at 200.0, got {}",
                pending[0].avg_price
            );
        }
    }

    #[test]
    fn test_wave42_terminal_sublot_cancelled_retains_baseline_for_late_reconcile() {
        use crate::oms::reconciliation::ReconciliationUpdate;

        // 1st lot booked at 50 @ 100.0 (notional 5,000), then sub-lot carry to 80 @ 137.5
        // (30 shares @ 200.0 -> cumulative notional 11,000).
        let mut book = super::super::order_book::OrderBook::with_capacity(2);
        let mut o = make_test_order("TERM-SUB-1", OrderStatus::PartTraded, 50);
        o.quantity = 100;
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("TERM-SUB-1", o);

        let mut pending = Vec::new();
        {
            let mut g = book.get_mut("TERM-SUB-1").expect("tracked");
            let prev = g.booked_baseline();
            g.traded_qty = 80;
            g.avg_traded_price = 137.5;
            g.record_booked_baseline(None, prev);
            assert_eq!(g.booked_baseline(), (50, 100.0));

            // Equal-qty REST reconcile seals the order Cancelled while still carrying
            // the 30-share sub-lot remainder -> must NOT clear booked_baselines, and
            // OrderMut::drop at scope exit must ALSO retain it.
            let cancel_upd = ReconciliationUpdate {
                order_id: "TERM-SUB-1".to_owned(),
                status: OrderStatus::Cancelled,
                traded_qty: 80,
                avg_traded_price: 137.5,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &cancel_upd,
                100,
                false,
                &mut pending
            ));
            assert!(pending.is_empty());
            assert_eq!(g.status, OrderStatus::Cancelled);
            assert!(g.needs_reconciliation);
            assert_eq!(g.booked_baseline(), (50, 100.0));
        }
        assert!(
            book.has_booked_baseline("TERM-SUB-1"),
            "terminal Cancelled order with sub-lot remainder must retain booked_baselines after drop"
        );

        // An intermediate equal-qty poll on the already-terminal Cancelled order must
        // keep both booked_baselines and needs_reconciliation intact.
        {
            let mut g = book.get_mut("TERM-SUB-1").expect("tracked");
            let poll_upd = ReconciliationUpdate {
                order_id: "TERM-SUB-1".to_owned(),
                status: OrderStatus::Cancelled,
                traded_qty: 80,
                avg_traded_price: 137.55,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &poll_upd,
                150,
                false,
                &mut pending
            ));
            assert!(pending.is_empty());
            assert!(g.needs_reconciliation);
            assert_eq!(g.booked_baseline(), (50, 100.0));
        }
        assert!(book.has_booked_baseline("TERM-SUB-1"));

        // Late REST reconcile advances the terminal Cancelled order to 100 @ 150.0
        // (total notional 15,000 - booked 5,000 = 10,000 / 50 = ₹200.00, NOT ₹162.50).
        {
            let mut g = book.get_mut("TERM-SUB-1").expect("tracked");
            let late_upd = ReconciliationUpdate {
                order_id: "TERM-SUB-1".to_owned(),
                status: OrderStatus::Cancelled,
                traded_qty: 100,
                avg_traded_price: 150.0,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &late_upd,
                200,
                false,
                &mut pending
            ));
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].fill_lots, 1);
            assert!(
                (pending[0].avg_price - 200.0).abs() < 1e-6,
                "late reconcile on terminal sub-lot order must price lot 2 at 200.0 (not 162.5), got {}",
                pending[0].avg_price
            );
            assert!(!g.needs_reconciliation);
        }
        assert!(
            !book.has_booked_baseline("TERM-SUB-1"),
            "booked_baselines must be cleared once late reconcile lot-aligns the terminal order"
        );
    }

    #[test]
    fn test_wave42_redteam_ws_fill_keeps_authoritative_order_segment() {
        use tickvault_common::order_types::OrderUpdate;
        use tickvault_common::types::ExchangeSegment;

        let mut oms = make_wave42_dry_oms(50);
        let mut ord = make_test_order("RT3-SEG", OrderStatus::Pending, 75);
        ord.exchange_segment = ExchangeSegment::BseFno;
        ord.quantity = 75;
        oms.orders.insert("RT3-SEG", ord);

        // Adversarial WS frame carries conflicting NSE/D ("NSE_FNO") wire chars for a tracked BSE_FNO order!
        let ws = OrderUpdate {
            order_no: "RT3-SEG".to_owned(),
            status: "TRADED".to_owned(),
            correlation_id: String::new(),
            exchange: "NSE".to_owned(),
            segment: "D".to_owned(),
            security_id: "52432".to_owned(),
            client_id: "100".to_owned(),
            exch_order_no: String::new(),
            product: String::new(),
            txn_type: "B".to_owned(),
            order_type: "LMT".to_owned(),
            validity: "DAY".to_owned(),
            quantity: 75,
            traded_qty: 75,
            remaining_quantity: 0,
            price: 100.0,
            trigger_price: 0.0,
            traded_price: 100.0,
            avg_traded_price: 100.0,
            symbol: String::new(),
            display_name: String::new(),
            remarks: String::new(),
            reason_description: String::new(),
            order_date_time: String::new(),
            exch_order_time: String::new(),
            last_updated_time: String::new(),
            instrument: String::new(),
            lot_size: 75,
            strike_price: 0.0,
            expiry_date: String::new(),
            opt_type: String::new(),
            isin: String::new(),
            disc_quantity: 0,
            disc_qty_rem: 0,
            leg_no: 0,
            product_name: String::new(),
            ref_ltp: 0.0,
            tick_size: 0.0,
            source: String::new(),
            off_mkt_flag: String::new(),
            algo_ord_no: String::new(),
            mkt_type: String::new(),
            series: String::new(),
            good_till_days_date: String::new(),
            algo_id: String::new(),
            multiplier: 0,
        };
        let fill = oms
            .handle_order_update(&ws)
            .expect("ok")
            .expect("fill emitted");
        assert_eq!(
            fill.segment_code,
            ExchangeSegment::BseFno.binary_code(),
            "WS fill must keep authoritative tracked order.exchange_segment, never wire override"
        );
    }

    #[tokio::test]
    async fn test_wave42_super_order_and_modify_freeze_lot_and_traded_qty_guards() {
        use crate::oms::freeze::{ContractRef, FreezeBook, FreezeRow, FreezeTable};
        use crate::oms::types::{ModifyOrderRequest, ModifySuperOrderLeg, PlaceSuperOrderRequest};
        use chrono::NaiveDate;
        use std::sync::Arc;
        use tickvault_common::order_types::{
            OrderType, OrderValidity, ProductType, TransactionType,
        };
        use tickvault_common::types::ExchangeSegment;

        let mut oms = make_wave42_dry_oms(50);
        let day = NaiveDate::from_ymd_opt(2027, 4, 15).expect("date");
        let table = FreezeTable::from_rows([FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY".to_owned(),
            effective_from: NaiveDate::from_ymd_opt(2026, 4, 1).expect("date"),
            units: 900,
        }]);
        let (book, _report) = FreezeBook::build(
            &table,
            day,
            [ContractRef {
                security_id: 52432,
                segment: ExchangeSegment::NseFno,
                symbol: "NIFTY",
                lot_size: 75,
            }],
        );
        oms.set_freeze_book(Arc::new(book));

        // 1. place_super_order enforces installed FreezeBook (cap 900 tightens caller freeze_limit 1800).
        let oversize_super = PlaceSuperOrderRequest {
            security_id: 52432,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            quantity: 975, // > 900 book cap, even though caller passes 1800!
            price: 100.0,
            target_price: 130.0,
            stop_loss_price: 80.0,
            trailing_jump: 5.0,
            lot_size: 75,
            expiry_date: Some(day),
        };
        assert!(
            oms.place_super_order(oversize_super.clone(), 1_800)
                .await
                .is_err(),
            "place_super_order must enforce installed FreezeBook cap"
        );

        let mut ok_super = oversize_super;
        ok_super.quantity = 300;
        let placed = oms
            .place_super_order(ok_super, 1_800)
            .await
            .expect("valid super order within freeze cap must succeed");

        // 2. modify_order enforces quantity > traded_qty and lot_size multiple even when lowering!
        let mut ord = make_test_order("MOD-1", OrderStatus::PartTraded, 75);
        ord.security_id = 52432;
        ord.quantity = 300;
        ord.traded_qty = 150;
        oms.orders.insert("MOD-1", ord);

        let mk_mod = |quantity: i64| ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity,
            price: 101.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        assert!(
            oms.modify_order("MOD-1", mk_mod(150)).await.is_err(),
            "modify_order must reject quantity == traded_qty"
        );
        assert!(
            oms.modify_order("MOD-1", mk_mod(75)).await.is_err(),
            "modify_order must reject quantity < traded_qty"
        );
        assert!(
            oms.modify_order("MOD-1", mk_mod(200)).await.is_err(),
            "modify_order must reject non-lot-multiple even when lowering from 300 to 200"
        );
        oms.modify_order("MOD-1", mk_mod(225))
            .await
            .expect("225 > 150 traded and 225 % 75 == 0 must succeed");

        // 3. modify_super_order_leg enforces freeze, lot multiple, quantity > traded_qty,
        // trailing_jump < trail_span, cross-leg ordering vs entry_price, and bumps state_revision.
        if let Some(mut entry) = oms.orders.get_mut(&placed.entry_order_id) {
            entry.traded_qty = 75;
            entry.status = OrderStatus::PartTraded;
        }
        // Entry leg above freeze book cap (975 > 900) refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::Entry {
                    order_type: OrderType::Limit,
                    quantity: 975,
                    price: 100.0,
                    target_price: 130.0,
                    stop_loss_price: 80.0,
                    trailing_jump: 5.0,
                },
            )
            .await
            .is_err()
        );
        // Entry leg quantity <= traded_qty (75 <= 75) refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::Entry {
                    order_type: OrderType::Limit,
                    quantity: 75,
                    price: 100.0,
                    target_price: 130.0,
                    stop_loss_price: 80.0,
                    trailing_jump: 5.0,
                },
            )
            .await
            .is_err()
        );
        // Entry leg non-lot-multiple (200 % 75 != 0) refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::Entry {
                    order_type: OrderType::Limit,
                    quantity: 200,
                    price: 100.0,
                    target_price: 130.0,
                    stop_loss_price: 80.0,
                    trailing_jump: 5.0,
                },
            )
            .await
            .is_err()
        );
        // Target leg <= entry_price (100.0) on BUY refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::Target { target_price: 95.0 },
            )
            .await
            .is_err()
        );
        // StopLoss leg >= entry_price (100.0) on BUY refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::StopLoss {
                    stop_loss_price: 105.0,
                    trailing_jump: 1.0,
                },
            )
            .await
            .is_err()
        );
        // StopLoss trailing_jump >= span (|100 - 90| = 10, jump = 10) refused:
        assert!(
            oms.modify_super_order_leg(
                &placed.entry_order_id,
                ModifySuperOrderLeg::StopLoss {
                    stop_loss_price: 90.0,
                    trailing_jump: 10.0,
                },
            )
            .await
            .is_err()
        );
        // Valid StopLoss leg modify succeeds AND bumps state_revision!
        let rev_before = oms.safety_state_revision_tuple().2;
        oms.modify_super_order_leg(
            &placed.entry_order_id,
            ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 90.0,
                trailing_jump: 5.0,
            },
        )
        .await
        .expect("valid StopLoss modify must succeed");
        let rev_after = oms.safety_state_revision_tuple().2;
        assert!(
            rev_after > rev_before,
            "apply_super_modify must bump state_revision ({rev_before} -> {rev_after})"
        );
    }

    #[tokio::test]
    async fn test_wave42_open_circuit_breaker_does_not_burn_rate_limiter() {
        // Wave 42 #9: when circuit breaker is Open, check_order_gates must refuse
        // BEFORE consuming the single rate-limiter slot.
        let mut oms = make_wave42_dry_oms(1);
        for _ in 0..10 {
            oms.circuit_breaker.record_failure();
        }
        assert!(
            matches!(oms.check_order_gates(), Err(OmsError::CircuitBreakerOpen)),
            "tripped circuit breaker must fail with CircuitBreakerOpen"
        );
        // Resetting the circuit breaker leaves the 1/sec rate-limiter slot untouched!
        oms.circuit_breaker.reset();
        let _probe_guard = oms
            .check_order_gates()
            .expect("rate-limiter slot must NOT have been burned while circuit breaker was Open");
    }

    #[tokio::test]
    async fn test_wave42_place_order_sliced_deduplicates_broker_order_ids() {
        use crate::oms::order_readiness::{OrderReadinessState, ProbeOutcome, apply_probe_outcome};
        use crate::oms::types::PlaceOrderRequest;
        use std::sync::Arc;
        use tickvault_common::order_types::{
            OrderType, OrderValidity, ProductType, TransactionType,
        };
        use tickvault_common::types::ExchangeSegment;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = r#"[{"orderId":"DUP-1","orderStatus":"PENDING"},{"orderId":"DUP-1","orderStatus":"PENDING"},{"orderId":"UNIQ-2","orderStatus":"PENDING"}]"#;
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .expect("http");
        let api_client =
            crate::oms::OrderApiClient::new(http, format!("http://{addr}"), "100".to_owned());
        let mut oms = crate::oms::OrderManagementSystem::new(
            api_client,
            crate::oms::OrderRateLimiter::new(20),
            Box::new(Wave42TokenProvider),
            "100".to_owned(),
        );
        oms.enable_live_mode();
        let readiness = Arc::new(OrderReadinessState::new());
        apply_probe_outcome(
            &readiness,
            ProbeOutcome {
                profile_ok: true,
                token_headroom_secs: 86_400,
            },
            crate::oms::engine::now_epoch_s(),
        );
        oms.set_order_readiness(readiness);

        let req = PlaceOrderRequest {
            security_id: 52432,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Sell,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 1_800,
            price: 100.0,
            trigger_price: 0.0,
            lot_size: 75,
            expiry_date: None,
        };
        let ids = oms
            .place_order_sliced(req, 900)
            .await
            .expect("sliced placement must succeed");
        assert_eq!(
            ids,
            vec!["DUP-1".to_owned(), "UNIQ-2".to_owned()],
            "duplicate broker orderId must be deduplicated"
        );
        server.abort();
    }

    #[test]
    fn test_sync_booked_baseline_tracks_sublot_and_clears_aligned_or_terminal() {
        use super::super::order_book::OrderBook;
        use crate::oms::types::ManagedOrder;
        use std::collections::HashMap;
        use tickvault_common::order_types::{
            OrderType, OrderValidity, ProductType, TransactionType,
        };
        use tickvault_common::types::ExchangeSegment;

        let mut book = OrderBook::with_capacity(4);
        let mut mirror: HashMap<String, (i64, f64), ahash::RandomState> =
            HashMap::with_capacity_and_hasher(0, ahash::RandomState::new());
        let ord = ManagedOrder {
            order_id: "SYNC-1".to_owned(),
            correlation_id: "c-sync-1".to_owned(),
            security_id: 50001,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 150,
            price: 100.0,
            trigger_price: 0.0,
            status: OrderStatus::PartTraded,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 75,
            created_at_us: 1,
            updated_at_us: 1,
            needs_reconciliation: false,
            modification_count: 0,
        };
        book.insert("SYNC-1".to_owned(), ord);
        {
            let mut g = book.get_mut("SYNC-1").expect("present");
            g.traded_qty = 100; // 75 booked + 25 sub-lot carry
            g.avg_traded_price = 120.0;
            g.record_booked_baseline(None, (75, 100.0));
            sync_booked_baseline(&mut mirror, &g);
            assert_eq!(mirror.get("SYNC-1").copied(), Some((75, 100.0)));

            // Lot-aligned removes mirror entry.
            g.traded_qty = 150;
            g.clear_booked_baseline();
            sync_booked_baseline(&mut mirror, &g);
            assert!(!mirror.contains_key("SYNC-1"));
        }
    }

    #[test]
    fn test_validate_super_leg_modify_entry_market_and_limit_boundaries() {
        use crate::oms::types::ModifySuperOrderLeg;
        use tickvault_common::order_types::{OrderType, TransactionType};

        let check = |tx: TransactionType,
                     order_type: OrderType,
                     price: f64,
                     target_price: f64,
                     stop_loss_price: f64,
                     trailing_jump: f64| {
            validate_super_leg_modify_against_state(
                &ModifySuperOrderLeg::Entry {
                    order_type,
                    quantity: 150,
                    price,
                    target_price,
                    stop_loss_price,
                    trailing_jump,
                },
                tx,
                0.0,
                130.0,
                80.0,
                0.0,
                75,
                75,
            )
        };

        // BUY Market: price=0.0 allowed; target > sl required; trail span = |target - sl| = 30.0
        // (distinct from |price - sl| = 90.0 and target + sl = 210.0).
        assert!(
            check(
                TransactionType::Buy,
                OrderType::Market,
                0.0,
                120.0,
                90.0,
                0.0
            )
            .is_ok()
        );
        assert!(
            check(
                TransactionType::Buy,
                OrderType::Market,
                0.0,
                120.0,
                90.0,
                29.99
            )
            .is_ok()
        );
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Market,
                0.0,
                120.0,
                90.0,
                30.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Market,
                0.0,
                90.0,
                90.0,
                0.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Market,
                0.0,
                80.0,
                90.0,
                0.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));

        // SELL Market: target < sl required; trail span = |target - sl| = 30.0
        // (negative target - sl = -30.0 kills missing .abs(), |price - sl| = 110.0 kills wrong branch).
        assert!(
            check(
                TransactionType::Sell,
                OrderType::Market,
                0.0,
                80.0,
                110.0,
                0.0
            )
            .is_ok()
        );
        assert!(
            check(
                TransactionType::Sell,
                OrderType::Market,
                0.0,
                80.0,
                110.0,
                29.99
            )
            .is_ok()
        );
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Market,
                0.0,
                80.0,
                110.0,
                30.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Market,
                0.0,
                110.0,
                110.0,
                0.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Market,
                0.0,
                120.0,
                110.0,
                0.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));

        // BUY Limit: target > price > sl; trail span = |price - sl| = 20.0
        // (distinct from |target - sl| = 70.0 and price + sl = 180.0).
        assert!(
            check(
                TransactionType::Buy,
                OrderType::Limit,
                100.0,
                150.0,
                80.0,
                0.0
            )
            .is_ok()
        );
        assert!(
            check(
                TransactionType::Buy,
                OrderType::Limit,
                100.0,
                150.0,
                80.0,
                19.99
            )
            .is_ok()
        );
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Limit,
                100.0,
                150.0,
                80.0,
                20.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Limit,
                100.0,
                100.0,
                80.0,
                5.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Buy,
                OrderType::Limit,
                100.0,
                150.0,
                100.0,
                5.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));

        // SELL Limit: target < price < sl; trail span = |price - sl| = 20.0
        // (negative price - sl = -20.0 kills missing .abs(), |target - sl| = 70.0 kills wrong branch).
        assert!(
            check(
                TransactionType::Sell,
                OrderType::Limit,
                100.0,
                50.0,
                120.0,
                0.0
            )
            .is_ok()
        );
        assert!(
            check(
                TransactionType::Sell,
                OrderType::Limit,
                100.0,
                50.0,
                120.0,
                19.99
            )
            .is_ok()
        );
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Limit,
                100.0,
                50.0,
                120.0,
                20.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Limit,
                100.0,
                100.0,
                120.0,
                5.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            check(
                TransactionType::Sell,
                OrderType::Limit,
                100.0,
                50.0,
                100.0,
                5.0
            ),
            Err(OmsError::RiskRejected { .. })
        ));

        // Non-finite / negative entry price, target, SL, and trailing_jump rejected.
        for bad_price in [-0.01, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                check(
                    TransactionType::Buy,
                    OrderType::Market,
                    bad_price,
                    120.0,
                    90.0,
                    0.0
                ),
                Err(OmsError::RiskRejected { .. })
            ));
        }
        for bad_leg in [0.0, -1.0, f64::NAN] {
            assert!(matches!(
                check(
                    TransactionType::Buy,
                    OrderType::Market,
                    0.0,
                    bad_leg,
                    90.0,
                    0.0
                ),
                Err(OmsError::RiskRejected { .. })
            ));
            assert!(matches!(
                check(
                    TransactionType::Buy,
                    OrderType::Market,
                    0.0,
                    120.0,
                    bad_leg,
                    0.0
                ),
                Err(OmsError::RiskRejected { .. })
            ));
        }
        for bad_trail in [-0.01, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                check(
                    TransactionType::Buy,
                    OrderType::Market,
                    0.0,
                    120.0,
                    90.0,
                    bad_trail
                ),
                Err(OmsError::RiskRejected { .. })
            ));
        }
    }

    #[test]
    fn wave44_price_cap_parity_rejects_above_max_plausible_across_validation_helpers() {
        let cap = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;

        // 1. is_plausible_fill_price exact boundary checks
        assert!(is_plausible_fill_price(cap));
        assert!(is_plausible_fill_price(0.05));
        assert!(!is_plausible_fill_price(cap + 0.01));
        assert!(!is_plausible_fill_price(1e308));
        assert!(!is_plausible_fill_price(0.0));
        assert!(!is_plausible_fill_price(-1.0));
        assert!(!is_plausible_fill_price(f64::NAN));
        assert!(!is_plausible_fill_price(f64::INFINITY));

        // 2. verify_fill_is_sane enforces <= MAX_PLAUSIBLE_MARK_PRICE
        assert!(verify_fill_is_sane(0, 25, Some(cap)));
        assert!(!verify_fill_is_sane(0, 25, Some(cap + 1.0)));
        assert!(!verify_fill_is_sane(0, 0, Some(cap + 1.0)));
        assert!(verify_fill_is_sane(0, 0, Some(0.0)));

        // 3. resolve_dhan_avg_price falls back when average_traded_price > MAX_PLAUSIBLE_MARK_PRICE
        assert_eq!(resolve_dhan_avg_price(cap + 1.0, 105.0), 105.0);
        assert_eq!(resolve_dhan_avg_price(cap, 105.0), cap);
        assert_eq!(resolve_dhan_avg_price(cap + 1.0, cap + 2.0), cap + 1.0);

        // 4. resolve_fill_delta_price rejects BOTH wire_avg_price > cap AND computed delta_price > cap
        assert_eq!(
            resolve_fill_delta_price(0, 0.0, 25, cap, 25),
            Some((cap, false))
        );
        assert_eq!(resolve_fill_delta_price(0, 0.0, 25, cap + 1.0, 25), None);
        // Plausible wire_avg_price (0.9 * cap), prior booked 1000 @ 100.0, delta 25 ->
        // computed delta_price = (1025 * 0.9 * cap - 1000 * 100) / 25 >> cap -> MUST reject (None)!
        assert_eq!(
            resolve_fill_delta_price(1_000, 100.0, 1_025, cap * 0.9, 25),
            None
        );

        // 5. apply_reconcile_update refuses BOTH wire > cap AND computed delta > cap
        // on non-terminal AND terminal orders without advancing traded_qty or latching terminal.
        let mut book = super::super::order_book::OrderBook::with_capacity(4);
        let mut ord = make_test_order("REC-CAP", OrderStatus::PartTraded, 25);
        ord.traded_qty = 1_000;
        ord.avg_traded_price = 100.0;
        book.insert("REC-CAP", ord);

        // 5a: wire price > cap on non-terminal
        let wire_bad = ReconciliationUpdate {
            order_id: "REC-CAP".to_owned(),
            status: OrderStatus::Traded,
            traded_qty: 1_025,
            avg_traded_price: cap + 1.0,
        };
        {
            let mut g = book.get_mut("REC-CAP").expect("tracked");
            let mut fills = Vec::new();
            assert!(!apply_reconcile_update(
                &mut g, &wire_bad, 100, false, &mut fills
            ));
            assert!(fills.is_empty());
            assert_eq!(g.status, OrderStatus::PartTraded);
            assert_eq!(g.traded_qty, 1_000);
            assert!(g.needs_reconciliation);
        }

        // 5b: plausible wire price but computed delta > cap on non-terminal
        let delta_bad = ReconciliationUpdate {
            order_id: "REC-CAP".to_owned(),
            status: OrderStatus::Traded,
            traded_qty: 1_025,
            avg_traded_price: cap * 0.9,
        };
        {
            let mut g = book.get_mut("REC-CAP").expect("tracked");
            g.needs_reconciliation = false;
            let mut fills = Vec::new();
            assert!(!apply_reconcile_update(
                &mut g, &delta_bad, 200, false, &mut fills
            ));
            assert!(fills.is_empty());
            assert_eq!(g.status, OrderStatus::PartTraded);
            assert_eq!(g.traded_qty, 1_000);
            assert!(g.needs_reconciliation);
        }

        // 5c: terminal order with wire > cap AND computed delta > cap
        let mut term = make_test_order("REC-TERM", OrderStatus::Traded, 25);
        term.traded_qty = 1_000;
        term.avg_traded_price = 100.0;
        book.insert("REC-TERM", term);
        for bad_price in [cap + 1.0, cap * 0.9] {
            let upd = ReconciliationUpdate {
                order_id: "REC-TERM".to_owned(),
                status: OrderStatus::Traded,
                traded_qty: 1_025,
                avg_traded_price: bad_price,
            };
            let mut g = book.get_mut("REC-TERM").expect("tracked");
            g.needs_reconciliation = false;
            let mut fills = Vec::new();
            assert!(!apply_reconcile_update(
                &mut g, &upd, 300, false, &mut fills
            ));
            assert!(fills.is_empty());
            assert_eq!(g.traded_qty, 1_000);
            assert!((g.avg_traded_price - 100.0).abs() < 1e-9);
            assert!(g.needs_reconciliation);
        }

        // 6. apply_verify_fill_mutation rejects > cap across Filled, PartiallyFilled, and Terminal
        for (id, verdict, probe_qty, probe_price) in [
            (
                "V-FILLED",
                crate::oms::types::ExecutionVerdict::Filled {
                    traded_qty: 1_025,
                    avg_price: cap + 1.0,
                },
                Some(1_025),
                Some(cap + 1.0),
            ),
            (
                "V-FILLED-DELTA",
                crate::oms::types::ExecutionVerdict::Filled {
                    traded_qty: 1_025,
                    avg_price: cap * 0.9,
                },
                Some(1_025),
                Some(cap * 0.9),
            ),
            (
                "V-PART",
                crate::oms::types::ExecutionVerdict::PartiallyFilled {
                    traded_qty: 1_025,
                    remaining: 25,
                },
                Some(1_025),
                Some(cap + 1.0),
            ),
            (
                "V-TERM",
                crate::oms::types::ExecutionVerdict::Terminal {
                    status: OrderStatus::Cancelled,
                },
                Some(1_025),
                Some(cap + 1.0),
            ),
        ] {
            let mut b = super::super::order_book::OrderBook::with_capacity(2);
            let mut o = make_test_order(id, OrderStatus::PartTraded, 25);
            o.traded_qty = 1_000;
            o.avg_traded_price = 100.0;
            b.insert(id, o);
            let mut g = b.get_mut(id).expect("tracked");
            let mut fills = Vec::new();
            let (mutated, flagged) =
                apply_verify_fill_mutation(&mut g, &verdict, probe_qty, probe_price, &mut fills);
            assert!(!mutated, "{id} must not mutate traded_qty");
            assert!(
                flagged,
                "{id} must flag reconcile and refuse terminal latch"
            );
            assert!(fills.is_empty(), "{id} must not emit FillEvent");
            assert_eq!(g.traded_qty, 1_000);
            assert!(g.needs_reconciliation);
        }

        // 7. flag_ws_terminal_sublot_remainder flags terminal sub-lot only
        let mut b = super::super::order_book::OrderBook::with_capacity(3);
        let mut o_sub = make_test_order("WS-SUB", OrderStatus::Traded, 25);
        o_sub.traded_qty = 35;
        b.insert("WS-SUB", o_sub);
        {
            let mut g = b.get_mut("WS-SUB").expect("tracked");
            flag_ws_terminal_sublot_remainder(&mut g);
            assert!(g.needs_reconciliation);
        }
        let mut o_exact = make_test_order("WS-EXACT", OrderStatus::Traded, 25);
        o_exact.traded_qty = 50;
        b.insert("WS-EXACT", o_exact);
        {
            let mut g = b.get_mut("WS-EXACT").expect("tracked");
            flag_ws_terminal_sublot_remainder(&mut g);
            assert!(!g.needs_reconciliation);
        }
        let mut o_active = make_test_order("WS-ACTIVE", OrderStatus::PartTraded, 25);
        o_active.traded_qty = 35;
        b.insert("WS-ACTIVE", o_active);
        {
            let mut g = b.get_mut("WS-ACTIVE").expect("tracked");
            flag_ws_terminal_sublot_remainder(&mut g);
            assert!(!g.needs_reconciliation);
        }
    }

    #[tokio::test]
    async fn test_wave44_fix3_verify_filled_sublot_and_partially_filled_flagged_gate() {
        use crate::oms::types::ExecutionVerdict;
        use tickvault_common::order_types::{
            OrderType, OrderValidity, ProductType, TransactionType,
        };
        use tickvault_common::types::ExchangeSegment;

        let mut oms = make_wave42_dry_oms(50);

        // Finding #3: ExecutionVerdict::Filled with sub-lot remainder (35 % 25 != 0)
        // books the 1 whole lot, flags needs_reconciliation, refuses latching terminal
        // OrderStatus::Traded, and preserves booked_baselines for REST reconcile.
        let id_sub = oms
            .place_order(crate::oms::types::PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 120.0,
                trigger_price: 0.0,
                lot_size: 25,
                expiry_date: None,
            })
            .await
            .expect("place");
        oms.apply_verify_verdict(
            &id_sub,
            &ExecutionVerdict::Filled {
                traded_qty: 35,
                avg_price: 110.0,
            },
            Some(35),
            Some(110.0),
            2,
            30,
        );
        let fills = oms.drain_verify_fills();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].fill_lots, 1);
        let ord_sub = oms.order(&id_sub).expect("tracked");
        assert_eq!(ord_sub.traded_qty, 35);
        assert!(ord_sub.needs_reconciliation);
        assert_ne!(
            ord_sub.status,
            OrderStatus::Traded,
            "sub-lot Filled verdict must refuse latching terminal Traded"
        );
        assert!(
            oms.snapshot_safety_state()
                .booked_baselines
                .iter()
                .any(|(oid, qty, _)| oid == &id_sub && *qty == 25),
            "non-terminal sub-lot Filled order must retain its booked_baseline"
        );

        // Negative control: lot-aligned Filled (50 % 25 == 0) latches Traded cleanly.
        let id_ok = oms
            .place_order(crate::oms::types::PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 120.0,
                trigger_price: 0.0,
                lot_size: 25,
                expiry_date: None,
            })
            .await
            .expect("place");
        oms.apply_verify_verdict(
            &id_ok,
            &ExecutionVerdict::Filled {
                traded_qty: 50,
                avg_price: 110.0,
            },
            Some(50),
            Some(110.0),
            2,
            30,
        );
        let ord_ok = oms.order(&id_ok).expect("tracked");
        assert_eq!(ord_ok.status, OrderStatus::Traded);
        assert!(!ord_ok.needs_reconciliation);

        // Finding #7: PartiallyFilled with invalid/missing avg_price flags reconcile
        // and MUST NOT transition Pending -> PartTraded.
        let id_part_bad = oms
            .place_order(crate::oms::types::PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 50,
                price: 120.0,
                trigger_price: 0.0,
                lot_size: 25,
                expiry_date: None,
            })
            .await
            .expect("place");
        let initial_status = oms.order(&id_part_bad).expect("tracked").status;
        oms.apply_verify_verdict(
            &id_part_bad,
            &ExecutionVerdict::PartiallyFilled {
                traded_qty: 25,
                remaining: 25,
            },
            Some(25),
            Some(crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0),
            2,
            30,
        );
        let ord_part_bad = oms.order(&id_part_bad).expect("tracked");
        assert!(ord_part_bad.needs_reconciliation);
        assert_eq!(ord_part_bad.traded_qty, 0);
        assert_eq!(
            ord_part_bad.status, initial_status,
            "flagged PartiallyFilled must refuse transitioning to PartTraded"
        );
    }

    #[test]
    fn test_wave45_validation_mutants_l243_and_l674() {
        use crate::oms::ExecutionVerdict;
        use crate::oms::reconciliation::ReconciliationUpdate;
        use crate::oms::types::ModifySuperOrderLeg;

        let max_price = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;

        // --- Kill mutant at validation.rs:243 (`&&` -> `||` in apply_reconcile_update) ---
        // Terminal order with equal traded_qty and IMPLAUSIBLE avg_traded_price (0.0 or > max_price)
        // must NOT overwrite avg_traded_price and MUST set needs_reconciliation=true.
        let mut rbook = super::super::order_book::OrderBook::with_capacity(4);
        let mut term = make_test_order("TERM-L243", OrderStatus::Traded, 25);
        term.traded_qty = 50;
        term.avg_traded_price = 100.0;
        term.needs_reconciliation = false;
        rbook.insert("TERM-L243", term);
        let mut pending = Vec::new();
        {
            let mut g = rbook.get_mut("TERM-L243").expect("tracked");
            for bad_price in [0.0, -5.0, f64::NAN, max_price + 1.0] {
                let upd = ReconciliationUpdate {
                    order_id: "TERM-L243".to_owned(),
                    status: OrderStatus::Traded,
                    traded_qty: 50,
                    avg_traded_price: bad_price,
                };
                assert!(
                    !apply_reconcile_update(&mut g, &upd, 200, false, &mut pending),
                    "terminal order with equal qty and implausible price {bad_price} must not emit fill"
                );
                assert!(
                    (g.avg_traded_price - 100.0).abs() < 1e-9,
                    "implausible price {bad_price} must NOT overwrite terminal avg_traded_price"
                );
                assert!(
                    g.needs_reconciliation,
                    "implausible price {bad_price} on terminal equal-qty reconcile must flag needs_reconciliation"
                );
            }

            // Positive control: plausible price updates avg_traded_price and clears needs_reconciliation.
            let ok_upd = ReconciliationUpdate {
                order_id: "TERM-L243".to_owned(),
                status: OrderStatus::Traded,
                traded_qty: 50,
                avg_traded_price: 102.5,
            };
            assert!(!apply_reconcile_update(
                &mut g,
                &ok_upd,
                201,
                false,
                &mut pending
            ));
            assert!((g.avg_traded_price - 102.5).abs() < 1e-9);
            assert!(!g.needs_reconciliation);
        }

        // --- Kill ALL 3 mutants at validation.rs:674 (`||` -> `&&`, `%` -> `/`, `%` -> `+`) ---
        // Seed a sparse booked_baseline whose saved_qty (50) EQUALS old_booked_qty (50)
        // when traded_qty is aligned to 50. Only calling `clear_booked_baseline()` removes
        // that entry so `has_booked_baseline` becomes false and `booked_baseline()` reflects 105.0.
        let mut vbook = super::super::order_book::OrderBook::with_capacity(4);
        let mut ord = make_test_order("VF-L674", OrderStatus::PartTraded, 50);
        ord.traded_qty = 50;
        ord.avg_traded_price = 100.0;
        vbook.insert("VF-L674", ord);
        let mut fills = Vec::new();
        {
            let mut g = vbook.get_mut("VF-L674").expect("tracked");
            g.traded_qty = 80;
            g.record_booked_baseline(None, (50, 90.0));
            // Align traded_qty back to 50 while leaving the sparse (50, 90.0) baseline present.
            g.traded_qty = 50;
            g.avg_traded_price = 100.0;
            assert_eq!(g.booked_baseline(), (50, 90.0));

            let verdict = ExecutionVerdict::Filled {
                traded_qty: 50,
                avg_price: 105.0,
            };
            let (mutated, flagged) =
                apply_verify_fill_mutation(&mut g, &verdict, Some(50), Some(105.0), &mut fills);
            assert!(mutated);
            assert!(!flagged);
            assert!((g.avg_traded_price - 105.0).abs() < 1e-9);
            assert_eq!(
                g.booked_baseline(),
                (50, 105.0),
                "lot-aligned equal-qty Filled price correction MUST clear sparse booked_baseline"
            );
        }
        assert!(
            !vbook.has_booked_baseline("VF-L674"),
            "sparse booked_baseline entry must be removed on lot-aligned equal-qty Filled update"
        );

        // Negative control on L674: sub-lot remainder (75 % 50 != 0) MUST keep sparse baseline.
        let mut sbook = super::super::order_book::OrderBook::with_capacity(2);
        let mut sub = make_test_order("VF-L674-SUB", OrderStatus::PartTraded, 50);
        sub.traded_qty = 75;
        sub.avg_traded_price = 100.0;
        sbook.insert("VF-L674-SUB", sub);
        {
            let mut g = sbook.get_mut("VF-L674-SUB").expect("tracked");
            g.record_booked_baseline(None, (50, 90.0));
            let verdict = ExecutionVerdict::Filled {
                traded_qty: 75,
                avg_price: 105.0,
            };
            let (mutated, flagged) =
                apply_verify_fill_mutation(&mut g, &verdict, Some(75), Some(105.0), &mut fills);
            assert!(mutated);
            assert!(flagged);
            assert_eq!(g.booked_baseline(), (50, 90.0));
        }
        assert!(sbook.has_booked_baseline("VF-L674-SUB"));

        // Exercise newly hardened bounds in `validate_super_leg_modify_against_state`.
        let tx = tickvault_common::order_types::TransactionType::Buy;
        assert!(matches!(
            validate_super_leg_modify_against_state(
                &ModifySuperOrderLeg::Target {
                    target_price: max_price + 1.0,
                },
                tx,
                100.0,
                110.0,
                95.0,
                0.0,
                0,
                25,
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            validate_super_leg_modify_against_state(
                &ModifySuperOrderLeg::StopLoss {
                    stop_loss_price: 95.0,
                    trailing_jump: -0.0,
                },
                tx,
                100.0,
                110.0,
                95.0,
                0.0,
                0,
                25,
            ),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(matches!(
            validate_super_leg_modify_against_state(
                &ModifySuperOrderLeg::Entry {
                    order_type: tickvault_common::order_types::OrderType::Limit,
                    quantity: 50,
                    price: -0.0,
                    target_price: 110.0,
                    stop_loss_price: 95.0,
                    trailing_jump: 0.0,
                },
                tx,
                100.0,
                110.0,
                95.0,
                0.0,
                0,
                25,
            ),
            Err(OmsError::RiskRejected { .. })
        ));
    }

    #[test]
    fn test_wave48_validation_mutants_lot_size_and_super_leg_modify_boundaries() {
        use super::super::ModifySuperOrderLeg;
        let max_price = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
        let tx_buy = tickvault_common::order_types::TransactionType::Buy;

        // 1. validate_place_lot_size_and_expiry exact boundaries (lot_size = 0, 1, 25).
        assert!(matches!(
            validate_place_lot_size_and_expiry(1, 10, 0, None),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(validate_place_lot_size_and_expiry(1, 1, 1, None).is_ok());
        assert!(validate_place_lot_size_and_expiry(1, 37, 1, None).is_ok());
        assert!(validate_place_lot_size_and_expiry(1, 25, 25, None).is_ok());
        assert!(matches!(
            validate_place_lot_size_and_expiry(1, 30, 25, None),
            Err(OmsError::RiskRejected { .. })
        ));

        // 2. Entry price exact MAX_PLAUSIBLE_MARK_PRICE boundary (kills L1026 > -> >= and > -> ==).
        assert!(
            validate_super_leg_modify_against_state(
                &ModifySuperOrderLeg::Entry {
                    order_type: tickvault_common::order_types::OrderType::Market,
                    quantity: 50,
                    price: max_price,
                    target_price: 120.0,
                    stop_loss_price: 90.0,
                    trailing_jump: 0.0,
                },
                tx_buy,
                0.0,
                120.0,
                90.0,
                0.0,
                0,
                25,
            )
            .is_ok(),
            "MARKET Entry modify with price == MAX_PLAUSIBLE_MARK_PRICE must pass L1026"
        );
        match validate_super_leg_modify_against_state(
            &ModifySuperOrderLeg::Entry {
                order_type: tickvault_common::order_types::OrderType::Market,
                quantity: 50,
                price: max_price + 1.0,
                target_price: 120.0,
                stop_loss_price: 90.0,
                trailing_jump: 0.0,
            },
            tx_buy,
            0.0,
            120.0,
            90.0,
            0.0,
            0,
            25,
        ) {
            Err(OmsError::RiskRejected { reason }) => {
                assert!(
                    reason.contains("super order entry price"),
                    "price above MAX_PLAUSIBLE_MARK_PRICE must fail at L1026, got {reason}"
                );
            }
            other => {
                panic!("expected RiskRejected for price > MAX_PLAUSIBLE_MARK_PRICE, got {other:?}")
            }
        }

        // 3. check_trail exact MAX_PLAUSIBLE_MARK_PRICE boundary (kills L990 > -> >=, > -> ==, and L991 || -> &&).
        match validate_super_leg_modify_against_state(
            &ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 90.0,
                trailing_jump: max_price,
            },
            tx_buy,
            100.0,
            120.0,
            90.0,
            0.0,
            0,
            25,
        ) {
            Err(OmsError::RiskRejected { reason }) => {
                assert!(
                    reason.contains("must be below span"),
                    "trailing_jump == MAX_PLAUSIBLE_MARK_PRICE must pass plausibility check and fail span check, got {reason}"
                );
            }
            other => panic!("expected span RiskRejected at exact max_price, got {other:?}"),
        }
        match validate_super_leg_modify_against_state(
            &ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 90.0,
                trailing_jump: max_price + 1.0,
            },
            tx_buy,
            100.0,
            120.0,
            90.0,
            0.0,
            0,
            25,
        ) {
            Err(OmsError::RiskRejected { reason }) => {
                assert!(
                    reason.contains("must be finite and plausible"),
                    "trailing_jump > MAX_PLAUSIBLE_MARK_PRICE must fail plausibility check at L990/L991, got {reason}"
                );
            }
            other => panic!("expected plausibility RiskRejected above max_price, got {other:?}"),
        }
    }

    struct SinkSubscriber;
    impl tracing::Subscriber for SinkSubscriber {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn test_wave49_validation_terminal_sublot_and_reconcile_upward_fill_coverage() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            // 1. L136-141: WS seals terminal order with unbooked sub-lot remainder ->
            //    flags needs_reconciliation=true and emits OMS-GAP-01 error fields.
            let mut book = super::super::order_book::OrderBook::with_capacity(8);
            let mut term_sublot = make_test_order("WS-SUBLOT", OrderStatus::Cancelled, 25);
            term_sublot.traded_qty = 30;
            book.insert("WS-SUBLOT", term_sublot);
            {
                let mut g = book.get_mut("WS-SUBLOT").expect("tracked");
                flag_ws_terminal_sublot_remainder(&mut g);
                assert!(
                    g.needs_reconciliation,
                    "terminal order with unbooked sub-lot remainder (30 % 25 == 5) must flag needs_reconciliation"
                );
            }

            let mut active_sublot =
                make_test_order("WS-ACTIVE-SUBLOT", OrderStatus::PartTraded, 25);
            active_sublot.traded_qty = 30;
            book.insert("WS-ACTIVE-SUBLOT", active_sublot);
            {
                let mut g = book.get_mut("WS-ACTIVE-SUBLOT").expect("tracked");
                flag_ws_terminal_sublot_remainder(&mut g);
                assert!(
                    !g.needs_reconciliation,
                    "non-terminal order with sub-lot remainder must not be flagged by terminal WS guard"
                );
            }

            let mut term_aligned = make_test_order("WS-ALIGNED", OrderStatus::Traded, 25);
            term_aligned.traded_qty = 50;
            book.insert("WS-ALIGNED", term_aligned);
            {
                let mut g = book.get_mut("WS-ALIGNED").expect("tracked");
                flag_ws_terminal_sublot_remainder(&mut g);
                assert!(!g.needs_reconciliation);
            }

            // 2. L191-200: REST reconcile upward traded_qty on terminal order where wire
            //    avg_traded_price is plausible (60_000_000 <= MAX_PLAUSIBLE_MARK_PRICE)
            //    but computed incremental delta_price (179_999_800) exceeds cap -> refused.
            let mut implausible = make_test_order("REC-IMPLAUSIBLE", OrderStatus::Traded, 25);
            implausible.traded_qty = 50;
            implausible.avg_traded_price = 100.0;
            book.insert("REC-IMPLAUSIBLE", implausible);
            let mut fills = Vec::new();
            {
                let mut g = book.get_mut("REC-IMPLAUSIBLE").expect("tracked");
                let upd = ReconciliationUpdate {
                    order_id: "REC-IMPLAUSIBLE".to_owned(),
                    status: OrderStatus::Traded,
                    traded_qty: 75,
                    avg_traded_price: 60_000_000.0,
                };
                assert!(!apply_reconcile_update(
                    &mut g, &upd, 100, false, &mut fills
                ));
                assert_eq!(
                    g.traded_qty, 50,
                    "implausible delta must refuse traded_qty advance"
                );
                assert!(g.needs_reconciliation);
                assert!(fills.is_empty());
            }

            // 3. L201-218 & L230-232: valid lot-aligned upward correction on terminal order
            //    emits missed FillEvent and clears needs_reconciliation.
            let mut upward_ok = make_test_order("REC-UP-OK", OrderStatus::Traded, 25);
            upward_ok.traded_qty = 25;
            upward_ok.avg_traded_price = 100.0;
            upward_ok.needs_reconciliation = true;
            book.insert("REC-UP-OK", upward_ok);
            {
                let mut g = book.get_mut("REC-UP-OK").expect("tracked");
                let upd = ReconciliationUpdate {
                    order_id: "REC-UP-OK".to_owned(),
                    status: OrderStatus::Traded,
                    traded_qty: 50,
                    avg_traded_price: 110.0,
                };
                assert!(!apply_reconcile_update(
                    &mut g, &upd, 200, false, &mut fills
                ));
                assert_eq!(g.traded_qty, 50);
                assert!((g.avg_traded_price - 110.0).abs() < 1e-6);
                assert!(!g.needs_reconciliation);
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].fill_lots, 1);
                assert!((fills[0].avg_price - 120.0).abs() < 1e-6);
            }
            fills.clear();

            // 4. L219-229: valid upward correction on terminal order leaving unbooked sub-lot
            //    remainder emits whole-lot FillEvent AND keeps needs_reconciliation=true.
            let mut upward_sub = make_test_order("REC-UP-SUBLOT", OrderStatus::Cancelled, 25);
            upward_sub.traded_qty = 25;
            upward_sub.avg_traded_price = 100.0;
            book.insert("REC-UP-SUBLOT", upward_sub);
            {
                let mut g = book.get_mut("REC-UP-SUBLOT").expect("tracked");
                let upd = ReconciliationUpdate {
                    order_id: "REC-UP-SUBLOT".to_owned(),
                    status: OrderStatus::Cancelled,
                    traded_qty: 60,
                    avg_traded_price: 110.0,
                };
                assert!(!apply_reconcile_update(
                    &mut g, &upd, 300, false, &mut fills
                ));
                assert_eq!(g.traded_qty, 60);
                assert!(
                    g.needs_reconciliation,
                    "unbooked sub-lot remainder (60 % 25 == 10) must keep needs_reconciliation=true"
                );
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].fill_lots, 1);
            }
            fills.clear();

            // 5. L234-245: invalid avg_traded_price (0.0) on upward fill for terminal order
            //    refuses traded_qty advance and keeps needs_reconciliation=true.
            let mut bad_price = make_test_order("REC-BAD-PRICE", OrderStatus::Traded, 25);
            bad_price.traded_qty = 25;
            bad_price.avg_traded_price = 100.0;
            book.insert("REC-BAD-PRICE", bad_price);
            {
                let mut g = book.get_mut("REC-BAD-PRICE").expect("tracked");
                let upd = ReconciliationUpdate {
                    order_id: "REC-BAD-PRICE".to_owned(),
                    status: OrderStatus::Traded,
                    traded_qty: 50,
                    avg_traded_price: 0.0,
                };
                assert!(!apply_reconcile_update(
                    &mut g, &upd, 400, false, &mut fills
                ));
                assert_eq!(
                    g.traded_qty, 25,
                    "invalid avg_traded_price must refuse advance"
                );
                assert!(g.needs_reconciliation);
                assert!(fills.is_empty());
            }
        });
    }
}
