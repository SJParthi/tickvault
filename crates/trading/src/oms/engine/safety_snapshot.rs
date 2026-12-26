//! Crash-safe daily persistence hooks for [`OrderManagementSystem`].
//!
//! Kept in a sibling submodule of `oms/engine.rs` to respect
//! `source_size_ratchet_guard.rs` (`oms/engine.rs` stays well under the
//! 10,000-line ceiling) while having direct access to `orders`, `order_budget`,
//! `correlations`, `halt`, and `paper_order_counter`.

use std::collections::HashSet;

use tracing::{error, info};

use tickvault_common::error_code::ErrorCode;

use super::{HaltInfo, OrderManagementSystem, WriteFailureHalt, now_epoch_us, validation};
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
        b"SAFETY_STATE_WRITE_FAILED" => "SAFETY_STATE_WRITE_FAILED",
        _ => "RESTORED_HALT",
    }
}

impl OrderManagementSystem {
    /// Drains any [`super::FillEvent`]s emitted by REST verify probes
    /// (`verify_order_execution` → `apply_verify_verdict`) so callers can
    /// forward them to `RiskEngine::record_fill` without ever double-counting
    /// or swallowing verify-detected fills.
    #[must_use]
    pub fn drain_verify_fills(&mut self) -> Vec<super::FillEvent> {
        std::mem::take(&mut self.pending_verify_fills)
    }

    /// O(1), zero-alloc change-detection tuple for deciding whether the OMS
    /// portion of the crash-safe checkpoint needs to be republished.
    #[must_use]
    pub fn safety_state_revision_tuple(&self) -> (u64, u64, u64, u32, usize, bool) {
        (
            self.total_placed,
            self.total_updates,
            self.state_revision,
            self.order_budget.used_today(),
            self.orders.active_count(),
            self.halt.is_some(),
        )
    }

    /// Captures daily OMS safety state (broker order budget tiers, active
    /// non-terminal orders, active broker `order_no` aliases, paper order
    /// counter, and any active halt latch).
    #[must_use]
    pub fn snapshot_safety_state(&self) -> OmsSafetySnapshot {
        let active_orders = self.orders.active_values().cloned().collect();
        // O(1) EXEMPT: cold-path crash-safe snapshot (only runs on OMS state mutation)
        let mut order_no_aliases: Vec<(String, String)> = self
            .order_no_aliases
            .iter()
            .filter(|(_, canonical)| {
                self.orders
                    .get(canonical.as_str())
                    .is_some_and(|order| !order.is_terminal())
            })
            .map(|(alias, canonical)| (alias.clone(), canonical.clone()))
            .collect();
        order_no_aliases.sort();
        let multi_slice_correlations = self.correlations.multi_slice_correlations();
        // A failed-write halt is never saved: a file that holds this snapshot
        // was written, so it must not halt the next boot for good.
        let halt = match self.write_failure_halt.as_ref() {
            Some(held) => held.prior.as_ref(),
            None => self.halt.as_ref(),
        };
        let halt = halt.map(|h| OmsHaltSnapshot {
            cause: h.cause.to_owned(),
            detail: h.detail.clone(),
            at_epoch_us: h.at_epoch_us,
        });
        let mut booked_baselines: Vec<(String, i64, f64)> = self
            .booked_baselines
            .iter()
            .filter(|(id, _)| {
                self.orders
                    .get(id.as_str())
                    .is_some_and(|order| !order.is_terminal())
            })
            .map(|(id, &(qty, avg))| (id.clone(), qty, avg))
            .collect();
        booked_baselines.sort_by(|a, b| a.0.cmp(&b.0));
        OmsSafetySnapshot {
            order_budget: self.order_budget.snapshot(),
            paper_order_counter: self.paper_order_counter,
            halt,
            active_orders,
            order_no_aliases,
            multi_slice_correlations,
            booked_baselines,
        }
    }

