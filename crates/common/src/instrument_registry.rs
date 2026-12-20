//! O(1) instrument registry for subscribed instruments.
//!
//! Maps `security_id` → full instrument metadata for every subscribed instrument.
//! Built once at startup from `FnoUniverse`, shared via `Arc` across the pipeline.
//!
//! # Performance
//! All lookups are O(1) via `HashMap`. The registry is immutable after construction
//! — no locks, no contention, no allocation on the hot path.
//!
//! # Subscribed Instrument Categories
//! 1. **5 major index values** (IDX_I): NIFTY, BANKNIFTY, SENSEX, MIDCPNIFTY, FINNIFTY
//! 2. **Index derivatives** (NSE_FNO/BSE_FNO): ALL expiries, ALL strikes for 5 major indices
//! 3. **Display indices** (IDX_I): INDIA VIX, sectoral, broad market (23 total)
//! 4. **Stock equities** (NSE_EQ): price feeds for ~206 F&O stocks
//! 5. **Stock derivatives** (NSE_FNO): ATM ± N current expiry (priority) + progressive fill nearest-expiry-first to 25K capacity

use std::collections::HashMap;
use std::fmt;

use chrono::NaiveDate;

use crate::instrument_types::{
    ArchivedDerivativeContract, ArchivedFnoUnderlying, DerivativeContract, DhanInstrumentKind,
    FnoUnderlying, naive_date_from_archived_i32,
};
use crate::types::{ExchangeSegment, FeedMode, OptionType, SecurityId};

// ---------------------------------------------------------------------------
// Subscribed Instrument — what we know about each security_id
// ---------------------------------------------------------------------------

/// Category of a subscribed instrument for logging and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubscriptionCategory {
    /// Major index value feed (IDX_I segment, e.g., NIFTY 50 = 13).
    MajorIndexValue,
    /// Display-only index (IDX_I segment, e.g., INDIA VIX = 21).
    DisplayIndex,
    /// Index derivative contract (futures or options on major indices).
    IndexDerivative,
    /// Stock equity price feed (NSE_EQ segment, e.g., RELIANCE = 2885).
    StockEquity,
    /// Stock derivative contract (futures or options on stocks, current expiry).
    StockDerivative,
}

impl SubscriptionCategory {
    /// Returns the canonical string for logging and metrics.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MajorIndexValue => "MajorIndexValue",
            Self::DisplayIndex => "DisplayIndex",
            Self::IndexDerivative => "IndexDerivative",
            Self::StockEquity => "StockEquity",
            Self::StockDerivative => "StockDerivative",
        }
    }
}

impl fmt::Display for SubscriptionCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata for a single subscribed instrument.
///
/// Provides O(1) enrichment when a tick arrives: given `security_id`,
/// instantly know what this instrument is, its underlying, strike, expiry, etc.
#[derive(Debug, Clone)]
pub struct SubscribedInstrument {
    /// The security ID (same as the HashMap key, stored here for convenience).
    pub security_id: SecurityId,

    /// Exchange segment for WebSocket subscription JSON.
    pub exchange_segment: ExchangeSegment,

    /// Which category this instrument belongs to.
    pub category: SubscriptionCategory,

    /// Human-readable label for logging (e.g., "NIFTY", "RELIANCE 18000 CE Mar26").
    pub display_label: String,

    /// Underlying symbol (e.g., "NIFTY", "RELIANCE"). Same as symbol for indices/equities.
    pub underlying_symbol: String,

    /// Instrument kind for derivatives. `None` for indices and equities.
    pub instrument_kind: Option<DhanInstrumentKind>,

    /// Expiry date for derivatives. `None` for indices and equities.
    pub expiry_date: Option<NaiveDate>,

    /// Strike price for options. `None` for futures, indices, equities.
    pub strike_price: Option<f64>,

    /// Option type for options. `None` for futures, indices, equities.
    pub option_type: Option<OptionType>,

    /// Feed mode this instrument is subscribed with.
    pub feed_mode: FeedMode,
}

impl SubscribedInstrument {
    /// Returns the precise instrument-type tag (operator-facing classification).
    ///
    /// Maps:
    /// - `instrument_kind = Some(FutureIndex)` → `"FUTIDX"`
    /// - `instrument_kind = Some(FutureStock)` → `"FUTSTK"`
    /// - `instrument_kind = Some(OptionIndex)` → `"OPTIDX"`
    /// - `instrument_kind = Some(OptionStock)` → `"OPTSTK"`
    /// - `category in (MajorIndexValue, DisplayIndex)` → `"INDEX"`
    /// - `category = StockEquity` → `"EQUITY"`
    /// - all other (defensive) → `"UNKNOWN"`
    ///
    /// Used by `movers_pipeline` to populate the `instrument_type`
    /// SYMBOL column on `movers_1s` so downstream selectors (depth-20 /
    /// depth-200 dynamic top-volume) can filter by precise classification
    /// (`OPTSTK` only, `FUTIDX` only, etc.) without an additional registry
    /// lookup per query.
    #[must_use]
    pub fn instrument_type_tag(&self) -> &'static str {
        if let Some(kind) = self.instrument_kind {
            return kind.as_dhan_api_string();
        }
        match self.category {
            SubscriptionCategory::MajorIndexValue | SubscriptionCategory::DisplayIndex => "INDEX",
            SubscriptionCategory::StockEquity => "EQUITY",
            _ => "UNKNOWN",
        }
    }
}

// ---------------------------------------------------------------------------
// Instrument Registry
// ---------------------------------------------------------------------------

/// Immutable O(1) registry of all subscribed instruments.
///
/// Built once at startup, shared via `Arc<InstrumentRegistry>` across the pipeline.
/// Every tick from the WebSocket can be enriched in O(1) by looking up `security_id`.
#[derive(Clone)]
pub struct InstrumentRegistry {
    // 2026-08-08: the LEGACY single-segment `instruments` index — a map keyed
    // on the BARE security_id, holding a full `SubscribedInstrument` per id —
    // was DELETED here, together with the two collision-lossy accessors it
    // served (`get(id)` / `contains(id)`).
    //
    // Its doc comment claimed it was "kept for the 59 existing call sites that
    // do not know the segment at lookup time". A full sweep of crates/*/src on
    // 2026-08-08 found ZERO production call sites — the 5 real ones were
    // migrated to `get_with_segment` back in 2026-04-17 (commit c7397b3), and
    // the only remaining callers were assertions in this file plus one DHAT
    // test and one Criterion bench (both migrated in the same PR). So the map
    // was storing a second full copy of every instrument, and exposing an API
    // that silently returns the WRONG instrument on a cross-segment id reuse,
    // purely to serve its own tests.
    //
    // `(security_id, exchange_segment)` is now the only way to reach an
    // instrument, which is exactly what I-P1-11 requires. Collision detection
    // is unchanged and still reported via `cross_segment_collisions()` /
    // `collision_pairs()`; see `from_instruments` for the construction-time
    // probe that replaced the duplicate-insert trick.
    /// I-P1-11 (2026-04-17): O(1) segment-aware lookup. Stores BOTH
    /// colliding entries when Dhan reuses a numeric `security_id` across
    /// segments (e.g. FINNIFTY IDX_I id=27 + NSE_EQ id=27). This is the
    /// correct source of truth for any caller that has the segment
    /// available at lookup time (e.g. the tick processor reads segment
    /// from the 8-byte binary header byte 3).
    by_composite: HashMap<(SecurityId, ExchangeSegment), SubscribedInstrument>,

    /// Summary counts per category for logging.
    category_counts: HashMap<SubscriptionCategory, usize>,

    /// Total subscribed instrument count.
    total_count: usize,

    /// O(1) reverse lookup: underlying_symbol → price_feed_security_id.
    /// Built at construction time from MajorIndexValue + StockEquity instruments.
    /// Used by GreeksAggregator to map F&O tick → underlying spot price.
    underlying_symbol_to_security_id: HashMap<String, SecurityId>,

    /// I-P1-11 gap G: count of cross-segment security_id collisions
    /// detected at construction time. Exposed via
    /// [`cross_segment_collisions`](Self::cross_segment_collisions)
    /// so callers in metrics-enabled crates can emit a Prometheus
    /// counter. `0` is the healthy baseline — any non-zero value on
    /// startup means Dhan's CSV reused an id across segments and the
    /// operator should verify both segments are streaming ticks.
    cross_segment_collisions: u64,

    /// I-P1-11 (2026-04-19, PR #288): specific colliding pairs detected at
    /// construction. Each entry = `(security_id, losing_segment, winning_segment)`
    /// where `losing_segment` is the one dropped from the legacy single-segment
    /// `instruments` map and `winning_segment` is the one kept. Both entries
    /// ARE still addressable via `by_composite`/`get_with_segment`; this field
    /// exists so operators can see WHICH ids collided without grepping logs.
    /// Cold-path (used by operator diagnostics + session-start snapshot).
    // APPROVED: Vec is cold-path operator-facing diagnostic, not hot-path lookup.
    collision_pairs: Vec<(SecurityId, ExchangeSegment, ExchangeSegment)>,
}

impl InstrumentRegistry {
    /// Creates an empty registry (used in tests or offline mode).
    pub fn empty() -> Self {
        Self {
            by_composite: HashMap::new(),
            category_counts: HashMap::new(),
            total_count: 0,
            underlying_symbol_to_security_id: HashMap::new(),
            cross_segment_collisions: 0,
            collision_pairs: Vec::new(),
        }
    }

