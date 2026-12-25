//! The OMS side of the exchange freeze quantity (`oms::freeze` holds the pure
//! rules): the day's limits, the one-order check that no caller can skip, the
//! cut of a bigger PAPER order into pieces, and the order-rate charge of a cut
//! order, which counts every piece.
//!
//! OFF unless the order runtime installs a [`FreezeBook`]
//! (`[freeze_limits] enabled`, default false): with no book every method here
//! lets the order through unchanged.
//!
//! This module sends nothing: it has no API client call, and
//! [`OrderManagementSystem::place_paper_in_pieces`] refuses an OMS that is not
//! dry-run. The live cut stays the broker's own `POST /orders/slicing`, behind
//! the exit-order lockout.
//!
//! A sibling submodule of `oms/engine.rs`, which is close to the file size
//! ceiling of `source_size_ratchet_guard.rs`.

use std::sync::Arc;

use metrics::counter;
use tickvault_common::order_types::OrderStatus;
use tickvault_common::types::ExchangeSegment;

use super::super::freeze::{FreezeBook, FreezeLimit, compute_lot_slices, exit_piece_units};
use super::{
    ManagedOrder, OmsAlert, OmsError, OrderManagementSystem, OwnedHalfOpenProbeGuard,
    PlaceOrderRequest, now_epoch_us, validate_order_fields, validation,
};

impl OrderManagementSystem {
    /// Installs the day's freeze limits. From then on an order above one
    /// order's maximum is refused by [`Self::place_order`] and
    /// [`Self::modify_order`], whoever the caller is.
    pub fn set_freeze_book(&mut self, book: Arc<FreezeBook>) {
        self.freeze_book = Some(book);
    }

    /// The installed limits; `None` while the feature is off.
    #[must_use]
    pub fn freeze_book(&self) -> Option<&Arc<FreezeBook>> {
        self.freeze_book.as_ref()
    }

    /// The most units one order of this instrument may carry (one lot at the
    /// least), when its freeze limit is known. O(1).
    fn piece_units(&self, security_id: u64, segment: ExchangeSegment, lot: u32) -> Option<i64> {
        match self.freeze_book.as_ref()?.limit(security_id, segment) {
            FreezeLimit::Units(freeze) => Some(exit_piece_units(freeze, i64::from(lot))),
            FreezeLimit::NotADerivative | FreezeLimit::Unknown => None,
        }
    }

    /// Refuses a quantity no single order may carry. An instrument with no
    /// known limit passes here: the paper entry gate refuses it by name, and an
    /// exit must still go out. A single lot always passes. O(1).
    pub(super) fn refuse_above_freeze(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        quantity: i64,
        lot: u32,
    ) -> Result<(), OmsError> {
        match self.piece_units(security_id, segment, lot) {
            Some(max) if quantity > max => Err(OmsError::RiskRejected {
                reason: format!(
                    "order quantity {quantity} is above the most one order may carry \
                     ({max} units at the exchange freeze limit, lot {lot})"
                ),
            }),
            _ => Ok(()),
        }
    }

    /// The smaller of the caller's freeze limit and the day's own for an explicit
    /// `(security_id, segment, lot_size)`. O(1).
    pub(super) fn tighten_freeze_for(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        lot_size: u32,
        freeze_limit: i64,
    ) -> i64 {
        self.piece_units(security_id, segment, lot_size)
            .map_or(freeze_limit, |max| freeze_limit.min(max))
    }

    /// The smaller of the caller's freeze limit and the day's own. O(1).
    pub(super) fn tighten_freeze(&self, request: &PlaceOrderRequest, freeze_limit: i64) -> i64 {
        self.tighten_freeze_for(
            request.security_id,
            request.exchange_segment,
            request.lot_size,
            freeze_limit,
        )
    }

    /// Whether the exchange would refuse `request` as one order. O(1).
    #[must_use]
    pub fn needs_pieces(&self, request: &PlaceOrderRequest) -> bool {
        self.piece_units(
            request.security_id,
            request.exchange_segment,
            request.lot_size,
        )
        .is_some_and(|max| request.quantity > max)
    }

    /// Orders left in the tightest of the minute, hour and day limits. O(1).
    pub fn order_budget_left(&mut self) -> u32 {
        self.order_budget.left_now()
    }

