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
) -> bool {
    let has_positive_fill_delta = update.traded_qty > order.traded_qty;
    let price_valid = update.avg_traded_price.is_finite()
        && (update.avg_traded_price > 0.0
            || (update.traded_qty == 0 && update.avg_traded_price == 0.0));

    // C8 (fix-round 2026-07-14, honest envelope): an UPWARD traded_qty
    // correction raises the delta baseline WITHOUT emitting a FillEvent —
    // the missed fill can never reach `record_fill` afterwards (any later WS
    // redelivery computes delta 0). Loud until the pre-live follow-up
    // (reconcile-emitted FillEvents) lands — see
    // `.claude/rules/project/order-runtime-dryrun.md` §3.
    if has_positive_fill_delta && price_valid {
        error!(
            code = ErrorCode::OmsGapReconciliation.code_str(),
            order_id = %update.order_id,
            local_qty = order.traded_qty,
            broker_qty = update.traded_qty,
            "OMS-GAP-02: reconcile corrected traded_qty UPWARD — the \
             missed fill delta is SWALLOWED (no FillEvent); the risk \
             book diverges from the broker until manually corrected \
             (pre-live follow-up: reconcile-emitted fills)"
        );
    }

    if order.is_terminal() {
        let status_suppressed = order.status != update.status;
        let fill_rejected = if has_positive_fill_delta {
            if price_valid {
                order.traded_qty = update.traded_qty;
                order.avg_traded_price = update.avg_traded_price;
                order.clear_booked_baseline();
                false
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
            && update.avg_traded_price.is_finite()
            && update.avg_traded_price > 0.0
        {
            order.avg_traded_price = update.avg_traded_price;
            order.clear_booked_baseline();
            false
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
    order.traded_qty = update.traded_qty;
    order.avg_traded_price = update.avg_traded_price;
    order.clear_booked_baseline();
    order.needs_reconciliation = !status_valid || prior_invalid_broker_status;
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
/// and finite; malformed broker values (including `0.0` avg price on a real
/// fill) trigger `needs_reconciliation` instead of corrupting tracked state.
pub(super) fn verify_fill_is_sane(
    current_traded_qty: i64,
    new_traded_qty: i64,
    avg_price: Option<f64>,
) -> bool {
    new_traded_qty >= 0
        && new_traded_qty >= current_traded_qty
        && avg_price.is_none_or(|p| p.is_finite() && (p > 0.0 || (new_traded_qty == 0 && p >= 0.0)))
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
            if *traded_qty > order.traded_qty {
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
                (true, false)
            } else if *avg_price > 0.0 && (order.avg_traded_price - *avg_price).abs() > f64::EPSILON
            {
                order.avg_traded_price = *avg_price;
                (true, false)
            } else {
                (false, false)
            }
        }
        super::ExecutionVerdict::PartiallyFilled { traded_qty, .. } => {
            if *traded_qty > order.traded_qty {
                let prev_booked = order.booked_baseline();
                let valid_price = probe_avg_price.filter(|p| p.is_finite() && *p > 0.0);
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
                if order.traded_qty > 0 && order.traded_qty % lot_i64 != 0 {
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
                let valid_price = probe_avg_price.filter(|p| p.is_finite() && *p > 0.0);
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
            if new_qty > 0 && new_qty % lot_i64 != 0 {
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

/// Computes the incremental slice fill price from cumulative broker VWAPs.
///
/// Rejects non-finite or non-positive `wire_avg_price` outright (`None`).
/// Short-circuits first fills (`old_qty <= 0`) directly to `wire_avg_price`
/// so extreme prices (e.g. `1e308`) never overflow `new_qty * wire_avg_price`.
/// When prior fills exist (`old_qty > 0`) but `old_avg` is missing, `<= 0.0`,
/// or non-finite (e.g. after safety-snapshot restore), falls back directly to
/// `wire_avg_price` (`used_fallback = true`) instead of substituting `0.0`
/// (which would fabricate an inflated `(new_qty / qty_delta)x` slice price).
/// When 2-decimal-place broker VWAP rounding makes
/// `(new_qty * wire_avg - old_qty * old_avg) <= 0.0` on a subsequent partial
/// slice despite a positive finite `wire_avg_price`, falls back to
/// `wire_avg_price` so valid partial fills are never silently dropped.
pub(super) fn resolve_fill_delta_price(
    old_qty: i64,
    old_avg: f64,
    new_qty: i64,
    wire_avg_price: f64,
    qty_delta: i64,
) -> Option<(f64, bool)> {
    if !wire_avg_price.is_finite() || wire_avg_price <= 0.0 || qty_delta <= 0 {
        return None;
    }
    if old_qty <= 0 {
        return Some((wire_avg_price, false));
    }
    if !old_avg.is_finite() || old_avg <= 0.0 {
        return Some((wire_avg_price, true));
    }
    let delta_value = (new_qty as f64) * wire_avg_price - (old_qty as f64) * old_avg;
    let delta_price = delta_value / (qty_delta as f64);
    if delta_price.is_finite() && delta_price > 0.0 {
        Some((delta_price, false))
    } else {
        Some((wire_avg_price, true))
    }
}

/// Resolves the effective average fill price from a Dhan REST order payload,
/// falling back to finite positive `traded_price` when `average_traded_price`
/// is non-finite or `<= 0.0`.
pub(super) fn resolve_dhan_avg_price(average_traded_price: f64, traded_price: f64) -> f64 {
    if average_traded_price.is_finite() && average_traded_price > 0.0 {
        average_traded_price
    } else if traded_price.is_finite() && traded_price > 0.0 {
        traded_price
    } else {
        average_traded_price
    }
}

/// Rejects `lot_size == 0` (prevents SafetyStateWriter checkpoint poisoning)
/// and expired derivative contracts against IST date.
pub(super) fn validate_place_lot_size_and_expiry(
    security_id: u64,
    lot_size: u32,
    expiry_date: Option<chrono::NaiveDate>,
) -> Result<(), OmsError> {
    if lot_size == 0 {
        return Err(OmsError::RiskRejected {
            reason: "order lot_size must be positive, got 0".to_owned(),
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
            validate_place_lot_size_and_expiry(13, 0, None),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(validate_place_lot_size_and_expiry(13, 25, None).is_ok());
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
            let skipped = apply_reconcile_update(&mut guard, &bad_terminal, 100, false);
            assert!(!skipped);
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
            let skipped = apply_reconcile_update(&mut guard, &bad_non_terminal, 200, false);
            assert!(!skipped);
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
            let skipped =
                apply_reconcile_update(&mut guard, &updates[0], 1_000, invalid.contains("ORD-C"));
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
}