    /// Creates a registry from a pre-built instrument vec.
    ///
    /// Dhan reuses the same numeric `security_id` across different
    /// `ExchangeSegment` values (e.g. FINNIFTY IDX_I id=27 + some NSE_EQ
    /// stock id=27). Because 59 existing call sites use the legacy
    /// `get(security_id)` API that has no segment, we maintain TWO
    /// indexes:
    ///
    /// - `instruments` (legacy): keyed on `security_id` alone. When a
    ///   collision is detected, we emit a WARN log per collision so the
    ///   drop is visible. One entry wins.
    /// - `by_composite` (I-P1-11): keyed on `(security_id, segment)`.
    ///   Stores BOTH colliding entries. Callers that know the segment
    ///   (e.g. tick processor reading byte 3 of the 8-byte header) use
    ///   `get_with_segment` for disambiguated lookup.
    pub fn from_instruments(instruments: Vec<SubscribedInstrument>) -> Self {
        let mut by_composite: HashMap<(SecurityId, ExchangeSegment), SubscribedInstrument> =
            HashMap::with_capacity(instruments.len());
        // 2026-08-08: replaces the deleted legacy single-segment `instruments`
        // map for the SOLE purpose of collision DETECTION. It records the
        // last-seen segment per numeric id and is dropped at the end of
        // construction — nothing looks up an instrument by id alone anymore.
        // Semantics are byte-identical to the old `map.insert()` probe:
        // `HashMap::insert` returns the previous value and overwrites, so a
        // 3-segment collision still yields the same sequential
        // (id, prev, new) pair chain it always did.
        // I-P1-11 note: the map below is keyed on the bare `security_id` ON
        // PURPOSE. It is NOT an instrument lookup table — it is the collision
        // PROBE, and detecting "one id appearing under two segments" requires a
        // key that deliberately ignores the segment. The segment is the VALUE,
        // not part of the key; the map holds no instrument and is dropped at the
        // end of construction, so nothing is ever RESOLVED through it. Every
        // real lookup goes through `by_composite`, keyed on the full
        // `(security_id, exchange_segment)` composite.
        // APPROVED: single-segment context — collision probe only, never a lookup (I-P1-11).
        let mut last_segment_for_id: HashMap<SecurityId, ExchangeSegment> =
            HashMap::with_capacity(instruments.len());
        // I-P1-11 gap G (2026-04-17): count cross-segment collisions
        // detected during build so callers in metrics-enabled crates
        // can emit a Prometheus counter without this common crate
        // taking a metrics dependency.
        let mut cross_segment_collisions: u64 = 0;
        // PR #288: keep a short list of (id, losing, winning) tuples so
        // session-start + `make doctor` can show operators exactly which
        // ids collided. Bounded by Dhan's CSV size in practice; typical
        // production count is 0-3.
        let mut collision_pairs: Vec<(SecurityId, ExchangeSegment, ExchangeSegment)> = Vec::new();

        for instrument in instruments {
            // Composite index: stores every unique (id, segment) pair,
            // so both colliding entries are addressable.
            by_composite.insert(
                (instrument.security_id, instrument.exchange_segment),
                instrument.clone(),
            );

            // I-P1-11 collision DETECTION. When two Dhan instruments share the
            // same numeric id across segments (e.g. NIFTY id=13 IDX_I + ABB
            // id=13 NSE_EQ) both are already stored above in the authoritative
            // `by_composite` index — no data is lost, and since 2026-08-08
            // there is no longer any id-only map for one of them to be dropped
            // from. We log at INFO (not ERROR, not WARN) because every caller
            // now looks up via `get_with_segment(id, segment)` — the lossy
            // id-only `get(id)` API has been deleted, so this condition can no
            // longer cause a wrong-instrument read. The count stays exposed via
            // `cross_segment_collisions()` for operator visibility
            // (make doctor / /health surface it as a gauge).
            if let Some(prev_segment) =
                last_segment_for_id.insert(instrument.security_id, instrument.exchange_segment)
                && prev_segment != instrument.exchange_segment
            {
                cross_segment_collisions = cross_segment_collisions.saturating_add(1);
                collision_pairs.push((
                    instrument.security_id,
                    prev_segment,
                    instrument.exchange_segment,
                ));
                // The previously-seen instrument is still addressable in
                // `by_composite` under its own segment, so the forensic
                // `prev_symbol` field survives the removal of the legacy map
                // without holding a second full copy of every instrument.
                let prev_symbol = by_composite
                    .get(&(instrument.security_id, prev_segment))
                    .map_or("<unknown>", |prev| prev.underlying_symbol.as_str());
                tracing::info!(
                    code = crate::error_code::ErrorCode::InstrumentP1CrossSegmentCollision.code_str(),
                    severity = crate::error_code::ErrorCode::InstrumentP1CrossSegmentCollision.severity().as_str(),
                    security_id = instrument.security_id,
                    prev_segment = ?prev_segment,
                    new_segment = ?instrument.exchange_segment,
                    prev_symbol = %prev_symbol,
                    new_symbol = %instrument.underlying_symbol,
                    "I-P1-11: Dhan id reused across segments — BOTH entries \
                     stored safely in composite (id, segment) index. No data \
                     loss. All callers use get_with_segment(); the lossy \
                     id-only get(id) API was deleted 2026-08-08."
                );
            }
        }

        // I-P1-11: Count categories from the SEGMENT-AWARE composite map so
        // both colliding entries (e.g. NIFTY IDX_I id=13 + some NSE_EQ id=13)
        // contribute to their respective category counts. Using the legacy
        // `map` here would under-count whenever a cross-segment collision
        // silently overwrote one entry.
        let mut category_counts: HashMap<SubscriptionCategory, usize> = HashMap::new();
        for instrument in by_composite.values() {
            let count = category_counts.entry(instrument.category).or_insert(0);
            *count = count.saturating_add(1);
        }

        // I-P1-11: total count = composite map len (both colliding entries counted).
        let total_count = by_composite.len();

        // I-P1-11: Build reverse lookup from the composite map so that when
        // NIFTY IDX_I id=13 and some NSE_EQ stock id=13 collide, the NIFTY
        // entry (distinct `underlying_symbol`) still registers its price feed
        // correctly regardless of insertion order.
        // Only indices and equities serve as price feeds for F&O underlyings.
        // Wave-33: deterministic O(1) tie-breaking on duplicate `underlying_symbol`
        // across segments/records — always retain the minimum `security_id` so the
        // reverse lookup never depends on `HashMap` iteration order.
        let mut underlying_symbol_to_security_id: HashMap<String, SecurityId> = HashMap::new();
        for instrument in by_composite.values() {
            match instrument.category {
                SubscriptionCategory::MajorIndexValue | SubscriptionCategory::StockEquity => {
                    if let Some(existing_id) =
                        underlying_symbol_to_security_id.get_mut(&instrument.underlying_symbol)
                    {
                        if instrument.security_id < *existing_id {
                            *existing_id = instrument.security_id;
                        }
                    } else {
                        underlying_symbol_to_security_id
                            .insert(instrument.underlying_symbol.clone(), instrument.security_id);
                    }
                }
                _ => {}
            }
        }

        Self {
            by_composite,
            category_counts,
            total_count,
            underlying_symbol_to_security_id,
            cross_segment_collisions,
            collision_pairs,
        }
    }

    /// I-P1-11 (PR #288, 2026-04-19): returns the specific colliding
    /// `(security_id, losing_segment, winning_segment)` tuples detected
    /// at construction time. Each tuple means: Dhan's instrument master
    /// contained `security_id` under BOTH `losing_segment` and
    /// `winning_segment`; the legacy `instruments` map kept `winning`
    /// (second-seen wins the insert race). BOTH are stored in
    /// `by_composite` — use `get_with_segment()` for disambiguated lookup.
    ///
    /// Returns an empty slice when no collisions (healthy baseline).
    /// This is a cold-path operator diagnostic — not for use in any
    /// hot-path tick / order routing.
    #[inline]
    pub fn collision_pairs(&self) -> &[(SecurityId, ExchangeSegment, ExchangeSegment)] {
        &self.collision_pairs
    }

    /// I-P1-11 gap G: returns the number of cross-segment `security_id`
    /// collisions detected during construction. Callers in metrics-enabled
    /// crates should emit this as a Prometheus gauge (not a counter — the
    /// value is a SNAPSHOT at registry-build time, not a running total).
    ///
    /// `0` is the healthy baseline.
    #[inline]
    // TEST-EXEMPT: covered by tests::test_cross_segment_collisions_counts_both_colliding_pairs (in-module; the former subscription_planner citation died with the planner in PR-C3, 2026-07-14)
    pub fn cross_segment_collisions(&self) -> u64 {
        self.cross_segment_collisions
    }