    /// Places one PAPER order per piece of a quantity above the freeze limit:
    /// whole lots, the pieces adding up to the request, one correlation id.
    /// All or nothing, and every piece is counted against the order limits.
    /// O(pieces), at most `exit_rules::MAX_ORDER_SLICES`.
    ///
    /// # Errors
    /// Not a dry-run OMS, an invalid request, no known limit, or a refusal of
    /// the order book, order limits or circuit breaker (nothing is placed).
    pub fn place_paper_in_pieces(
        &mut self,
        request: &PlaceOrderRequest,
    ) -> Result<Vec<String>, OmsError> {
        let refused = |reason: &str| OmsError::RiskRejected {
            reason: reason.to_owned(),
        };
        if !self.dry_run {
            return Err(refused("cutting an order here is paper only"));
        }
        validation::refuse_corrupt_state_halt(self.halt.as_ref().map(|h| h.cause))?;
        validate_order_fields(request)?;
        let piece = self
            .piece_units(
                request.security_id,
                request.exchange_segment,
                request.lot_size,
            )
            .ok_or_else(|| refused("no freeze limit is known for this instrument"))?;
        let slices = compute_lot_slices(request.quantity, piece, i64::from(request.lot_size))?;
        validation::check_sliced_book_capacity(
            self.orders.len(),
            slices.len(),
            Self::MAX_TRACKED_ORDERS,
        )?;
        // Held to the end: a paper placement records no outcome, so dropping
        // the guard gives a half-open probe back, as `place_order` does.
        let _probe = self.check_order_gates_for(slices.len())?;
        Ok(self.insert_paper_slices(request, &slices))
    }

    /// The order limits and the circuit breaker for one request the exchange
    /// counts as `orders` orders. A refusal gives back whatever the earlier
    /// gate counted. Checks the circuit breaker before the non-rollbackable
    /// per-second rate limiter so an open breaker never burns rate slots.
    /// O(orders), at most the per-second limit.
    pub(super) fn check_order_gates_for(
        &mut self,
        orders: usize,
    ) -> Result<OwnedHalfOpenProbeGuard, OmsError> {
        let orders = u32::try_from(orders).unwrap_or(u32::MAX);
        self.order_budget.try_consume_many_now(orders)?;
        let guard = match self.circuit_breaker.check_owned_guard() {
            Ok(guard) => guard,
            Err(err) => {
                self.order_budget.give_back(); // B2 review: nothing sent
                self.fire_alert(OmsAlert::CircuitBreakerOpened {
                    consecutive_failures: u64::from(self.circuit_breaker.failure_count()),
                });
                return Err(err);
            }
        };
        if let Err(err) = self.rate_limiter.check_many(orders) {
            drop(guard); // Release HalfOpen probe if taken
            self.order_budget.give_back(); // B2 review: nothing sent
            self.fire_alert(OmsAlert::RateLimitExhausted {
                limit_type: "per_second".to_string(),
            });
            return Err(err);
        }
        Ok(guard)
    }

    /// Records one confirmed PAPER order per slice under one correlation id
    /// and returns their ids in slice order. No HTTP. O(slices).
    pub(super) fn insert_paper_slices(
        &mut self,
        request: &PlaceOrderRequest,
        slices: &[i64],
    ) -> Vec<String> {
        let correlation_id = self.correlations.next_id();
        let now_us = now_epoch_us();
        let mut order_ids = Vec::with_capacity(slices.len());
        for slice_qty in slices {
            self.paper_order_counter = self.paper_order_counter.saturating_add(1);
            let paper_order_id = format!("PAPER-{}", self.paper_order_counter);
            let order = ManagedOrder {
                order_id: paper_order_id.clone(),
                correlation_id: correlation_id.clone(),
                security_id: request.security_id,
                exchange_segment: request.exchange_segment,
                transaction_type: request.transaction_type,
                order_type: request.order_type,
                product_type: request.product_type,
                validity: request.validity,
                quantity: *slice_qty,
                price: request.price,
                trigger_price: request.trigger_price,
                status: OrderStatus::Confirmed,
                traded_qty: 0,
                avg_traded_price: 0.0,
                lot_size: request.lot_size,
                created_at_us: now_us,
                updated_at_us: now_us,
                needs_reconciliation: false,
                modification_count: 0,
            };
            self.orders.insert(paper_order_id.as_str(), order);
            self.total_placed = self.total_placed.saturating_add(1);
            counter!("tv_orders_placed_total", "mode" => "paper").increment(1);
            order_ids.push(paper_order_id);
        }
        if order_ids.len() > 1 {
            self.correlations.track_multi_slice(&correlation_id);
        } else if let Some(first) = order_ids.first() {
            self.correlations.track(correlation_id, first.clone());
        }
        order_ids
    }
}
