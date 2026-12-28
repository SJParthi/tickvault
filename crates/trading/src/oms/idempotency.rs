//! Order idempotency using UUID v4 correlation IDs.
//!
//! Each order placed through the OMS gets a unique correlation ID.
//! Dhan echoes this ID back in the place response and in WebSocket order updates,
//! enabling matching between our request and the resulting order.
//!
//! Dhan `correlationId` max length is **30 characters**, charset `[a-zA-Z0-9 _-]`.
//! UUID v4 (36 chars) exceeds this limit, so we strip hyphens to produce a
//! 32-char hex string, then truncate to 30 chars. This preserves 120 bits of
//! entropy (30 hex chars = 120 bits), which is collision-safe for our volume.
//!
//! # Phase 1 (current)
//! In-memory map of `correlation_id → order_id`, **bounded** at
//! [`MAX_TRACKED_CORRELATIONS`]. Sufficient for single-instance deployment.
//!
//! ## Space (2026-08-10 — the bound and the inline key)
//!
//! Before: `HashMap<String, String>` with no cap, no eviction, and — the
//! actual defect — no flag saying so. `track()` only ever inserted; the sole
//! removal was the wholesale [`CorrelationTracker::clear`] on daily reset.
//! Growth was therefore bounded only by the EXTERNAL convention that the
//! broker's daily order ceiling is a few thousand; the type enforced nothing,
//! and a runaway retry loop (or a future multi-day process) would grow it
//! without limit and without a single log line.
//!
//! Now, two changes:
//!
//! 1. **Hard cap, fail-closed and LOUD.** At [`MAX_TRACKED_CORRELATIONS`] the
//!    tracker REFUSES the new correlation — it never evicts an existing one.
//!    A correlation ID is an ORDER-TRACKING IDENTITY: evicting one silently
//!    orphans a broker response that can no longer be matched back to the
//!    request that produced it. The refusal returns [`TrackOutcome`], fires
//!    `error!(code = OMS-GAP-05)` **carrying both IDs** (so the mapping the
//!    tracker refused to hold is still recoverable by hand from the log), and
//!    increments `tv_oms_correlations_refused_total`.
//! 2. **Inline `Copy` key, no per-entry key allocation.** The key is a
//!    [`CorrelationKey`] — `[u8; 30] + len`, sized by Dhan's own 30-char
//!    `correlationId` limit — instead of a heap `String`. One fewer
//!    allocation per order, and a per-entry footprint that is now a fixed,
//!    statable number rather than "however long the caller's string was".
//!    The VALUE stays a `String`: Dhan's `order_id` has no documented length
//!    bound, and inventing one would be the same unflagged assumption this
//!    change exists to remove.
//!
//! **Known limitation (unchanged):** On crash, all mappings are lost. The
//! reconciliation module (`reconciliation.rs`) re-syncs state from Dhan REST
//! API on startup. Phase 2 persistence: reuse the file-based token-cache
//! pattern (`crates/core/src/auth/token_cache.rs`) — Valkey was removed in #O4.

use std::collections::HashMap;

use tickvault_common::constants::DHAN_CORRELATION_ID_MAX_LENGTH;
use tickvault_common::error_code::ErrorCode;
use tracing::error;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Capacity bound
// ---------------------------------------------------------------------------

/// Hard cap on distinct tracked correlations.
///
/// Sized as ~7x the documented Dhan daily order ceiling (7,000 orders/day —
/// CLAUDE.md "rate limiter (GCRA: 10/sec, 7000/day)"), and the map is cleared
/// on every daily reset. It therefore CANNOT bite normal operation — which is
/// the point: it exists so that an abnormal one (a retry storm, a reset that
/// never runs, a process living across days) is BOUNDED and LOUD instead of
/// growing until the box dies.
///
/// Memory ceiling at the cap: 50,000 × (32 B inline key + 24 B `String`
/// header + the order-id bytes) ≈ 5 MB — a stated ceiling, not a hope.
/// Raising it is a deliberate, reviewable edit.
pub const MAX_TRACKED_CORRELATIONS: usize = 50_000;

/// Correlation ids generated AHEAD of use, on the cold path.
///
/// # Why (2026-10-30, the order-path sub-microsecond work)
///
/// Measured on the x86 dev container with the production metrics recorder
/// installed: `Uuid::new_v4()` is one OS random-number call, about 290 ns of
/// the 333 ns [`CorrelationTracker::generate_id`] took, and the paper
/// placement as a whole was 1.18 µs at p50 and 5.5 µs at p99. The id is
/// random either way; WHEN it is drawn does not change what it is. So
/// [`CorrelationTracker::new`] and [`CorrelationTracker::clear`] (boot and the
/// 16:00 IST daily reset, both cold) draw this many ids into a pool, and
/// [`CorrelationTracker::next_id`] hands one out with no OS call.
///
/// Each pooled id is used once (popped) and is the same 30-character
/// lowercase-hex UUID v4 prefix `generate_id` returns. A pool that runs dry
/// (more than this many orders in one day) falls back to `generate_id`, so
/// the worst case is exactly today's cost, never a refusal.
///
/// Space: 256 × 30 B = 7.5 KiB per tracker, fixed. Refill time: up to 256 OS
/// calls (about 75 µs measured), at boot and at the daily reset only.
pub const CORRELATION_ID_POOL_SIZE: usize = 256;