    // 2026-08-08: `pub fn get(&self, security_id) -> Option<&SubscribedInstrument>`
    // was DELETED here. It read the legacy single-segment index and therefore
    // returned "whichever entry won the insert race" on a cross-segment id
    // reuse — a silent wrong-instrument read. It had zero production callers.
    // Use `get_with_segment(id, segment)`; the segment is always available at
    // the call site (the tick processor reads it from byte 3 of the 8-byte
    // binary header).
    /// I-P1-11 (2026-04-17): O(1) segment-aware lookup. Returns the
    /// exact instrument for the given `(security_id, segment)` pair,
    /// correctly disambiguating cross-segment collisions (e.g.
    /// FINNIFTY IDX_I id=27 vs some NSE_EQ id=27).
    ///
    /// Every caller that has the segment at lookup time (tick processor
    /// reads segment from the 8-byte header byte 3) SHOULD use this
    /// instead of `get(id)`.
    #[inline]
    // TEST-EXEMPT: covered by tests::test_get_with_segment_disambiguates_cross_segment_collision (in-module; the former subscription_planner citation died with the planner in PR-C3, 2026-07-14)
    pub fn get_with_segment(
        &self,
        security_id: SecurityId,
        segment: ExchangeSegment,
    ) -> Option<&SubscribedInstrument> {
        self.by_composite.get(&(security_id, segment))
    }

    /// I-P1-11: returns `true` if the exact `(security_id, segment)` pair
    /// is registered. Use this over `contains(id)` when the segment is
    /// known to avoid false positives from a different-segment entry
    /// with the same numeric id.
    #[inline]
    // TEST-EXEMPT: covered by tests::test_contains_with_segment_matches_get_with_segment (in-module; the former subscription_planner citation died with the planner in PR-C3, 2026-07-14)
    pub fn contains_with_segment(&self, security_id: SecurityId, segment: ExchangeSegment) -> bool {
        self.by_composite.contains_key(&(security_id, segment))
    }

    // 2026-08-08: `pub fn contains(&self, security_id) -> bool` was DELETED
    // here for the same reason as `get`: it consulted the legacy single-segment
    // index, so it reported `true` for an id that exists only under a
    // DIFFERENT segment — a false positive by construction. Zero production
    // callers. Use `contains_with_segment(id, segment)`.
    /// Total number of subscribed instruments.
    #[inline]
    pub fn len(&self) -> usize {
        self.total_count
    }

    /// Returns `true` if the registry is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_count == 0
    }

    /// Returns the count for a specific category.
    pub fn category_count(&self, category: SubscriptionCategory) -> usize {
        self.category_counts.get(&category).copied().unwrap_or(0)
    }

    /// Returns a reference to all category counts.
    pub fn category_counts(&self) -> &HashMap<SubscriptionCategory, usize> {
        &self.category_counts
    }

    /// Returns an iterator over all subscribed instruments.
    ///
    /// I-P1-11 (2026-04-17): Iterates the SEGMENT-AWARE composite index so
    /// callers such as the WebSocket subscribe-message builder emit messages
    /// for BOTH entries when Dhan reuses a numeric `security_id` across
    /// segments. Iterating the legacy `self.instruments.values()` here caused
    /// NIFTY IDX_I id=13 to never receive a subscribe message (overwritten in
    /// the single-segment HashMap by an NSE_EQ id=13 instrument) and the
    /// main feed delivered zero index ticks to the tick table.
    pub fn iter(&self) -> impl Iterator<Item = &SubscribedInstrument> {
        self.by_composite.values()
    }

    /// O(1) reverse lookup: returns the price_feed_security_id for an underlying symbol.
    ///
    /// Used by `GreeksAggregator` to find the spot price security_id from an F&O
    /// tick's `underlying_symbol`. Returns `None` if the symbol is not tracked.
    #[inline]
    pub fn get_underlying_security_id(&self, symbol: &str) -> Option<SecurityId> {
        self.underlying_symbol_to_security_id.get(symbol).copied()
    }

    /// Returns all security_ids grouped by exchange segment.
    ///
    /// Used by the subscription planner to build WebSocket subscription messages.
    ///
    /// I-P1-11 (2026-04-17): Iterates the SEGMENT-AWARE composite index so
    /// both colliding entries (e.g. NIFTY IDX_I id=13 AND some NSE_EQ id=13)
    /// are emitted into their respective segment buckets. Previously this
    /// used the legacy single-segment map and dropped one entry.
    pub fn by_exchange_segment(&self) -> HashMap<ExchangeSegment, Vec<SecurityId>> {
        let mut grouped: HashMap<ExchangeSegment, Vec<SecurityId>> = HashMap::new();
        for instrument in self.by_composite.values() {
            grouped
                .entry(instrument.exchange_segment)
                .or_default()
                .push(instrument.security_id);
        }
        grouped
    }
}

impl fmt::Debug for InstrumentRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentRegistry")
            .field("total_count", &self.total_count)
            .field("category_counts", &self.category_counts)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Builder helpers — convert FnoUniverse entities to SubscribedInstrument
// ---------------------------------------------------------------------------

/// Creates a `SubscribedInstrument` for a major index value feed.
pub fn make_major_index_instrument(
    security_id: SecurityId,
    symbol: &str,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    SubscribedInstrument {
        security_id,
        exchange_segment: ExchangeSegment::IdxI,
        category: SubscriptionCategory::MajorIndexValue,
        display_label: symbol.to_string(),
        underlying_symbol: symbol.to_string(),
        instrument_kind: None,
        expiry_date: None,
        strike_price: None,
        option_type: None,
        feed_mode,
    }
}

/// Creates a `SubscribedInstrument` for a display-only index.
pub fn make_display_index_instrument(
    security_id: SecurityId,
    symbol: &str,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    SubscribedInstrument {
        security_id,
        exchange_segment: ExchangeSegment::IdxI,
        category: SubscriptionCategory::DisplayIndex,
        display_label: symbol.to_string(),
        underlying_symbol: symbol.to_string(),
        instrument_kind: None,
        expiry_date: None,
        strike_price: None,
        option_type: None,
        feed_mode,
    }
}

/// Creates a `SubscribedInstrument` for a stock equity price feed.
pub fn make_stock_equity_instrument(
    underlying: &FnoUnderlying,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    SubscribedInstrument {
        security_id: underlying.price_feed_security_id,
        exchange_segment: underlying.price_feed_segment,
        category: SubscriptionCategory::StockEquity,
        display_label: underlying.underlying_symbol.clone(),
        underlying_symbol: underlying.underlying_symbol.clone(),
        instrument_kind: None,
        expiry_date: None,
        strike_price: None,
        option_type: None,
        feed_mode,
    }
}

/// Accepts strictly positive finite option strikes; maps futures (`0.0`),
/// negative values, `NaN`, and `±inf` to `None`.
#[inline]
fn sanitize_strike_price(strike: f64) -> Option<f64> {
    (strike.is_finite() && strike > 0.0).then_some(strike)
}

/// Creates a `SubscribedInstrument` from a derivative contract.
pub fn make_derivative_instrument(
    contract: &DerivativeContract,
    category: SubscriptionCategory,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    SubscribedInstrument {
        security_id: contract.security_id,
        exchange_segment: contract.exchange_segment,
        category,
        display_label: contract.display_name.clone(),
        underlying_symbol: contract.underlying_symbol.clone(),
        instrument_kind: Some(contract.instrument_kind),
        expiry_date: Some(contract.expiry_date),
        strike_price: sanitize_strike_price(contract.strike_price),
        option_type: contract.option_type,
        feed_mode,
    }
}

// ---------------------------------------------------------------------------
// Builder helpers — zero-copy archived types → SubscribedInstrument
// ---------------------------------------------------------------------------

/// Creates a `SubscribedInstrument` for a stock equity price feed from an archived underlying.
pub fn make_stock_equity_instrument_from_archived(
    underlying: &ArchivedFnoUnderlying,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    SubscribedInstrument {
        security_id: underlying.price_feed_security_id.to_native(),
        exchange_segment: ExchangeSegment::from(&underlying.price_feed_segment),
        category: SubscriptionCategory::StockEquity,
        display_label: underlying.underlying_symbol.as_str().to_owned(),
        underlying_symbol: underlying.underlying_symbol.as_str().to_owned(),
        instrument_kind: None,
        expiry_date: None,
        strike_price: None,
        option_type: None,
        feed_mode,
    }
}

