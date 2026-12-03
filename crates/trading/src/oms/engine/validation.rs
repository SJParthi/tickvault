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
/// safety checkpoint halted the engine.
pub(super) fn refuse_corrupt_state_halt(cause: Option<&'static str>) -> Result<(), OmsError> {
    if cause == Some("CORRUPT_STATE") {
        return Err(OmsError::OrderPathHalted {
            cause: "CORRUPT_STATE",
        });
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
/// and finite; malformed broker values trigger `needs_reconciliation` instead
/// of corrupting tracked order state.
pub(super) fn verify_fill_is_sane(
    current_traded_qty: i64,
    new_traded_qty: i64,
    avg_price: Option<f64>,
) -> bool {
    new_traded_qty >= 0
        && new_traded_qty >= current_traded_qty
        && avg_price.is_none_or(|p| p.is_finite() && p >= 0.0)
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
    }
}