/// Outcome of [`CorrelationTracker::track`].
///
/// Deliberately NOT `#[must_use]`: existing call sites in the OMS engine
/// invoke `track()` as a statement, and a `must_use` here would break the
/// build for every one of them without making any of them safer today. The
/// refusal arms are already loud on their own (coded `error!` + counter); the
/// return value exists so a caller CAN branch once there is something useful
/// to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackOutcome {
    /// New correlation recorded.
    Tracked,
    /// An existing correlation ID's order ID was overwritten (the pre-2026-08-10
    /// `HashMap::insert` behaviour, now named).
    Replaced,
    /// REFUSED — the tracker is at [`MAX_TRACKED_CORRELATIONS`]. The mapping
    /// is NOT held in memory; the coded `error!` carries both IDs.
    CapacityExhausted,
    /// REFUSED — the correlation ID exceeds [`DHAN_CORRELATION_ID_MAX_LENGTH`]
    /// bytes and cannot be stored inline.
    ///
    /// Truncating to fit was rejected: two distinct IDs sharing a 30-byte
    /// prefix would collide and match the WRONG order. An over-long ID is
    /// also one Dhan itself would reject, so it can never round-trip through
    /// the broker anyway — refusing loudly is the honest answer.
    IdTooLong,
}

// ---------------------------------------------------------------------------
// CorrelationKey — inline, Copy, no heap
// ---------------------------------------------------------------------------

/// Fixed-size correlation-ID key: at most [`DHAN_CORRELATION_ID_MAX_LENGTH`]
/// bytes held INLINE, so a tracked correlation costs zero key allocations.
///
/// Unused tail bytes are always zero, so the derived `Eq`/`Hash` over
/// `(len, bytes)` agree with byte-string equality of the used prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CorrelationKey {
    len: u8,
    bytes: [u8; DHAN_CORRELATION_ID_MAX_LENGTH],
}

impl CorrelationKey {
    /// Returns `None` when the ID does not fit — NEVER a truncation (see
    /// [`TrackOutcome::IdTooLong`]).
    fn new(id: &str) -> Option<Self> {
        let src = id.as_bytes();
        if src.len() > DHAN_CORRELATION_ID_MAX_LENGTH {
            return None;
        }
        let mut bytes = [0u8; DHAN_CORRELATION_ID_MAX_LENGTH];
        bytes[..src.len()].copy_from_slice(src);
        Some(Self {
            len: src.len() as u8,
            bytes,
        })
    }
    /// Returns the inline correlation ID bytes as a UTF-8 string slice.
    fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).ok()
    }
}

// ---------------------------------------------------------------------------
// CorrelationTracker
// ---------------------------------------------------------------------------

/// Target of a tracked correlation ID.
enum CorrelationTarget {
    /// Single-order correlation ID mapping unambiguously to one canonical order ID.
    Single(String),
    /// Multi-slice correlation ID shared across N > 1 slice orders.
    /// Must NEVER resolve to a single slice via correlation fallback in `handle_order_update`.
    MultiSlice,
}

/// Tracks correlation ID to order ID mappings for idempotency.
///
/// Used to match Dhan's asynchronous order responses with our requests.
/// Bounded at [`MAX_TRACKED_CORRELATIONS`] — see the module docs for the
/// refuse-never-evict rationale.
pub struct CorrelationTracker {
    /// Maps correlation_id (our UUID, inline) → single order_id or multi-slice sentinel.
    index: HashMap<CorrelationKey, CorrelationTarget, ahash::RandomState>,
    /// Ids drawn ahead of use; see [`CORRELATION_ID_POOL_SIZE`].
    id_pool: Vec<[u8; DHAN_CORRELATION_ID_MAX_LENGTH]>,
}

impl Default for CorrelationTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CorrelationTracker {
    /// Creates a new empty tracker.
    pub fn new() -> Self {
        let mut tracker = Self {
            index: HashMap::with_capacity_and_hasher(256, ahash::RandomState::new()),
            id_pool: Vec::with_capacity(CORRELATION_ID_POOL_SIZE),
        };
        tracker.refill_id_pool();
        tracker.prefault_index();
        tracker
    }

    /// Writes every page of the index's hash table once (cold, at
    /// construction), so a placement's `track` never takes a first-touch page
    /// fault; the same reason as the order book's prefault in `engine.rs`.
    /// The index is empty again afterwards, with the same capacity.
    // O(1) EXEMPT: bounded at CORRELATION_ID_POOL_SIZE inserts, cold path (construction only)
    fn prefault_index(&mut self) {
        let capacity = self.index.capacity().min(CORRELATION_ID_POOL_SIZE);
        for index in 0..capacity {
            let mut bytes = [0u8; DHAN_CORRELATION_ID_MAX_LENGTH];
            bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
            self.index.insert(
                CorrelationKey { len: 8, bytes },
                CorrelationTarget::Single(String::new()),
            );
        }
        self.index.clear();
    }

