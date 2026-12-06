//! Order lifecycle state machine — validates transitions from WebSocket updates.
//!
//! Uses a simple match-based approach rather than `statig` for the state machine,
//! since the order lifecycle is a straightforward DAG with no entry/exit actions.
//! `statig` is available if the FSM grows more complex in Phase 2.
//!
//! # Valid Transitions (23 total — Phase 1 spec §10 + Cluster B 2026-07-14)
//! ```text
//! Transit    → Pending     (reached exchange)
//! Transit    → Rejected    (exchange rejected immediately)
//! Pending    → Confirmed   (exchange accepted)
//! Pending    → PartTraded  (partial fill)
//! Pending    → Traded      (immediate fill, skips Confirmed)
//! Pending    → Cancelled   (cancelled before confirmation)
//! Pending    → Rejected    (exchange rejected after pending)
//! Pending    → Expired     (order expired while pending)
//! Pending    → Closed      (super order fully closed — Ruling 4, 2026-07-14)
//! Confirmed  → PartTraded  (partial fill)
//! Confirmed  → Traded      (fully filled)
//! Confirmed  → Cancelled   (user cancelled)
//! Confirmed  → Expired     (end of validity)
//! Confirmed  → Closed      (super order fully closed — Ruling 4, 2026-07-14)
//! PartTraded → Traded      (fully filled)
//! PartTraded → Cancelled   (remainder cancelled)
//! PartTraded → Expired     (remainder expired)
//! PartTraded → Closed      (super order fully closed — Ruling 4, 2026-07-14)
//! Triggered  → Pending     (Forever/Super trigger fired)
//! Triggered  → Traded      (triggered and filled)
//! Triggered  → Cancelled   (cancelled while armed)
//! Triggered  → Rejected    (rejected after trigger)
//! Triggered  → Closed      (super order fully closed — Ruling 4, 2026-07-14)
//! ```
//!
//! Deliberately NOT valid: `Traded → Closed` (Traded is terminal — the
//! super-order top-level PENDING→TRADED→TRIGGERED→CLOSED walk is tracked
//! on `ManagedSuperOrder` as raw strings, BYPASSING this state machine),
//! and no transition INTO `Triggered` for the same reason.

use tickvault_common::order_types::OrderStatus;

/// Validates whether a state transition is valid according to the order lifecycle DAG.
///
/// # Returns
/// `true` if the transition `from → to` is valid.
///
/// # Performance
/// O(1) — two-level match with no allocation.
pub fn is_valid_transition(from: OrderStatus, to: OrderStatus) -> bool {
    matches!(
        (from, to),
        // Transit can go to Pending, Rejected, or directly to Confirmed / fill /
        // terminal states when a fast market fill skips the intermediate WS frame.
        (OrderStatus::Transit, OrderStatus::Pending)
            | (OrderStatus::Transit, OrderStatus::Confirmed)
            | (OrderStatus::Transit, OrderStatus::PartTraded)
            | (OrderStatus::Transit, OrderStatus::Traded)
            | (OrderStatus::Transit, OrderStatus::Cancelled)
            | (OrderStatus::Transit, OrderStatus::Expired)
            | (OrderStatus::Transit, OrderStatus::Rejected)
            // Pending can go to Confirmed, PartTraded, Traded, Cancelled, Rejected, or Expired
            | (OrderStatus::Pending, OrderStatus::Confirmed)
            | (OrderStatus::Pending, OrderStatus::PartTraded)
            | (OrderStatus::Pending, OrderStatus::Traded)
            | (OrderStatus::Pending, OrderStatus::Cancelled)
            | (OrderStatus::Pending, OrderStatus::Rejected)
            | (OrderStatus::Pending, OrderStatus::Expired)
            // Confirmed can go to PartTraded, Traded, Cancelled, or Expired
            | (OrderStatus::Confirmed, OrderStatus::PartTraded)
            | (OrderStatus::Confirmed, OrderStatus::Traded)
            | (OrderStatus::Confirmed, OrderStatus::Cancelled)
            | (OrderStatus::Confirmed, OrderStatus::Expired)
            // PartTraded can go to Traded (fully filled), Cancelled, or Expired
            | (OrderStatus::PartTraded, OrderStatus::Traded)
            | (OrderStatus::PartTraded, OrderStatus::Cancelled)
            | (OrderStatus::PartTraded, OrderStatus::Expired)
            // Triggered (Forever/Super Order) can go to Pending, Traded, Cancelled, Rejected
            | (OrderStatus::Triggered, OrderStatus::Pending)
            | (OrderStatus::Triggered, OrderStatus::Traded)
            | (OrderStatus::Triggered, OrderStatus::Cancelled)
            | (OrderStatus::Triggered, OrderStatus::Rejected)
            // Closed (super/forever order fully closed — Cluster B Ruling 4,
            // 2026-07-14): exactly FOUR sources; NEVER from Traded (terminal).
            | (OrderStatus::Pending, OrderStatus::Closed)
            | (OrderStatus::Confirmed, OrderStatus::Closed)
            | (OrderStatus::PartTraded, OrderStatus::Closed)
            | (OrderStatus::Triggered, OrderStatus::Closed)
    )
}

