//! Tiny in-process TTL response caches for the two public QuestDB-backed
//! endpoints (2026-07-09 audit directive — DoS/DB-load hardening).
//!
//! Two shapes, both COLD-path (HTTP API only, never the tick pipeline):
//! - [`SingleSlotTtlCache`] — `/api/stats` (one JSON body, 5s TTL).
//! - [`BoundedTtlCache`] — `/api/quote/{security_id}` (per-(SID, segment) JSON body,
//!   1s TTL, hard entry cap; callers cache ONLY 200 bodies so
//!   attacker-chosen garbage security_ids can never grow the map).
//!   ⚠ CHANGED 2026-10-09: the quote handler now also caches a MISS (404,
//!   QuestDB answered with no row) for the same TTL, so garbage ids CAN
//!   enter the map. It stays capped at [`QUOTE_CACHE_MAX_ENTRIES`], every
//!   entry expires after 1 s, and the public rate limiter (5 requests a
//!   second) keeps the cap out of reach.
//!
//! std `Mutex` with `PoisonError::into_inner` recovery — a mutex is correct
//! on this cold path, and there is zero `unwrap`/`expect` in prod code.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::response::{IntoResponse, Response};

/// Cache marker header so the operator can curl-debug hit/miss behaviour.
pub(crate) const CACHE_MARKER_HEADER: &str = "x-tv-cache";

/// Builds a 200 JSON response from a pre-serialized body with the
/// `x-tv-cache: hit|miss` marker header. Shared by the stats + quote
/// handlers so cached and computed responses are byte-identical.
pub(crate) fn cached_json_response(body: String, cache_marker: &'static str) -> Response {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            ),
            (
                axum::http::HeaderName::from_static(CACHE_MARKER_HEADER),
                axum::http::HeaderValue::from_static(cache_marker),
            ),
        ],
        body,
    )
        .into_response()
}

/// Builds a `503 Service Unavailable` JSON response with `Retry-After: 1` when
/// a single-flight cache-miss refresh lock cannot be acquired within its
/// bounded timeout, preventing unbounded FIFO waiter queues under slow QuestDB.
pub(crate) fn single_flight_busy_response() -> Response {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        [
            (
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            ),
            (
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("1"),
            ),
        ],
        r#"{"error":"refresh busy — retry shortly"}"#,
    )
        .into_response()
}

/// Hard byte cap (4 MiB) for QuestDB `/exec` JSON responses read by HTTP API
/// handlers so a huge unexpected payload can never OOM the API process.
pub(crate) const MAX_QUESTDB_EXEC_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Threshold above which `read_json_capped` offloads JSON parsing off the
/// Tokio async worker pool onto `spawn_blocking` (16 KiB).
const JSON_SPAWN_BLOCKING_THRESHOLD_BYTES: usize = 16 * 1024;

const BLOCKING_POOL_TIMEOUT_SECS: u64 = 5;
/// Hard wall-clock deadline for offloading blocking disk/CPU work onto
/// Tokio's blocking pool so wedged I/O or pool saturation fails fast (503)
/// instead of hanging HTTP handlers indefinitely.
pub(crate) const BLOCKING_POOL_TIMEOUT: Duration = Duration::from_secs(BLOCKING_POOL_TIMEOUT_SECS);

/// Runs `work` on Tokio's blocking pool with an explicit wall-clock `timeout`.
/// Returns `None` on timeout, task panic, or runtime shutdown.
pub(crate) async fn run_blocking_with_timeout<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    tokio::time::timeout(timeout, tokio::task::spawn_blocking(work))
        .await
        .ok()
        .and_then(Result::ok)
}

/// Runs `work` on Tokio's blocking pool bounded by [`BLOCKING_POOL_TIMEOUT`] (5 s).
pub(crate) async fn run_blocking_bounded<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    run_blocking_with_timeout(BLOCKING_POOL_TIMEOUT, work).await
}

/// Streams a `reqwest::Response` into memory with a hard `max_bytes` ceiling
/// and parses it as JSON. Returns `None` on oversized, transport, or parse errors.
/// Payloads larger than [`JSON_SPAWN_BLOCKING_THRESHOLD_BYTES`] are parsed on
/// `tokio::task::spawn_blocking` (bounded to 5 s) so multi-MiB QuestDB replies
/// never stall Tokio workers.
pub(crate) async fn read_json_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<serde_json::Value> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.len() > JSON_SPAWN_BLOCKING_THRESHOLD_BYTES {
        run_blocking_bounded(move || serde_json::from_slice(&buf).ok())
            .await
            .flatten()
    } else {
        serde_json::from_slice(&buf).ok()
    }
}