    /// Generates a new correlation ID from UUID v4, truncated to 30 chars.
    ///
    /// Dhan `correlationId` max length is 30 characters with charset `[a-zA-Z0-9 _-]`.
    /// UUID v4 simple (no hyphens) = 32 hex chars; we take first 30 for Dhan compliance.
    ///
    /// # Returns
    /// A 30-character hex string (120 bits of entropy).
    pub fn generate_id(&self) -> String {
        correlation_id_string(&correlation_id_bytes(Uuid::new_v4()))
    }

    /// Returns a fresh correlation id from the pool drawn ahead of use, or
    /// draws one now ([`Self::generate_id`]) when the pool is empty.
    ///
    /// Same value class as `generate_id`: a 30-character lowercase-hex prefix
    /// of a fresh UUID v4. The engine's placement paths call this.
    ///
    /// # Performance
    /// O(1): one `Vec::pop` and one 30-byte `String` allocation. No OS call
    /// while the pool holds an id (see [`CORRELATION_ID_POOL_SIZE`]).
    pub fn next_id(&mut self) -> String {
        match self.id_pool.pop() {
            Some(bytes) => correlation_id_string(&bytes),
            None => self.generate_id(),
        }
    }

    /// Ids left in the pool (tests only).
    #[cfg(test)]
    fn pooled_ids(&self) -> usize {
        self.id_pool.len()
    }

    /// Tops the pool up to [`CORRELATION_ID_POOL_SIZE`]. Cold path only:
    /// construction and the daily reset.
    // O(1) EXEMPT: bounded refill of at most CORRELATION_ID_POOL_SIZE ids, cold path (boot and daily reset)
    fn refill_id_pool(&mut self) {
        while self.id_pool.len() < CORRELATION_ID_POOL_SIZE {
            self.id_pool.push(correlation_id_bytes(Uuid::new_v4()));
        }
    }

    /// Records a mapping from correlation ID to order ID.
    ///
    /// Called after a successful place order response from Dhan.
    ///
    /// FAIL-CLOSED at [`MAX_TRACKED_CORRELATIONS`]: the new correlation is
    /// REFUSED (never evicting an existing one), a coded `error!` carrying
    /// BOTH IDs is emitted so the mapping stays recoverable from the log, and
    /// `tv_oms_correlations_refused_total{reason}` increments. Overwriting an
    /// ID that is already tracked is always allowed — it consumes no new
    /// capacity and is the documented re-place/retry behaviour.
    ///
    /// O(1) average: one hash + one bucket probe. The `String` argument is
    /// consumed and its allocation released — the stored key is inline.
    pub fn track(&mut self, correlation_id: String, order_id: String) -> TrackOutcome {
        self.track_ref(&correlation_id, order_id)
    }

    /// [`Self::track`] for a caller that keeps its correlation id: the key is
    /// copied inline from the borrowed `&str`, so the caller need not clone
    /// a `String` only for this call to drop it. Identical outcomes, counter,
    /// and log lines.
    ///
    /// # Performance
    /// O(1) average, as `track`; one fewer allocation for the caller.
    pub fn track_ref(&mut self, correlation_id: &str, order_id: String) -> TrackOutcome {
        let Some(key) = CorrelationKey::new(correlation_id) else {
            metrics::counter!("tv_oms_correlations_refused_total", "reason" => "id_too_long")
                .increment(1);
            error!(
                code = ErrorCode::OmsGapIdempotency.code_str(),
                correlation_id = %correlation_id,
                order_id = %order_id,
                len = correlation_id.len(),
                max_len = DHAN_CORRELATION_ID_MAX_LENGTH,
                "REFUSED to track correlation — id exceeds the Dhan correlationId limit; \
                 this order's broker response cannot be matched back automatically \
                 (both ids are in this line for manual reconciliation)"
            );
            return TrackOutcome::IdTooLong;
        };

        // An overwrite is not new capacity, so it is checked FIRST — a
        // full tracker must still accept updates for orders it already holds.
        // Never downgrade a MultiSlice sentinel back to Single: once shared
        // across slices, single-order correlation fallback stays disabled.
        if let Some(slot) = self.index.get_mut(&key) {
            if !matches!(slot, CorrelationTarget::MultiSlice) {
                *slot = CorrelationTarget::Single(order_id);
            }
            return TrackOutcome::Replaced;
        }

        if self.index.len() >= MAX_TRACKED_CORRELATIONS {
            metrics::counter!("tv_oms_correlations_refused_total", "reason" => "capacity")
                .increment(1);
            error!(
                code = ErrorCode::OmsGapIdempotency.code_str(),
                correlation_id = %correlation_id,
                order_id = %order_id,
                cap = MAX_TRACKED_CORRELATIONS,
                live = self.index.len(),
                "REFUSED to track correlation — the tracker is at capacity; \
                 this order's broker response cannot be matched back automatically \
                 (both ids are in this line for manual reconciliation). \
                 Existing correlations are NEVER evicted to make room."
            );
            return TrackOutcome::CapacityExhausted;
        }

        self.index.insert(key, CorrelationTarget::Single(order_id));
        TrackOutcome::Tracked
    }