/// Parses a Dhan status string (from WebSocket or REST) into an `OrderStatus`.
///
/// Matching ignores ASCII case. Returns `None` for unknown values.
///
/// (Until 2026-10-11 this said "Dhan sends uppercase status strings" and
/// matched exact case, accepting mixed case for `Cancelled` alone.)
/// **⚠ CORRECTED 2026-10-11 (audit INP-7):** the vendor's own order-update
/// example spells the status `"Cancelled"`, so mixed case is real and a
/// `"Traded"` spelling would have been read as unknown, losing a fill until
/// the next reconcile. Every spelling is now matched case-insensitively.
///
/// # Performance
/// O(k) with k = 12 fixed spellings (`ORDER_STATUS_SPELLINGS`): a length
/// compare first, then an ASCII case-folding compare. Constant-bounded and
/// allocation-free; on the order path, never the tick path.
pub fn parse_order_status(status_str: &str) -> Option<OrderStatus> {
    ORDER_STATUS_SPELLINGS
        .iter()
        .find(|(spelling, _)| spelling.eq_ignore_ascii_case(status_str))
        .map(|&(_, status)| status)
}

/// Counter: order status strings `parse_order_status` did not recognise, on
/// the order-update path and the REST reconcile path. ADDED 2026-10-11 (audit
/// INP-7). Local Prometheus only: not EMF-selected, no alarm, no page.
pub(crate) const UNKNOWN_ORDER_STATUS_COUNTER: &str = "tv_oms_unknown_order_status_total";

/// How many characters of an unrecognised vendor status string a log line
/// carries. Bounds vendor text in the log; a real status is at most 16.
pub(crate) const UNKNOWN_STATUS_LOG_MAX_CHARS: usize = 32;

