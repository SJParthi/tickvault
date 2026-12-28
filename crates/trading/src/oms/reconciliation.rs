//! Order reconciliation — syncs OMS state with Dhan REST API.
//!
//! Runs on:
//! - Order update WebSocket reconnect
//! - OMS startup (seed state from today's orders)
//! - Periodic checks (configurable)
//!
//! Mismatches trigger ERROR-level logs (which route to Telegram alerts).

use std::collections::HashMap;

use tracing::{error, info, warn};

use tickvault_common::order_types::OrderStatus;

use super::state_machine::{
    UNKNOWN_ORDER_STATUS_COUNTER, UNKNOWN_STATUS_LOG_MAX_CHARS, parse_order_status,
};
use super::types::{DhanOrderResponse, ManagedOrder, ReconciliationReport};

/// A single correction to apply from reconciliation.
///
/// Carries status and fill data so the engine can sync everything in one pass.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconciliationUpdate {
    pub order_id: String,
    pub status: OrderStatus,
    pub traded_qty: i64,
    pub avg_traded_price: f64,
}

/// Half a paise, in rupees — the price-equality tolerance for reconciliation.
///
/// NSE's smallest tick is 0.05 (five paise), so two prices closer than half a
/// paise are the same price by any market definition, while float
/// representation noise on realistic prices is orders of magnitude smaller.
const PRICE_EQ_TOLERANCE_RUPEES: f64 = 0.005;

/// True when two prices are equal within [`PRICE_EQ_TOLERANCE_RUPEES`].
///
/// # Why not `f64::EPSILON`
///
/// `f64::EPSILON` (2.2e-16) is the gap between 1.0 and the next f64 — NOT a
/// general tolerance. At a price of ~100.0 the actual ULP is ~1.4e-14, roughly
/// 64x larger, so an absolute `f64::EPSILON` comparison is indistinguishable
/// from `!=` and flags every decimal-parse difference as a fill mismatch.
///
/// Non-finite inputs are never "equal" — a NaN price is a data fault and must
/// surface as a mismatch, not be silently accepted.
#[must_use]
pub fn prices_equal_within_paise(a: f64, b: f64) -> bool {
    if !a.is_finite() || !b.is_finite() {
        return false;
    }
    (a - b).abs() <= PRICE_EQ_TOLERANCE_RUPEES
}

/// Reconciles OMS order state against orders fetched from the Dhan REST API.
///
/// # Arguments
/// * `oms_orders` — Current OMS order state (keyed by order_id).
/// * `dhan_orders` — Orders fetched from `GET /v2/orders`.
///
/// # Returns
/// A `ReconciliationReport` with mismatch details, plus a list of
/// corrections to apply (status + fill data).
///
/// # Side Effects
/// Logs ERROR for each mismatch (triggers Telegram alert via tracing).
pub fn reconcile_orders<K, S>(
    oms_orders: &HashMap<K, ManagedOrder, S>,
    dhan_orders: &[DhanOrderResponse],
) -> (ReconciliationReport, Vec<ReconciliationUpdate>)
where
    // Generic over the key so the OMS book (`Arc<str>` keys since
    // 2026-11-23, audit plan PR6) and plain `String` maps both work.
    K: std::borrow::Borrow<str> + std::hash::Hash + Eq + std::fmt::Display,
    S: std::hash::BuildHasher,
{
    let empty_aliases: HashMap<String, String> = HashMap::new();
    reconcile_orders_with_aliases(oms_orders, &empty_aliases, dhan_orders)
}

/// Reconciles OMS orders against Dhan REST orders, resolving reassigned broker
/// `order_no` aliases in both forward and reverse passes so aliased orders are
/// neither reported as missing-from-OMS nor flagged as false ghost orders.
pub fn reconcile_orders_with_aliases<K, S, A>(
    oms_orders: &HashMap<K, ManagedOrder, S>,
    order_no_aliases: &HashMap<String, String, A>,
    dhan_orders: &[DhanOrderResponse],
) -> (ReconciliationReport, Vec<ReconciliationUpdate>)
where
    K: std::borrow::Borrow<str> + std::hash::Hash + Eq + std::fmt::Display,
    S: std::hash::BuildHasher,
    A: std::hash::BuildHasher,
{
    reconcile_orders_with_active_aliases(
        oms_orders,
        oms_orders
            .iter()
            .filter(|(_, o)| !o.is_terminal())
            .map(|(k, o)| (k.borrow(), o)),
        order_no_aliases,
        dhan_orders,
    )
}

fn resolve_canonical_id<'a, K, S, A>(
    raw_id: &'a str,
    oms_orders: &HashMap<K, ManagedOrder, S>,
    order_no_aliases: &'a HashMap<String, String, A>,
) -> &'a str
where
    K: std::borrow::Borrow<str> + std::hash::Hash + Eq,
    S: std::hash::BuildHasher,
    A: std::hash::BuildHasher,
{
    let mut current = raw_id;
    for _ in 0..4 {
        if oms_orders.contains_key(current) {
            return current;
        }
        match order_no_aliases.get(current) {
            Some(next) if next.as_str() != current => current = next.as_str(),
            _ => return current,
        }
    }
    current
}