    /// Marks `correlation_id` as shared across multiple sliced orders so
    /// [`Self::get_order_id`] refuses single-order fallback resolution and
    /// [`Self::is_multi_slice`] returns `true`. Bounded by [`MAX_TRACKED_CORRELATIONS`].
    pub fn track_multi_slice(&mut self, correlation_id: &str) -> TrackOutcome {
        let Some(key) = CorrelationKey::new(correlation_id) else {
            metrics::counter!("tv_oms_correlations_refused_total", "reason" => "id_too_long")
                .increment(1);
            error!(
                code = ErrorCode::OmsGapIdempotency.code_str(),
                correlation_id = %correlation_id,
                len = correlation_id.len(),
                max_len = DHAN_CORRELATION_ID_MAX_LENGTH,
                "REFUSED to track multi-slice correlation — id exceeds Dhan correlationId limit"
            );
            return TrackOutcome::IdTooLong;
        };

        if let Some(slot) = self.index.get_mut(&key) {
            *slot = CorrelationTarget::MultiSlice;
            return TrackOutcome::Replaced;
        }

        if self.index.len() >= MAX_TRACKED_CORRELATIONS {
            metrics::counter!("tv_oms_correlations_refused_total", "reason" => "capacity")
                .increment(1);
            error!(
                code = ErrorCode::OmsGapIdempotency.code_str(),
                correlation_id = %correlation_id,
                cap = MAX_TRACKED_CORRELATIONS,
                live = self.index.len(),
                "REFUSED to track multi-slice correlation — tracker is at capacity"
            );
            return TrackOutcome::CapacityExhausted;
        }

        self.index.insert(key, CorrelationTarget::MultiSlice);
        TrackOutcome::Tracked
    }

    /// Returns `true` when `correlation_id` is tracked as a multi-slice correlation ID. O(1).
    #[must_use]
    pub fn is_multi_slice(&self, correlation_id: &str) -> bool {
        CorrelationKey::new(correlation_id)
            .and_then(|key| self.index.get(&key))
            .is_some_and(|target| matches!(target, CorrelationTarget::MultiSlice))
    }

    /// Returns all currently tracked [`CorrelationTarget::MultiSlice`] correlation
    /// IDs in deterministic sorted order, bounded by [`MAX_TRACKED_CORRELATIONS`].
    ///
    /// Cold path — called when capturing a crash-safe OMS snapshot.
    // O(1) EXEMPT: cold-path crash-safe snapshot, bounded by MAX_TRACKED_CORRELATIONS
    #[must_use]
    pub fn multi_slice_correlations(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .index
            .iter()
            .filter_map(|(key, target)| match target {
                CorrelationTarget::MultiSlice => key.as_str().map(str::to_owned),
                CorrelationTarget::Single(_) => None,
            })
            .take(MAX_TRACKED_CORRELATIONS)
            .collect();
        out.sort();
        out
    }

    /// Looks up the order ID for a given correlation ID. O(1) average.
    ///
    /// Returns `None` for unknown IDs, IDs exceeding the Dhan length limit, and
    /// multi-slice correlation IDs (which do not uniquely identify one slice).
    pub fn get_order_id(&self, correlation_id: &str) -> Option<&String> {
        match self.index.get(&CorrelationKey::new(correlation_id)?) {
            Some(CorrelationTarget::Single(order_id)) => Some(order_id),
            Some(CorrelationTarget::MultiSlice) | None => None,
        }
    }

    /// Returns true if the correlation ID is tracked. O(1) average.
    pub fn contains(&self, correlation_id: &str) -> bool {
        CorrelationKey::new(correlation_id).is_some_and(|key| self.index.contains_key(&key))
    }

    /// Returns the number of tracked correlations.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns true if no correlations are tracked.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Clears all tracked correlations (daily reset).
    pub fn clear(&mut self) {
        self.index.clear();
        // The daily reset is cold, so the pool is topped up here and the
        // next day's first placements do not wait on the OS.
        self.refill_id_pool();
    }
}

/// The 30-byte correlation id for one UUID: the first
/// [`DHAN_CORRELATION_ID_MAX_LENGTH`] characters of its hyphen-less lowercase
/// hex form. Encoded on the stack (no allocation).
fn correlation_id_bytes(uuid: Uuid) -> [u8; DHAN_CORRELATION_ID_MAX_LENGTH] {
    let mut buffer = Uuid::encode_buffer();
    let hex = uuid.as_simple().encode_lower(&mut buffer);
    let mut bytes = [0u8; DHAN_CORRELATION_ID_MAX_LENGTH];
    bytes.copy_from_slice(&hex.as_bytes()[..DHAN_CORRELATION_ID_MAX_LENGTH]);
    bytes
}