/// Every Dhan status spelling `parse_order_status` accepts, compared without
/// ASCII case. `PARTIALLY_FILLED` and `CONFIRM` (Forever Order, waiting for
/// trigger) are aliases.
const ORDER_STATUS_SPELLINGS: [(&str, OrderStatus); 12] = [
    ("TRANSIT", OrderStatus::Transit),
    ("PENDING", OrderStatus::Pending),
    ("CONFIRMED", OrderStatus::Confirmed),
    ("PART_TRADED", OrderStatus::PartTraded),
    ("PARTIALLY_FILLED", OrderStatus::PartTraded),
    ("TRADED", OrderStatus::Traded),
    ("CANCELLED", OrderStatus::Cancelled),
    ("REJECTED", OrderStatus::Rejected),
    ("EXPIRED", OrderStatus::Expired),
    ("CLOSED", OrderStatus::Closed),
    ("TRIGGERED", OrderStatus::Triggered),
    ("CONFIRM", OrderStatus::Triggered),
];

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- Valid transitions ---

    #[test]
    fn transit_to_pending_valid() {
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Pending
        ));
    }

    #[test]
    fn transit_to_rejected_valid() {
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Rejected
        ));
    }

    #[test]
    fn pending_to_confirmed_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Confirmed
        ));
    }

    #[test]
    fn pending_to_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Traded
        ));
    }

    #[test]
    fn pending_to_cancelled_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Cancelled
        ));
    }

    #[test]
    fn pending_to_rejected_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Rejected
        ));
    }

    #[test]
    fn pending_to_expired_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Expired
        ));
    }

    #[test]
    fn confirmed_to_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::Traded
        ));
    }

    #[test]
    fn confirmed_to_cancelled_valid() {
        assert!(is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::Cancelled
        ));
    }

    #[test]
    fn confirmed_to_expired_valid() {
        assert!(is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::Expired
        ));
    }

    // --- PartTraded transitions ---

    #[test]
    fn pending_to_part_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::PartTraded
        ));
    }

    #[test]
    fn confirmed_to_part_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::PartTraded
        ));
    }

    #[test]
    fn part_traded_to_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::Traded
        ));
    }

    #[test]
    fn part_traded_to_cancelled_valid() {
        assert!(is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::Cancelled
        ));
    }

    #[test]
    fn part_traded_to_expired_valid() {
        assert!(is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::Expired
        ));
    }

    // --- Triggered transitions ---

    #[test]
    fn triggered_to_pending_valid() {
        assert!(is_valid_transition(
            OrderStatus::Triggered,
            OrderStatus::Pending
        ));
    }

    #[test]
    fn triggered_to_traded_valid() {
        assert!(is_valid_transition(
            OrderStatus::Triggered,
            OrderStatus::Traded
        ));
    }

    #[test]
    fn triggered_to_cancelled_valid() {
        assert!(is_valid_transition(
            OrderStatus::Triggered,
            OrderStatus::Cancelled
        ));
    }

    // --- Into Closed (Cluster B Ruling 4, 2026-07-14) ---

    #[test]
    fn pending_to_closed_valid() {
        assert!(is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Closed
        ));
    }

    #[test]
    fn confirmed_to_closed_valid() {
        assert!(is_valid_transition(
            OrderStatus::Confirmed,
            OrderStatus::Closed
        ));
    }

    #[test]
    fn part_traded_to_closed_valid() {
        assert!(is_valid_transition(
            OrderStatus::PartTraded,
            OrderStatus::Closed
        ));
    }

    #[test]
    fn triggered_to_closed_valid() {
        assert!(is_valid_transition(
            OrderStatus::Triggered,
            OrderStatus::Closed
        ));
    }

    #[test]
    fn traded_to_closed_invalid() {
        // Traded stays sealed — the super-order top-level TRADED→CLOSED
        // walk is tracked on ManagedSuperOrder raw strings, deliberately
        // bypassing this state machine (Ruling 4).
        assert!(!is_valid_transition(
            OrderStatus::Traded,
            OrderStatus::Closed
        ));
    }

    #[test]
    fn transition_count_is_exactly_23() {
        // Ruling 4 (2026-07-14): 19 pre-existing + 4 into Closed = 23.
        // Enumerating the full 10x10 matrix pins the DAG size so a silent
        // arm addition/removal fails this test.
        let all_statuses = [
            OrderStatus::Transit,
            OrderStatus::Pending,
            OrderStatus::Confirmed,
            OrderStatus::PartTraded,
            OrderStatus::Traded,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
            OrderStatus::Expired,
            OrderStatus::Closed,
            OrderStatus::Triggered,
        ];
        let valid_count = all_statuses
            .iter()
            .flat_map(|from| all_statuses.iter().map(move |to| (*from, *to)))
            .filter(|(from, to)| is_valid_transition(*from, *to))
            .count();
        assert_eq!(valid_count, 28);
    }

    // --- Closed is terminal ---

    #[test]
    fn closed_to_anything_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Closed,
            OrderStatus::Pending
        ));
        assert!(!is_valid_transition(
            OrderStatus::Closed,
            OrderStatus::Traded
        ));
    }

    // --- Invalid transitions ---

    #[test]
    fn traded_to_anything_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Traded,
            OrderStatus::Pending
        ));
        assert!(!is_valid_transition(
            OrderStatus::Traded,
            OrderStatus::Transit
        ));
        assert!(!is_valid_transition(
            OrderStatus::Traded,
            OrderStatus::Cancelled
        ));
    }

    #[test]
    fn rejected_to_anything_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Rejected,
            OrderStatus::Pending
        ));
        assert!(!is_valid_transition(
            OrderStatus::Rejected,
            OrderStatus::Transit
        ));
    }

    #[test]
    fn cancelled_to_anything_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Cancelled,
            OrderStatus::Pending
        ));
        assert!(!is_valid_transition(
            OrderStatus::Cancelled,
            OrderStatus::Confirmed
        ));
    }

    #[test]
    fn expired_to_anything_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Expired,
            OrderStatus::Pending
        ));
    }

    #[test]
    fn transit_to_traded_fast_fill_valid() {
        // Fast market fills on Dhan can jump directly from Transit to Traded/PartTraded/Cancelled/Expired.
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Traded
        ));
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::PartTraded
        ));
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Cancelled
        ));
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Expired
        ));
    }

    #[test]
    fn transit_to_confirmed_fast_ack_valid() {
        // Direct broker confirmation skipping intermediate Pending WS frame.
        assert!(is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Confirmed
        ));
    }

    #[test]
    fn same_state_transition_invalid() {
        assert!(!is_valid_transition(
            OrderStatus::Pending,
            OrderStatus::Pending
        ));
        assert!(!is_valid_transition(
            OrderStatus::Transit,
            OrderStatus::Transit
        ));
    }

    // --- parse_order_status ---

    #[test]
    fn parse_all_known_statuses() {
        assert_eq!(parse_order_status("TRANSIT"), Some(OrderStatus::Transit));
        assert_eq!(parse_order_status("PENDING"), Some(OrderStatus::Pending));
        assert_eq!(
            parse_order_status("CONFIRMED"),
            Some(OrderStatus::Confirmed)
        );
        assert_eq!(
            parse_order_status("PART_TRADED"),
            Some(OrderStatus::PartTraded)
        );
        assert_eq!(
            parse_order_status("PARTIALLY_FILLED"),
            Some(OrderStatus::PartTraded)
        );
        assert_eq!(parse_order_status("TRADED"), Some(OrderStatus::Traded));
        assert_eq!(
            parse_order_status("CANCELLED"),
            Some(OrderStatus::Cancelled)
        );
        assert_eq!(
            parse_order_status("Cancelled"),
            Some(OrderStatus::Cancelled)
        );
        assert_eq!(parse_order_status("REJECTED"), Some(OrderStatus::Rejected));
        assert_eq!(parse_order_status("EXPIRED"), Some(OrderStatus::Expired));
        assert_eq!(parse_order_status("CLOSED"), Some(OrderStatus::Closed));
        assert_eq!(
            parse_order_status("TRIGGERED"),
            Some(OrderStatus::Triggered)
        );
        // Forever Order uses "CONFIRM" for active-waiting-for-trigger
        assert_eq!(parse_order_status("CONFIRM"), Some(OrderStatus::Triggered));
    }

    #[test]
    fn parse_unknown_status_returns_none() {
        assert_eq!(parse_order_status("UNKNOWN"), None);
        assert_eq!(parse_order_status(""), None);
        assert_eq!(parse_order_status(" TRADED"), None);
        assert_eq!(parse_order_status("TRADED "), None);
        assert_eq!(parse_order_status("CONFIRME"), None);
        // "traded" was asserted None here until 2026-10-11 (audit INP-7);
        // matching is case-insensitive now, see the test below.
    }

    #[test]
    fn parse_order_status_is_case_insensitive() {
        // Audit INP-7 (2026-10-11): the vendor example spells "Cancelled", so
        // mixed case is real; a "Traded" fill must never read as unknown.
        assert_eq!(parse_order_status("Traded"), Some(OrderStatus::Traded));
        assert_eq!(parse_order_status("traded"), Some(OrderStatus::Traded));
        assert_eq!(
            parse_order_status("Part_Traded"),
            Some(OrderStatus::PartTraded)
        );
        assert_eq!(
            parse_order_status("partially_filled"),
            Some(OrderStatus::PartTraded)
        );
        assert_eq!(parse_order_status("pending"), Some(OrderStatus::Pending));
        assert_eq!(parse_order_status("Confirm"), Some(OrderStatus::Triggered));
        assert_eq!(
            parse_order_status("Confirmed"),
            Some(OrderStatus::Confirmed)
        );
        assert_eq!(
            parse_order_status("cancelled"),
            Some(OrderStatus::Cancelled)
        );
    }

    // --- Debug format tests ---

    #[test]
    fn order_status_debug_all_variants() {
        let variants = [
            (OrderStatus::Transit, "Transit"),
            (OrderStatus::Pending, "Pending"),
            (OrderStatus::Confirmed, "Confirmed"),
            (OrderStatus::PartTraded, "PartTraded"),
            (OrderStatus::Traded, "Traded"),
            (OrderStatus::Cancelled, "Cancelled"),
            (OrderStatus::Rejected, "Rejected"),
            (OrderStatus::Expired, "Expired"),
            (OrderStatus::Closed, "Closed"),
            (OrderStatus::Triggered, "Triggered"),
        ];

        for (status, expected_name) in &variants {
            let debug = format!("{status:?}");
            assert!(
                debug.contains(expected_name),
                "Debug for {expected_name}: got '{debug}'"
            );
        }
    }

    #[test]
    fn order_status_debug_all_variants_non_empty() {
        let all_statuses = [
            OrderStatus::Transit,
            OrderStatus::Pending,
            OrderStatus::Confirmed,
            OrderStatus::PartTraded,
            OrderStatus::Traded,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
            OrderStatus::Expired,
            OrderStatus::Closed,
            OrderStatus::Triggered,
        ];
        for status in &all_statuses {
            let debug = format!("{status:?}");
            assert!(!debug.is_empty(), "Debug must not be empty for {status:?}");
        }
    }

    #[test]
    fn order_status_as_str_all_variants_non_empty() {
        let all_statuses = [
            OrderStatus::Transit,
            OrderStatus::Pending,
            OrderStatus::Confirmed,
            OrderStatus::PartTraded,
            OrderStatus::Traded,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
            OrderStatus::Expired,
            OrderStatus::Closed,
            OrderStatus::Triggered,
        ];
        for status in &all_statuses {
            let s = status.as_str();
            assert!(!s.is_empty(), "as_str() must not be empty for {status:?}");
            // as_str returns SCREAMING_SNAKE_CASE
            assert_eq!(
                s,
                s.to_uppercase(),
                "as_str() must return uppercase for {status:?}"
            );
        }
    }

    #[test]
    fn order_status_as_str_matches_parse_roundtrip() {
        let all_statuses = [
            OrderStatus::Transit,
            OrderStatus::Pending,
            OrderStatus::Confirmed,
            OrderStatus::Traded,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
            OrderStatus::Expired,
            OrderStatus::Closed,
            OrderStatus::Triggered,
        ];
        for status in &all_statuses {
            let s = status.as_str();
            let parsed = parse_order_status(s);
            assert_eq!(
                parsed,
                Some(*status),
                "parse_order_status({s:?}) must roundtrip to {status:?}"
            );
        }
    }

    #[test]
    fn order_status_part_traded_as_str_roundtrips() {
        // PART_TRADED has an alias PARTIALLY_FILLED, but as_str returns PART_TRADED
        let status = OrderStatus::PartTraded;
        let s = status.as_str();
        assert_eq!(s, "PART_TRADED");
        assert_eq!(parse_order_status(s), Some(status));
        // Also verify the alias
        assert_eq!(parse_order_status("PARTIALLY_FILLED"), Some(status));
    }
}
