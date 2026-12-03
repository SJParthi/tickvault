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