/// Recovers the guard from a poisoned lock. Worst case one stale/partial
/// slot from the panicking thread — strictly better than panicking the API
/// task or returning 500 for a cache problem.
fn lock_recovering<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// SingleSlotTtlCache — /api/stats
// ---------------------------------------------------------------------------

/// One cached response body with a TTL. Overwritten in place on every
/// store; memory is bounded at exactly one body. Stores `Arc<str>` so the
/// mutex is released via an O(1) refcount bump without copying the payload
/// under the lock.
pub struct SingleSlotTtlCache {
    slot: Mutex<Option<(Instant, Arc<str>)>>,
    ttl: Duration,
}

impl SingleSlotTtlCache {
    /// Creates an empty cache with the given TTL.
    pub fn new(ttl: Duration) -> Self {
        Self {
            slot: Mutex::new(None),
            ttl,
        }
    }

    /// Returns the cached body when the slot is fresh (age < TTL).
    /// Lock hold is O(1) (`Arc::clone` only; any `String` copy happens outside the lock).
    pub fn get(&self) -> Option<String> {
        let hit = {
            let guard = lock_recovering(&self.slot);
            match guard.as_ref() {
                Some((stored_at, body)) if stored_at.elapsed() < self.ttl => Some(Arc::clone(body)),
                _ => None,
            }
        };
        hit.map(|arc| (*arc).to_owned())
    }

    /// Stores a body, replacing whatever was in the slot.
    pub fn put(&self, body: String) {
        let arc: Arc<str> = Arc::from(body);
        let mut guard = lock_recovering(&self.slot);
        *guard = Some((Instant::now(), arc));
    }
}

// ---------------------------------------------------------------------------
// BoundedTtlCache — /api/quote/{security_id}
// ---------------------------------------------------------------------------

/// Hard cap on cached quote entries.
///
/// **CORRECTED 2026-09-01 — this cap is a CONCURRENCY bound, not universe
/// headroom.** The subscribed universe is ~24,600 instruments, so 2048 is ~8%
/// of it. Paired with a monotonic FIFO expiry queue so eviction at cap checks
/// only expired front entries and returns in O(1) when all entries are fresh
/// (no O(2048) `retain` scan under the mutex).
pub const QUOTE_CACHE_MAX_ENTRIES: usize = 2048;

/// The quote cache key: `(security_id, segment code)` per I-P1-11.
///
/// 2026-10-02: was the bare `security_id`. The endpoint now takes an optional
/// `?segment=`, and a response for one segment must never be served for
/// another, so the segment is part of the request identity and of the key. A
/// request without a segment uses [`QUOTE_SEGMENT_UNSPECIFIED`], which no
/// exchange segment code uses.
pub type QuoteCacheKey = (u64, u8);

/// The segment half of a [`QuoteCacheKey`] for a request that named no
/// segment. `u8::MAX` is not an exchange segment code (they are 0..=8).
pub const QUOTE_SEGMENT_UNSPECIFIED: u8 = u8::MAX;