const fn status_progress_rank(status: OrderStatus) -> u8 {
    match status {
        OrderStatus::Transit => 0,
        OrderStatus::Pending => 1,
        OrderStatus::Confirmed => 2,
        OrderStatus::Triggered => 3,
        OrderStatus::PartTraded => 4,
        OrderStatus::Rejected | OrderStatus::Cancelled | OrderStatus::Expired => 5,
        OrderStatus::Traded => 6,
        OrderStatus::Closed => 7,
    }
}

fn resolve_broker_avg_price(dhan_order: &DhanOrderResponse) -> f64 {
    let max_price = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
    if dhan_order.average_traded_price.is_finite()
        && dhan_order.average_traded_price > 0.0
        && dhan_order.average_traded_price <= max_price
    {
        dhan_order.average_traded_price
    } else if dhan_order.traded_price.is_finite()
        && dhan_order.traded_price > 0.0
        && dhan_order.traded_price <= max_price
    {
        dhan_order.traded_price
    } else {
        dhan_order.average_traded_price
    }
}

/// Reconciles OMS orders against Dhan REST orders using a pre-indexed
/// active-order iterator for the reverse ghost-order check: O(B + A) instead
/// of O(B + N), avoiding full-book scans across accumulated terminal day orders.
pub fn reconcile_orders_with_active_aliases<'a, K, S, A, I>(
    oms_orders: &HashMap<K, ManagedOrder, S>,
    active_orders: I,
    order_no_aliases: &HashMap<String, String, A>,
    dhan_orders: &[DhanOrderResponse],
) -> (ReconciliationReport, Vec<ReconciliationUpdate>)
where
    K: std::borrow::Borrow<str> + std::hash::Hash + Eq + std::fmt::Display,
    S: std::hash::BuildHasher,
    A: std::hash::BuildHasher,
    I: IntoIterator<Item = (&'a str, &'a ManagedOrder)>,
{
    let mut report = ReconciliationReport::default();
    let mut updates: Vec<ReconciliationUpdate> = Vec::new();
    let mut dhan_canonical_ids: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(dhan_orders.len());

    // Deduplicate broker rows by `canonical_id` (resolving aliases cleanly)
    // so duplicate or aliased rows for the same order are counted once in the
    // report and never emit conflicting duplicate updates.
    struct DedupRow<'d> {
        canonical_id: &'d str,
        raw_order_id: &'d str,
        status: OrderStatus,
        traded_qty: i64,
        avg_price: f64,
    }
    let mut deduped: Vec<DedupRow<'_>> = Vec::with_capacity(dhan_orders.len());
    let mut index_by_canonical: HashMap<&str, usize> = HashMap::with_capacity(dhan_orders.len());

    for dhan_order in dhan_orders {
        let canonical_id =
            resolve_canonical_id(dhan_order.order_id.as_str(), oms_orders, order_no_aliases);
        dhan_canonical_ids.insert(canonical_id);

        let dhan_status = match parse_order_status(&dhan_order.order_status) {
            Some(status) => status,
            None => {
                // AUDIT INP-7 (2026-10-11): coded and counted. Still a skip:
                // the reconcile has no order of its own to flag here. Coded
                // OMS-GAP-02 because the rule for this skip lives under the
                // reconciliation gap; that code has no CloudWatch filter.
                metrics::counter!(UNKNOWN_ORDER_STATUS_COUNTER).increment(1);
                let shown_status: String = dhan_order
                    .order_status
                    .chars()
                    .take(UNKNOWN_STATUS_LOG_MAX_CHARS)
                    .collect();
                warn!(
                    code = tickvault_common::error_code::ErrorCode::OmsGapReconciliation
                        .code_str(),
                    source = "unknown_status_rest",
                    order_id = %dhan_order.order_id,
                    status = %shown_status,
                    "unknown order status from Dhan REST API — skipping"
                );
                continue;
            }
        };

        // Dhan's `GET /v2/orders` REST payload populates `filledQty`
        // (`filled_qty`), whereas `tradedQuantity` (`traded_quantity`) may
        // default to 0; mirror `oms/engine.rs` by taking the max and clamping
        // malformed negative quantities to 0.
        let dhan_traded_qty = dhan_order.filled_qty.max(dhan_order.traded_quantity).max(0);
        let dhan_avg_price = resolve_broker_avg_price(dhan_order);

        if let Some(&idx) = index_by_canonical.get(canonical_id) {
            let existing = &mut deduped[idx];
            warn!(
                code = tickvault_common::error_code::ErrorCode::OmsGapReconciliation.code_str(),
                canonical_id = %canonical_id,
                raw_order_id = %dhan_order.order_id,
                existing_status = %existing.status.as_str(),
                incoming_status = %dhan_status.as_str(),
                existing_qty = existing.traded_qty,
                incoming_qty = dhan_traded_qty,
                "duplicate broker rows resolved to the same canonical order ID — deduplicating"
            );
            let existing_rank = status_progress_rank(existing.status);
            let incoming_rank = status_progress_rank(dhan_status);
            let max_price = crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
            let incoming_price_ok = dhan_avg_price.is_finite()
                && dhan_avg_price <= max_price
                && (dhan_avg_price > 0.0 || (dhan_traded_qty == 0 && dhan_avg_price == 0.0));
            let existing_price_ok = existing.avg_price.is_finite()
                && existing.avg_price <= max_price
                && (existing.avg_price > 0.0
                    || (existing.traded_qty == 0 && existing.avg_price == 0.0));
            // Total preorder: a valid filled row (`qty > 0 && price_ok`) is
            // never overwritten by a higher-qty invalid-price duplicate, while
            // an invalid-price filled row still surfaces over an unfilled row.
            let incoming_valid_fill = dhan_traded_qty > 0 && incoming_price_ok;
            let existing_valid_fill = existing.traded_qty > 0 && existing_price_ok;
            let incoming_key = (
                incoming_valid_fill,
                dhan_traded_qty,
                incoming_rank,
                incoming_price_ok,
            );
            let existing_key = (
                existing_valid_fill,
                existing.traded_qty,
                existing_rank,
                existing_price_ok,
            );
            let take_incoming = incoming_key >= existing_key;
            if take_incoming {
                existing.raw_order_id = dhan_order.order_id.as_str();
                existing.status = dhan_status;
                existing.traded_qty = dhan_traded_qty;
                existing.avg_price = dhan_avg_price;
            }
        } else {
            let idx = deduped.len();
            index_by_canonical.insert(canonical_id, idx);
            deduped.push(DedupRow {
                canonical_id,
                raw_order_id: dhan_order.order_id.as_str(),
                status: dhan_status,
                traded_qty: dhan_traded_qty,
                avg_price: dhan_avg_price,
            });
        }
    }

    for row in deduped {
        report.total_checked = report.total_checked.saturating_add(1);

        match oms_orders.get(row.canonical_id) {
            Some(oms_order) => {
                let status_mismatch = oms_order.status != row.status;
                // 2026-08-07 (red-team finding #6): compare prices in paise
                // rather than absolute `f64::EPSILON`.
                let fill_mismatch = oms_order.traded_qty != row.traded_qty
                    || !prices_equal_within_paise(oms_order.avg_traded_price, row.avg_price);

                if status_mismatch || fill_mismatch {
                    // OMS-GAP-02: order book divergence between local + Dhan
                    // (status divergence, traded_qty divergence, or >0.5 paise
                    // average traded price divergence).
                    error!(
                        code = tickvault_common::error_code::ErrorCode::OmsGapReconciliation
                            .code_str(),
                        severity = tickvault_common::error_code::ErrorCode::OmsGapReconciliation
                            .severity()
                            .as_str(),
                        order_id = %row.canonical_id,
                        status_mismatch,
                        fill_mismatch,
                        oms_status = %oms_order.status.as_str(),
                        dhan_status = %row.status.as_str(),
                        oms_traded_qty = oms_order.traded_qty,
                        dhan_traded_qty = row.traded_qty,
                        oms_avg_price = oms_order.avg_traded_price,
                        dhan_avg_price = row.avg_price,
                        "RECONCILIATION MISMATCH — OMS and Dhan disagree on order state or fills"
                    );
                    report.mismatches_found = report.mismatches_found.saturating_add(1);
                    report
                        .mismatched_order_ids
                        .push(row.canonical_id.to_owned());
                    updates.push(ReconciliationUpdate {
                        order_id: row.canonical_id.to_owned(),
                        status: row.status,
                        traded_qty: row.traded_qty,
                        avg_traded_price: row.avg_price,
                    });
                }
            }
            None => {
                // Order exists on Dhan but not in OMS — may have been placed
                // before this OMS instance started, or missed during a gap.
                warn!(
                    order_id = %row.raw_order_id,
                    status = %row.status.as_str(),
                    "order found on Dhan but missing from OMS"
                );
                report.missing_from_oms = report.missing_from_oms.saturating_add(1);
            }
        }
    }

    // Reverse check: walk ONLY the active (non-terminal) orders — O(A) instead
    // of scanning accumulated terminal day orders.
    let mut seen_active: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (order_id, oms_order) in active_orders {
        let canonical_active = resolve_canonical_id(order_id, oms_orders, order_no_aliases);
        if !seen_active.insert(canonical_active) {
            continue;
        }
        if !oms_order.is_terminal() && !dhan_canonical_ids.contains(canonical_active) {
            warn!(
                order_id = %canonical_active,
                oms_status = %oms_order.status.as_str(),
                "GHOST ORDER — OMS has non-terminal order not found on Dhan"
            );
            report.missing_from_dhan = report.missing_from_dhan.saturating_add(1);
        }
    }

    if report.mismatches_found > 0 || report.missing_from_dhan > 0 {
        // OMS-GAP-02: reconciliation pass uncovered divergence(s).
        error!(
            code = tickvault_common::error_code::ErrorCode::OmsGapReconciliation.code_str(),
            severity = tickvault_common::error_code::ErrorCode::OmsGapReconciliation
                .severity()
                .as_str(),
            mismatches = report.mismatches_found,
            missing_from_dhan = report.missing_from_dhan,
            total_checked = report.total_checked,
            "OMS-GAP-02: RECONCILIATION COMPLETE — issues found (see above for details)"
        );
    } else if report.missing_from_oms > 0 {
        // Never "no mismatches" (2026-12-24): one of these can be our own order
        // whose reply was lost. Not an `error!`: an order placed by hand in the
        // same account lands here at every pass.
        warn!(
            total_checked = report.total_checked,
            missing_from_oms = report.missing_from_oms,
            "reconciliation complete — Dhan lists orders this process does not know"
        );
    } else {
        info!(
            total_checked = report.total_checked,
            "reconciliation complete — no mismatches"
        );
    }

    (report, updates)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::order_types::{OrderType, OrderValidity, ProductType, TransactionType};

    fn make_managed_order(order_id: &str, status: OrderStatus) -> ManagedOrder {
        ManagedOrder {
            order_id: order_id.to_owned(),
            correlation_id: "corr-1".to_owned(),
            security_id: 100,
            exchange_segment: tickvault_common::types::ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 50,
            price: 100.0,
            trigger_price: 0.0,
            status,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 25,
            created_at_us: 0,
            updated_at_us: 0,
            needs_reconciliation: false,
            modification_count: 0,
        }
    }

    fn make_dhan_order(order_id: &str, status: &str) -> DhanOrderResponse {
        DhanOrderResponse {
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
            traded_quantity: 0,
            traded_price: 0.0,
            remaining_quantity: 0,
            filled_qty: 0,
            average_traded_price: 0.0,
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
    fn no_orders_no_mismatches() {
        let oms: HashMap<String, ManagedOrder> = HashMap::new();
        let dhan: Vec<DhanOrderResponse> = vec![];
        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 0);
        assert_eq!(report.mismatches_found, 0);
        assert!(updates.is_empty());
    }

    #[test]
    fn matching_status_no_mismatch() {
        let mut oms = HashMap::new();
        oms.insert("1".to_owned(), make_managed_order("1", OrderStatus::Traded));
        let dhan = vec![make_dhan_order("1", "TRADED")];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 1);
        assert_eq!(report.mismatches_found, 0);
        assert!(updates.is_empty());
    }

    #[test]
    fn status_mismatch_detected() {
        let mut oms = HashMap::new();
        oms.insert(
            "1".to_owned(),
            make_managed_order("1", OrderStatus::Pending),
        );
        let dhan = vec![make_dhan_order("1", "TRADED")];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.mismatches_found, 1);
        assert_eq!(report.mismatched_order_ids, vec!["1"]);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].order_id, "1");
        assert_eq!(updates[0].status, OrderStatus::Traded);
    }

    #[test]
    fn missing_from_oms_detected() {
        let oms: HashMap<String, ManagedOrder> = HashMap::new();
        let dhan = vec![make_dhan_order("999", "CONFIRMED")];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.missing_from_oms, 1);
        assert_eq!(report.mismatches_found, 0);
        assert!(updates.is_empty());
    }

    #[test]
    fn unknown_dhan_status_skipped() {
        let mut oms = HashMap::new();
        oms.insert(
            "1".to_owned(),
            make_managed_order("1", OrderStatus::Transit),
        );
        let dhan = vec![make_dhan_order("1", "UNKNOWN_STATUS")];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 0); // skipped, not counted
        assert!(updates.is_empty());
    }

    #[test]
    fn fill_data_mismatch_generates_update() {
        let mut oms = HashMap::new();
        let mut order = make_managed_order("1", OrderStatus::Traded);
        order.traded_qty = 25; // OMS thinks 25 filled
        order.avg_traded_price = 100.0;
        oms.insert("1".to_owned(), order);

        let mut dhan = make_dhan_order("1", "TRADED");
        dhan.traded_quantity = 50; // Dhan says 50 filled
        dhan.average_traded_price = 102.5;
        let dhan = vec![dhan];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.mismatches_found, 1); // fill divergence is a real mismatch
        assert_eq!(report.mismatched_order_ids, vec!["1"]);
        assert_eq!(updates.len(), 1); // fill data mismatch triggers update
        assert_eq!(updates[0].traded_qty, 50);
        assert!((updates[0].avg_traded_price - 102.5).abs() < f64::EPSILON);
    }

    #[test]
    fn ghost_order_detected() {
        let mut oms = HashMap::new();
        // Non-terminal order in OMS but not in Dhan response = ghost
        oms.insert(
            "ghost-1".to_owned(),
            make_managed_order("ghost-1", OrderStatus::Confirmed),
        );
        // Terminal order in OMS but not in Dhan response = OK (already done)
        oms.insert(
            "done-1".to_owned(),
            make_managed_order("done-1", OrderStatus::Traded),
        );
        let dhan: Vec<DhanOrderResponse> = vec![];

        let (report, _updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.missing_from_dhan, 1); // only the non-terminal one
    }

    #[test]
    fn multiple_orders_mixed() {
        let mut oms = HashMap::new();
        oms.insert(
            "1".to_owned(),
            make_managed_order("1", OrderStatus::Confirmed),
        );
        oms.insert("2".to_owned(), make_managed_order("2", OrderStatus::Traded));

        let dhan = vec![
            make_dhan_order("1", "TRADED"),  // mismatch
            make_dhan_order("2", "TRADED"),  // match
            make_dhan_order("3", "PENDING"), // missing from OMS
        ];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 3);
        assert_eq!(report.mismatches_found, 1);
        assert_eq!(report.missing_from_oms, 1);
        assert_eq!(report.missing_from_dhan, 0); // both OMS orders appear in Dhan
        assert_eq!(updates.len(), 1);
    }

    // -----------------------------------------------------------------------
    // Edge cases: epsilon boundary, combined mismatches, unknown status count
    // -----------------------------------------------------------------------

    #[test]
    fn test_prices_equal_within_paise_is_a_real_tolerance_not_bitwise_equality() {
        // REGRESSION 2026-08-07 (red-team finding #6): the previous test was
        // VACUOUS. It asserted that `100.0 + f64::EPSILON` does not trip the
        // comparison — but `100.0 + f64::EPSILON == 100.0` is EXACTLY TRUE in
        // f64 (EPSILON is the ULP at 1.0, ~64x smaller than the ULP at 100.0),
        // so the "boundary" value it constructed was just 100.0. The test
        // passed no matter what the comparison did.
        //
        // These assertions are non-vacuous: each pair is a genuinely DIFFERENT
        // f64 from the other.
        assert_ne!(
            100.0_f64.to_bits(),
            100.000_1_f64.to_bits(),
            "precondition: the sub-paise probe must be a distinct f64"
        );

        // Sub-paise differences (real decimal-parse noise) are EQUAL.
        assert!(prices_equal_within_paise(100.0, 100.000_1));
        assert!(prices_equal_within_paise(100.0, 99.999_9));
        assert!(prices_equal_within_paise(23_925.65, 23_925.650_390_625));

        // A real one-paise difference is a MISMATCH.
        assert!(!prices_equal_within_paise(100.0, 100.01));
        // Exactly at the tolerance is equal; just past it is not.
        assert!(prices_equal_within_paise(100.0, 100.005));
        assert!(!prices_equal_within_paise(100.0, 100.006));

        // Non-finite is never equal — a NaN price must surface, not be absorbed.
        assert!(!prices_equal_within_paise(f64::NAN, 100.0));
        assert!(!prices_equal_within_paise(100.0, f64::NAN));
        assert!(!prices_equal_within_paise(f64::INFINITY, f64::INFINITY));
    }

    #[test]
    fn sub_paise_price_difference_does_not_emit_a_fill_update() {
        // End-to-end: the old absolute-EPSILON comparison emitted a spurious
        // update here; the paise tolerance does not.
        let mut oms = HashMap::new();
        let mut order = make_managed_order("1", OrderStatus::Traded);
        order.avg_traded_price = 100.0;
        oms.insert("1".to_owned(), order);

        let mut dhan = make_dhan_order("1", "TRADED");
        dhan.average_traded_price = 100.000_1; // a distinct f64, sub-paise apart
        let dhan = vec![dhan];

        let (_report, updates) = reconcile_orders(&oms, &dhan);
        assert!(
            updates.is_empty(),
            "a sub-paise decimal-parse difference must not be a fill mismatch"
        );
    }

    #[test]
    fn price_beyond_epsilon_triggers_fill_update() {
        let mut oms = HashMap::new();
        let mut order = make_managed_order("1", OrderStatus::Traded);
        order.avg_traded_price = 100.0;
        oms.insert("1".to_owned(), order);

        let mut dhan = make_dhan_order("1", "TRADED");
        // Use a clearly-different price that exceeds EPSILON tolerance
        dhan.average_traded_price = 100.5;
        let dhan = vec![dhan];

        let (_report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(updates.len(), 1, "price difference should trigger update");
    }

    #[test]
    fn status_and_fill_mismatch_on_same_order() {
        let mut oms = HashMap::new();
        let mut order = make_managed_order("1", OrderStatus::Pending);
        order.traded_qty = 0;
        oms.insert("1".to_owned(), order);

        let mut dhan = make_dhan_order("1", "TRADED");
        dhan.traded_quantity = 50;
        dhan.average_traded_price = 99.5;
        let dhan = vec![dhan];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.mismatches_found, 1);
        // Both status and fill mismatch → single update with both corrections
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].status, OrderStatus::Traded);
        assert_eq!(updates[0].traded_qty, 50);
    }

    #[test]
    fn unknown_status_not_counted_in_total_checked() {
        // OMS-GAP-02: Unknown Dhan status → skip, NOT counted in total_checked
        let oms: HashMap<String, ManagedOrder> = HashMap::new();
        let dhan = vec![
            make_dhan_order("1", "GIBBERISH"),
            make_dhan_order("2", "TRADED"),
        ];
        let (report, _) = reconcile_orders(&oms, &dhan);
        // Only the TRADED order is counted (GIBBERISH skipped)
        assert_eq!(report.total_checked, 1);
    }

    #[test]
    fn all_unknown_statuses_yields_zero_checked() {
        let oms: HashMap<String, ManagedOrder> = HashMap::new();
        let dhan = vec![
            make_dhan_order("1", "UNKNOWN_1"),
            make_dhan_order("2", "UNKNOWN_2"),
        ];
        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 0);
        assert!(updates.is_empty());
    }

    #[test]
    fn terminal_oms_order_missing_from_dhan_not_ghost() {
        // Terminal (Traded, Rejected, Cancelled, Expired) orders missing from
        // Dhan response should NOT count as ghost orders.
        let mut oms = HashMap::new();
        oms.insert(
            "t1".to_owned(),
            make_managed_order("t1", OrderStatus::Traded),
        );
        oms.insert(
            "t2".to_owned(),
            make_managed_order("t2", OrderStatus::Rejected),
        );
        oms.insert(
            "t3".to_owned(),
            make_managed_order("t3", OrderStatus::Cancelled),
        );
        oms.insert(
            "t4".to_owned(),
            make_managed_order("t4", OrderStatus::Expired),
        );
        let dhan: Vec<DhanOrderResponse> = vec![];

        let (report, _) = reconcile_orders(&oms, &dhan);
        assert_eq!(
            report.missing_from_dhan, 0,
            "terminal orders should not be flagged as ghosts"
        );
    }

    #[test]
    fn reconciliation_report_default_all_zeros() {
        let report = ReconciliationReport::default();
        assert_eq!(report.total_checked, 0);
        assert_eq!(report.mismatches_found, 0);
        assert_eq!(report.missing_from_oms, 0);
        assert_eq!(report.missing_from_dhan, 0);
        assert!(report.mismatched_order_ids.is_empty());
    }

    // -----------------------------------------------------------------------
    // Unknown Dhan status handling: skip, don't panic
    // -----------------------------------------------------------------------

    #[test]
    fn multiple_unknown_statuses_mixed_with_known() {
        let mut oms = HashMap::new();
        oms.insert(
            "1".to_owned(),
            make_managed_order("1", OrderStatus::Pending),
        );
        oms.insert(
            "2".to_owned(),
            make_managed_order("2", OrderStatus::Confirmed),
        );

        let dhan = vec![
            make_dhan_order("1", "BIZARRE_STATUS"),  // unknown → skip
            make_dhan_order("2", "TRADED"),          // known → mismatch
            make_dhan_order("3", "ANOTHER_UNKNOWN"), // unknown → skip
            make_dhan_order("4", "PENDING"),         // known → missing from OMS
        ];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        // Only "2" and "4" are counted (unknown statuses skipped)
        assert_eq!(report.total_checked, 2);
        assert_eq!(report.mismatches_found, 1); // order "2" Confirmed→Traded
        assert_eq!(report.missing_from_oms, 1); // order "4" not in OMS
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].order_id, "2");
    }

    // -----------------------------------------------------------------------
    // Ghost order detection: multiple non-terminal states
    // -----------------------------------------------------------------------

    #[test]
    fn ghost_orders_detected_for_all_non_terminal_states() {
        let mut oms = HashMap::new();
        // All non-terminal states missing from Dhan should be flagged as ghosts
        oms.insert(
            "t".to_owned(),
            make_managed_order("t", OrderStatus::Transit),
        );
        oms.insert(
            "p".to_owned(),
            make_managed_order("p", OrderStatus::Pending),
        );
        oms.insert(
            "c".to_owned(),
            make_managed_order("c", OrderStatus::Confirmed),
        );
        oms.insert(
            "pt".to_owned(),
            make_managed_order("pt", OrderStatus::PartTraded),
        );

        let dhan: Vec<DhanOrderResponse> = vec![];

        let (report, _) = reconcile_orders(&oms, &dhan);
        assert_eq!(
            report.missing_from_dhan, 4,
            "all 4 non-terminal orders should be detected as ghosts"
        );
    }

    #[test]
    fn ghost_detection_excludes_expired_orders() {
        let mut oms = HashMap::new();
        oms.insert(
            "e1".to_owned(),
            make_managed_order("e1", OrderStatus::Expired),
        );
        let dhan: Vec<DhanOrderResponse> = vec![];

        let (report, _) = reconcile_orders(&oms, &dhan);
        assert_eq!(
            report.missing_from_dhan, 0,
            "Expired is terminal — must not be flagged as ghost"
        );
    }

    // -----------------------------------------------------------------------
    // Missing-from-OMS warnings: Dhan has orders we don't
    // -----------------------------------------------------------------------

    #[test]
    fn multiple_orders_missing_from_oms() {
        let oms: HashMap<String, ManagedOrder> = HashMap::new();
        let dhan = vec![
            make_dhan_order("A", "PENDING"),
            make_dhan_order("B", "TRADED"),
            make_dhan_order("C", "CANCELLED"),
        ];

        let (report, _) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 3);
        assert_eq!(report.missing_from_oms, 3);
        assert_eq!(report.mismatches_found, 0);
    }

    // -----------------------------------------------------------------------
    // Fill-only mismatch (no status mismatch, only qty differs)
    // -----------------------------------------------------------------------

    #[test]
    fn qty_mismatch_only_generates_update_no_status_mismatch() {
        let mut oms = HashMap::new();
        let mut order = make_managed_order("1", OrderStatus::PartTraded);
        order.traded_qty = 10;
        order.avg_traded_price = 100.0;
        oms.insert("1".to_owned(), order);

        let mut dhan = make_dhan_order("1", "PART_TRADED");
        dhan.traded_quantity = 25; // qty differs
        dhan.average_traded_price = 100.0; // price same
        let dhan = vec![dhan];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(
            report.mismatches_found, 1,
            "qty divergence counts as a reconciliation mismatch"
        );
        assert_eq!(report.mismatched_order_ids, vec!["1"]);
        assert_eq!(updates.len(), 1, "qty mismatch should generate an update");
        assert_eq!(updates[0].traded_qty, 25);
    }

    // -----------------------------------------------------------------------
    // Ghost + mismatch in same reconciliation pass
    // -----------------------------------------------------------------------

    #[test]
    fn ghost_and_mismatch_in_same_pass() {
        let mut oms = HashMap::new();
        oms.insert(
            "1".to_owned(),
            make_managed_order("1", OrderStatus::Pending),
        );
        // "2" is non-terminal in OMS but NOT in Dhan → ghost
        oms.insert(
            "2".to_owned(),
            make_managed_order("2", OrderStatus::Confirmed),
        );

        // Only "1" appears in Dhan, with mismatched status
        let dhan = vec![make_dhan_order("1", "TRADED")];

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 1);
        assert_eq!(report.mismatches_found, 1);
        assert_eq!(report.missing_from_dhan, 1); // ghost "2"
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].order_id, "1");
    }

    // -----------------------------------------------------------------------
    // ReconciliationUpdate clone and eq
    // -----------------------------------------------------------------------

    #[test]
    fn reconciliation_update_clone_preserves_fields() {
        let update = ReconciliationUpdate {
            order_id: "ORD-1".to_owned(),
            status: OrderStatus::Traded,
            traded_qty: 50,
            avg_traded_price: 245.50,
        };

        let cloned = update.clone();
        assert_eq!(update, cloned);
        assert_eq!(cloned.order_id, "ORD-1");
        assert_eq!(cloned.status, OrderStatus::Traded);
        assert_eq!(cloned.traded_qty, 50);
        assert!((cloned.avg_traded_price - 245.50).abs() < f64::EPSILON);
    }

    // -----------------------------------------------------------------------
    // Large-scale reconciliation
    // -----------------------------------------------------------------------

    #[test]
    fn reconcile_many_orders_all_matching() {
        let mut oms = HashMap::new();
        let mut dhan = vec![];

        for i in 0..50_u32 {
            let id = format!("ORD-{i}");
            oms.insert(id.clone(), make_managed_order(&id, OrderStatus::Traded));
            dhan.push(make_dhan_order(&id, "TRADED"));
        }

        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.total_checked, 50);
        assert_eq!(report.mismatches_found, 0);
        assert_eq!(report.missing_from_oms, 0);
        assert_eq!(report.missing_from_dhan, 0);
        assert!(updates.is_empty());
    }

    // -----------------------------------------------------------------------
    // Tracing subscriber — forces field evaluation in error!/warn!/info! macros
    // -----------------------------------------------------------------------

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
    fn status_mismatch_with_tracing_evaluates_error_fields() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let mut oms = HashMap::new();
            oms.insert(
                "1".to_owned(),
                make_managed_order("1", OrderStatus::Pending),
            );
            let dhan = vec![make_dhan_order("1", "TRADED")];

            let (report, updates) = reconcile_orders(&oms, &dhan);
            assert_eq!(report.mismatches_found, 1);
            assert_eq!(updates.len(), 1);
        });
    }

    #[test]
    fn missing_from_oms_with_tracing_evaluates_warn_fields() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let oms: HashMap<String, ManagedOrder> = HashMap::new();
            let dhan = vec![make_dhan_order("999", "CONFIRMED")];

            let (report, _) = reconcile_orders(&oms, &dhan);
            assert_eq!(report.missing_from_oms, 1);
        });
    }

    #[test]
    fn ghost_order_with_tracing_evaluates_warn_fields() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let mut oms = HashMap::new();
            oms.insert(
                "ghost-1".to_owned(),
                make_managed_order("ghost-1", OrderStatus::Confirmed),
            );
            let dhan: Vec<DhanOrderResponse> = vec![];

            let (report, _) = reconcile_orders(&oms, &dhan);
            assert_eq!(report.missing_from_dhan, 1);
        });
    }

    #[test]
    fn combined_mismatches_with_tracing() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let mut oms = HashMap::new();
            oms.insert(
                "1".to_owned(),
                make_managed_order("1", OrderStatus::Confirmed),
            );
            oms.insert(
                "ghost-1".to_owned(),
                make_managed_order("ghost-1", OrderStatus::Pending),
            );
            let dhan = vec![
                make_dhan_order("1", "TRADED"),   // mismatch
                make_dhan_order("99", "PENDING"), // missing from OMS
            ];

            let (report, updates) = reconcile_orders(&oms, &dhan);
            assert_eq!(report.mismatches_found, 1);
            assert_eq!(report.missing_from_oms, 1);
            assert_eq!(report.missing_from_dhan, 1);
            assert_eq!(updates.len(), 1);
        });
    }

    #[test]
    fn reconcile_uses_filled_qty_when_traded_quantity_zero() {
        let mut oms = HashMap::new();
        let mut tracked = make_managed_order("1", OrderStatus::Traded);
        tracked.traded_qty = 50;
        tracked.avg_traded_price = 100.0;
        oms.insert("1".to_owned(), tracked);

        let mut dhan = make_dhan_order("1", "TRADED");
        dhan.traded_quantity = 0;
        dhan.filled_qty = 50;
        dhan.average_traded_price = 100.0;

        let (report, updates) = reconcile_orders(&oms, &[dhan.clone()]);
        assert_eq!(report.mismatches_found, 0);
        assert!(
            updates.is_empty(),
            "matching filled_qty=50 must not emit a zeroing update when traded_quantity=0"
        );

        dhan.filled_qty = 75;
        let (_, updates) = reconcile_orders(&oms, &[dhan]);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].traded_qty, 75);
    }

    #[test]
    fn test_reconcile_orders_with_active_aliases_boundary_empty_and_active_only() {
        let empty_oms: HashMap<String, ManagedOrder> = HashMap::new();
        let empty_aliases: HashMap<String, String> = HashMap::new();
        let (rep, updates) = reconcile_orders_with_active_aliases(
            &empty_oms,
            std::iter::empty::<(&str, &ManagedOrder)>(),
            &empty_aliases,
            &[],
        );
        assert_eq!(rep.total_checked, 0);
        assert_eq!(rep.missing_from_dhan, 0);
        assert!(updates.is_empty());

        let mut oms = HashMap::new();
        for i in 0..100 {
            let id = format!("TERM-{i}");
            oms.insert(id.clone(), make_managed_order(&id, OrderStatus::Traded));
        }
        let active_ghost = make_managed_order("ACT-GHOST", OrderStatus::Pending);
        let active_present = make_managed_order("ACT-OK", OrderStatus::Confirmed);
        oms.insert("ACT-GHOST".to_owned(), active_ghost);
        oms.insert("ACT-OK".to_owned(), active_present);

        let mut aliases = HashMap::new();
        aliases.insert("BROKER-ALIAS-1".to_owned(), "ACT-OK".to_owned());
        let broker = vec![make_dhan_order("BROKER-ALIAS-1", "CONFIRMED")];

        let active_only = [
            ("ACT-GHOST", oms.get("ACT-GHOST").unwrap()),
            ("ACT-OK", oms.get("ACT-OK").unwrap()),
        ];
        let (rep, updates) =
            reconcile_orders_with_active_aliases(&oms, active_only, &aliases, &broker);
        assert_eq!(rep.total_checked, 1);
        assert_eq!(rep.mismatches_found, 0);
        assert_eq!(rep.missing_from_oms, 0);
        assert_eq!(
            rep.missing_from_dhan, 1,
            "only active ghost order should be flagged; terminal day orders skipped"
        );
        assert!(updates.is_empty());
    }

    #[test]
    fn test_wave49_reconcile_alias_hops_unknown_status_duplicate_ranks_and_tracing_coverage() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let mut oms = HashMap::new();
            oms.insert(
                "ORD-RANK".to_owned(),
                make_managed_order("ORD-RANK", OrderStatus::Transit),
            );
            oms.insert(
                "ORD-GHOST".to_owned(),
                make_managed_order("ORD-GHOST", OrderStatus::Pending),
            );

            // 4+-hop alias chain (A0 -> A1 -> A2 -> A3 -> A4 -> A5) exercises the
            // loop-exhaustion return in resolve_canonical_id (L128), plus aliases for
            // duplicate broker rows and duplicate active-order entries.
            let mut aliases = HashMap::new();
            aliases.insert("A0".to_owned(), "A1".to_owned());
            aliases.insert("A1".to_owned(), "A2".to_owned());
            aliases.insert("A2".to_owned(), "A3".to_owned());
            aliases.insert("A3".to_owned(), "A4".to_owned());
            aliases.insert("A4".to_owned(), "A5".to_owned());
            aliases.insert("ALIAS-RANK".to_owned(), "ORD-RANK".to_owned());
            aliases.insert("ALIAS-GHOST".to_owned(), "ORD-GHOST".to_owned());

            assert_eq!(resolve_canonical_id("A0", &oms, &aliases), "A4");

            // Duplicate broker rows stepping through every OrderStatus variant cover all
            // status_progress_rank arms (L131-142) and duplicate dedup warning (L233-242),
            // while an unknown broker status covers L206-220 and A0 covers missing_from_oms.
            let broker = vec![
                make_dhan_order("UNK-1", "MYSTERY_BROKER_STATUS"),
                make_dhan_order("ORD-RANK", "TRANSIT"),
                make_dhan_order("ALIAS-RANK", "PENDING"),
                make_dhan_order("ORD-RANK", "CONFIRMED"),
                make_dhan_order("ALIAS-RANK", "TRIGGERED"),
                make_dhan_order("ORD-RANK", "PART_TRADED"),
                make_dhan_order("ALIAS-RANK", "REJECTED"),
                make_dhan_order("ORD-RANK", "CANCELLED"),
                make_dhan_order("ALIAS-RANK", "EXPIRED"),
                make_dhan_order("ORD-RANK", "TRADED"),
                make_dhan_order("ALIAS-RANK", "CLOSED"),
                make_dhan_order("A0", "CONFIRMED"),
            ];

            // Pass duplicate active entries resolving to the same canonical ghost ID
            // (exercises seen_active dedup at L352-354 and ghost logging at L356-361).
            let ghost_ref = oms.get("ORD-GHOST").expect("tracked ghost");
            let rank_ref = oms.get("ORD-RANK").expect("tracked rank");
            let active = [
                ("ORD-GHOST", ghost_ref),
                ("ALIAS-GHOST", ghost_ref),
                ("ORD-RANK", rank_ref),
            ];

            let (report, updates) =
                reconcile_orders_with_active_aliases(&oms, active, &aliases, &broker);
            assert_eq!(report.total_checked, 2);
            assert_eq!(report.mismatches_found, 1);
            assert_eq!(report.mismatched_order_ids, vec!["ORD-RANK"]);
            assert_eq!(report.missing_from_oms, 1);
            assert_eq!(
                report.missing_from_dhan, 1,
                "duplicate active alias for same ghost order must count once"
            );
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].order_id, "ORD-RANK");
            assert_eq!(updates[0].status, OrderStatus::Closed);

            // Clean reconciliation pass under tracing covers info! path (L387-390).
            let clean_oms: HashMap<String, ManagedOrder> = HashMap::new();
            let (clean_rep, clean_upd) = reconcile_orders(&clean_oms, &[]);
            assert_eq!(clean_rep.total_checked, 0);
            assert!(clean_upd.is_empty());
        });
    }
}
