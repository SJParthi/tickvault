//! The OMS order map with an O(1) count of active (non-terminal) orders.
//!
//! Audit plan PR6 (`active-plan-audit-fixes-2026-09-26.md`): the order runtime
//! asks `active_order_count()` once a second and after every order event and
//! mark batch, and that answer was a scan of every order held, terminal ones
//! included: O(orders), bounded by `MAX_TRACKED_ORDERS` (25,000).
//!
//! `OrderBook` keeps the set of active order keys beside the map. Every way
//! to change an order goes through this type: `insert` and `clear` adjust the
//! set directly, and `get_mut` hands out an [`OrderMut`] guard that remembers
//! whether the order was active and corrects the set when the guard is
//! dropped. So no call site has to remember to update anything, and a new
//! mutation site cannot bypass the set without changing this file (the map is
//! private here).
//!
//! 2026-11-23 (PR6, index half): the count became a SET of keys, so the
//! active orders can be walked without visiting the terminal ones
//! ([`OrderBook::active_values`]). `active_orders()` and the order runtime's
//! paper-order rebuild walk the active set instead of every order of the day.
//!
//! # Complexity
//! `active_count` is O(1). `active_values` is O(set capacity) plus one map
//! probe per active order: a hash-set walk visits every bucket, and the set
//! keeps its capacity across the daily `clear` (the 256-order prefault, or
//! the peak of orders open at once since boot, whichever is larger; never
//! shrunk, so the placement path does not reallocate). `insert`,
//! `get_mut` and the guard's drop are O(1) average (hash probes plus two
//! `is_terminal` matches). No allocation beyond the map's own: the map key
//! is an `Arc<str>` built once by the caller, and the active set shares it
//! (a reference-count bump), so a placement still allocates exactly what it
//! did before this change (pinned by the order-path DHAT gate,
//! `crates/app/tests/dhat_order_path_recorder.rs`). The one exception is a
//! terminal order made active again through `get_mut`, which the state
//! machine never allows: it allocates a fresh key. `clear` is O(n) in the
//! map, as before.
//!
//! # Honest limits
//! - A guard leaked with `std::mem::forget` would skip its correction. Nothing
//!   in the engine does that; `OrderManagementSystem::active_order_count`
//!   cross-checks the count against the full scan in every debug build, so the
//!   whole test suite exercises it.
//! - The set is per map ENTRY (map key), exactly as the old scan counted.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::oms::types::ManagedOrder;

/// The order map, keyed by order id, hashed with `ahash`. The key is an
/// `Arc<str>` so the active set below shares it (a reference-count bump, no
/// allocation) instead of holding a second copy of every open order's id.
pub(crate) type OrderMap = HashMap<Arc<str>, ManagedOrder, ahash::RandomState>;

/// The OMS order map plus the keys of its non-terminal orders.
#[derive(Debug)]
pub(crate) struct OrderBook {
    map: OrderMap,
    active: HashSet<Arc<str>, ahash::RandomState>,
    /// Sparse booked-fill baseline `(booked_qty, booked_avg_price)` populated
    /// ONLY when an order holds an unbooked sub-lot remainder (`traded_qty % lot_size != 0`),
    /// so `extract_fill_delta` / `extract_verify_fill_event` subtract the exact
    /// booked notional rather than `old_booked_qty * wire_vwap_over_old_qty`.
    /// Zero allocation on normal lot-aligned fills.
    booked_baselines: HashMap<Arc<str>, (i64, f64), ahash::RandomState>,
    /// Correlation IDs whose active slices have already been flagged for
    /// reconciliation by [`Self::flag_reconciliation_for_correlation`], keeping
    /// repeated unknown multi-slice WS frames O(1) after the first scan.
    flagged_multi_slice_correlations: HashSet<String, ahash::RandomState>,
}