    /// Restores persisted OMS safety state at boot.
    ///
    /// Validates ALL orders, aliases, booked baselines, and multi-slice
    /// correlation IDs BEFORE mutating `self` (atomic fail-closed): rejects cap
    /// overflow, duplicate/empty `order_id`s, terminal orders inside
    /// `active_orders`, `lot_size == 0`, `quantity <= 0`, negative `traded_qty`,
    /// non-finite or negative floats, duplicate/self-loop/colliding/dangling
    /// `order_no_aliases`, invalid `booked_baselines`, `paper_order_counter == u64::MAX`,
    /// and invalid/over-cap `multi_slice_correlations`.
    ///
    /// - `order_budget` is ALWAYS restored for the current IST calendar day
    ///   (survives 16:00 IST evening restarts; rolls cleanly at 00:00 IST).
    /// - An active OMS `halt` latch is ALWAYS restored (Cluster F R8: persists
    ///   across daily resets until explicit `clear_order_halt()`).
    /// - `active_orders`, `order_no_aliases`, `booked_baselines`, `correlations`,
    ///   and `paper_order_counter` are restored ONLY when `restore_intraday_orders`
    ///   is `true` (same trading reset epoch).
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
        if snap.paper_order_counter == u64::MAX {
            return Err("oms_paper_order_counter_exhausted");
        }
        if snap.active_orders.len() > Self::MAX_TRACKED_ORDERS {
            return Err("oms_active_orders_exceed_cap");
        }
        if snap.order_no_aliases.len() > Self::MAX_TRACKED_ORDER_ALIASES {
            return Err("oms_order_no_aliases_exceed_cap");
        }
        if snap.booked_baselines.len() > Self::MAX_TRACKED_ORDERS {
            return Err("oms_booked_baselines_exceed_cap");
        }
        if snap.multi_slice_correlations.len() > crate::oms::idempotency::MAX_TRACKED_CORRELATIONS {
            return Err("oms_multi_slice_correlations_exceed_cap");
        }
        for corr in &snap.multi_slice_correlations {
            if corr.is_empty()
                || corr.len() > tickvault_common::constants::DHAN_CORRELATION_ID_MAX_LENGTH
            {
                return Err("oms_invalid_multi_slice_correlation");
            }
        }
        let mut seen_orders = std::collections::HashMap::with_capacity(snap.active_orders.len());
        for order in &snap.active_orders {
            if order.order_id.is_empty() {
                return Err("oms_empty_order_id");
            }
            if order.is_terminal() {
                return Err("oms_terminal_order_in_active_snapshot");
            }
            if seen_orders
                .insert(order.order_id.as_str(), (order.traded_qty, order.lot_size))
                .is_some()
            {
                return Err("oms_duplicate_order_id");
            }
            // Note: broker overfills (`traded_qty > quantity`) are tolerated so
            // an exchange anomaly cannot permanently poison checkpoints; only
            // negative `traded_qty` is impossible.
            if order.lot_size == 0 || order.quantity <= 0 || order.traded_qty < 0 {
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
        let mut seen_aliases = HashSet::with_capacity(snap.order_no_aliases.len());
        for (alias, canonical) in &snap.order_no_aliases {
            if alias.is_empty() || canonical.is_empty() {
                return Err("oms_invalid_order_no_alias");
            }
            if alias == canonical {
                return Err("oms_self_loop_order_no_alias");
            }
            if !seen_aliases.insert(alias.as_str()) {
                return Err("oms_duplicate_order_no_alias");
            }
            if seen_orders.contains_key(alias.as_str()) {
                return Err("oms_order_no_alias_collides_with_active_order");
            }
            if !seen_orders.contains_key(canonical.as_str()) {
                return Err("oms_invalid_order_no_alias");
            }
        }
        let mut seen_baselines = HashSet::with_capacity(snap.booked_baselines.len());
        for (order_id, booked_qty, booked_avg) in &snap.booked_baselines {
            if order_id.is_empty() || !seen_baselines.insert(order_id.as_str()) {
                return Err("oms_invalid_booked_baseline");
            }
            let Some(&(traded_qty, lot_size)) = seen_orders.get(order_id.as_str()) else {
                return Err("oms_invalid_booked_baseline");
            };
            let lot = i64::from(lot_size.max(1));
            if traded_qty <= 0
                || traded_qty % lot == 0
                || *booked_qty != (traded_qty / lot).saturating_mul(lot)
                || !booked_avg.is_finite()
                || *booked_avg < 0.0
                || *booked_avg > crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE
                || (*booked_qty > 0 && *booked_avg <= 0.0)
            {
                return Err("oms_invalid_booked_baseline");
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
            // Restore multi-slice sentinels BEFORE active_orders so a single
            // surviving slice from a multi-slice parent stays marked MultiSlice
            // and can never downgrade back to Single(order_id).
            for corr in &snap.multi_slice_correlations {
                let _ = self.correlations.track_multi_slice(corr);
            }
            let mut restored_active = 0usize;
            for order in &snap.active_orders {
                self.orders.insert(order.order_id.as_str(), order.clone());
                if !order.correlation_id.is_empty() {
                    if self.correlations.is_multi_slice(&order.correlation_id) {
                        // Already marked as shared across slices.
                    } else if self
                        .correlations
                        .get_order_id(&order.correlation_id)
                        .is_some_and(|existing| existing != &order.order_id)
                    {
                        let _ = self.correlations.track_multi_slice(&order.correlation_id);
                    } else {
                        let _ = self
                            .correlations
                            .track_ref(&order.correlation_id, order.order_id.clone());
                    }
                }
                restored_active += 1;
            }
            for (alias, canonical) in &snap.order_no_aliases {
                self.order_no_aliases
                    .insert(alias.clone(), canonical.clone());
            }
            for &(ref order_id, booked_qty, booked_avg) in &snap.booked_baselines {
                if let Some(mut order) = self.orders.get_mut(order_id) {
                    order.record_booked_baseline(None, (booked_qty, booked_avg));
                    validation::sync_booked_baseline(&mut self.booked_baselines, &order);
                }
            }
            info!(
                restored_active,
                restored_aliases = snap.order_no_aliases.len(),
                restored_booked_baselines = self.booked_baselines.len(),
                restored_multi_slice_correlations = snap.multi_slice_correlations.len(),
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
        self.state_revision = self.state_revision.wrapping_add(1);
        Ok(())
    }

    /// Fail-closed lock invoked when the on-disk safety state file fails
    /// integrity or schema checks at boot: clears any partially restored orders,
    /// forces `"CORRUPT_STATE"` halt unconditionally (blocking BOTH live and
    /// dry-run placements across midnight), and exhausts the current IST day's
    /// `OrderBudget`.
    pub fn force_halt_corrupt_state(&mut self, now_epoch_secs: u64) {
        self.orders.clear();
        self.booked_baselines.clear();
        self.order_no_aliases.clear();
        self.correlations.clear();
        self.write_failure_halt = None;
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
        self.state_revision = self.state_revision.wrapping_add(1);
        error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            "OMS fail-closed halt engaged (CORRUPT_STATE) and daily order budget exhausted"
        );
    }

    /// Runtime fail-closed halt invoked when [`crate::safety_state::SafetyStateWriter`]
    /// fails to persist a checkpoint (e.g. ENOSPC / EIO).
    ///
    /// Unlike [`Self::force_halt_corrupt_state`] (boot-only), this **preserves**
    /// all live open orders, `order_no_aliases`, and `correlations` in RAM so
    /// in-flight fills and cancellations continue to be tracked while blocking
    /// all new dry-run and live placements/modifications. Idempotent. It ends
    /// when the file is safe again ([`Self::clear_safety_state_write_failed`])
    /// and keeps the halt it covers.
    pub fn halt_safety_state_write_failed(&mut self) -> bool {
        if self
            .halt
            .as_ref()
            .is_some_and(|h| h.cause == "CORRUPT_STATE" || h.cause == "SAFETY_STATE_WRITE_FAILED")
        {
            return false;
        }
        self.write_failure_halt = Some(WriteFailureHalt {
            prior: self.halt.take(),
        });
        self.halt = Some(HaltInfo {
            cause: "SAFETY_STATE_WRITE_FAILED",
            detail: "runtime safety-state checkpoint write failed (ENOSPC/EIO) — \
                     new order placements halted while open orders remain tracked"
                .to_owned(),
            at_epoch_us: now_epoch_us(),
        });
        metrics::gauge!("tv_oms_halted").set(1.0);
        metrics::counter!("tv_oms_halt_engaged_total", "cause" => "other").increment(1);
        self.state_revision = self.state_revision.wrapping_add(1);
        error!(
            code = ErrorCode::RiskGapPreTrade.code_str(),
            "OMS fail-closed halt engaged (SAFETY_STATE_WRITE_FAILED) — live open orders preserved"
        );
        true
    }

    /// Ends a halt set by [`Self::halt_safety_state_write_failed`] once the
    /// safety file is safe again; the halt it covered (if any) is back in
    /// force. A `SAFETY_STATE_WRITE_FAILED` halt restored from an older file
    /// is not one of these and stays. Returns `true` when there was one to end.
    pub fn clear_safety_state_write_failed(&mut self) -> bool {
        let Some(held) = self.write_failure_halt.take() else {
            return false;
        };
        self.halt = held.prior;
        metrics::gauge!("tv_oms_halted").set(if self.halt.is_some() { 1.0 } else { 0.0 });
        self.state_revision = self.state_revision.wrapping_add(1);
        true
    }

    /// A halt that arrives while a failed safety-file write already holds the
    /// path is kept underneath it, so recovery does not lose it. Returns
    /// `true` when it was kept (the first one).
    pub(super) fn hold_under_write_failure(&mut self, cause: &'static str, detail: &str) -> bool {
        let Some(held) = self.write_failure_halt.as_mut() else {
            return false;
        };
        if held.prior.is_some() {
            return false;
        }
        held.prior = Some(HaltInfo {
            cause,
            detail: detail.to_owned(),
            at_epoch_us: now_epoch_us(),
        });
        self.state_revision = self.state_revision.wrapping_add(1);
        validation::record_halt_engaged_metric(cause);
        true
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
        let now_ist_day = (chrono::Utc::now().timestamp() + 19_800).div_euclid(86_400);
        let now_secs = (now_ist_day * 86_400 - 19_800 + 10 * 3_600) as u64;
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
        let rev_before = oms.safety_state_revision_tuple();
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
                1,
                crate::oms::rate_limiter::OrderBudget::MAX_PER_DAY,
                0,
                true
            )
        );
        assert_ne!(rev_before, oms.safety_state_revision_tuple());

        // clear_order_halt and reset_daily both bump state_revision.
        let rev_halted = oms.safety_state_revision_tuple();
        oms.clear_order_halt();
        let rev_cleared = oms.safety_state_revision_tuple();
        assert!(rev_cleared.2 > rev_halted.2);
        oms.reset_daily();
        assert!(oms.safety_state_revision_tuple().2 > rev_cleared.2);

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

    #[test]
    fn test_oms_order_no_aliases_and_broker_overfill_roundtrip() {
        let now_secs = 1_796_200_000_u64;
        let mut oms = test_oms();
        let mut snap = oms.snapshot_safety_state();
        let mut overfilled = sample_active_order("LIVE-1");
        overfilled.traded_qty = 150; // broker overfill (> quantity 75) must not poison restore
        snap.active_orders.push(overfilled);
        snap.order_no_aliases
            .push(("BROKER-ALIAS-1".to_owned(), "LIVE-1".to_owned()));

        oms.restore_safety_state(&snap, now_secs, true)
            .expect("alias + overfill snapshot must restore");
        assert_eq!(
            oms.order("BROKER-ALIAS-1").map(|o| o.order_id.as_str()),
            Some("LIVE-1")
        );
        let roundtripped = oms.snapshot_safety_state();
        assert_eq!(
            roundtripped.order_no_aliases,
            vec![("BROKER-ALIAS-1".to_owned(), "LIVE-1".to_owned())]
        );

        // Dangling alias pointing to non-existent canonical order fails closed.
        let mut dangling = snap.clone();
        dangling
            .order_no_aliases
            .push(("GHOST-ALIAS".to_owned(), "MISSING-ORDER".to_owned()));
        assert_eq!(
            test_oms().restore_safety_state(&dangling, now_secs, true),
            Err("oms_invalid_order_no_alias")
        );

        // Empty order_id and negative traded_qty fail closed.
        let mut empty_id = snap.clone();
        empty_id.active_orders[0].order_id.clear();
        assert_eq!(
            test_oms().restore_safety_state(&empty_id, now_secs, true),
            Err("oms_empty_order_id")
        );
        let mut neg_traded = snap.clone();
        neg_traded.active_orders[0].traded_qty = -5;
        assert_eq!(
            test_oms().restore_safety_state(&neg_traded, now_secs, true),
            Err("oms_invalid_order_quantity_or_lot_size")
        );

        // All canonical_halt_cause mappings restore without leaking heap strings.
        for (raw, expected) in [
            ("DH-901", "DH-901"),
            ("DH-902", "DH-902"),
            ("DH-903", "DH-903"),
            ("DATA-810", "DATA-810"),
            ("CORRUPT_STATE", "CORRUPT_STATE"),
            ("UNKNOWN_BROKER_CODE", "RESTORED_HALT"),
        ] {
            let mut h_snap = snap.clone();
            h_snap.halt = Some(OmsHaltSnapshot {
                cause: raw.to_owned(),
                detail: "test".to_owned(),
                at_epoch_us: 1_796_200_000_000_000,
            });
            let mut restored = test_oms();
            restored
                .restore_safety_state(&h_snap, now_secs, false)
                .expect("halt restore");
            assert!(restored.is_order_halted());
            assert_eq!(
                restored
                    .snapshot_safety_state()
                    .halt
                    .as_ref()
                    .map(|h| h.cause.as_str()),
                Some(expected)
            );
        }
    }

    #[test]
    fn synchronous_traded_emits_first_fill_then_preserves_c3_guard() {
        let mut oms = test_oms();
        let order = crate::oms::ManagedOrder {
            order_id: "SYNC-1".to_owned(),
            correlation_id: "CORR-SYNC-1".to_owned(),
            security_id: 50001,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 75,
            price: 100.0,
            trigger_price: 0.0,
            status: OrderStatus::Traded,
            traded_qty: 0,
            avg_traded_price: 0.0,
            lot_size: 75,
            created_at_us: 1_796_200_000_000_000,
            updated_at_us: 1_796_200_000_000_000,
            needs_reconciliation: false,
            modification_count: 0,
        };
        oms.orders.insert("SYNC-1", order);

        let first_ws = tickvault_common::order_types::OrderUpdate {
            order_no: "SYNC-1".to_owned(),
            status: "TRADED".to_owned(),
            correlation_id: "CORR-SYNC-1".to_owned(),
            exchange: String::new(),
            segment: "NSE_FNO".to_owned(),
            security_id: "50001".to_owned(),
            client_id: String::new(),
            exch_order_no: String::new(),
            product: "INTRADAY".to_owned(),
            txn_type: "BUY".to_owned(),
            order_type: "LIMIT".to_owned(),
            validity: "DAY".to_owned(),
            quantity: 75,
            traded_qty: 75,
            remaining_quantity: 0,
            price: 100.0,
            trigger_price: 0.0,
            traded_price: 101.25,
            avg_traded_price: 101.25,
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
            .handle_order_update(&first_ws)
            .expect("first fill succeeds")
            .expect("synchronous TRADED must emit initial FillEvent");
        assert_eq!(fill.fill_lots, 1);
        assert_eq!(fill.lot_size, 75);
        assert!((fill.avg_price - 101.25).abs() < f64::EPSILON);

        // Second TRADED redelivery with higher qty MUST still hit C3 refusal.
        let mut second_ws = first_ws;
        second_ws.traded_qty = 150;
        let second = oms.handle_order_update(&second_ws).expect("no error");
        assert!(second.is_none(), "C3: terminal order must never re-fill");
        let tracked = oms.order("SYNC-1").expect("tracked");
        assert_eq!(tracked.traded_qty, 75);
        assert!(tracked.needs_reconciliation);
    }

    #[test]
    fn test_clear_safety_state_write_failed_restores_the_halt_it_covered() {
        // No halt underneath: orders pass again, and the file never held it.
        let mut oms = test_oms();
        assert!(!oms.clear_safety_state_write_failed(), "nothing to end");
        assert!(oms.halt_safety_state_write_failed());
        assert!(!oms.halt_safety_state_write_failed());
        assert!(oms.is_order_halted());
        assert!(oms.snapshot_safety_state().halt.is_none());
        assert!(oms.clear_safety_state_write_failed());
        assert!(!oms.is_order_halted());

        // A broker halt from before, and one that came during it.
        let mut before = test_oms();
        assert!(before.engage_halt("DH-902", "before".to_owned()));
        assert!(before.halt_safety_state_write_failed());
        let mut during = test_oms();
        assert!(during.halt_safety_state_write_failed());
        assert!(during.engage_halt("DH-902", "during".to_owned()));
        assert!(!during.engage_halt("DH-903", "second".to_owned()));
        for oms in [&mut before, &mut during] {
            let saved = oms.snapshot_safety_state().halt.expect("the broker halt");
            assert_eq!(saved.cause, "DH-902");
            assert!(oms.clear_safety_state_write_failed());
            assert_eq!(oms.halt.as_ref().map(|h| h.cause), Some("DH-902"));
        }

        // A corrupt file is never recovered this way.
        let mut corrupt = test_oms();
        corrupt.force_halt_corrupt_state(1_700_000_000);
        assert!(!corrupt.halt_safety_state_write_failed());
        assert!(!corrupt.clear_safety_state_write_failed());
        assert!(corrupt.is_order_halted());
    }

    #[test]
    fn test_restore_safety_state_rejects_inconsistent_or_implausible_booked_baselines() {
        let now_secs = 1_796_200_000_u64;
        let mut base = test_oms().snapshot_safety_state();
        base.active_orders.push(crate::oms::ManagedOrder {
            order_id: "SUB-1".to_owned(),
            correlation_id: "CORR-SUB-1".to_owned(),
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
            traded_qty: 80,
            avg_traded_price: 110.0,
            lot_size: 50,
            created_at_us: 1,
            updated_at_us: 1,
            needs_reconciliation: false,
            modification_count: 0,
        });
        base.booked_baselines = vec![("SUB-1".to_owned(), 50, 100.0)];
        test_oms()
            .restore_safety_state(&base, now_secs, true)
            .expect("valid sub-lot baseline must restore");

        // Lot-aligned order must not carry a booked_baseline.
        let mut aligned = base.clone();
        aligned.active_orders[0].traded_qty = 100;
        aligned.booked_baselines = vec![("SUB-1".to_owned(), 100, 100.0)];
        assert_eq!(
            test_oms().restore_safety_state(&aligned, now_secs, true),
            Err("oms_invalid_booked_baseline")
        );

        // Wrong booked_qty (0 != (80/50)*50 = 50) rejected.
        let mut wrong_qty = base.clone();
        wrong_qty.booked_baselines = vec![("SUB-1".to_owned(), 0, 0.0)];
        assert_eq!(
            test_oms().restore_safety_state(&wrong_qty, now_secs, true),
            Err("oms_invalid_booked_baseline")
        );

        // Implausible booked_avg (> MAX_PLAUSIBLE_MARK_PRICE) rejected.
        let mut huge_avg = base.clone();
        huge_avg.booked_baselines = vec![(
            "SUB-1".to_owned(),
            50,
            crate::risk::engine::RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
        )];
        assert_eq!(
            test_oms().restore_safety_state(&huge_avg, now_secs, true),
            Err("oms_invalid_booked_baseline")
        );
    }
}