struct CacheNode {
    key: QuoteCacheKey,
    stored_at: Instant,
    body: Arc<str>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Fixed-cap intrusive doubly-linked arena ordered monotonically by `stored_at`
/// (oldest at `head`, newest at `tail`). Every live key occupies exactly one
/// slot (`nodes.len() <= max_entries` always), eliminating head-of-line FIFO
/// bloat and guaranteeing strict worst-case O(1) `get`/`put`/eviction.
struct BoundedCacheInner {
    map: HashMap<QuoteCacheKey, usize>,
    nodes: Vec<Option<CacheNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl BoundedCacheInner {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn unlink(&mut self, idx: usize) {
        let Some((prev, next)) = self
            .nodes
            .get(idx)
            .and_then(Option::as_ref)
            .map(|n| (n.prev, n.next))
        else {
            return;
        };
        if let Some(p) = prev {
            if let Some(pn) = self.nodes.get_mut(p).and_then(Option::as_mut) {
                pn.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(nn) = self.nodes.get_mut(n).and_then(Option::as_mut) {
                nn.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_tail(&mut self, idx: usize) {
        let prev_tail = self.tail;
        if let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) {
            node.prev = prev_tail;
            node.next = None;
        }
        if let Some(t) = prev_tail {
            if let Some(tn) = self.nodes.get_mut(t).and_then(Option::as_mut) {
                tn.next = Some(idx);
            }
        } else {
            self.head = Some(idx);
        }
        self.tail = Some(idx);
    }

    fn remove_slot(&mut self, idx: usize) -> Option<CacheNode> {
        self.unlink(idx);
        let node = self.nodes.get_mut(idx)?.take()?;
        self.map.remove(&node.key);
        self.free.push(idx);
        Some(node)
    }

    /// Strict O(1) eviction of the single oldest entry if expired.
    /// Because all entries share one fixed `ttl` and every insert/overwrite
    /// appends to `tail`, `head` is always the earliest-expiring entry.
    fn evict_one_expired_head(&mut self, ttl: Duration) -> Option<CacheNode> {
        let head_idx = self.head?;
        let expired = self
            .nodes
            .get(head_idx)
            .and_then(Option::as_ref)
            .is_some_and(|n| n.stored_at.elapsed() >= ttl);
        if expired {
            self.remove_slot(head_idx)
        } else {
            None
        }
    }
}

/// Per-key TTL cache with a hard entry cap. All operations (`get`, `put`
/// overwrite, `put` at cap, and expired-head eviction) are strict worst-case
/// O(1) using an intrusive doubly-linked arena capped at `max_entries` (zero
/// O(cap) scans, zero stale FIFO nodes, zero evict-thrash).
///
/// Key = [`QuoteCacheKey`], the composite `(security_id, segment code)`, so
/// two segments that share a `security_id` are two entries (I-P1-11).
pub struct BoundedTtlCache {
    inner: Mutex<BoundedCacheInner>,
    ttl: Duration,
    max_entries: usize,
    /// The memory watchdog's shed signal last seen (plan item 4): when it
    /// moves, the cache empties itself and gives its table back.
    shed_seen: AtomicU64,
}

impl BoundedTtlCache {
    /// Creates an empty cache with the given TTL and entry cap.
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(BoundedCacheInner::new()),
            ttl,
            max_entries,
            shed_seen: AtomicU64::new(tickvault_storage::memory_watchdog::shed_generation()),
        }
    }

    /// Returns the cached body for `key` when fresh. Lazily evicts an
    /// expired entry for that key in strict O(1) so dead entries free their slot.
    /// Lock hold is O(1) (`Arc::clone` only; any `String` copy or displaced drop
    /// happens outside the lock).
    pub fn get(&self, key: QuoteCacheKey) -> Option<String> {
        let (hit, displaced_shed, displaced_node) = {
            let mut guard = lock_recovering(&self.inner);
            let displaced_shed = self.shed_if_signalled(&mut guard);
            let idx = guard.map.get(&key).copied();
            let (hit, displaced_node) = match idx {
                Some(i) => {
                    let fresh = guard
                        .nodes
                        .get(i)
                        .and_then(Option::as_ref)
                        .filter(|n| n.stored_at.elapsed() < self.ttl)
                        .map(|n| Arc::clone(&n.body));
                    if fresh.is_some() {
                        (fresh, None)
                    } else {
                        (None, guard.remove_slot(i))
                    }
                }
                None => (None, None),
            };
            (hit, displaced_shed, displaced_node)
        };
        drop(displaced_node);
        drop(displaced_shed);
        hit.map(|arc| (*arc).to_owned())
    }

    /// Stores a body for `key` in strict worst-case O(1). An existing key
    /// overwrites in place and moves to the newest tail with zero extra nodes.
    /// At cap, if the oldest head entry has expired it is evicted in O(1); if
    /// all entries are still fresh, a new key skip-inserts immediately in O(1).
    /// Any shed arena, evicted node, or overwritten body is dropped after
    /// releasing `self.inner`.
    pub fn put(&self, key: QuoteCacheKey, body: String) {
        if self.max_entries == 0 {
            return;
        }
        let arc: Arc<str> = Arc::from(body);
        let (displaced_shed, displaced_body, displaced_evicted, unused_arc) = {
            let mut guard = lock_recovering(&self.inner);
            let now = Instant::now();
            let displaced_shed = self.shed_if_signalled(&mut guard);
            if let Some(&idx) = guard.map.get(&key) {
                guard.unlink(idx);
                let displaced_body =
                    guard
                        .nodes
                        .get_mut(idx)
                        .and_then(Option::as_mut)
                        .map(|node| {
                            node.stored_at = now;
                            std::mem::replace(&mut node.body, arc)
                        });
                guard.push_tail(idx);
                (displaced_shed, displaced_body, None, None)
            } else {
                let mut displaced_evicted = None;
                if guard.map.len() >= self.max_entries {
                    displaced_evicted = guard.evict_one_expired_head(self.ttl);
                }
                if guard.map.len() >= self.max_entries {
                    (displaced_shed, None, displaced_evicted, Some(arc))
                } else {
                    let node = CacheNode {
                        key,
                        stored_at: now,
                        body: arc,
                        prev: None,
                        next: None,
                    };
                    let idx = if let Some(free_idx) = guard.free.pop() {
                        if let Some(slot) = guard.nodes.get_mut(free_idx) {
                            *slot = Some(node);
                        }
                        free_idx
                    } else {
                        let new_idx = guard.nodes.len();
                        guard.nodes.push(Some(node));
                        new_idx
                    };
                    guard.map.insert(key, idx);
                    guard.push_tail(idx);
                    (displaced_shed, None, displaced_evicted, None)
                }
            }
        };
        drop(unused_arc);
        drop(displaced_evicted);
        drop(displaced_body);
        drop(displaced_shed);
    }

    /// Swaps out the arena in O(1) when the memory watchdog has sent a shed
    /// signal since the last look (plan item 4), returning the displaced
    /// [`BoundedCacheInner`] to be dropped after releasing `self.inner`.
    fn shed_if_signalled(&self, inner: &mut BoundedCacheInner) -> Option<BoundedCacheInner> {
        let generation = tickvault_storage::memory_watchdog::shed_generation();
        if self.shed_seen.load(Ordering::Relaxed) != generation {
            self.shed_seen.store(generation, Ordering::Relaxed);
            return Some(std::mem::replace(inner, BoundedCacheInner::new()));
        }
        None
    }

    /// Current entry count (tests + observability).
    pub fn len(&self) -> usize {
        lock_recovering(&self.inner).map.len()
    }

    /// Whether the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The NSE_EQ segment code, for keys in the tests below.
    const NSE_EQ: u8 = tickvault_common::constants::EXCHANGE_SEGMENT_NSE_EQ;

    #[test]
    fn test_bounded_cache_empties_itself_on_a_shed_signal() {
        // Plan item 4: a moved shed generation empties the cache on its
        // next use, and only once per signal.
        let cache = BoundedTtlCache::new(Duration::from_secs(60), 8);
        cache.put((1, NSE_EQ), "a".to_string());
        cache.put((2, NSE_EQ), "b".to_string());
        assert_eq!(cache.len(), 2);
        // Simulate a signal the cache has not seen yet.
        let seen = cache.shed_seen.load(Ordering::Relaxed);
        cache
            .shed_seen
            .store(seen.wrapping_add(1), Ordering::Relaxed);
        assert_eq!(cache.get((1, NSE_EQ)), None, "shed on the next use");
        assert_eq!(cache.len(), 0);
        cache.put((3, NSE_EQ), "c".to_string());
        assert_eq!(
            cache.get((3, NSE_EQ)),
            Some("c".to_string()),
            "refills normally"
        );
    }
    /// The IDX_I segment code.
    const IDX_I: u8 = tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;

    #[test]
    fn test_single_slot_put_get_roundtrip() {
        let cache = SingleSlotTtlCache::new(Duration::from_secs(5));
        assert!(cache.get().is_none(), "empty cache misses");
        cache.put("{\"a\":1}".to_string());
        assert_eq!(cache.get().as_deref(), Some("{\"a\":1}"));
    }

    #[test]
    fn test_single_slot_overwrite_replaces_body() {
        let cache = SingleSlotTtlCache::new(Duration::from_secs(5));
        cache.put("first".to_string());
        cache.put("second".to_string());
        assert_eq!(cache.get().as_deref(), Some("second"));
    }

    #[test]
    fn test_single_slot_ttl_expiry() {
        // 300ms TTL (not 10ms): under llvm-cov instrumentation a >10ms
        // preemption between put and the fresh-hit assert would flake.
        let cache = SingleSlotTtlCache::new(Duration::from_millis(300));
        cache.put("stale-soon".to_string());
        assert!(cache.get().is_some(), "fresh entry hits");
        std::thread::sleep(Duration::from_millis(400));
        assert!(cache.get().is_none(), "expired entry misses");
    }

    #[test]
    fn test_bounded_cache_put_get_roundtrip() {
        let cache = BoundedTtlCache::new(Duration::from_secs(1), 4);
        assert!(cache.get((13, NSE_EQ)).is_none());
        cache.put((13, NSE_EQ), "nifty".to_string());
        assert_eq!(cache.get((13, NSE_EQ)).as_deref(), Some("nifty"));
        assert!(cache.get((25, NSE_EQ)).is_none(), "other key still misses");
    }

    #[test]
    fn test_bounded_cache_ttl_expiry_and_lazy_eviction() {
        let cache = BoundedTtlCache::new(Duration::from_millis(10), 4);
        cache.put((13, NSE_EQ), "nifty".to_string());
        std::thread::sleep(Duration::from_millis(25));
        assert!(cache.get((13, NSE_EQ)).is_none(), "expired entry misses");
        assert!(
            cache.is_empty(),
            "expired entry is lazily evicted on lookup"
        );
    }

    /// Adversarial-review 2026-07-09 fix: at cap, EXPIRED dead keys are
    /// swept so daily SID churn can never permanently self-disable the
    /// cache for new keys.
    #[test]
    fn test_bounded_cache_at_cap_sweeps_expired_then_inserts() {
        let cache = BoundedTtlCache::new(Duration::from_millis(10), 2);
        cache.put((1, NSE_EQ), "a".to_string());
        cache.put((2, NSE_EQ), "b".to_string());
        std::thread::sleep(Duration::from_millis(25));
        // Both entries are dead. A NEW key at cap must sweep them and
        // insert instead of being skip-inserted forever.
        cache.put((3, NSE_EQ), "c".to_string());
        assert_eq!(
            cache.get((3, NSE_EQ)).as_deref(),
            Some("c"),
            "new key must be cached after the expired sweep frees space"
        );
        assert!(cache.len() <= 2, "map never exceeds the cap");
    }

    #[test]
    fn test_bounded_cache_cap_skip_insert_for_new_keys() {
        let cache = BoundedTtlCache::new(Duration::from_secs(5), 2);
        cache.put((1, NSE_EQ), "a".to_string());
        cache.put((2, NSE_EQ), "b".to_string());
        // At cap: a NEW key is skip-inserted...
        cache.put((3, NSE_EQ), "c".to_string());
        assert!(
            cache.get((3, NSE_EQ)).is_none(),
            "new key at cap must not be cached"
        );
        assert_eq!(cache.len(), 2, "map never exceeds the cap");
        // ...and the existing entries are untouched (no evict-thrash).
        assert_eq!(cache.get((1, NSE_EQ)).as_deref(), Some("a"));
        assert_eq!(cache.get((2, NSE_EQ)).as_deref(), Some("b"));
    }

    #[test]
    fn test_bounded_cache_only_present_key_overwrites_at_cap() {
        let cache = BoundedTtlCache::new(Duration::from_secs(5), 2);
        cache.put((1, NSE_EQ), "a".to_string());
        cache.put((2, NSE_EQ), "b".to_string());
        // Existing key overwrites in place even at cap.
        cache.put((2, NSE_EQ), "b2".to_string());
        assert_eq!(cache.get((2, NSE_EQ)).as_deref(), Some("b2"));
        assert_eq!(cache.len(), 2);
    }

    /// I-P1-11: the same `security_id` in two segments is two entries. A body
    /// cached for one segment, or for a request that named none, is never
    /// served for another.
    #[test]
    fn test_bounded_cache_keys_differ_by_segment() {
        let cache = BoundedTtlCache::new(Duration::from_secs(5), 8);
        cache.put((27, IDX_I), "finnifty-index".to_string());
        assert!(cache.get((27, NSE_EQ)).is_none(), "another segment misses");
        assert!(
            cache.get((27, QUOTE_SEGMENT_UNSPECIFIED)).is_none(),
            "an unspecified-segment request misses a segment-scoped entry"
        );
        cache.put((27, NSE_EQ), "equity".to_string());
        assert_eq!(cache.get((27, IDX_I)).as_deref(), Some("finnifty-index"));
        assert_eq!(cache.get((27, NSE_EQ)).as_deref(), Some("equity"));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn test_quote_segment_unspecified_is_not_a_segment_code() {
        assert_eq!(
            tickvault_common::segment::segment_code_to_str(QUOTE_SEGMENT_UNSPECIFIED),
            "UNKNOWN"
        );
    }

    #[test]
    fn test_poisoned_lock_recovers() {
        use std::sync::Arc;
        // 3600s TTL: sanitizer builds (-Z build-std) stall ~22s symbolizing the
        // poisoner's panic backtrace, which blew a 5s TTL (safety run
        // 29230855037). TTL expiry is NOT what this test verifies — that is
        // pinned by test_single_slot_ttl_expiry with its own short local TTL.
        let cache = Arc::new(SingleSlotTtlCache::new(Duration::from_secs(3600)));
        cache.put("pre-poison".to_string());
        let poisoner = Arc::clone(&cache);
        // Panic while holding the lock to poison it.
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.slot.lock();
            panic!("poison the cache lock (test)");
        });
        assert!(handle.join().is_err(), "poisoner thread must panic");
        // The cache still works — no panic, no 500-class failure.
        assert_eq!(cache.get().as_deref(), Some("pre-poison"));
        cache.put("post-poison".to_string());
        assert_eq!(cache.get().as_deref(), Some("post-poison"));
    }

    #[test]
    fn test_cached_json_response_headers_and_body() {
        let response = cached_json_response("{\"a\":1}".to_string(), "hit");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        assert_eq!(
            response
                .headers()
                .get(CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("hit"),
        );
    }

    #[tokio::test]
    async fn test_read_json_capped_accepts_valid_and_rejects_oversized_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let responses = [
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"ok\":123}",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\":123}",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n14\r\n{\"a\":\"012345678901\"}\r\n0\r\n\r\n",
            ];
            for resp in responses {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut req = [0u8; 512];
                let _ = s.read(&mut req).await;
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/exec");
        let r1 = client.get(&url).send().await.unwrap();
        assert_eq!(
            read_json_capped(r1, 32).await,
            Some(serde_json::json!({"ok": 123}))
        );
        let r2 = client.get(&url).send().await.unwrap();
        assert_eq!(
            read_json_capped(r2, 32).await,
            None,
            "Content-Length > cap must fail"
        );
        let r3 = client.get(&url).send().await.unwrap();
        assert_eq!(
            read_json_capped(r3, 12).await,
            None,
            "chunked payload > cap must fail"
        );
    }

    #[test]
    fn test_quote_cache_cap_constant_is_bounded() {
        // Memory envelope pin: cap x ~300B body ≈ well under 1 MiB.
        // CORRECTED 2026-09-01: this floor used to say "must hold the daily
        // universe", which stopped being true when the universe went to
        // ~24,600. The cap is a per-second CONCURRENCY bound, so the floor
        // is now justified as such — 1,200 concurrent distinct quotes inside
        // one second is already far above anything an operator surface does.
        assert!(
            QUOTE_CACHE_MAX_ENTRIES >= 1200,
            "must absorb a realistic burst of distinct quotes within one TTL"
        );
        assert!(
            QUOTE_CACHE_MAX_ENTRIES <= 10_000,
            "must stay memory-bounded"
        );
    }

    #[test]
    fn test_bounded_cache_arena_stays_strictly_bounded_under_head_of_line_overwrites() {
        let cache = BoundedTtlCache::new(Duration::from_secs(60), 4);
        // Pin a fresh head key A, then overwrite key B 2,000 times inside A's TTL.
        cache.put((1, NSE_EQ), "pin".to_string());
        for i in 0..2_000 {
            cache.put((2, NSE_EQ), format!("v{i}"));
        }
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get((1, NSE_EQ)).as_deref(), Some("pin"));
        assert_eq!(cache.get((2, NSE_EQ)).as_deref(), Some("v1999"));
        let guard = lock_recovering(&cache.inner);
        assert_eq!(
            guard.nodes.len(),
            2,
            "intrusive arena must allocate zero stale nodes under head-of-line overwrites"
        );
        assert!(guard.free.is_empty());
        // Head must remain the older pinned key (1) and tail the refreshed key (2).
        let head_key = guard
            .head
            .and_then(|i| guard.nodes[i].as_ref())
            .map(|n| n.key);
        let tail_key = guard
            .tail
            .and_then(|i| guard.nodes[i].as_ref())
            .map(|n| n.key);
        assert_eq!(head_key, Some((1, NSE_EQ)));
        assert_eq!(tail_key, Some((2, NSE_EQ)));
        drop(guard);

        // max_entries == 0 must stay empty and never allocate.
        let zero = BoundedTtlCache::new(Duration::from_secs(60), 0);
        zero.put((1, NSE_EQ), "ignored".to_string());
        assert!(zero.is_empty());
    }

    #[tokio::test]
    async fn test_read_json_capped_offloads_large_payload_above_16kib_threshold() {
        use tokio::io::AsyncWriteExt;

        // Valid JSON > 16 KiB exercises the spawn_blocking path.
        let big_pad = "a".repeat(JSON_SPAWN_BLOCKING_THRESHOLD_BYTES + 2048);
        let big_json = format!(r#"{{"ok":true,"pad":"{big_pad}"}}"#);
        let invalid_big = format!(
            "{{not-json-{}",
            "b".repeat(JSON_SPAWN_BLOCKING_THRESHOLD_BYTES + 1024)
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            big_json.len(),
            big_json
        );
        let bad_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            invalid_big.len(),
            invalid_big
        );
        tokio::spawn(async move {
            for payload in [valid_resp, bad_resp] {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                    let _ = s.write_all(payload.as_bytes()).await;
                    let _ = s.shutdown().await;
                }
            }
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/");
        let r_ok = client.get(&url).send().await.unwrap();
        let parsed = read_json_capped(r_ok, MAX_QUESTDB_EXEC_JSON_BYTES)
            .await
            .expect(">16 KiB valid JSON must parse via spawn_blocking");
        assert_eq!(parsed["ok"], serde_json::json!(true));
        assert_eq!(
            parsed["pad"].as_str().map(str::len),
            Some(JSON_SPAWN_BLOCKING_THRESHOLD_BYTES + 2048)
        );
        let r_bad = client.get(&url).send().await.unwrap();
        assert_eq!(
            read_json_capped(r_bad, MAX_QUESTDB_EXEC_JSON_BYTES).await,
            None,
            ">16 KiB malformed JSON must return None"
        );
    }

    #[tokio::test]
    async fn test_run_blocking_with_timeout_completes_and_enforces_deadline() {
        assert_eq!(BLOCKING_POOL_TIMEOUT, Duration::from_secs(5));
        assert_eq!(run_blocking_bounded(|| 42_u32).await, Some(42));
        let timed_out = run_blocking_with_timeout(Duration::from_millis(20), || {
            std::thread::sleep(Duration::from_millis(120));
            7_u32
        })
        .await;
        assert_eq!(
            timed_out, None,
            "stalled blocking work must time out and return None"
        );
    }

    #[tokio::test]
    async fn test_run_blocking_bounded_completes_and_times_out() {
        assert_eq!(
            BLOCKING_POOL_TIMEOUT,
            Duration::from_secs(BLOCKING_POOL_TIMEOUT_SECS)
        );
        assert_eq!(run_blocking_bounded(|| 42_u32).await, Some(42));
        // Pause Tokio time after the fast call and explicitly advance past
        // BLOCKING_POOL_TIMEOUT so the deadline fires deterministically in <1ms.
        tokio::time::pause();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let task = tokio::spawn(async move {
            run_blocking_bounded(move || {
                let _ = rx.recv();
                99_u32
            })
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(BLOCKING_POOL_TIMEOUT + Duration::from_secs(1)).await;
        let timed_out = task.await.expect("spawned task must not panic");
        drop(tx);
        assert_eq!(
            timed_out, None,
            "stalled run_blocking_bounded work must time out and return None"
        );
    }

    #[test]
    fn test_wave49_bounded_cache_intrusive_list_unlink_edges_and_free_slot_reuse() {
        // 1. Direct arena edge guards: unlink/remove_slot on invalid or vacant index
        //    and evict_one_expired_head on an empty arena must no-op cleanly.
        let mut inner = BoundedCacheInner::new();
        inner.unlink(0);
        inner.unlink(99);
        inner.remove_slot(0);
        inner.evict_one_expired_head(Duration::from_secs(1));
        assert!(inner.head.is_none() && inner.tail.is_none());

        // 2. 3-entry list (1 <-> 2 <-> 3): overwrite middle (2), then head (1),
        //    then tail (1) to exercise all prev/next link combinations in unlink().
        let cache = BoundedTtlCache::new(Duration::from_secs(60), 3);
        cache.put((1, NSE_EQ), "v1".to_string());
        cache.put((2, NSE_EQ), "v2".to_string());
        cache.put((3, NSE_EQ), "v3".to_string());
        // Overwrite middle node (prev=Some, next=Some) -> order becomes 1 <-> 3 <-> 2.
        cache.put((2, NSE_EQ), "v2b".to_string());
        // Overwrite head node (prev=None, next=Some) -> order becomes 3 <-> 2 <-> 1.
        cache.put((1, NSE_EQ), "v1b".to_string());
        // Overwrite tail node (prev=Some, next=None) -> order remains 3 <-> 2 <-> 1.
        cache.put((1, NSE_EQ), "v1c".to_string());
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get((1, NSE_EQ)).as_deref(), Some("v1c"));
        assert_eq!(cache.get((2, NSE_EQ)).as_deref(), Some("v2b"));
        assert_eq!(cache.get((3, NSE_EQ)).as_deref(), Some("v3"));
        {
            let guard = lock_recovering(&cache.inner);
            assert_eq!(guard.nodes.len(), 3);
            let head_key = guard
                .head
                .and_then(|i| guard.nodes[i].as_ref())
                .map(|n| n.key);
            let tail_key = guard
                .tail
                .and_then(|i| guard.nodes[i].as_ref())
                .map(|n| n.key);
            assert_eq!(head_key, Some((3, NSE_EQ)));
            assert_eq!(tail_key, Some((1, NSE_EQ)));
        }

        // 3. Free-slot reuse after lazy expiry eviction: evict head + middle, then
        //    insert new keys and confirm slots are popped from `free` without growing `nodes`.
        let short = BoundedTtlCache::new(Duration::from_millis(15), 3);
        short.put((10, NSE_EQ), "a".to_string());
        short.put((20, NSE_EQ), "b".to_string());
        short.put((30, NSE_EQ), "c".to_string());
        std::thread::sleep(Duration::from_millis(30));
        // Lazily evict middle (20) then head (10) via get().
        assert!(short.get((20, NSE_EQ)).is_none());
        assert!(short.get((10, NSE_EQ)).is_none());
        assert_eq!(short.len(), 1);
        // Re-inserting two keys reuses the two freed arena slots cleanly.
        short.put((40, NSE_EQ), "d".to_string());
        short.put((50, NSE_EQ), "e".to_string());
        assert_eq!(short.len(), 3);
        {
            let guard = lock_recovering(&short.inner);
            assert_eq!(guard.nodes.len(), 3);
            assert!(guard.free.is_empty());
        }
        // Now at cap with expired head (30): inserting (60) evicts (30) and reuses its slot.
        short.put((60, NSE_EQ), "f".to_string());
        assert_eq!(short.get((60, NSE_EQ)).as_deref(), Some("f"));
        assert!(short.get((30, NSE_EQ)).is_none());
    }

    #[test]
    fn test_wave50_bounded_cache_shed_and_overwrite_displace_outside_lock() {
        let cache = BoundedTtlCache::new(Duration::from_secs(60), 4);
        cache.put((1, NSE_EQ), "first".to_string());
        cache.put((2, NSE_EQ), "second".to_string());

        // Overwrite replaces the stored Arc<str> and releases the displaced allocation.
        let old_weak = {
            let guard = lock_recovering(&cache.inner);
            let idx = guard.map[&(1, NSE_EQ)];
            Arc::downgrade(&guard.nodes[idx].as_ref().expect("node").body)
        };
        assert_eq!(old_weak.strong_count(), 1);
        cache.put((1, NSE_EQ), "updated".to_string());
        assert!(
            old_weak.upgrade().is_none(),
            "overwritten Arc<str> must be dropped"
        );
        assert_eq!(cache.get((1, NSE_EQ)).as_deref(), Some("updated"));

        // Shed signal swaps out the entire populated arena via std::mem::replace,
        // leaving a fresh zero-capacity BoundedCacheInner under the lock.
        let seen = cache.shed_seen.load(Ordering::Relaxed);
        cache
            .shed_seen
            .store(seen.wrapping_add(1), Ordering::Relaxed);
        let displaced = {
            let mut guard = lock_recovering(&cache.inner);
            let displaced = cache.shed_if_signalled(&mut guard);
            assert!(guard.map.is_empty());
            assert_eq!(guard.map.capacity(), 0);
            assert!(guard.nodes.is_empty());
            assert_eq!(guard.nodes.capacity(), 0);
            displaced
        };
        let displaced = displaced.expect("shed returns displaced arena");
        assert_eq!(displaced.map.len(), 2);
        drop(displaced);

        // Second call at same generation is a no-op returning None.
        {
            let mut guard = lock_recovering(&cache.inner);
            assert!(cache.shed_if_signalled(&mut guard).is_none());
        }

        // Shed triggered via put() replaces cleanly and stores the new entry.
        cache.put((3, NSE_EQ), "v3".to_string());
        let seen2 = cache.shed_seen.load(Ordering::Relaxed);
        cache
            .shed_seen
            .store(seen2.wrapping_add(1), Ordering::Relaxed);
        cache.put((4, NSE_EQ), "v4".to_string());
        assert_eq!(cache.len(), 1);
        assert!(cache.get((3, NSE_EQ)).is_none());
        assert_eq!(cache.get((4, NSE_EQ)).as_deref(), Some("v4"));
    }

    #[tokio::test]
    async fn test_single_flight_busy_response() {
        let resp = single_flight_busy_response();
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 4096)
            .await
            .expect("body");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(
            parsed["error"]
                .as_str()
                .is_some_and(|e| e.contains("refresh busy")),
            "{parsed}"
        );
    }
}