impl OrderBook {
    /// An empty book pre-sized for `capacity` orders.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity_and_hasher(capacity, ahash::RandomState::new()),
            active: HashSet::with_capacity_and_hasher(capacity, ahash::RandomState::new()),
            booked_baselines: HashMap::with_capacity_and_hasher(0, ahash::RandomState::new()),
            flagged_multi_slice_correlations: HashSet::with_capacity_and_hasher(
                0,
                ahash::RandomState::new(),
            ),
        }
    }

    /// The underlying map, read-only.
    pub(crate) fn map(&self) -> &OrderMap {
        &self.map
    }

    /// Number of non-terminal orders. O(1).
    pub(crate) fn active_count(&self) -> usize {
        self.active.len()
    }

    /// The non-terminal orders, in no particular order. O(set capacity) plus
    /// one map probe per active order (see the module complexity note):
    /// terminal orders (which pile up until the daily reset) are not visited.
    pub(crate) fn active_values(&self) -> impl Iterator<Item = &ManagedOrder> {
        self.active.iter().filter_map(|key| self.map.get(key))
    }

    /// Non-terminal `(&Arc<str>, &ManagedOrder)` pairs so callers (order
    /// tracker, pending-paper index) can share the order id via O(1) `Arc::clone`
    /// without allocating a fresh `String`.
    pub(crate) fn active_entries(&self) -> impl Iterator<Item = (&Arc<str>, &ManagedOrder)> {
        self.active
            .iter()
            .filter_map(|key| self.map.get(key).map(|order| (key, order)))
    }

    /// Returns a cheap `Arc<str>` handle to the stored order-id key if present. O(1).
    pub(crate) fn get_key_arc(&self, key: &str) -> Option<Arc<str>> {
        self.map.get_key_value(key).map(|(k, _)| Arc::clone(k))
    }

    /// Number of map entries (active and terminal).
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the book holds no order.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether an order is held under `key`.
    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// The order held under `key`.
    pub(crate) fn get(&self, key: &str) -> Option<&ManagedOrder> {
        self.map.get(key)
    }

    /// All orders, active and terminal.
    pub(crate) fn values(&self) -> std::collections::hash_map::Values<'_, Arc<str>, ManagedOrder> {
        self.map.values()
    }

    /// Insert or replace the order under `key`, keeping the active set exact.
    ///
    /// Pass the id as `&str` (one allocation, for the shared key) rather than
    /// a cloned `String`, which would allocate twice. The active set takes a
    /// clone of the `Arc`: a reference-count bump, no allocation.
    pub(crate) fn insert(
        &mut self,
        key: impl Into<Arc<str>>,
        order: ManagedOrder,
    ) -> Option<ManagedOrder> {
        let key: Arc<str> = key.into();
        self.booked_baselines.remove(&key);
        if order.is_terminal() {
            self.active.remove(&key);
        } else {
            if !self.flagged_multi_slice_correlations.is_empty() {
                self.flagged_multi_slice_correlations
                    .remove(order.correlation_id.as_str());
            }
            self.active.insert(Arc::clone(&key));
        }
        self.map.insert(key, order)
    }

    /// Remove every order. O(n) in the map.
    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.active.clear();
        self.booked_baselines.clear();
        self.flagged_multi_slice_correlations.clear();
    }

    /// Clears the multi-slice correlation flag latch (called after a REST
    /// reconciliation pass clears `needs_reconciliation` on still-active slices).
    // TEST-EXEMPT: tested by test_wave42_terminal_drop_clears_booked_baseline_and_correlation_latch
    pub(crate) fn clear_flagged_multi_slice_correlations(&mut self) {
        self.flagged_multi_slice_correlations.clear();
    }

    /// A mutable handle to the order under `key`. The active set is corrected
    /// when the handle is dropped, whatever the caller changed.
    pub(crate) fn get_mut<'a, 'k>(&'a mut self, key: &'k str) -> Option<OrderMut<'a, 'k>> {
        let Self {
            map,
            active,
            booked_baselines,
            ..
        } = self;
        map.get_mut(key).map(|order| OrderMut {
            was_active: !order.is_terminal(),
            order,
            active,
            booked_baselines,
            key,
        })
    }

    /// Flags every active order carrying `correlation_id` for reconciliation.
    /// O(active) on the first unknown frame for a correlation, then O(1) via
    /// `flagged_multi_slice_correlations` latch on subsequent repeats. Does not
    /// alter `status`, so the active set invariant stays intact.
    pub(crate) fn flag_reconciliation_for_correlation(&mut self, correlation_id: &str) -> usize {
        if self
            .flagged_multi_slice_correlations
            .contains(correlation_id)
        {
            return 0;
        }
        let mut flagged = 0usize;
        for key in &self.active {
            if let Some(order) = self.map.get_mut(key)
                && order.correlation_id == correlation_id
            {
                order.needs_reconciliation = true;
                flagged += 1;
            }
        }
        if self.flagged_multi_slice_correlations.len()
            < crate::oms::idempotency::MAX_TRACKED_CORRELATIONS
        {
            self.flagged_multi_slice_correlations
                .insert(correlation_id.to_owned());
        }
        flagged
    }

    /// Returns whether `order_id` currently retains a sparse sub-lot booked
    /// baseline. Test-only inspection helper.
    #[cfg(test)]
    pub(crate) fn has_booked_baseline(&self, order_id: &str) -> bool {
        self.booked_baselines.contains_key(order_id)
    }
}