/// Creates a `SubscribedInstrument` from an archived derivative contract.
pub fn make_derivative_instrument_from_archived(
    contract: &ArchivedDerivativeContract,
    category: SubscriptionCategory,
    feed_mode: FeedMode,
) -> SubscribedInstrument {
    let strike = contract.strike_price.to_native();
    SubscribedInstrument {
        security_id: contract.security_id.to_native(),
        exchange_segment: ExchangeSegment::from(&contract.exchange_segment),
        category,
        display_label: contract.display_name.as_str().to_owned(),
        underlying_symbol: contract.underlying_symbol.as_str().to_owned(),
        instrument_kind: Some(DhanInstrumentKind::from(&contract.instrument_kind)),
        expiry_date: naive_date_from_archived_i32(&contract.expiry_date),
        strike_price: sanitize_strike_price(strike),
        option_type: contract.option_type.as_ref().map(OptionType::from),
        feed_mode,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_instrument(
        security_id: SecurityId,
        category: SubscriptionCategory,
    ) -> SubscribedInstrument {
        SubscribedInstrument {
            security_id,
            exchange_segment: ExchangeSegment::IdxI,
            category,
            display_label: format!("TEST_{security_id}"),
            underlying_symbol: "TEST".to_string(),
            instrument_kind: None,
            expiry_date: None,
            strike_price: None,
            option_type: None,
            feed_mode: FeedMode::Ticker,
        }
    }

    // 2026-05-02 PR-B: ratchet tests for `instrument_type_tag` — the
    // helper used by `movers_pipeline` to populate the
    // `instrument_type` SYMBOL column on `movers_1s`. Pins the operator's
    // 4-bucket classification: INDEX / EQUITY / FUTIDX|FUTSTK|FUTCOM|FUTCUR
    // / OPTIDX|OPTSTK|OPTFUT|OPTCUR.

    #[test]
    fn test_instrument_type_tag_returns_index_for_major_index_value() {
        let inst = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        assert_eq!(inst.instrument_type_tag(), "INDEX");
    }

    #[test]
    fn test_instrument_type_tag_returns_index_for_display_index() {
        let inst = sample_instrument(21, SubscriptionCategory::DisplayIndex);
        assert_eq!(inst.instrument_type_tag(), "INDEX");
    }

    #[test]
    fn test_instrument_type_tag_returns_equity_for_stock_equity() {
        let inst = sample_instrument(2885, SubscriptionCategory::StockEquity);
        assert_eq!(inst.instrument_type_tag(), "EQUITY");
    }

    #[test]
    fn test_instrument_type_tag_returns_optstk_for_stock_option() {
        let mut inst = sample_instrument(50000, SubscriptionCategory::StockDerivative);
        inst.instrument_kind = Some(DhanInstrumentKind::OptionStock);
        assert_eq!(inst.instrument_type_tag(), "OPTSTK");
    }

    #[test]
    fn test_instrument_type_tag_returns_futstk_for_stock_future() {
        let mut inst = sample_instrument(50001, SubscriptionCategory::StockDerivative);
        inst.instrument_kind = Some(DhanInstrumentKind::FutureStock);
        assert_eq!(inst.instrument_type_tag(), "FUTSTK");
    }

    #[test]
    fn test_instrument_type_tag_returns_optidx_for_index_option() {
        let mut inst = sample_instrument(50002, SubscriptionCategory::IndexDerivative);
        inst.instrument_kind = Some(DhanInstrumentKind::OptionIndex);
        assert_eq!(inst.instrument_type_tag(), "OPTIDX");
    }

    #[test]
    fn test_instrument_type_tag_returns_futidx_for_index_future() {
        let mut inst = sample_instrument(50003, SubscriptionCategory::IndexDerivative);
        inst.instrument_kind = Some(DhanInstrumentKind::FutureIndex);
        assert_eq!(inst.instrument_type_tag(), "FUTIDX");
    }

    #[test]
    fn test_instrument_type_tag_returns_unknown_for_derivative_without_kind() {
        // A derivative row whose DhanInstrumentKind never resolved must fall
        // to the explicit "UNKNOWN" bucket — never a wrong INDEX/EQUITY tag.
        let stock = sample_instrument(50004, SubscriptionCategory::StockDerivative);
        assert_eq!(stock.instrument_type_tag(), "UNKNOWN");
        let index = sample_instrument(50005, SubscriptionCategory::IndexDerivative);
        assert_eq!(index.instrument_type_tag(), "UNKNOWN");
    }

    #[test]
    fn test_instrument_type_tag_all_seven_buckets_are_unique() {
        // Pins the operator's 4-bucket classification: every category +
        // instrument_kind combination produces a distinct, well-defined tag.
        let buckets = [
            ("INDEX", SubscriptionCategory::MajorIndexValue, None),
            ("EQUITY", SubscriptionCategory::StockEquity, None),
            (
                "FUTIDX",
                SubscriptionCategory::IndexDerivative,
                Some(DhanInstrumentKind::FutureIndex),
            ),
            (
                "FUTSTK",
                SubscriptionCategory::StockDerivative,
                Some(DhanInstrumentKind::FutureStock),
            ),
            (
                "OPTIDX",
                SubscriptionCategory::IndexDerivative,
                Some(DhanInstrumentKind::OptionIndex),
            ),
            (
                "OPTSTK",
                SubscriptionCategory::StockDerivative,
                Some(DhanInstrumentKind::OptionStock),
            ),
        ];
        for (expected, cat, kind) in buckets {
            let mut inst = sample_instrument(1, cat);
            inst.instrument_kind = kind;
            assert_eq!(
                inst.instrument_type_tag(),
                expected,
                "category={cat:?}, kind={kind:?}"
            );
        }
    }

    #[test]
    fn test_empty_registry() {
        let registry = InstrumentRegistry::empty();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(
            registry
                .get_with_segment(13, ExchangeSegment::IdxI)
                .is_none()
        );
        assert!(!registry.contains_with_segment(13, ExchangeSegment::IdxI));
    }

    /// Ratchet: the I-P1-11 cross-segment event is NOT a data loss —
    /// `by_composite` stores both entries safely and every production
    /// caller uses `get_with_segment`. This test blocks any future
    /// regression that bumps the log back up to `error!` (which would
    /// route to Telegram via Loki and spam operators every boot for a
    /// benign Dhan CSV id reuse like NIFTY id=13 + ABB id=13).
    #[test]
    fn test_cross_segment_log_level_is_info_not_error() {
        let source = include_str!("instrument_registry.rs");
        // Anchor on a substring unique to the production log call site
        // (the test's own string literals intentionally differ).
        let prod_msg = "Dhan id reused across segments";
        let idx = source
            .find(prod_msg)
            .expect("I-P1-11 production log message must exist verbatim");
        let window_start = idx.saturating_sub(1500);
        let window = &source[window_start..idx];
        assert!(
            window.contains("tracing::info!"),
            "I-P1-11 cross-segment log must be info!, not error! or warn! \
             — composite index stores both entries, no data loss. Window: {window}"
        );
        let lines_before: Vec<&str> = window.lines().rev().take(30).collect();
        for line in &lines_before {
            assert!(
                !line.trim_start().starts_with("tracing::error!"),
                "Do not restore tracing::error! for I-P1-11 — it is not a \
                 data-loss event; downgrade kept the Telegram alert channel \
                 clear for real errors. Offending line: {line}"
            );
        }
    }

    #[test]
    fn test_from_instruments_single() {
        let instruments = vec![sample_instrument(13, SubscriptionCategory::MajorIndexValue)];
        let registry = InstrumentRegistry::from_instruments(instruments);
        assert_eq!(registry.len(), 1);
        assert!(!registry.is_empty());
        assert!(registry.contains_with_segment(13, ExchangeSegment::IdxI));
        assert!(!registry.contains_with_segment(99, ExchangeSegment::IdxI));
        let inst = registry
            .get_with_segment(13, ExchangeSegment::IdxI)
            .unwrap();
        assert_eq!(inst.security_id, 13);
        assert_eq!(inst.category, SubscriptionCategory::MajorIndexValue);
    }

    #[test]
    fn test_from_instruments_multiple_categories() {
        let instruments = vec![
            sample_instrument(13, SubscriptionCategory::MajorIndexValue),
            sample_instrument(25, SubscriptionCategory::MajorIndexValue),
            sample_instrument(21, SubscriptionCategory::DisplayIndex),
            sample_instrument(2885, SubscriptionCategory::StockEquity),
            sample_instrument(50000, SubscriptionCategory::IndexDerivative),
            sample_instrument(60000, SubscriptionCategory::StockDerivative),
        ];
        let registry = InstrumentRegistry::from_instruments(instruments);
        assert_eq!(registry.len(), 6);
        assert_eq!(
            registry.category_count(SubscriptionCategory::MajorIndexValue),
            2
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::DisplayIndex),
            1
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockEquity),
            1
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::IndexDerivative),
            1
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockDerivative),
            1
        );
    }

    #[test]
    fn test_category_count_missing_returns_zero() {
        let instruments = vec![sample_instrument(13, SubscriptionCategory::MajorIndexValue)];
        let registry = InstrumentRegistry::from_instruments(instruments);
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockDerivative),
            0
        );
    }

    #[test]
    fn test_by_exchange_segment() {
        let mut inst1 = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        inst1.exchange_segment = ExchangeSegment::IdxI;
        let mut inst2 = sample_instrument(2885, SubscriptionCategory::StockEquity);
        inst2.exchange_segment = ExchangeSegment::NseEquity;
        let mut inst3 = sample_instrument(50000, SubscriptionCategory::IndexDerivative);
        inst3.exchange_segment = ExchangeSegment::NseFno;

        let registry = InstrumentRegistry::from_instruments(vec![inst1, inst2, inst3]);
        let grouped = registry.by_exchange_segment();
        assert_eq!(grouped.get(&ExchangeSegment::IdxI).unwrap().len(), 1);
        assert_eq!(grouped.get(&ExchangeSegment::NseEquity).unwrap().len(), 1);
        assert_eq!(grouped.get(&ExchangeSegment::NseFno).unwrap().len(), 1);
        assert!(!grouped.contains_key(&ExchangeSegment::BseFno));
    }

    #[test]
    fn test_iter_returns_all() {
        let instruments = vec![
            sample_instrument(1, SubscriptionCategory::MajorIndexValue),
            sample_instrument(2, SubscriptionCategory::DisplayIndex),
            sample_instrument(3, SubscriptionCategory::StockEquity),
        ];
        let registry = InstrumentRegistry::from_instruments(instruments);
        let collected: Vec<SecurityId> = registry.iter().map(|i| i.security_id).collect();
        assert_eq!(collected.len(), 3);
        assert!(collected.contains(&1));
        assert!(collected.contains(&2));
        assert!(collected.contains(&3));
    }

    #[test]
    fn test_make_major_index_instrument() {
        let inst = make_major_index_instrument(13, "NIFTY", FeedMode::Ticker);
        assert_eq!(inst.security_id, 13);
        assert_eq!(inst.exchange_segment, ExchangeSegment::IdxI);
        assert_eq!(inst.category, SubscriptionCategory::MajorIndexValue);
        assert_eq!(inst.display_label, "NIFTY");
        assert_eq!(inst.underlying_symbol, "NIFTY");
        assert!(inst.instrument_kind.is_none());
        assert!(inst.expiry_date.is_none());
        assert!(inst.strike_price.is_none());
        assert!(inst.option_type.is_none());
        assert_eq!(inst.feed_mode, FeedMode::Ticker);
    }

    #[test]
    fn test_make_display_index_instrument() {
        let inst = make_display_index_instrument(21, "INDIA VIX", FeedMode::Ticker);
        assert_eq!(inst.category, SubscriptionCategory::DisplayIndex);
        assert_eq!(inst.display_label, "INDIA VIX");
    }

    #[test]
    fn test_make_stock_equity_instrument() {
        let underlying = FnoUnderlying {
            underlying_symbol: "RELIANCE".to_string(),
            underlying_security_id: 26000,
            price_feed_security_id: 2885,
            price_feed_segment: ExchangeSegment::NseEquity,
            derivative_segment: ExchangeSegment::NseFno,
            kind: crate::instrument_types::UnderlyingKind::Stock,
            lot_size: 250,
            contract_count: 100,
        };
        let inst = make_stock_equity_instrument(&underlying, FeedMode::Ticker);
        assert_eq!(inst.security_id, 2885);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseEquity);
        assert_eq!(inst.category, SubscriptionCategory::StockEquity);
        assert_eq!(inst.underlying_symbol, "RELIANCE");
    }

    #[test]
    fn test_make_derivative_instrument_option() {
        let contract = DerivativeContract {
            security_id: 52432,
            underlying_symbol: "NIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 3, 27).unwrap(),
            strike_price: 18000.0,
            option_type: Some(OptionType::Call),
            lot_size: 50,
            tick_size: 0.05,
            symbol_name: "NIFTY-27MAR26-18000-CE".to_string(),
            display_name: "NIFTY 18000 CE Mar26".to_string(),
        };
        let inst = make_derivative_instrument(
            &contract,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Ticker,
        );
        assert_eq!(inst.security_id, 52432);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseFno);
        assert_eq!(inst.category, SubscriptionCategory::IndexDerivative);
        assert_eq!(inst.underlying_symbol, "NIFTY");
        assert_eq!(inst.instrument_kind, Some(DhanInstrumentKind::OptionIndex));
        assert_eq!(
            inst.expiry_date,
            Some(NaiveDate::from_ymd_opt(2026, 3, 27).unwrap())
        );
        assert_eq!(inst.strike_price, Some(18000.0));
        assert_eq!(inst.option_type, Some(OptionType::Call));
    }

    #[test]
    fn test_make_derivative_instrument_future_no_strike() {
        let contract = DerivativeContract {
            security_id: 99999,
            underlying_symbol: "RELIANCE".to_string(),
            instrument_kind: DhanInstrumentKind::FutureStock,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 3, 27).unwrap(),
            strike_price: 0.0,
            option_type: None,
            lot_size: 250,
            tick_size: 0.05,
            symbol_name: "RELIANCE-27MAR26-FUT".to_string(),
            display_name: "RELIANCE FUT Mar26".to_string(),
        };
        let inst = make_derivative_instrument(
            &contract,
            SubscriptionCategory::StockDerivative,
            FeedMode::Ticker,
        );
        assert!(inst.strike_price.is_none()); // 0.0 → None
        assert!(inst.option_type.is_none());
    }

    #[test]
    fn test_subscription_category_as_str() {
        assert_eq!(
            SubscriptionCategory::MajorIndexValue.as_str(),
            "MajorIndexValue"
        );
        assert_eq!(SubscriptionCategory::DisplayIndex.as_str(), "DisplayIndex");
        assert_eq!(
            SubscriptionCategory::IndexDerivative.as_str(),
            "IndexDerivative"
        );
        assert_eq!(SubscriptionCategory::StockEquity.as_str(), "StockEquity");
        assert_eq!(
            SubscriptionCategory::StockDerivative.as_str(),
            "StockDerivative"
        );
    }

    #[test]
    fn test_subscription_category_display_all_variants() {
        assert_eq!(
            format!("{}", SubscriptionCategory::MajorIndexValue),
            "MajorIndexValue"
        );
        assert_eq!(
            format!("{}", SubscriptionCategory::DisplayIndex),
            "DisplayIndex"
        );
        assert_eq!(
            format!("{}", SubscriptionCategory::IndexDerivative),
            "IndexDerivative"
        );
        assert_eq!(
            format!("{}", SubscriptionCategory::StockEquity),
            "StockEquity"
        );
        assert_eq!(
            format!("{}", SubscriptionCategory::StockDerivative),
            "StockDerivative"
        );
    }

    #[test]
    fn test_registry_debug_format() {
        let registry = InstrumentRegistry::from_instruments(vec![sample_instrument(
            13,
            SubscriptionCategory::MajorIndexValue,
        )]);
        let debug = format!("{:?}", registry);
        assert!(debug.contains("InstrumentRegistry"));
        assert!(debug.contains("total_count: 1"));
    }

    #[test]
    fn test_duplicate_security_id_last_wins() {
        // If same security_id appears twice, the last one wins (HashMap behavior).
        let inst1 = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        let inst2 = sample_instrument(13, SubscriptionCategory::DisplayIndex);
        let registry = InstrumentRegistry::from_instruments(vec![inst1, inst2]);
        // HashMap insert order: last wins
        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry
                .get_with_segment(13, ExchangeSegment::IdxI)
                .unwrap()
                .category,
            SubscriptionCategory::DisplayIndex
        );
    }

    #[test]
    fn test_category_counts_reference() {
        let instruments = vec![
            sample_instrument(1, SubscriptionCategory::MajorIndexValue),
            sample_instrument(2, SubscriptionCategory::MajorIndexValue),
            sample_instrument(3, SubscriptionCategory::StockEquity),
        ];
        let registry = InstrumentRegistry::from_instruments(instruments);
        let counts = registry.category_counts();
        assert_eq!(counts.len(), 2);
        assert_eq!(
            *counts.get(&SubscriptionCategory::MajorIndexValue).unwrap(),
            2
        );
        assert_eq!(*counts.get(&SubscriptionCategory::StockEquity).unwrap(), 1);
    }

    // --- Archived instrument builder tests ---

    #[test]
    fn test_make_stock_equity_from_archived() {
        let underlying = FnoUnderlying {
            underlying_symbol: "RELIANCE".to_string(),
            underlying_security_id: 26000,
            price_feed_security_id: 2885,
            price_feed_segment: ExchangeSegment::NseEquity,
            derivative_segment: ExchangeSegment::NseFno,
            kind: crate::instrument_types::UnderlyingKind::Stock,
            lot_size: 250,
            contract_count: 100,
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&underlying).unwrap();
        let archived = rkyv::access::<ArchivedFnoUnderlying, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_stock_equity_instrument_from_archived(archived, FeedMode::Ticker);
        assert_eq!(inst.security_id, 2885);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseEquity);
        assert_eq!(inst.category, SubscriptionCategory::StockEquity);
        assert_eq!(inst.underlying_symbol, "RELIANCE");
        assert!(inst.instrument_kind.is_none());
        assert!(inst.expiry_date.is_none());
        assert!(inst.strike_price.is_none());
    }

    #[test]
    fn test_make_derivative_from_archived_option_with_strike() {
        let contract = DerivativeContract {
            security_id: 52432,
            underlying_symbol: "NIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 3, 27).unwrap(),
            strike_price: 18000.0,
            option_type: Some(OptionType::Call),
            lot_size: 50,
            tick_size: 0.05,
            symbol_name: "NIFTY-27MAR26-18000-CE".to_string(),
            display_name: "NIFTY 18000 CE Mar26".to_string(),
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
        let archived =
            rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_derivative_instrument_from_archived(
            archived,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Ticker,
        );
        assert_eq!(inst.security_id, 52432);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseFno);
        assert_eq!(inst.category, SubscriptionCategory::IndexDerivative);
        assert_eq!(inst.underlying_symbol, "NIFTY");
        assert_eq!(inst.instrument_kind, Some(DhanInstrumentKind::OptionIndex));
        assert_eq!(
            inst.expiry_date,
            Some(NaiveDate::from_ymd_opt(2026, 3, 27).unwrap())
        );
        assert_eq!(inst.strike_price, Some(18000.0));
        assert_eq!(inst.option_type, Some(OptionType::Call));
    }

    #[test]
    fn test_make_derivative_from_archived_future_zero_strike() {
        let contract = DerivativeContract {
            security_id: 99999,
            underlying_symbol: "RELIANCE".to_string(),
            instrument_kind: DhanInstrumentKind::FutureStock,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 3, 27).unwrap(),
            strike_price: 0.0,
            option_type: None,
            lot_size: 250,
            tick_size: 0.05,
            symbol_name: "RELIANCE-27MAR26-FUT".to_string(),
            display_name: "RELIANCE FUT Mar26".to_string(),
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
        let archived =
            rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_derivative_instrument_from_archived(
            archived,
            SubscriptionCategory::StockDerivative,
            FeedMode::Ticker,
        );
        assert!(inst.strike_price.is_none()); // 0.0 → None
        assert!(inst.option_type.is_none());
        assert_eq!(inst.instrument_kind, Some(DhanInstrumentKind::FutureStock));
    }

    // --- Category counting with all 5 categories ---

    #[test]
    fn test_category_counts_all_five_categories() {
        let instruments = vec![
            sample_instrument(1, SubscriptionCategory::MajorIndexValue),
            sample_instrument(2, SubscriptionCategory::MajorIndexValue),
            sample_instrument(3, SubscriptionCategory::MajorIndexValue),
            sample_instrument(10, SubscriptionCategory::DisplayIndex),
            sample_instrument(11, SubscriptionCategory::DisplayIndex),
            sample_instrument(100, SubscriptionCategory::IndexDerivative),
            sample_instrument(101, SubscriptionCategory::IndexDerivative),
            sample_instrument(102, SubscriptionCategory::IndexDerivative),
            sample_instrument(103, SubscriptionCategory::IndexDerivative),
            sample_instrument(200, SubscriptionCategory::StockEquity),
            sample_instrument(300, SubscriptionCategory::StockDerivative),
            sample_instrument(301, SubscriptionCategory::StockDerivative),
        ];
        let registry = InstrumentRegistry::from_instruments(instruments);
        assert_eq!(registry.len(), 12);

        assert_eq!(
            registry.category_count(SubscriptionCategory::MajorIndexValue),
            3,
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::DisplayIndex),
            2,
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::IndexDerivative),
            4,
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockEquity),
            1,
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockDerivative),
            2,
        );

        // category_counts() map should have exactly 5 entries
        let counts = registry.category_counts();
        assert_eq!(counts.len(), 5);

        // Sum of all category counts should equal total
        let sum: usize = counts.values().sum();
        assert_eq!(sum, registry.len());
    }

    // --- Archived builder: stock equity with BSE segment ---

    #[test]
    fn test_make_stock_equity_from_archived_bse_segment() {
        let underlying = FnoUnderlying {
            underlying_symbol: "SENSEX_STOCK".to_string(),
            underlying_security_id: 30000,
            price_feed_security_id: 5001,
            price_feed_segment: ExchangeSegment::BseEquity,
            derivative_segment: ExchangeSegment::BseFno,
            kind: crate::instrument_types::UnderlyingKind::Stock,
            lot_size: 100,
            contract_count: 50,
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&underlying).unwrap();
        let archived = rkyv::access::<ArchivedFnoUnderlying, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_stock_equity_instrument_from_archived(archived, FeedMode::Quote);

        assert_eq!(inst.security_id, 5001);
        assert_eq!(inst.exchange_segment, ExchangeSegment::BseEquity);
        assert_eq!(inst.category, SubscriptionCategory::StockEquity);
        assert_eq!(inst.underlying_symbol, "SENSEX_STOCK");
        assert_eq!(inst.display_label, "SENSEX_STOCK");
        assert_eq!(inst.feed_mode, FeedMode::Quote);
        assert!(inst.instrument_kind.is_none());
        assert!(inst.expiry_date.is_none());
        assert!(inst.strike_price.is_none());
        assert!(inst.option_type.is_none());
    }

    // --- Archived builder: derivative with Put option ---

    #[test]
    fn test_make_derivative_from_archived_put_option() {
        let contract = DerivativeContract {
            security_id: 52500,
            underlying_symbol: "BANKNIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 4, 30).unwrap(),
            strike_price: 45000.0,
            option_type: Some(OptionType::Put),
            lot_size: 15,
            tick_size: 0.05,
            symbol_name: "BANKNIFTY-30APR26-45000-PE".to_string(),
            display_name: "BANKNIFTY 45000 PE Apr26".to_string(),
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
        let archived =
            rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_derivative_instrument_from_archived(
            archived,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Full,
        );

        assert_eq!(inst.security_id, 52500);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseFno);
        assert_eq!(inst.category, SubscriptionCategory::IndexDerivative);
        assert_eq!(inst.underlying_symbol, "BANKNIFTY");
        assert_eq!(inst.display_label, "BANKNIFTY 45000 PE Apr26");
        assert_eq!(inst.instrument_kind, Some(DhanInstrumentKind::OptionIndex));
        assert_eq!(
            inst.expiry_date,
            Some(NaiveDate::from_ymd_opt(2026, 4, 30).unwrap())
        );
        assert_eq!(inst.strike_price, Some(45000.0));
        assert_eq!(inst.option_type, Some(OptionType::Put));
        assert_eq!(inst.feed_mode, FeedMode::Full);
    }

    // --- by_exchange_segment with multiple instruments per segment ---

    #[test]
    fn test_by_exchange_segment_multiple_per_segment() {
        let mut inst1 = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        inst1.exchange_segment = ExchangeSegment::IdxI;
        let mut inst2 = sample_instrument(25, SubscriptionCategory::MajorIndexValue);
        inst2.exchange_segment = ExchangeSegment::IdxI;
        let mut inst3 = sample_instrument(2885, SubscriptionCategory::StockEquity);
        inst3.exchange_segment = ExchangeSegment::NseEquity;
        let mut inst4 = sample_instrument(2886, SubscriptionCategory::StockEquity);
        inst4.exchange_segment = ExchangeSegment::NseEquity;
        let mut inst5 = sample_instrument(50000, SubscriptionCategory::IndexDerivative);
        inst5.exchange_segment = ExchangeSegment::NseFno;

        let registry =
            InstrumentRegistry::from_instruments(vec![inst1, inst2, inst3, inst4, inst5]);
        let grouped = registry.by_exchange_segment();

        assert_eq!(grouped.len(), 3); // 3 distinct segments
        assert_eq!(grouped.get(&ExchangeSegment::IdxI).unwrap().len(), 2);
        assert_eq!(grouped.get(&ExchangeSegment::NseEquity).unwrap().len(), 2);
        assert_eq!(grouped.get(&ExchangeSegment::NseFno).unwrap().len(), 1);
    }

    // --- Registry clone produces independent copy ---

    #[test]
    fn test_registry_clone_is_independent() {
        let instruments = vec![
            sample_instrument(1, SubscriptionCategory::MajorIndexValue),
            sample_instrument(2, SubscriptionCategory::StockEquity),
        ];
        let original = InstrumentRegistry::from_instruments(instruments);
        let cloned = original.clone();

        assert_eq!(original.len(), cloned.len());
        assert!(cloned.contains_with_segment(1, ExchangeSegment::IdxI));
        assert!(cloned.contains_with_segment(2, ExchangeSegment::IdxI));
        assert_eq!(
            cloned.category_count(SubscriptionCategory::MajorIndexValue),
            1,
        );
    }

    // --- iter count matches len ---

    #[test]
    fn test_iter_count_matches_len() {
        let instruments = vec![
            sample_instrument(1, SubscriptionCategory::MajorIndexValue),
            sample_instrument(2, SubscriptionCategory::DisplayIndex),
            sample_instrument(3, SubscriptionCategory::StockEquity),
            sample_instrument(4, SubscriptionCategory::IndexDerivative),
            sample_instrument(5, SubscriptionCategory::StockDerivative),
        ];
        let registry = InstrumentRegistry::from_instruments(instruments);
        assert_eq!(registry.iter().count(), registry.len());
    }

    // --- Empty registry edge cases ---

    #[test]
    fn test_empty_registry_by_exchange_segment() {
        let registry = InstrumentRegistry::empty();
        let grouped = registry.by_exchange_segment();
        assert!(grouped.is_empty());
    }

    #[test]
    fn test_empty_registry_category_counts_empty() {
        let registry = InstrumentRegistry::empty();
        assert!(registry.category_counts().is_empty());
        assert_eq!(
            registry.category_count(SubscriptionCategory::MajorIndexValue),
            0,
        );
    }

    #[test]
    fn test_empty_registry_iter_empty() {
        let registry = InstrumentRegistry::empty();
        assert_eq!(registry.iter().count(), 0);
    }

    // --- make_derivative_instrument with stock derivative category ---

    #[test]
    fn test_make_derivative_instrument_stock_derivative_category() {
        let contract = DerivativeContract {
            security_id: 70000,
            underlying_symbol: "HDFCBANK".to_string(),
            instrument_kind: DhanInstrumentKind::OptionStock,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 3, 27).unwrap(),
            strike_price: 1700.0,
            option_type: Some(OptionType::Call),
            lot_size: 550,
            tick_size: 0.05,
            symbol_name: "HDFCBANK-27MAR26-1700-CE".to_string(),
            display_name: "HDFCBANK 1700 CE Mar26".to_string(),
        };
        let inst = make_derivative_instrument(
            &contract,
            SubscriptionCategory::StockDerivative,
            FeedMode::Quote,
        );
        assert_eq!(inst.security_id, 70000);
        assert_eq!(inst.category, SubscriptionCategory::StockDerivative);
        assert_eq!(inst.underlying_symbol, "HDFCBANK");
        assert_eq!(inst.instrument_kind, Some(DhanInstrumentKind::OptionStock));
        assert_eq!(inst.strike_price, Some(1700.0));
        assert_eq!(inst.option_type, Some(OptionType::Call));
        assert_eq!(inst.feed_mode, FeedMode::Quote);
    }

    // --- SubscriptionCategory hash used as HashMap key ---

    #[test]
    fn test_subscription_category_hash_all_distinct() {
        use std::collections::HashSet;
        let categories = [
            SubscriptionCategory::MajorIndexValue,
            SubscriptionCategory::DisplayIndex,
            SubscriptionCategory::IndexDerivative,
            SubscriptionCategory::StockEquity,
            SubscriptionCategory::StockDerivative,
        ];
        let set: HashSet<SubscriptionCategory> = categories.iter().copied().collect();
        assert_eq!(set.len(), 5);
    }

    // --- Underlying reverse lookup tests ---

    #[test]
    fn test_underlying_reverse_lookup() {
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.underlying_symbol = "NIFTY".to_string();
        let mut reliance = sample_instrument(2885, SubscriptionCategory::StockEquity);
        reliance.underlying_symbol = "RELIANCE".to_string();
        let registry = InstrumentRegistry::from_instruments(vec![nifty, reliance]);

        assert_eq!(registry.get_underlying_security_id("NIFTY"), Some(13));
        assert_eq!(registry.get_underlying_security_id("RELIANCE"), Some(2885));
    }

    #[test]
    fn test_underlying_reverse_lookup_missing() {
        let nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        let registry = InstrumentRegistry::from_instruments(vec![nifty]);
        assert_eq!(registry.get_underlying_security_id("BANKNIFTY"), None);
    }

    #[test]
    fn test_underlying_reverse_lookup_excludes_derivatives() {
        // Derivatives should NOT appear in the reverse lookup
        let mut deriv = sample_instrument(50000, SubscriptionCategory::IndexDerivative);
        deriv.underlying_symbol = "NIFTY".to_string();
        let registry = InstrumentRegistry::from_instruments(vec![deriv]);
        // Derivative with underlying_symbol = "NIFTY" should not be in reverse map
        assert_eq!(registry.get_underlying_security_id("NIFTY"), None);
    }

    #[test]
    fn test_underlying_reverse_lookup_empty_registry() {
        let registry = InstrumentRegistry::empty();
        assert_eq!(registry.get_underlying_security_id("NIFTY"), None);
    }

    // I-P1-11 (2026-04-17): Regression tests for segment-aware iteration.
    // Dhan reuses numeric `security_id` across different segments
    // (e.g. NIFTY IDX_I id=13 + some NSE_EQ id=13). The subscription builder
    // in `main.rs` pipes `registry.iter()` into `InstrumentSubscription`.
    // If `iter()` returned the legacy `self.instruments.values()` only one
    // of the two colliding entries would receive a subscribe message to
    // Dhan — the symptom observed live on 2026-04-17 where NIFTY IDX_I
    // ticks never arrived in the tick table even though the registry
    // nominally contained the entry.

    #[test]
    fn test_iter_returns_both_colliding_segments() {
        let mut nifty_idx = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty_idx.exchange_segment = ExchangeSegment::IdxI;
        nifty_idx.underlying_symbol = "NIFTY".to_string();
        nifty_idx.display_label = "NIFTY".to_string();

        let mut stock_id13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock_id13.exchange_segment = ExchangeSegment::NseEquity;
        stock_id13.underlying_symbol = "ZZSTOCK".to_string();
        stock_id13.display_label = "ZZSTOCK".to_string();

        let registry = InstrumentRegistry::from_instruments(vec![nifty_idx, stock_id13]);

        // iter() MUST yield BOTH entries — one per (id, segment) pair.
        let collected: Vec<(SecurityId, ExchangeSegment)> = registry
            .iter()
            .map(|i| (i.security_id, i.exchange_segment))
            .collect();
        assert_eq!(
            collected.len(),
            2,
            "iter() must yield both colliding entries"
        );
        assert!(collected.contains(&(13, ExchangeSegment::IdxI)));
        assert!(collected.contains(&(13, ExchangeSegment::NseEquity)));
    }

    #[test]
    fn test_by_exchange_segment_returns_both_colliding_segments() {
        let mut nifty_idx = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty_idx.exchange_segment = ExchangeSegment::IdxI;
        let mut stock_id13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock_id13.exchange_segment = ExchangeSegment::NseEquity;

        let registry = InstrumentRegistry::from_instruments(vec![nifty_idx, stock_id13]);
        let grouped = registry.by_exchange_segment();

        // Both segments present, each holds the id=13 entry.
        assert_eq!(grouped.get(&ExchangeSegment::IdxI).unwrap(), &vec![13]);
        assert_eq!(grouped.get(&ExchangeSegment::NseEquity).unwrap(), &vec![13]);
    }

    #[test]
    fn test_len_counts_both_colliding_segments() {
        let mut nifty_idx = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty_idx.exchange_segment = ExchangeSegment::IdxI;
        let mut stock_id13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock_id13.exchange_segment = ExchangeSegment::NseEquity;

        let registry = InstrumentRegistry::from_instruments(vec![nifty_idx, stock_id13]);
        // Composite map holds both; len() reflects that.
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn test_category_counts_include_both_colliding_segments() {
        let mut nifty_idx = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty_idx.exchange_segment = ExchangeSegment::IdxI;
        let mut stock_id13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock_id13.exchange_segment = ExchangeSegment::NseEquity;

        let registry = InstrumentRegistry::from_instruments(vec![nifty_idx, stock_id13]);
        // Each entry's category is counted independently.
        assert_eq!(
            registry.category_count(SubscriptionCategory::MajorIndexValue),
            1
        );
        assert_eq!(
            registry.category_count(SubscriptionCategory::StockEquity),
            1
        );
    }

    // I-P1-11 gap G (2026-04-17): cross-segment collision counter
    // is exposed for Prometheus metric emission by callers.

    #[test]
    fn test_cross_segment_collisions_zero_when_no_collisions() {
        let registry = InstrumentRegistry::from_instruments(vec![
            sample_instrument(13, SubscriptionCategory::MajorIndexValue),
            sample_instrument(25, SubscriptionCategory::MajorIndexValue),
        ]);
        assert_eq!(
            registry.cross_segment_collisions(),
            0,
            "no collisions in a clean universe"
        );
    }

    #[test]
    fn test_cross_segment_collisions_counts_both_colliding_pairs() {
        // Two distinct id-level collisions: id=13 and id=27.
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.exchange_segment = ExchangeSegment::IdxI;
        let mut stock13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock13.exchange_segment = ExchangeSegment::NseEquity;
        let mut finnifty = sample_instrument(27, SubscriptionCategory::MajorIndexValue);
        finnifty.exchange_segment = ExchangeSegment::IdxI;
        let mut stock27 = sample_instrument(27, SubscriptionCategory::StockEquity);
        stock27.exchange_segment = ExchangeSegment::NseEquity;

        let registry =
            InstrumentRegistry::from_instruments(vec![nifty, stock13, finnifty, stock27]);
        assert_eq!(
            registry.cross_segment_collisions(),
            2,
            "two colliding id-pairs must report count=2"
        );
    }

    #[test]
    fn test_cross_segment_collisions_ignores_same_segment_duplicates() {
        // Two entries with same id AND same segment — this is a different
        // bug class (non-unique id within a segment). The cross-segment
        // counter must NOT increment for this.
        let inst1 = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        let inst2 = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        let registry = InstrumentRegistry::from_instruments(vec![inst1, inst2]);
        assert_eq!(
            registry.cross_segment_collisions(),
            0,
            "same-segment duplicate is NOT a cross-segment collision"
        );
    }

    // PR #288 (2026-04-19): collision_pairs() getter tests.
    #[test]
    fn test_collision_pairs_empty_when_no_collisions() {
        let registry = InstrumentRegistry::from_instruments(vec![
            sample_instrument(13, SubscriptionCategory::MajorIndexValue),
            sample_instrument(25, SubscriptionCategory::MajorIndexValue),
        ]);
        assert!(
            registry.collision_pairs().is_empty(),
            "no collisions -> collision_pairs is empty"
        );
    }

    #[test]
    fn test_collision_pairs_records_each_id_with_both_segments() {
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.exchange_segment = ExchangeSegment::IdxI;
        let mut stock13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock13.exchange_segment = ExchangeSegment::NseEquity;
        let registry = InstrumentRegistry::from_instruments(vec![nifty, stock13]);
        let pairs = registry.collision_pairs();
        assert_eq!(pairs.len(), 1, "exactly one id collided");
        assert_eq!(pairs[0].0, 13, "collision was on id=13");
        assert_ne!(
            pairs[0].1, pairs[0].2,
            "losing and winning segments must differ"
        );
        let segments = [pairs[0].1, pairs[0].2];
        assert!(
            segments.contains(&ExchangeSegment::IdxI),
            "IDX_I must appear in the collision pair"
        );
        assert!(
            segments.contains(&ExchangeSegment::NseEquity),
            "NSE_EQ must appear in the collision pair"
        );
    }

    #[test]
    fn test_collision_pairs_length_matches_count() {
        let mut a = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        a.exchange_segment = ExchangeSegment::IdxI;
        let mut b = sample_instrument(13, SubscriptionCategory::StockEquity);
        b.exchange_segment = ExchangeSegment::NseEquity;
        let mut c = sample_instrument(27, SubscriptionCategory::MajorIndexValue);
        c.exchange_segment = ExchangeSegment::IdxI;
        let mut d = sample_instrument(27, SubscriptionCategory::StockEquity);
        d.exchange_segment = ExchangeSegment::NseEquity;
        let registry = InstrumentRegistry::from_instruments(vec![a, b, c, d]);
        assert_eq!(
            registry.collision_pairs().len() as u64,
            registry.cross_segment_collisions(),
            "collision_pairs().len() must equal cross_segment_collisions()"
        );
    }

    #[test]
    fn test_empty_registry_collision_pairs_is_empty() {
        assert!(InstrumentRegistry::empty().collision_pairs().is_empty());
    }

    #[test]
    fn test_empty_registry_cross_segment_collisions_is_zero() {
        assert_eq!(InstrumentRegistry::empty().cross_segment_collisions(), 0);
    }

    #[test]
    fn test_underlying_reverse_lookup_distinct_symbols_across_colliding_ids() {
        // NIFTY IDX_I id=13 AND a stock named ZZSTOCK id=13 in NSE_EQ.
        // Both should register their own symbol → id mapping regardless
        // of HashMap insertion order (by_composite iteration is order-
        // independent for distinct symbols).
        let mut nifty_idx = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty_idx.exchange_segment = ExchangeSegment::IdxI;
        nifty_idx.underlying_symbol = "NIFTY".to_string();
        let mut stock_id13 = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock_id13.exchange_segment = ExchangeSegment::NseEquity;
        stock_id13.underlying_symbol = "ZZSTOCK".to_string();

        let registry = InstrumentRegistry::from_instruments(vec![nifty_idx, stock_id13]);
        assert_eq!(registry.get_underlying_security_id("NIFTY"), Some(13));
        assert_eq!(registry.get_underlying_security_id("ZZSTOCK"), Some(13));
    }

    #[test]
    fn test_get_with_segment_disambiguates_cross_segment_collision() {
        // I-P1-11: direct test for get_with_segment (instrument_registry.rs:340-346).
        // When id=13 exists in both IDX_I and NSE_EQ, get_with_segment must return
        // the correct entry for each segment independently.
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.exchange_segment = ExchangeSegment::IdxI;
        nifty.underlying_symbol = "NIFTY".to_string();
        let mut stock = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock.exchange_segment = ExchangeSegment::NseEquity;
        stock.underlying_symbol = "ZZSTOCK".to_string();

        let registry = InstrumentRegistry::from_instruments(vec![nifty, stock]);

        let idx = registry
            .get_with_segment(13, ExchangeSegment::IdxI)
            .expect("IDX_I entry must be retrievable by composite key");
        assert_eq!(idx.underlying_symbol, "NIFTY");
        assert_eq!(idx.exchange_segment, ExchangeSegment::IdxI);

        let eq = registry
            .get_with_segment(13, ExchangeSegment::NseEquity)
            .expect("NSE_EQ entry must be retrievable by composite key");
        assert_eq!(eq.underlying_symbol, "ZZSTOCK");
        assert_eq!(eq.exchange_segment, ExchangeSegment::NseEquity);

        // A non-registered (id, segment) pair returns None.
        assert!(
            registry
                .get_with_segment(13, ExchangeSegment::NseFno)
                .is_none()
        );
        assert!(
            registry
                .get_with_segment(9_999, ExchangeSegment::IdxI)
                .is_none()
        );
    }

    #[test]
    fn test_contains_with_segment_matches_get_with_segment() {
        // I-P1-11: direct test for contains_with_segment
        // (instrument_registry.rs:354-356). Must agree with get_with_segment
        // on every queried pair.
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.exchange_segment = ExchangeSegment::IdxI;
        let mut stock = sample_instrument(13, SubscriptionCategory::StockEquity);
        stock.exchange_segment = ExchangeSegment::NseEquity;

        let registry = InstrumentRegistry::from_instruments(vec![nifty, stock]);

        assert!(registry.contains_with_segment(13, ExchangeSegment::IdxI));
        assert!(registry.contains_with_segment(13, ExchangeSegment::NseEquity));
        assert!(!registry.contains_with_segment(13, ExchangeSegment::NseFno));
        assert!(!registry.contains_with_segment(9_999, ExchangeSegment::IdxI));
    }

    #[test]
    fn test_get_underlying_security_id_found_and_missing() {
        let mut nifty = sample_instrument(13, SubscriptionCategory::MajorIndexValue);
        nifty.exchange_segment = ExchangeSegment::IdxI;
        nifty.underlying_symbol = "NIFTY".to_string();
        let registry = InstrumentRegistry::from_instruments(vec![nifty]);
        assert_eq!(registry.get_underlying_security_id("NIFTY"), Some(13));
        assert_eq!(registry.get_underlying_security_id("UNKNOWN"), None);
    }

    #[test]
    fn test_make_stock_equity_instrument_from_archived_preserves_fields() {
        let underlying = FnoUnderlying {
            underlying_symbol: "INFY".to_string(),
            underlying_security_id: 1594,
            price_feed_security_id: 1594,
            price_feed_segment: ExchangeSegment::NseEquity,
            derivative_segment: ExchangeSegment::NseFno,
            kind: crate::instrument_types::UnderlyingKind::Stock,
            lot_size: 400,
            contract_count: 40,
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&underlying).unwrap();
        let archived = rkyv::access::<ArchivedFnoUnderlying, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_stock_equity_instrument_from_archived(archived, FeedMode::Full);
        assert_eq!(inst.security_id, 1594);
        assert_eq!(inst.exchange_segment, ExchangeSegment::NseEquity);
        assert_eq!(inst.category, SubscriptionCategory::StockEquity);
        assert_eq!(inst.display_label, "INFY");
        assert_eq!(inst.feed_mode, FeedMode::Full);
    }

    #[test]
    fn test_make_derivative_instrument_from_archived_maps_strike_and_option_type() {
        let contract = DerivativeContract {
            security_id: 61234,
            underlying_symbol: "BANKNIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 4, 30).unwrap(),
            strike_price: 51000.0,
            option_type: Some(OptionType::Put),
            lot_size: 15,
            tick_size: 0.05,
            symbol_name: "BANKNIFTY-30APR26-51000-PE".to_string(),
            display_name: "BANKNIFTY 51000 PE Apr26".to_string(),
        };
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
        let archived =
            rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
        let inst = make_derivative_instrument_from_archived(
            archived,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Quote,
        );
        assert_eq!(inst.security_id, 61234);
        assert_eq!(inst.strike_price, Some(51000.0));
        assert_eq!(inst.option_type, Some(OptionType::Put));
        assert_eq!(inst.feed_mode, FeedMode::Quote);
    }

    #[test]
    fn test_underlying_reverse_lookup_tie_breaking_is_deterministic_min_security_id() {
        let mut nse = sample_instrument(2885, SubscriptionCategory::StockEquity);
        nse.exchange_segment = ExchangeSegment::NseEquity;
        nse.underlying_symbol = "RELIANCE".to_string();

        let mut bse = sample_instrument(500_325, SubscriptionCategory::StockEquity);
        bse.exchange_segment = ExchangeSegment::BseEquity;
        bse.underlying_symbol = "RELIANCE".to_string();

        let mut idx_low = sample_instrument(99, SubscriptionCategory::MajorIndexValue);
        idx_low.exchange_segment = ExchangeSegment::IdxI;
        idx_low.underlying_symbol = "RELIANCE".to_string();

        // Regardless of insertion order (and HashMap seed randomization), the
        // minimum security_id always wins deterministically.
        for order in [
            vec![nse.clone(), bse.clone(), idx_low.clone()],
            vec![bse.clone(), nse.clone(), idx_low.clone()],
            vec![idx_low.clone(), bse.clone(), nse.clone()],
            vec![bse, idx_low, nse],
        ] {
            let registry = InstrumentRegistry::from_instruments(order);
            assert_eq!(registry.get_underlying_security_id("RELIANCE"), Some(99));
        }
    }

    #[test]
    fn test_make_derivative_instrument_rejects_non_finite_and_non_positive_strikes() {
        let base_contract = |strike_price: f64| DerivativeContract {
            security_id: 77_001,
            underlying_symbol: "NIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 4, 30).unwrap(),
            strike_price,
            option_type: Some(OptionType::Call),
            lot_size: 75,
            tick_size: 0.05,
            symbol_name: "NIFTY-BAD".to_string(),
            display_name: "NIFTY BAD".to_string(),
        };

        for bad_strike in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -25_000.0,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
        ] {
            let contract = base_contract(bad_strike);
            let live = make_derivative_instrument(
                &contract,
                SubscriptionCategory::IndexDerivative,
                FeedMode::Quote,
            );
            assert!(
                live.strike_price.is_none(),
                "live builder must reject strike {bad_strike:?}"
            );

            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
            let archived =
                rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
            let from_archived = make_derivative_instrument_from_archived(
                archived,
                SubscriptionCategory::IndexDerivative,
                FeedMode::Quote,
            );
            assert!(
                from_archived.strike_price.is_none(),
                "archived builder must reject strike {bad_strike:?}"
            );
        }

        // Valid positive finite strikes are accepted identically on both paths.
        for good_strike in [f64::MIN_POSITIVE, 0.05, 24_500.5] {
            let contract = base_contract(good_strike);
            let live = make_derivative_instrument(
                &contract,
                SubscriptionCategory::IndexDerivative,
                FeedMode::Quote,
            );
            assert_eq!(live.strike_price, Some(good_strike));

            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).unwrap();
            let archived =
                rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).unwrap();
            let from_archived = make_derivative_instrument_from_archived(
                archived,
                SubscriptionCategory::IndexDerivative,
                FeedMode::Quote,
            );
            assert_eq!(from_archived.strike_price, Some(good_strike));
        }
    }
}
