//! Crash-safe daily persistence hooks for [`OrderManagementSystem`].
//!
//! Kept in a sibling submodule of `oms/engine.rs` to respect
//! `source_size_ratchet_guard.rs` (`oms/engine.rs` stays well under the
//! 10,000-line ceiling) while having direct access to `orders`, `order_budget`,
//! `correlations`, `halt`, and `paper_order_counter`.

use std::collections::HashSet;

use tracing::{error, info};

use tickvault_common::error_code::ErrorCode;

use super::{HaltInfo, OrderManagementSystem, now_epoch_us};
use crate::safety_state::{OmsHaltSnapshot, OmsSafetySnapshot};

/// Maps a serialized OMS halt cause string back to a static label so
/// `HaltInfo::cause: &'static str` never leaks heap memory on restore.
const fn canonical_halt_cause(raw: &str) -> &'static str {
    let b = raw.as_bytes();
    match b {
        b"DH-901" => "DH-901",
        b"DH-902" => "DH-902",
        b"DH-903" => "DH-903",
        b"DATA-810" => "DATA-810",
        b"CORRUPT_STATE" => "CORRUPT_STATE",
        _ => "RESTORED_HALT",
    }
}

impl OrderManagementSystem {
    /// O(1), zero-alloc change-detection tuple for deciding whether the OMS
    /// portion of the crash-safe checkpoint needs to be republished.
    #[must_use]
    pub fn safety_state_revision_tuple(&self) -> (u64, u64, u32, usize, bool) {
        (
            self.total_placed,
            self.total_updates,
            self.order_budget.used_today(),
            self.orders.active_count(),
            self.halt.is_some(),
        )
    }

    /// Captures daily OMS safety state (broker order budget tiers, active
    /// non-terminal orders, paper order counter, and any active halt latch).
    #[must_use]
    pub fn snapshot_safety_state(&self) -> OmsSafetySnapshot {
        let active_orders = self.orders.active_values().cloned().collect();
        let halt = self.halt.as_ref().map(|h| OmsHaltSnapshot {
            cause: h.cause.to_owned(),
            detail: h.detail.clone(),
            at_epoch_us: h.at_epoch_us,
        });
        OmsSafetySnapshot {
            order_budget: self.order_budget.snapshot(),
            paper_order_counter: self.paper_order_counter,
            halt,
            active_orders,
        }
    }

    /// Restores persisted OMS safety state at boot.
    ///
    /// Validates ALL orders BEFORE mutating `self` (atomic fail-closed):
    /// rejects cap overflow, duplicate/empty `order_id`s, terminal orders inside
    /// `active_orders`, `lot_size == 0`, `quantity <= 0`, out-of-range
    /// `traded_qty`, and non-finite or negative floats.
    ///
    /// - `order_budget` is ALWAYS restored for the current IST calendar day
    ///   (survives 16:00 IST evening restarts; rolls cleanly at 00:00 IST).
    /// - An active OMS `halt` latch is ALWAYS restored (Cluster F R8: persists
    ///   across daily resets until explicit `clear_order_halt()`).
    /// - `active_orders`, `correlations`, and `paper_order_counter` are restored
    ///   ONLY when `restore_intraday_orders` is `true` (same trading reset epoch).
    ///
    /// # Errors
    /// Returns an error tag if the snapshot violates any integrity invariant
    /// (caller must fail closed).
    pub fn restore_safety_state(
        &mut self,
        snap: &OmsSafetySnapshot,
        now_epoch_secs: u64,
        restore_intraday_orders: bool,
    ) -> Result<(), &'static str> {
        if snap.active_orders.len() > Self::MAX_TRACKED_ORDERS {
            return Err("oms_active_orders_exceed_cap");
        }
        let mut seen_ids = HashSet::with_capacity(snap.active_orders.len());
        for order in &snap.active_orders {
            if order.order_id.is_empty() {
                return Err("oms_empty_order_id");
            }
            if order.is_terminal() {
                return Err("oms_terminal_order_in_active_snapshot");
            }
            if !seen_ids.insert(order.order_id.as_str()) {
                return Err("oms_duplicate_order_id");
            }
            if order.lot_size == 0
                || order.quantity <= 0
                || order.traded_qty < 0
                || order.traded_qty > order.quantity
            {
                return Err("oms_invalid_order_quantity_or_lot_size");
            }
            if !order.price.is_finite()
                || !order.trigger_price.is_finite()
                || !order.avg_traded_price.is_finite()
                || order.price < 0.0
                || order.trigger_price < 0.0
                || order.avg_traded_price < 0.0
            {
                return Err("oms_order_invalid_float");
            }
        }