/// A mutable order handle that keeps the active set exact.
#[derive(Debug)]
pub(crate) struct OrderMut<'a, 'k> {
    order: &'a mut ManagedOrder,
    active: &'a mut HashSet<Arc<str>, ahash::RandomState>,
    booked_baselines: &'a mut HashMap<Arc<str>, (i64, f64), ahash::RandomState>,
    key: &'k str,
    was_active: bool,
}

impl OrderMut<'_, '_> {
    /// Returns `(old_booked_qty, old_booked_avg_price)` for this order. O(1).
    /// When the order has a carried sub-lot remainder, returns the saved exact
    /// booked baseline; otherwise falls back to `(old_booked_qty, order.avg_traded_price)`.
    pub(crate) fn booked_baseline(&self) -> (i64, f64) {
        let lot_i64 = i64::from(self.order.lot_size.max(1));
        let old_qty = self.order.traded_qty.max(0);
        let old_booked_qty = (old_qty / lot_i64).saturating_mul(lot_i64);
        if let Some(&(saved_qty, saved_avg)) = self.booked_baselines.get(self.key)
            && saved_qty == old_booked_qty
        {
            return (saved_qty, saved_avg);
        }
        (old_booked_qty, self.order.avg_traded_price)
    }

    /// Updates or clears the sparse booked-fill baseline after `order.traded_qty`
    /// advances. Zero heap allocations on lot-aligned fills.
    pub(crate) fn record_booked_baseline(
        &mut self,
        fill: Option<&super::FillEvent>,
        prev_booked: (i64, f64),
    ) {
        let new_traded_qty = self.order.traded_qty;
        let lot_i64 = i64::from(self.order.lot_size.max(1));
        if new_traded_qty <= 0 || new_traded_qty % lot_i64 == 0 {
            self.booked_baselines.remove(self.key);
            return;
        }
        let (prev_qty, prev_avg) = prev_booked;
        let (next_qty, next_avg) = if let Some(fill) = fill
            && fill.fill_lots != 0
        {
            let delta_qty = i64::from(fill.fill_lots.unsigned_abs()).saturating_mul(lot_i64);
            let next_qty = prev_qty.saturating_add(delta_qty);
            let next_notional = (prev_qty as f64) * prev_avg + (delta_qty as f64) * fill.avg_price;
            let next_avg = if next_qty > 0 && next_notional.is_finite() {
                next_notional / (next_qty as f64)
            } else {
                prev_avg
            };
            (next_qty, next_avg)
        } else {
            (prev_qty, prev_avg)
        };
        if let Some(entry) = self.booked_baselines.get_mut(self.key) {
            *entry = (next_qty, next_avg);
        } else {
            self.booked_baselines
                .insert(Arc::from(self.key), (next_qty, next_avg));
        }
    }

    /// Clears any sparse sub-lot booked baseline (called after REST reconcile
    /// overwrites `traded_qty` / `avg_traded_price`). O(1).
    pub(crate) fn clear_booked_baseline(&mut self) {
        self.booked_baselines.remove(self.key);
    }
}

impl Deref for OrderMut<'_, '_> {
    type Target = ManagedOrder;
    fn deref(&self) -> &ManagedOrder {
        self.order
    }
}

impl DerefMut for OrderMut<'_, '_> {
    fn deref_mut(&mut self) -> &mut ManagedOrder {
        self.order
    }
}