/// One allocation: the id bytes are ASCII hex, so each byte is one `char`.
fn correlation_id_string(bytes: &[u8; DHAN_CORRELATION_ID_MAX_LENGTH]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_id_fits_dhan_correlation_id_limit() {
        let tracker = CorrelationTracker::new();
        let id = tracker.generate_id();
        assert_eq!(id.len(), DHAN_CORRELATION_ID_MAX_LENGTH);
        // Must be valid hex (subset of Dhan's allowed charset [a-zA-Z0-9 _-])
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_id_returns_unique_ids() {
        let tracker = CorrelationTracker::new();
        let id1 = tracker.generate_id();
        let id2 = tracker.generate_id();
        assert_ne!(id1, id2);
    }

    #[test]
    fn track_and_lookup() {
        let mut tracker = CorrelationTracker::new();
        tracker.track("corr-1".to_owned(), "order-100".to_owned());

        assert_eq!(
            tracker.get_order_id("corr-1"),
            Some(&"order-100".to_owned())
        );
        assert!(tracker.contains("corr-1"));
        assert!(!tracker.contains("corr-2"));
    }

    #[test]
    fn new_tracker_is_empty() {
        let tracker = CorrelationTracker::new();
        assert!(tracker.is_empty());
        assert_eq!(tracker.len(), 0);
    }

    #[test]
    fn clear_removes_all() {
        let mut tracker = CorrelationTracker::new();
        tracker.track("c1".to_owned(), "o1".to_owned());
        tracker.track("c2".to_owned(), "o2".to_owned());
        assert_eq!(tracker.len(), 2);

        tracker.clear();
        assert!(tracker.is_empty());
        assert!(tracker.get_order_id("c1").is_none());
    }

    #[test]
    fn default_trait_creates_empty_tracker() {
        let tracker = CorrelationTracker::default();
        assert!(tracker.is_empty());
        assert_eq!(tracker.len(), 0);
    }

    // -----------------------------------------------------------------
    // 2026-08-10 — bounded space + inline key.
    // -----------------------------------------------------------------

    /// Fills the tracker to exactly `n` distinct correlations.
    fn fill(tracker: &mut CorrelationTracker, n: usize) {
        for i in 0..n {
            assert_eq!(
                tracker.track(format!("corr-{i}"), format!("order-{i}")),
                TrackOutcome::Tracked,
                "entry {i} must land below the cap"
            );
        }
    }

    #[test]
    fn track_refuses_at_capacity_and_never_evicts() {
        // Boundary: exactly at the cap everything lands; ONE past the cap is
        // REFUSED — and the refusal must not cost an existing correlation.
        // Evicting would orphan an in-flight order's identity, which is worse
        // than refusing the new one loudly.
        let mut tracker = CorrelationTracker::new();
        fill(&mut tracker, MAX_TRACKED_CORRELATIONS);
        assert_eq!(tracker.len(), MAX_TRACKED_CORRELATIONS);

        assert_eq!(
            tracker.track("one-past".to_owned(), "order-one-past".to_owned()),
            TrackOutcome::CapacityExhausted
        );
        assert_eq!(
            tracker.len(),
            MAX_TRACKED_CORRELATIONS,
            "a refusal must not grow the map"
        );
        assert!(
            !tracker.contains("one-past"),
            "the refused correlation is NOT held — never a silent half-track"
        );
        assert!(tracker.get_order_id("one-past").is_none());

        // Nothing was evicted: the first and last entries both survive.
        assert_eq!(
            tracker.get_order_id("corr-0"),
            Some(&"order-0".to_owned()),
            "the OLDEST correlation must survive — refuse-new, never evict-old"
        );
        assert_eq!(
            tracker.get_order_id(&format!("corr-{}", MAX_TRACKED_CORRELATIONS - 1)),
            Some(&format!("order-{}", MAX_TRACKED_CORRELATIONS - 1))
        );

        // Repeated refusals stay stable (no drift, no partial insert).
        for _ in 0..5 {
            assert_eq!(
                tracker.track("one-past".to_owned(), "order-one-past".to_owned()),
                TrackOutcome::CapacityExhausted
            );
        }
        assert_eq!(tracker.len(), MAX_TRACKED_CORRELATIONS);
    }

    #[test]
    fn track_at_capacity_still_replaces_an_already_tracked_correlation() {
        // A full tracker must still accept UPDATES for orders it already
        // holds — an overwrite consumes no new capacity, and refusing it
        // would freeze a stale order id in place at exactly the moment the
        // system is under stress.
        let mut tracker = CorrelationTracker::new();
        fill(&mut tracker, MAX_TRACKED_CORRELATIONS);
        assert_eq!(
            tracker.track("corr-7".to_owned(), "order-7-REPLACED".to_owned()),
            TrackOutcome::Replaced
        );
        assert_eq!(
            tracker.get_order_id("corr-7"),
            Some(&"order-7-REPLACED".to_owned())
        );
        assert_eq!(
            tracker.len(),
            MAX_TRACKED_CORRELATIONS,
            "replace never grows"
        );
    }

    #[test]
    fn clear_restores_capacity_after_exhaustion() {
        // The daily reset is the documented way back: after `clear()` the
        // tracker accepts new correlations again.
        let mut tracker = CorrelationTracker::new();
        fill(&mut tracker, MAX_TRACKED_CORRELATIONS);
        assert_eq!(
            tracker.track("blocked".to_owned(), "o".to_owned()),
            TrackOutcome::CapacityExhausted
        );
        tracker.clear();
        assert!(tracker.is_empty());
        assert_eq!(
            tracker.track("blocked".to_owned(), "o".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.get_order_id("blocked"), Some(&"o".to_owned()));
    }

    #[test]
    fn track_refuses_over_long_correlation_id_instead_of_truncating() {
        // Truncating to the 30-byte inline key would make two distinct IDs
        // that share a 30-byte prefix collide — and a collision here matches
        // the WRONG order. Refuse instead, loudly.
        let mut tracker = CorrelationTracker::new();
        let base = "a".repeat(DHAN_CORRELATION_ID_MAX_LENGTH);
        let too_long_a = format!("{base}X");
        let too_long_b = format!("{base}Y");
        assert_eq!(
            tracker.track(too_long_a.clone(), "order-A".to_owned()),
            TrackOutcome::IdTooLong
        );
        assert_eq!(
            tracker.track(too_long_b.clone(), "order-B".to_owned()),
            TrackOutcome::IdTooLong
        );
        assert!(tracker.is_empty(), "neither over-long id may be stored");
        // And neither is findable under the truncated prefix.
        assert!(tracker.get_order_id(&too_long_a).is_none());
        assert!(tracker.get_order_id(&too_long_b).is_none());
        assert!(!tracker.contains(&base));

        // The exact-limit id IS storable, and does not answer for either.
        assert_eq!(
            tracker.track(base.clone(), "order-EXACT".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.get_order_id(&base), Some(&"order-EXACT".to_owned()));
        assert!(
            tracker.get_order_id(&too_long_a).is_none(),
            "an over-long id must MISS, never match its own 30-byte prefix"
        );
    }

    #[test]
    fn track_boundary_lengths_empty_one_byte_and_exactly_max() {
        // Empty + maximal inputs.
        let mut tracker = CorrelationTracker::new();
        assert_eq!(
            tracker.track(String::new(), "order-empty".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.get_order_id(""), Some(&"order-empty".to_owned()));
        assert_eq!(
            tracker.track("x".to_owned(), "order-1".to_owned()),
            TrackOutcome::Tracked
        );
        let exact = "z".repeat(DHAN_CORRELATION_ID_MAX_LENGTH);
        assert_eq!(
            tracker.track(exact.clone(), "order-30".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(
            tracker.len(),
            3,
            "empty, 1-byte and 30-byte ids are distinct"
        );
        // The generated id (the real production shape) is exactly at the limit.
        let generated = tracker.generate_id();
        assert_eq!(generated.len(), DHAN_CORRELATION_ID_MAX_LENGTH);
        assert_eq!(
            tracker.track(generated.clone(), "order-gen".to_owned()),
            TrackOutcome::Tracked,
            "a generate_id() value must always be trackable"
        );
        assert_eq!(
            tracker.get_order_id(&generated),
            Some(&"order-gen".to_owned())
        );
    }

    #[test]
    fn track_distinguishes_ids_sharing_a_long_prefix() {
        // The inline key must compare the LENGTH as well as the bytes: a
        // 29-byte id and the same 29 bytes plus one more are different orders.
        let mut tracker = CorrelationTracker::new();
        let short = "b".repeat(DHAN_CORRELATION_ID_MAX_LENGTH - 1);
        let long = "b".repeat(DHAN_CORRELATION_ID_MAX_LENGTH);
        tracker.track(short.clone(), "order-short".to_owned());
        tracker.track(long.clone(), "order-long".to_owned());
        assert_eq!(tracker.len(), 2);
        assert_eq!(
            tracker.get_order_id(&short),
            Some(&"order-short".to_owned())
        );
        assert_eq!(tracker.get_order_id(&long), Some(&"order-long".to_owned()));
        // Differ in the LAST byte only.
        let mut tail_differs = long.clone();
        tail_differs.pop();
        tail_differs.push('c');
        tracker.track(tail_differs.clone(), "order-tail".to_owned());
        assert_eq!(tracker.len(), 3);
        assert_eq!(tracker.get_order_id(&long), Some(&"order-long".to_owned()));
        assert_eq!(
            tracker.get_order_id(&tail_differs),
            Some(&"order-tail".to_owned())
        );
    }

    proptest::proptest! {
        /// Arbitrary in-range IDs round-trip, distinct IDs never alias, and
        /// the map size equals the number of DISTINCT IDs seen — the property
        /// the `String` key gave for free and the inline key must preserve.
        #[test]
        fn track_inline_key_roundtrips_arbitrary_in_range_ids(
            ids in proptest::collection::vec("[a-zA-Z0-9 _-]{0,30}", 1..60)
        ) {
            let mut tracker = CorrelationTracker::new();
            let mut expected: std::collections::HashMap<String, String> =
                std::collections::HashMap::with_capacity(ids.len());
            for (i, id) in ids.iter().enumerate() {
                let order = format!("order-{i}");
                let outcome = tracker.track(id.clone(), order.clone());
                proptest::prop_assert!(
                    matches!(outcome, TrackOutcome::Tracked | TrackOutcome::Replaced),
                    "an in-range id must never be refused: {outcome:?}"
                );
                expected.insert(id.clone(), order);
            }
            proptest::prop_assert_eq!(tracker.len(), expected.len());
            for (id, order) in &expected {
                proptest::prop_assert_eq!(tracker.get_order_id(id), Some(order));
                proptest::prop_assert!(tracker.contains(id));
            }
        }
    }

    #[test]
    fn multiple_correlations() {
        let mut tracker = CorrelationTracker::new();
        tracker.track("c1".to_owned(), "o1".to_owned());
        tracker.track("c2".to_owned(), "o2".to_owned());
        tracker.track("c3".to_owned(), "o3".to_owned());

        assert_eq!(tracker.len(), 3);
        assert_eq!(tracker.get_order_id("c1"), Some(&"o1".to_owned()));
        assert_eq!(tracker.get_order_id("c2"), Some(&"o2".to_owned()));
        assert_eq!(tracker.get_order_id("c3"), Some(&"o3".to_owned()));
    }

    // -----------------------------------------------------------------
    // 2026-10-30 — the id pool and the one-allocation encoder.
    // -----------------------------------------------------------------

    /// The pre-2026-10-30 encoder, kept verbatim as the oracle.
    fn legacy_correlation_id(uuid: Uuid) -> String {
        let hex = uuid.as_simple().to_string();
        hex[..DHAN_CORRELATION_ID_MAX_LENGTH].to_string()
    }

    proptest::proptest! {
        #[test]
        fn proptest_encoder_matches_the_legacy_two_allocation_form(
            raw in proptest::prelude::any::<u128>()
        ) {
            let uuid = Uuid::from_u128(raw);
            proptest::prop_assert_eq!(
                correlation_id_string(&correlation_id_bytes(uuid)),
                legacy_correlation_id(uuid)
            );
        }
    }

    #[test]
    fn test_encoder_matches_the_legacy_form_at_the_extremes() {
        for raw in [0_u128, u128::MAX, 1, 1 << 127] {
            let uuid = Uuid::from_u128(raw);
            assert_eq!(
                correlation_id_string(&correlation_id_bytes(uuid)),
                legacy_correlation_id(uuid)
            );
        }
    }

    #[test]
    fn test_new_tracker_starts_with_a_full_pool() {
        let tracker = CorrelationTracker::new();
        assert_eq!(tracker.pooled_ids(), CORRELATION_ID_POOL_SIZE);
        assert!(
            tracker.is_empty(),
            "a pooled id is not a tracked correlation"
        );
    }

    #[test]
    fn test_next_id_is_a_v4_prefix_of_the_dhan_length_and_never_repeats() {
        let mut tracker = CorrelationTracker::new();
        let mut seen = std::collections::HashSet::new();
        // Past the pool, so the on-demand fallback is covered too.
        for _ in 0..(CORRELATION_ID_POOL_SIZE + 64) {
            let id = tracker.next_id();
            assert_eq!(id.len(), DHAN_CORRELATION_ID_MAX_LENGTH);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "not lowercase hex: {id}"
            );
            // Hex character 12 is the UUID version nibble.
            assert_eq!(id.as_bytes()[12], b'4', "not a UUID v4 prefix: {id}");
            assert!(seen.insert(id), "an id repeated");
        }
        assert_eq!(
            tracker.pooled_ids(),
            0,
            "the pool drained, then the fallback served"
        );
    }

    #[test]
    fn test_clear_refills_the_pool_for_the_next_day() {
        let mut tracker = CorrelationTracker::new();
        for _ in 0..10 {
            let _ = tracker.next_id();
        }
        assert_eq!(tracker.pooled_ids(), CORRELATION_ID_POOL_SIZE - 10);
        tracker.clear();
        assert_eq!(tracker.pooled_ids(), CORRELATION_ID_POOL_SIZE);
    }

    /// `track_ref` and `track` must agree on every outcome, for the same
    /// sequence of calls on two trackers.
    #[test]
    fn test_track_ref_matches_track_outcomes_and_keeps_the_callers_id() {
        let mut by_value = CorrelationTracker::new();
        let mut by_ref = CorrelationTracker::new();
        let too_long = "x".repeat(DHAN_CORRELATION_ID_MAX_LENGTH + 1);
        let calls: [(&str, &str); 4] = [
            ("corr-a", "order-1"),
            ("corr-a", "order-2"),
            ("corr-b", "order-3"),
            (too_long.as_str(), "order-4"),
        ];
        for (corr, order) in calls {
            let kept = corr.to_owned();
            let outcome_ref = by_ref.track_ref(&kept, order.to_owned());
            let outcome_value = by_value.track(corr.to_owned(), order.to_owned());
            assert_eq!(outcome_ref, outcome_value, "outcomes differ for {corr}");
            assert_eq!(kept, corr, "the caller keeps its id unchanged");
        }
        assert_eq!(by_ref.len(), by_value.len());
        for corr in ["corr-a", "corr-b"] {
            assert_eq!(by_ref.get_order_id(corr), by_value.get_order_id(corr));
        }
        assert_eq!(by_ref.get_order_id("corr-a"), Some(&"order-2".to_owned()));
    }

    #[test]
    fn test_track_multi_slice_and_is_multi_slice_refuse_single_order_fallback() {
        let mut tracker = CorrelationTracker::new();
        assert_eq!(
            tracker.track_multi_slice("corr-slice-1"),
            TrackOutcome::Tracked
        );
        assert!(tracker.is_multi_slice("corr-slice-1"));
        assert!(tracker.contains("corr-slice-1"));
        assert!(
            tracker.get_order_id("corr-slice-1").is_none(),
            "multi-slice correlation must never resolve to a single slice order"
        );
        assert_eq!(
            tracker.track_multi_slice("corr-slice-1"),
            TrackOutcome::Replaced
        );

        // Single-order correlation upgrades cleanly to multi-slice.
        assert_eq!(
            tracker.track("corr-upgrade".to_owned(), "ORD-1".to_owned()),
            TrackOutcome::Tracked
        );
        assert!(!tracker.is_multi_slice("corr-upgrade"));
        assert_eq!(
            tracker.track_multi_slice("corr-upgrade"),
            TrackOutcome::Replaced
        );
        assert!(tracker.is_multi_slice("corr-upgrade"));
        assert!(tracker.get_order_id("corr-upgrade").is_none());

        // track_ref / track MUST NEVER downgrade a MultiSlice sentinel back to Single.
        assert_eq!(
            tracker.track_ref("corr-upgrade", "ORD-LATE".to_owned()),
            TrackOutcome::Replaced
        );
        assert!(tracker.is_multi_slice("corr-upgrade"));
        assert!(
            tracker.get_order_id("corr-upgrade").is_none(),
            "track_ref must never downgrade MultiSlice back to Single"
        );
        assert_eq!(
            tracker.track("corr-slice-1".to_owned(), "ORD-SINGLE".to_owned()),
            TrackOutcome::Replaced
        );
        assert!(tracker.is_multi_slice("corr-slice-1"));
        assert!(tracker.get_order_id("corr-slice-1").is_none());

        // Single-only correlation is excluded from multi_slice_correlations();
        // returned list is deterministic and sorted.
        assert_eq!(
            tracker.track("corr-single-only".to_owned(), "ORD-S".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(
            tracker.multi_slice_correlations(),
            vec!["corr-slice-1".to_owned(), "corr-upgrade".to_owned()]
        );

        // Over-long ID refused cleanly.
        let too_long = "z".repeat(DHAN_CORRELATION_ID_MAX_LENGTH + 1);
        assert_eq!(
            tracker.track_multi_slice(&too_long),
            TrackOutcome::IdTooLong
        );
        assert!(!tracker.is_multi_slice(&too_long));

        tracker.clear();
        assert!(!tracker.is_multi_slice("corr-slice-1"));
        assert!(tracker.multi_slice_correlations().is_empty());
    }

    #[test]
    fn test_multi_slice_correlations_returns_sorted_multi_slice_ids_only() {
        let mut tracker = CorrelationTracker::new();
        assert!(tracker.multi_slice_correlations().is_empty());

        // Mix single-order and multi-slice correlations in unsorted insertion order.
        assert_eq!(
            tracker.track("single-a".to_owned(), "ORD-1".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.track_multi_slice("z-slice"), TrackOutcome::Tracked);
        assert_eq!(tracker.track_multi_slice("a-slice"), TrackOutcome::Tracked);
        assert_eq!(
            tracker.track("single-b".to_owned(), "ORD-2".to_owned()),
            TrackOutcome::Tracked
        );
        assert_eq!(tracker.track_multi_slice("m-slice"), TrackOutcome::Tracked);

        assert_eq!(
            tracker.multi_slice_correlations(),
            vec![
                "a-slice".to_owned(),
                "m-slice".to_owned(),
                "z-slice".to_owned()
            ]
        );

        tracker.clear();
        assert!(tracker.multi_slice_correlations().is_empty());
    }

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
    fn test_wave49_idempotency_refusal_logging_and_multi_slice_capacity_exhausted() {
        tracing::subscriber::with_default(SinkSubscriber, || {
            let mut tracker = CorrelationTracker::new();
            let too_long = "x".repeat(DHAN_CORRELATION_ID_MAX_LENGTH + 1);

            // L293-302: track_ref IdTooLong with active tracing subscriber.
            assert_eq!(
                tracker.track_ref(&too_long, "ORD-LONG".to_owned()),
                TrackOutcome::IdTooLong
            );
            // L342-351: track_multi_slice IdTooLong with active tracing subscriber.
            assert_eq!(
                tracker.track_multi_slice(&too_long),
                TrackOutcome::IdTooLong
            );
            assert!(tracker.is_empty());

            // Fill to MAX_TRACKED_CORRELATIONS, then verify CapacityExhausted on BOTH
            // track_ref (L317-330) and track_multi_slice (L359-370), while upgrading an
            // already-tracked correlation at capacity succeeds as Replaced.
            fill(&mut tracker, MAX_TRACKED_CORRELATIONS);
            assert_eq!(
                tracker.track_ref("over-cap-single", "ORD-CAP".to_owned()),
                TrackOutcome::CapacityExhausted
            );
            assert_eq!(
                tracker.track_multi_slice("over-cap-slice"),
                TrackOutcome::CapacityExhausted
            );
            assert!(!tracker.is_multi_slice("over-cap-slice"));
            assert_eq!(tracker.len(), MAX_TRACKED_CORRELATIONS);

            assert_eq!(tracker.track_multi_slice("corr-0"), TrackOutcome::Replaced);
            assert!(tracker.is_multi_slice("corr-0"));
            assert!(tracker.get_order_id("corr-0").is_none());
            assert_eq!(tracker.len(), MAX_TRACKED_CORRELATIONS);
        });
    }
}