        self.order_budget
            .restore_from(snap.order_budget, now_epoch_secs);

        if let Some(ref halt_snap) = snap.halt {
            let cause = canonical_halt_cause(&halt_snap.cause);
            self.halt = Some(HaltInfo {
                cause,
                detail: halt_snap.detail.clone(),
                at_epoch_us: halt_snap.at_epoch_us,
            });
            metrics::gauge!("tv_oms_halted").set(1.0);
        }

        if restore_intraday_orders {
            self.paper_order_counter = self.paper_order_counter.max(snap.paper_order_counter);
            let mut restored_active = 0usize;
            for order in &snap.active_orders {
                self.orders.insert(order.order_id.as_str(), order.clone());
                if !order.correlation_id.is_empty() {
                    let _ = self
                        .correlations
                        .track_ref(&order.correlation_id, order.order_id.clone());
                }
                restored_active += 1;
            }
            info!(
                restored_active,
                paper_order_counter = self.paper_order_counter,
                used_today = self.order_budget.used_today(),
                oms_halted = self.halt.is_some(),
                "OMS crash-safe daily state restored"
            );
        } else {
            info!(
                used_today = self.order_budget.used_today(),
                oms_halted = self.halt.is_some(),
                "OMS cross-epoch restore: preserved IST day order budget and halt latch"
            );
        }
        Ok(())
    }

    /// Fail-closed lock invoked when the on-disk safety state file fails
    /// integrity or schema checks at boot: clears any partially restored orders,
    /// forces `"CORRUPT_STATE"` halt unconditionally (blocking BOTH live and
    /// dry-run placements across midnight), and exhausts the current IST day's
    /// `OrderBudget`.
    pub fn force_halt_corrupt_state(&mut self, now_epoch_secs: u64) {
        self.orders.clear();
        self.correlations.clear();
        self.halt = Some(HaltInfo {
            cause: "CORRUPT_STATE",
            detail: "on-disk trading safety checkpoint failed integrity/schema check — \
                     manual inspection required"
                .to_owned(),
            at_epoch_us: now_epoch_us(),
        });
        metrics::gauge!("tv_oms_halted").set(1.0);
        metrics::counter!("tv_oms_halt_engaged_total", "cause" => "other").increment(1);
        self.order_budget
            .exhaust_day_for_corrupt_state(now_epoch_secs);
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            "OMS fail-closed halt engaged (CORRUPT_STATE) and daily order budget exhausted"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oms::types::OmsError;
    use crate::oms::{OrderApiClient, OrderRateLimiter, PlaceOrderRequest, TokenProvider};
    use tickvault_common::order_types::{
        OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
    };
    use tickvault_common::types::ExchangeSegment;

    struct DummyToken;
    impl TokenProvider for DummyToken {
        fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
            Ok(secrecy::SecretString::from("test-token"))
        }
    }

    fn test_oms() -> OrderManagementSystem {
        OrderManagementSystem::new(
            OrderApiClient::new(
                reqwest::Client::new(),
                "https://api.dhan.co/v2".to_owned(),
                "100".to_owned(),
            ),
            OrderRateLimiter::new(100),
            Box::new(DummyToken),
            "100".to_owned(),
        )
    }

    fn sample_active_order(id: &str) -> crate::oms::ManagedOrder {
        crate::oms::ManagedOrder {
            order_id: id.to_owned(),
            correlation_id: format!("corr-{id}"),
            security_id: 49_081,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 75,
            price: 120.5,
            trigger_price: 0.0,
            status: OrderStatus::Pending,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 75,
            created_at_us: 1_796_199_000_000_000,
            updated_at_us: 1_796_199_000_000_000,
            needs_reconciliation: false,
            modification_count: 0,
        }
    }

    #[test]
    fn test_snapshot_safety_state_and_restore_safety_state_roundtrip() {
        let now_secs = 1_796_200_000_u64;
        let mut oms = test_oms();
        let mut snap = oms.snapshot_safety_state();
        snap.paper_order_counter = 7;
        snap.order_budget.day.used = 3;
        snap.order_budget.day.window_start_secs = now_secs;
        snap.active_orders.push(sample_active_order("PAPER-7"));

        // Valid intraday restore populates orders, correlations, budget, and counter.
        oms.restore_safety_state(&snap, now_secs, true)
            .expect("valid snapshot restores");
        assert_eq!(oms.active_order_count(), 1);
        assert!(oms.order("PAPER-7").is_some());
        assert_eq!(
            oms.correlations
                .get_order_id("corr-PAPER-7")
                .map(String::as_str),
            Some("PAPER-7")
        );
        assert_eq!(oms.snapshot_safety_state().order_budget.day.used, 3);

        // Duplicate order_id rejected fail-closed.
        let mut dup = snap.clone();
        dup.active_orders.push(sample_active_order("PAPER-7"));
        assert!(
            test_oms()
                .restore_safety_state(&dup, now_secs, true)
                .is_err()
        );

        // Zero lot_size rejected fail-closed.
        let mut zero_lot = snap.clone();
        zero_lot.active_orders[0].lot_size = 0;
        assert!(
            test_oms()
                .restore_safety_state(&zero_lot, now_secs, true)
                .is_err()
        );

        // Terminal order inside active_orders rejected fail-closed.
        let mut term = snap;
        term.active_orders[0].status = OrderStatus::Traded;
        assert!(
            test_oms()
                .restore_safety_state(&term, now_secs, true)
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_oms_snapshot_restore_intraday_cross_epoch_and_corrupt_dry_run_block() {
        let now_secs = 1_796_200_000_u64;
        let mut oms = test_oms();
        let rev0 = oms.safety_state_revision_tuple();
        let order_id = oms
            .place_order(PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 75,
                price: 120.5,
                trigger_price: 0.0,
                lot_size: 75,
                expiry_date: None,
            })
            .await
            .expect("paper place");
        let rev1 = oms.safety_state_revision_tuple();
        assert_ne!(rev0, rev1);

        let snap = oms.snapshot_safety_state();
        assert_eq!(snap.active_orders.len(), 1);
        assert_eq!(snap.active_orders[0].order_id, order_id);
        assert_eq!(snap.order_budget.day.used, 1);

        // Same-epoch restore recovers active orders + budget + paper counter.
        let mut restored = test_oms();
        restored
            .restore_safety_state(&snap, now_secs, true)
            .expect("intraday restore");
        assert_eq!(restored.active_order_count(), 1);
        assert!(restored.order(&order_id).is_some());

        // Next paper order ID does not collide with restored PAPER-1.
        let next_id = restored
            .place_order(PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 75,
                price: 121.0,
                trigger_price: 0.0,
                lot_size: 75,
                expiry_date: None,
            })
            .await
            .expect("second paper place");
        assert_ne!(next_id, order_id);

        // Cross-epoch restore (e.g. post-16:00 evening restart on same IST day)
        // skips old intraday active orders but preserves the IST day budget.
        let mut cross_epoch = test_oms();
        cross_epoch
            .restore_safety_state(&snap, now_secs, false)
            .expect("cross-epoch restore");
        assert_eq!(cross_epoch.active_order_count(), 0);
        assert_eq!(cross_epoch.snapshot_safety_state().order_budget.day.used, 1);

        // CORRUPT_STATE clears any restored orders and blocks dry-run place_order even
        // if the daily budget were later rolled past midnight.
        restored.force_halt_corrupt_state(now_secs);
        assert_eq!(restored.active_order_count(), 0);
        let err = restored
            .place_order(PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 75,
                price: 121.0,
                trigger_price: 0.0,
                lot_size: 75,
                expiry_date: None,
            })
            .await
            .expect_err("CORRUPT_STATE must block dry-run placements");
        assert!(matches!(
            err,
            OmsError::OrderPathHalted {
                cause: "CORRUPT_STATE"
            }
        ));
    }

    #[test]
    fn test_oms_force_halt_corrupt_state_and_safety_state_revision_tuple() {
        let now_secs = 1_796_200_000_u64;
        let mut oms = test_oms();
        assert!(!oms.is_order_halted());
        oms.force_halt_corrupt_state(now_secs);
        assert!(oms.is_order_halted());
        assert_eq!(
            oms.snapshot_safety_state().order_budget.day.used,
            crate::oms::rate_limiter::OrderBudget::MAX_PER_DAY
        );
        assert_eq!(
            oms.safety_state_revision_tuple(),
            (
                0,
                0,
                crate::oms::rate_limiter::OrderBudget::MAX_PER_DAY,
                0,
                true
            )
        );

        // Non-finite order price in snapshot must fail closed.
        let mut bad_snap = oms.snapshot_safety_state();
        let mut bad_order = sample_active_order("BAD-1");
        bad_order.price = f64::NAN;
        bad_snap.active_orders.push(bad_order);
        let mut fresh = test_oms();
        assert!(
            fresh
                .restore_safety_state(&bad_snap, now_secs, true)
                .is_err()
        );
    }
}