impl Drop for OrderMut<'_, '_> {
    fn drop(&mut self) {
        let is_active = !self.order.is_terminal();
        if !is_active {
            let lot_i64 = i64::from(self.order.lot_size.max(1));
            if self.order.traded_qty <= 0 || self.order.traded_qty % lot_i64 == 0 {
                self.booked_baselines.remove(self.key);
            }
        }
        match (self.was_active, is_active) {
            (true, false) => {
                self.active.remove(self.key);
            }
            (false, true) => {
                // A terminal order becoming active again: not a transition
                // the state machine allows, so this allocation is never paid
                // on a normal order path. Kept so the set stays exact anyway.
                self.active.insert(Arc::from(self.key));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::order_types::{
        OrderStatus, OrderType, OrderValidity, ProductType, TransactionType,
    };
    use tickvault_common::types::ExchangeSegment;

    const ALL: [OrderStatus; 10] = [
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

    fn order(id: &str, status: OrderStatus) -> ManagedOrder {
        ManagedOrder {
            order_id: id.to_owned(),
            correlation_id: format!("c-{id}"),
            security_id: 100,
            exchange_segment: ExchangeSegment::NseFno,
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

    fn scan(book: &OrderBook) -> usize {
        book.values().filter(|o| !o.is_terminal()).count()
    }

    /// The active orders' ids, sorted, from the index and from a full scan.
    fn ids_both_ways(book: &OrderBook) -> (Vec<String>, Vec<String>) {
        let mut indexed: Vec<String> = book.active_values().map(|o| o.order_id.clone()).collect();
        let mut scanned: Vec<String> = book
            .values()
            .filter(|o| !o.is_terminal())
            .map(|o| o.order_id.clone())
            .collect();
        indexed.sort();
        scanned.sort();
        (indexed, scanned)
    }

    #[test]
    fn test_active_values_walks_only_open_orders() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        book.insert("b".to_owned(), order("b", OrderStatus::Traded));
        book.insert("c".to_owned(), order("c", OrderStatus::Confirmed));
        let (indexed, scanned) = ids_both_ways(&book);
        assert_eq!(indexed, ["a", "c"]);
        assert_eq!(indexed, scanned);
        if let Some(mut o) = book.get_mut("a") {
            o.status = OrderStatus::Cancelled;
        }
        assert_eq!(ids_both_ways(&book).0, ["c"]);
        book.clear();
        assert_eq!(book.active_values().count(), 0);
    }

    #[test]
    fn test_insert_counts_only_non_terminal_orders() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        book.insert("b".to_owned(), order("b", OrderStatus::Traded));
        assert_eq!(book.active_count(), 1);
        assert_eq!(book.len(), 2);
        assert!(!book.is_empty());
    }

    #[test]
    fn test_insert_replacing_an_order_corrects_the_count() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        let old = book.insert("a".to_owned(), order("a", OrderStatus::Cancelled));
        assert!(old.is_some());
        assert_eq!(book.active_count(), 0);
        book.insert("a".to_owned(), order("a", OrderStatus::Confirmed));
        assert_eq!(book.active_count(), 1);
    }

    #[test]
    fn test_get_mut_guard_corrects_the_count_on_drop() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        if let Some(mut o) = book.get_mut("a") {
            o.status = OrderStatus::Traded;
        }
        assert_eq!(book.active_count(), 0);
        if let Some(mut o) = book.get_mut("a") {
            o.status = OrderStatus::Triggered;
        }
        assert_eq!(book.active_count(), 1);
        // An unchanged handle leaves the count alone.
        assert!(book.get_mut("a").is_some());
        assert_eq!(book.active_count(), 1);
        assert!(book.get_mut("missing").is_none());
    }

    #[test]
    fn test_clear_resets_the_count() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        book.clear();
        assert_eq!(book.active_count(), 0);
        assert!(book.is_empty());
        assert!(!book.contains_key("a"));
        assert!(book.get("a").is_none());
        assert!(book.map().is_empty());
    }

    #[test]
    fn test_accessors_with_capacity_map_values_len_get_contains_key_is_empty() {
        let mut book = OrderBook::with_capacity(2);
        assert!(book.is_empty());
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        book.insert("b".to_owned(), order("b", OrderStatus::Rejected));
        assert_eq!(book.len(), 2);
        assert_eq!(book.map().len(), 2);
        assert_eq!(book.values().count(), 2);
        assert!(book.contains_key("a"));
        assert_eq!(book.get("b").map(|o| o.status), Some(OrderStatus::Rejected));
        assert_eq!(book.active_count(), scan(&book));
    }

    #[test]
    fn test_active_entries_and_get_key_arc() {
        let mut book = OrderBook::with_capacity(4);
        book.insert("a".to_owned(), order("a", OrderStatus::Pending));
        book.insert("b".to_owned(), order("b", OrderStatus::Traded));
        let active: Vec<(&str, OrderStatus)> = book
            .active_entries()
            .map(|(k, o)| (k.as_ref(), o.status))
            .collect();
        assert_eq!(active, vec![("a", OrderStatus::Pending)]);
        assert_eq!(book.get_key_arc("a").as_deref(), Some("a"));
        assert_eq!(book.get_key_arc("b").as_deref(), Some("b"));
        assert!(book.get_key_arc("missing").is_none());
    }

    #[test]
    fn test_flag_reconciliation_for_correlation_flags_only_matching_active_orders() {
        let mut book = OrderBook::with_capacity(4);
        let mut s1 = order("s1", OrderStatus::Pending);
        s1.correlation_id = "corr-multi".to_owned();
        let mut s2 = order("s2", OrderStatus::Transit);
        s2.correlation_id = "corr-multi".to_owned();
        let mut term = order("s3", OrderStatus::Traded);
        term.correlation_id = "corr-multi".to_owned();
        let mut other = order("o1", OrderStatus::Pending);
        other.correlation_id = "corr-other".to_owned();

        book.insert("s1", s1);
        book.insert("s2", s2);
        book.insert("s3", term);
        book.insert("o1", other);

        let flagged = book.flag_reconciliation_for_correlation("corr-multi");
        assert_eq!(flagged, 2);
        assert!(book.get("s1").unwrap().needs_reconciliation);
        assert!(book.get("s2").unwrap().needs_reconciliation);
        assert!(!book.get("s3").unwrap().needs_reconciliation);
        assert!(!book.get("o1").unwrap().needs_reconciliation);
        assert_eq!(book.active_count(), scan(&book));
    }

    proptest! {
        /// The O(1) count equals the old full scan after every step of a
        /// random sequence of inserts, replacements, status changes and
        /// clears.
        #[test]
        fn proptest_active_count_equals_the_scan(
            ops in proptest::collection::vec((0u8..4, 0usize..6, 0usize..10), 1..200)
        ) {
            let mut book = OrderBook::with_capacity(8);
            for (kind, key, status) in ops {
                let id = format!("o{key}");
                let st = ALL[status];
                match kind {
                    0 | 1 => { book.insert(id.clone(), order(&id, st)); }
                    2 => { if let Some(mut o) = book.get_mut(id.as_str()) { o.status = st; } }
                    _ => { if key == 0 { book.clear(); } }
                }
                prop_assert_eq!(book.active_count(), scan(&book));
                let (indexed, scanned) = ids_both_ways(&book);
                prop_assert_eq!(indexed, scanned);
            }
        }
    }

    #[test]
    fn test_booked_baseline_returns_exact_saved_notional_across_sublot_carry() {
        let mut book = OrderBook::with_capacity(2);
        let mut o = order("b1", OrderStatus::PartTraded);
        o.lot_size = 50;
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("b1", o);

        let mut g = book.get_mut("b1").expect("order exists");
        let prev = g.booked_baseline();
        assert_eq!(prev, (50, 100.0));
        // Sub-lot carry (50 -> 80 @ 137.5) must preserve (50, 100.0).
        g.traded_qty = 80;
        g.avg_traded_price = 137.5;
        g.record_booked_baseline(None, prev);
        assert_eq!(g.booked_baseline(), (50, 100.0));
    }

    #[test]
    fn test_record_booked_baseline_updates_and_clears_on_whole_lot_alignment() {
        let mut book = OrderBook::with_capacity(2);
        let mut o = order("b2", OrderStatus::PartTraded);
        o.lot_size = 50;
        book.insert("b2", o);

        let mut g = book.get_mut("b2").expect("order exists");
        let prev0 = g.booked_baseline();
        assert_eq!(prev0, (0, 0.0));
        g.traded_qty = 80;
        g.avg_traded_price = 137.5;
        let fill1 = crate::oms::FillEvent {
            security_id: 1,
            segment_code: 2,
            fill_lots: 1,
            avg_price: 137.5,
            lot_size: 50,
            order_id: "b2".to_owned(),
            opens_order: true,
        };
        g.record_booked_baseline(Some(&fill1), prev0);
        assert_eq!(g.booked_baseline(), (50, 137.5));

        // Returning to a whole-lot multiple clears the sparse entry.
        let prev1 = g.booked_baseline();
        g.traded_qty = 100;
        g.avg_traded_price = 150.0;
        g.record_booked_baseline(Some(&fill1), prev1);
        assert_eq!(g.booked_baseline(), (100, 150.0));
    }

    #[test]
    fn test_clear_booked_baseline_resets_sparse_entry_after_reconcile() {
        let mut book = OrderBook::with_capacity(2);
        let mut o = order("b3", OrderStatus::PartTraded);
        o.lot_size = 50;
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("b3", o);

        let mut g = book.get_mut("b3").expect("order exists");
        let prev = g.booked_baseline();
        g.traded_qty = 80;
        g.avg_traded_price = 137.5;
        g.record_booked_baseline(None, prev);
        assert_eq!(g.booked_baseline(), (50, 100.0));

        g.clear_booked_baseline();
        assert_eq!(g.booked_baseline(), (50, 137.5));
    }

    #[test]
    fn test_wave42_terminal_drop_clears_booked_baseline_and_correlation_latch() {
        let mut book = OrderBook::with_capacity(4);
        let mut o = order("b4", OrderStatus::PartTraded);
        o.lot_size = 50;
        o.traded_qty = 50;
        o.avg_traded_price = 100.0;
        book.insert("b4", o);

        {
            let mut g = book.get_mut("b4").expect("order exists");
            let prev = g.booked_baseline();
            g.traded_qty = 80;
            g.avg_traded_price = 137.5;
            g.record_booked_baseline(None, prev);
            assert!(
                book_has_booked_baseline_via_guard(&g),
                "sub-lot carry must populate booked_baselines"
            );
            g.status = OrderStatus::Cancelled;
        }
        // Terminal order with unbooked sub-lot remainder (80 % 50 != 0) must RETAIN
        // its sparse booked_baselines entry so a late REST reconcile prices lot 2 exactly.
        assert_eq!(
            book.booked_baselines.get("b4").copied(),
            Some((50, 100.0)),
            "terminal OrderMut::drop with unbooked sub-lot remainder must retain booked_baselines"
        );

        // Once the terminal order becomes lot-aligned (100 % 50 == 0), OrderMut::drop
        // must evict the key from booked_baselines so terminal orders never leak.
        {
            let mut g = book.get_mut("b4").expect("order exists");
            g.traded_qty = 100;
            g.avg_traded_price = 150.0;
        }
        assert!(
            !book.booked_baselines.contains_key("b4"),
            "lot-aligned terminal OrderMut::drop must evict booked_baselines entry"
        );

        // Multi-slice unknown correlation latch: first call flags siblings and latches;
        // repeated calls return 0 in O(1) without re-scanning active orders.
        let mut s1 = order("s1", OrderStatus::Pending);
        s1.correlation_id = "corr-slice".to_owned();
        let mut s2 = order("s2", OrderStatus::PartTraded);
        s2.correlation_id = "corr-slice".to_owned();
        book.insert("s1", s1);
        book.insert("s2", s2);

        assert_eq!(book.flag_reconciliation_for_correlation("corr-slice"), 2);
        assert!(book.get("s1").expect("s1").needs_reconciliation);
        assert!(book.get("s2").expect("s2").needs_reconciliation);
        assert_eq!(
            book.flag_reconciliation_for_correlation("corr-slice"),
            0,
            "latched correlation must short-circuit in O(1)"
        );

        // Inserting a new active slice with the same correlation invalidates the latch.
        let mut s3 = order("s3", OrderStatus::Pending);
        s3.correlation_id = "corr-slice".to_owned();
        book.insert("s3", s3);
        assert_eq!(book.flag_reconciliation_for_correlation("corr-slice"), 3);

        // Reconcile completion clears the latch so subsequent incidents can flag again.
        book.clear_flagged_multi_slice_correlations();
        assert_eq!(book.flag_reconciliation_for_correlation("corr-slice"), 3);
    }

    fn book_has_booked_baseline_via_guard(g: &OrderMut<'_, '_>) -> bool {
        g.booked_baseline() == (50, 100.0)
    }

    #[test]
    fn test_has_booked_baseline_boundary_empty_and_cleared() {
        let mut book = OrderBook::with_capacity(4);
        assert!(!book.has_booked_baseline(""));
        assert!(!book.has_booked_baseline("missing"));

        let mut ord = order("b-zero", OrderStatus::PartTraded);
        ord.lot_size = 50;
        ord.traded_qty = 75;
        book.insert("b-zero", ord);
        {
            let mut g = book.get_mut("b-zero").expect("b-zero");
            g.record_booked_baseline(None, (50, 100.0));
        }
        assert!(book.has_booked_baseline("b-zero"));

        book.clear();
        assert!(!book.has_booked_baseline("b-zero"));
    }
}
