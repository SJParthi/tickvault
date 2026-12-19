//! Cold-path OMS request validation helpers extracted from `engine.rs` to keep
//! `engine.rs` beneath the source-size ratchet ceiling.

use metrics::counter;
use tracing::error;

use tickvault_common::error_code::ErrorCode;

use crate::oms::exit_rules;
use crate::oms::types::OmsError;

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
    })
}

/// Applies a verify-probe fill update to `order`, pushing any newly observed
/// [`super::FillEvent`] to `pending_fills` BEFORE advancing `order.traded_qty`
/// so `RiskEngine` never misses a fill and partial probes without a valid
/// `probe_avg_price` never poison subsequent VWAP delta math.
///
/// Returns `(mutated, flagged_reconcile)` where `mutated` is `true` if
/// `order.traded_qty` or `order.avg_traded_price` changed, and
/// `flagged_reconcile` is `true` if this call rejected the fill and flagged
/// `order.needs_reconciliation`.
pub(super) fn apply_verify_fill_mutation(
    order: &mut super::order_book::OrderMut<'_, '_>,
    verdict: &super::ExecutionVerdict,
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
        _ => (false, false),
    }
}

/// Computes the incremental slice fill price from cumulative broker VWAPs.
///
/// Rejects non-finite or non-positive `wire_avg_price` outright (`None`).
/// Short-circuits first fills (`old_qty == 0`) directly to `wire_avg_price`
/// so extreme prices (e.g. `1e308`) never overflow `new_qty * wire_avg_price`.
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
    if old_qty == 0 {
        return Some((wire_avg_price, false));
    }
    let safe_old_avg = if old_avg.is_finite() && old_avg > 0.0 {
        old_avg
    } else {
        0.0
    };
    let delta_value = (new_qty as f64) * wire_avg_price - (old_qty as f64) * safe_old_avg;
    let delta_price = delta_value / (qty_delta as f64);
    if delta_price.is_finite() && delta_price > 0.0 {
        Some((delta_price, false))
    } else if old_qty > 0 {
        Some((wire_avg_price, true))
    } else {
        None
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
    }

    #[test]
    fn validate_place_lot_size_and_expiry_rejects_zero_lot_size() {
        assert!(matches!(
            validate_place_lot_size_and_expiry(13, 0, None),
            Err(OmsError::RiskRejected { .. })
        ));
        assert!(validate_place_lot_size_and_expiry(13, 25, None).is_ok());
    }
}
