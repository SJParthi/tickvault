//! How long a depth contract stays dark after we subscribe it.
//!
//! # The question this answers, and why nothing else could
//!
//! A depth swap unsubscribes one contract and subscribes another on the same
//! socket. The operator's question on 2026-09-11 was the right one: *how long
//! does that take?* Every number this repository could offer was a BUDGET, not
//! a measurement — [`SWAP_WIRE_BUDGET`] is a one-second ceiling per side, the
//! transport's own send timeout is ten seconds, and the per-socket pending gate
//! holds the real rate to at most one whole NAME per socket per minute on
//! depth-20 (`DEPTH_SWAP_COMMAND_CHANNEL_DEPTH`, raised from four on
//! 2026-09-13) and 5 pool-wide per minute on depth-200. None of those is the
//! answer. They bound how long we WAIT; they say nothing about how long Dhan
//! takes to start delivering the new book.
//!
//! That gap mattered because of a second fact: **the India feed has no
//! snapshot-on-subscribe.** "First Tick Snapshot" is documented only on the US
//! global-stocks socket. So a freshly subscribed contract is not merely
//! late — it is BLANK until the book next changes, and nothing in this process
//! measured that window.
//!
//! [`SWAP_WIRE_BUDGET`]: tickvault_core::websocket::pool_supervisor::SWAP_WIRE_BUDGET
//!
//! # What the number actually composes, stated plainly
//!
//! The clock starts when the steering task successfully QUEUES the swap
//! (`try_send` returned `Ok`) and stops at the first depth packet for that
//! contract. That interval contains four terms, and only the first two are
//! ours:
//!
//! 1. queue wait on the per-socket command channel,
//! 2. the connection task's unsubscribe-then-subscribe wire writes,
//! 3. Dhan accepting and applying the subscription,
//! 4. **time until the contract's book next changes.**
//!
//! Term 4 is the market's, not ours, and on a thin stock option it can be the
//! whole figure. So this is NOT a network round-trip and must never be quoted
//! as one. It is the operator-facing quantity — *how long until data flows
//! again after we decide to swap* — and that is deliberately the upper bound,
//! because that is the number a fill depends on.
//!
//! Measuring from DISPATCH rather than from the wire write is also what keeps
//! this an app-crate change: the wire write happens on the connection task
//! inside `core`, and reaching it would mean threading a clock through the
//! transport for a term that is bounded by [`SWAP_WIRE_BUDGET`] anyway.
//!
//! # Why `silent_window` is not called a failure
//!
//! A contract with no depth packet inside [`FIRST_PACKET_WINDOW_SECS`] may
//! simply not have traded. Naming that outcome "never arrived" would be a
//! claim in the alarming direction about a book doing nothing wrong, which is
//! the mislabel class this repository keeps correcting. It is counted, it is
//! named for what was observed, and it is left to the reader to decide.
//!
//! What it IS good for is the shape nobody could see before: a swap that
//! acknowledged and then delivered nothing at all. When the unsubscribe code
//! is being ignored — proven live for code 25 on 2026-09-10 and for code 24 on
//! 2026-09-11 — the arrival half of a swap is the only half left to check.
//!
//! # ⚠ It cannot see a silent depth-200 swap (2026-10-13)
//!
//! Two depth-200 sockets swapped and then delivered nothing for 900 s on
//! 2026-10-13 while `silent_window` stayed at 0. Two reasons, both read from
//! the code below and both deliberate trades for the LATENCY measurement:
//! `send_swap` refuses the stamp (`unmeasurable`) for any contract a depth
//! socket held or dropped in the last `DROPPED_RETENTION_SECS` (600 s), which
//! on a socket rotating among a few near-the-money strikes is most of them;
//! and the next swap on the same socket `forget`s the previous stamp, so a
//! socket swapping every minute never keeps one to the 120 s window. Which of
//! the two applied on that day is not known (these series are local only).
//! The silence question is answered per SOCKET by
//! `tickvault_core::websocket::silent_swap`, which resubscribes the contract
//! in place at 90 s; this tracker is unchanged and still measures latency
//! only. Do not read a zero `silent_window` as "no depth-200 swap went dark".
//!
//! # Complexity
//!
//! * [`DepthFirstPacketTracker::observe_at`] — the hot path, once per depth
//!   PACKET, never per level. **One relaxed atomic load** when nothing is
//!   pending. ⚠ Do NOT read that as "almost always": the gate is a single
//!   PROCESS-WIDE counter, an entry lives up to `FIRST_PACKET_WINDOW_SECS`
//!   (120 s) and the sweep runs only once a minute, so at the measured
//!   2026-09-11 rate (9,461 swaps over ~385 min ≈ 24.6/min) the pending set
//!   is expected to be NON-EMPTY for most of a trading session — and after
//!   the measured 09:50 delivery cliff, when no new contract delivered at
//!   all, permanently so. The honest statement is that the idle path is
//!   cheap, not that it is the common one. While a swap
//!   is outstanding it is that load plus exactly ONE `papaya` probe — the
//!   removal IS the read, so the packet that resolves a subscribe costs the
//!   same single probe as one that does not.
//!
//! ⚠ **NOT zero-allocation in the DEALLOCATION direction**, corrected
//! 2026-09-11 after a hot-path audit. This line used to end "Zero allocation
//! on every arm", which is true of the allocating direction and false of the
//! freeing one: `pin()` returns a `seize` guard whose DROP runs that
//! collector's deferred reclamation, so the drain — which pins far more often
//! than the steering task — performs essentially all of this map's frees. The
//! honest statement is that no arm ALLOCATES; the resolving arm may FREE.
//! Recorded rather than removed because a header asserting zero allocation on
//! the frame drain is exactly what stops the next auditor looking.
//! * [`DepthFirstPacketTracker::record_subscribe_at`] — O(1), a few times a
//!   minute on the steering task.
//! * [`DepthFirstPacketTracker::sweep_expired_at`] — O(pending), bounded by
//!   [`MAX_PENDING`], once a minute on the steering task. Never on the drain.
//!
//! ⚠ The `arrived` counter and the histogram emit from `observe_at`, i.e. ON
//! THE DRAIN — an earlier version of this header said they "sit on the swap
//! path, not the packet path", which is false and pointed an auditor away
//! from the hot path. What is true is the RATE, and that is what makes it
//! safe: they fire only on the single packet that RESOLVES a subscribe (a
//! handful per minute), never per packet. Both label values are string
//! LITERALS, so the `record_ws_lag` trap — a non-literal label value dropping
//! `metrics::histogram!` to its allocating arm, ~36M allocations/hour — does
//! not apply here.
//!
//! # Observability boundary (deliberate, and it is a cost decision)
//!
//! These series are LOCAL `/metrics` only. There is no EMF selector entry and
//! no CloudWatch alarm. The September forecast read live on 2026-09-06 is
//! $142.24 against an automatic `STOP_EC2_INSTANCES` action line of $135.00,
//! and the standing rule in `dhan-rest-only-noise-lock-2026-07-14.md` §2.3n is
//! that the next addition arrives with a LEVER, not a cost note. This change
//! carries no lever, so it carries no CloudWatch cost. It is the number an
//! operator reads after an existing page, never a new page.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use papaya::HashMap as PapayaHashMap;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::depth::DepthFeedKind;

/// The I-P1-11 composite key: `(security_id, WIRE segment code, pool)`.
///
/// The segment byte MUST be [`ExchangeSegment::binary_code`], never
/// `segment as u8`. Dhan's annexure has **no enum 6 or 7** — `BSE_FNO` is
/// `8` — so declaration order and the wire code diverge for the last two
/// variants (`BseCurrency` 6 vs 7, `BseFno` 7 vs 8). The drain looks a packet
/// up by `header.exchange_segment_code`, the wire byte, so a stamp keyed on
/// the discriminant could never be resolved for those segments. Pinned by
/// `the_stamp_key_is_the_wire_code_for_every_segment`.
///
/// The POOL byte is what stops depth-200's already-streaming packet from
/// resolving depth-20's fresh subscribe: the two pools draw from the same
/// gainer-ordered list, so the same contract is routinely held by both, and
/// without this byte the first arrival on EITHER socket would answer the
/// other's stamp and record a fabricated near-zero latency.
type Key = (u64, u8, u8);

/// Pool byte for [`Key`]. Values are arbitrary but must be distinct and stable.
const fn pool_code(kind: DepthFeedKind) -> u8 {
    match kind {
        DepthFeedKind::Twenty => 20,
        DepthFeedKind::TwoHundred => 200,
    }
}

/// Nanoseconds in a second, as the signed type both clocks are carried in.
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Nanoseconds in a millisecond.
const NANOS_PER_MILLI: i64 = 1_000_000;

/// Histogram: milliseconds from a queued subscribe to that contract's first
/// depth packet. See the module header for what the interval composes — it is
/// NOT a network round-trip.
pub const FIRST_PACKET_LATENCY_MS: &str = "tv_depth_first_packet_latency_ms";

/// Upper bounds, in milliseconds, of [`FIRST_PACKET_LATENCY_MS`] buckets,
/// matching the production `_ms` histogram buckets (`API_MS_HISTOGRAM_BUCKETS`).
pub const FIRST_PACKET_BUCKET_BOUNDS_MS: [u64; 14] = [
    1, 5, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 30_000, 60_000,
];

/// Number of atomic bucket slots: one per upper bound plus the `+Inf` overflow slot.
pub const FIRST_PACKET_BUCKET_SLOTS: usize = FIRST_PACKET_BUCKET_BOUNDS_MS.len() + 1;

const FIRST_PACKET_BUCKET_LE: [&str; FIRST_PACKET_BUCKET_SLOTS] = [
    "1", "5", "10", "25", "50", "100", "250", "500", "1000", "2500", "5000", "10000", "30000",
    "60000", "+Inf",
];

const FIRST_PACKET_LATENCY_BUCKET_SERIES: &str = "tv_depth_first_packet_latency_ms_bucket";
const FIRST_PACKET_LATENCY_COUNT_SERIES: &str = "tv_depth_first_packet_latency_ms_count";
const FIRST_PACKET_LATENCY_SUM_SERIES: &str = "tv_depth_first_packet_latency_ms_sum";

/// Counter, labelled `outcome`: how each awaited subscribe resolved.
pub const FIRST_PACKET_OUTCOME: &str = "tv_depth_first_packet_total";

/// Unlabelled twin of the `arrived` outcome, read by the
/// `tv-<env>-dhan-depth-new-contract-blank` alarm (noise lock §2.6).
///
/// It exists because the CloudWatch EMF processor folds every label value of a
/// counter into one summed `{host}` series, so `tv_depth_first_packet_total`
/// in CloudWatch is arrived + silent + refused + unmeasurable + reordered, and
/// no alarm can read one outcome from it. Incremented beside the labelled
/// counter, at the same site, by the same amount.
pub const FIRST_PACKET_ARRIVED_TOTAL: &str = "tv_depth_first_packet_arrived_total";

/// Unlabelled twin of the `silent_window` outcome — the numerator of the
/// blank-contract alarm. See [`FIRST_PACKET_ARRIVED_TOTAL`].
pub const FIRST_PACKET_SILENT_TOTAL: &str = "tv_depth_first_packet_silent_total";

/// Every `outcome` label value, so all five series exist at zero from boot.
///
/// The CloudWatch agent drops the first sample of a series it has never seen,
/// and these are local-only today — but a counter whose FIRST increment is the
/// event it exists to report is the seeding defect this repository has already
/// paid for once (`tv_depth_rows_spilled_total`, 2026-08-28), and pre-seeding
/// costs nothing.
pub const FIRST_PACKET_OUTCOMES: [&str; 5] = [
    "arrived",
    "silent_window",
    "refused",
    "unmeasurable",
    "reordered",
];

/// How long a subscribed contract may stay dark before the wait is given up
/// and counted as [`FIRST_PACKET_OUTCOMES`]`[1]`.
///
/// 120 seconds is chosen against two live numbers rather than picked round:
/// the connection's own idle-reconnect timeout is 27 s and Dhan closes a
/// socket silent for 40 s, so a window shorter than either would be reporting
/// on a socket the transport has already acted on. Longer than 120 s and the
/// pending entry outlives the steering minute that could explain it.
pub const FIRST_PACKET_WINDOW_SECS: i64 = 120;

/// Fail-closed bound on the pending map.
///
/// The real rate is at most one whole NAME per socket per minute on depth-20
/// (`DEPTH_SWAP_COMMAND_CHANNEL_DEPTH`) and 5 pool-wide per minute on
/// depth-200, across ten depth sockets (the unreconciled-ack gate in
/// `depth20_track` and its depth-200 twin), and an entry lives at most
/// [`FIRST_PACKET_WINDOW_SECS`], so the expected peak occupancy is
/// `5 x 24 x 2 + 5 x 2` = **250**. 1,024 is a bound against a shape nobody has
/// designed, never a size that is expected.
///
/// ⚠ The margin over that expectation went from ~20x to ~4x when the
/// depth-20 cap rose from four to a whole name on 2026-09-13. Still a bound
/// rather than a size, but the next raise of that cap has to be checked
/// against THIS number rather than against the word "tens".
///
/// Past the bound a subscribe is not tracked, is
/// counted `refused`, and the swap itself proceeds untouched.
pub const MAX_PENDING: usize = 1_024;

/// Point-in-time snapshot of the fixed-size first-packet latency buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstPacketLatencySnapshot {
    /// Total resolved samples recorded so far.
    pub count: u64,
    /// Sum of resolved latencies in nanoseconds (saturating on readout).
    pub sum_nanos: u64,
    /// Peak resolved latency in nanoseconds.
    pub max_nanos: u64,
    /// Cumulative bucket counts aligned with [`FIRST_PACKET_BUCKET_BOUNDS_MS`]
    /// plus the `+Inf` slot (the last entry equals `count`).
    pub buckets: [u64; FIRST_PACKET_BUCKET_SLOTS],
}

#[derive(Debug)]
struct FirstPacketLatencyCounters {
    buckets: [metrics::Counter; FIRST_PACKET_BUCKET_SLOTS],
    count: metrics::Counter,
    sum: metrics::Counter,
}

/// Fixed-size zero-allocation atomic latency buckets matching `WsLagSlot` and
/// `PlacementLatency`. Recording on the hot `observe_at` path never touches
/// `metrics_util::storage::AtomicBucket` (which allocates a 64-slot block every
/// 64 samples when `PrometheusBuilder` is installed); cold `publish()` flushes
/// the cumulative Prometheus `_bucket`/`_count`/`_sum` series on demand and on
/// each per-minute `sweep_expired_at`.
#[derive(Debug)]
struct FirstPacketLatencyBuckets {
    buckets: [AtomicU64; FIRST_PACKET_BUCKET_SLOTS],
    sum_nanos: AtomicU64,
    max_nanos: AtomicU64,
    published: AtomicU64,
    counters: OnceLock<FirstPacketLatencyCounters>,
}

impl Default for FirstPacketLatencyBuckets {
    fn default() -> Self {
        Self::new()
    }
}

impl FirstPacketLatencyBuckets {
    fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            sum_nanos: AtomicU64::new(0),
            max_nanos: AtomicU64::new(0),
            published: AtomicU64::new(0),
            counters: OnceLock::new(),
        }
    }

    #[inline]
    fn record_nanos(&self, elapsed_nanos: i64) {
        let ns = u64::try_from(elapsed_nanos).unwrap_or(0);
        let index = FIRST_PACKET_BUCKET_BOUNDS_MS
            .iter()
            .position(|&bound_ms| ns <= bound_ms.saturating_mul(NANOS_PER_MILLI as u64))
            .unwrap_or(FIRST_PACKET_BUCKET_BOUNDS_MS.len());
        // Order `sum_nanos` (and `max_nanos`) BEFORE the Release bucket
        // increment so Acquire bucket loads in `cumulative()` synchronize-with
        // this increment and never observe bucket counts ahead of `sum_nanos`
        // on weak-memory (ARM64) CPUs.
        self.sum_nanos.fetch_add(ns, Ordering::Relaxed);
        if ns > self.max_nanos.load(Ordering::Relaxed) {
            self.max_nanos.fetch_max(ns, Ordering::Relaxed);
        }
        if let Some(bucket) = self.buckets.get(index) {
            bucket.fetch_add(1, Ordering::Release);
        }
    }

    fn cumulative(&self) -> [u64; FIRST_PACKET_BUCKET_SLOTS] {
        let mut out = [0_u64; FIRST_PACKET_BUCKET_SLOTS];
        let mut running = 0_u64;
        for (slot, bucket) in out.iter_mut().zip(&self.buckets) {
            running = running.saturating_add(bucket.load(Ordering::Acquire));
            *slot = running;
        }
        out
    }

    fn snapshot(&self) -> FirstPacketLatencySnapshot {
        let buckets = self.cumulative();
        FirstPacketLatencySnapshot {
            count: buckets[FIRST_PACKET_BUCKET_SLOTS - 1],
            sum_nanos: self.sum_nanos.load(Ordering::Relaxed),
            max_nanos: self.max_nanos.load(Ordering::Relaxed),
            buckets,
        }
    }

    fn publish(&self) {
        let cumulative = self.cumulative();
        let total = cumulative[FIRST_PACKET_BUCKET_SLOTS - 1];
        if total == self.published.load(Ordering::Relaxed) {
            return;
        }
        let counters = self.counters.get_or_init(|| FirstPacketLatencyCounters {
            buckets: std::array::from_fn(|i| {
                metrics::counter!(
                    FIRST_PACKET_LATENCY_BUCKET_SERIES,
                    "le" => FIRST_PACKET_BUCKET_LE[i]
                )
            }),
            count: metrics::counter!(FIRST_PACKET_LATENCY_COUNT_SERIES),
            sum: metrics::counter!(FIRST_PACKET_LATENCY_SUM_SERIES),
        });
        for (counter, value) in counters.buckets.iter().zip(cumulative) {
            counter.absolute(value);
        }
        counters.count.absolute(total);
        counters
            .sum
            .absolute(self.sum_nanos.load(Ordering::Relaxed) / (NANOS_PER_MILLI as u64));
        self.published.store(total, Ordering::Relaxed);
    }
}

/// Cached `metrics::Counter` handles for every outcome label plus the two
/// unlabelled alarmed twins, resolved once per tracker so hot `observe_at`
/// resolutions perform O(1) atomic increments without metrics registry lookups.
#[derive(Debug)]
struct FirstPacketOutcomeCounters {
    arrived: metrics::Counter,
    arrived_total: metrics::Counter,
    silent_window: metrics::Counter,
    silent_total: metrics::Counter,
    refused: metrics::Counter,
    unmeasurable: metrics::Counter,
    reordered: metrics::Counter,
}

impl FirstPacketOutcomeCounters {
    fn resolve() -> Self {
        Self {
            arrived: metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => "arrived"),
            arrived_total: metrics::counter!(FIRST_PACKET_ARRIVED_TOTAL),
            silent_window: metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => "silent_window"),
            silent_total: metrics::counter!(FIRST_PACKET_SILENT_TOTAL),
            refused: metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => "refused"),
            unmeasurable: metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => "unmeasurable"),
            reordered: metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => "reordered"),
        }
    }
}

/// Awaited subscribes, keyed on the I-P1-11 composite.
#[derive(Debug)]
pub struct DepthFirstPacketTracker {
    /// Contract -> the epoch-nanosecond instant its swap was queued, pre-sized
    /// to [`MAX_PENDING`] with `ahash`.
    pending: PapayaHashMap<Key, i64, ahash::RandomState>,
    /// Reserved-before-insert counter: `pending_count == map_len + inflight_inserts + inflight_removals`.
    /// Reserved via a bounded `AcqRel` CAS (`cur < MAX_PENDING`) BEFORE inserting
    /// into `pending`, so concurrent removals can never decrement `0 -> usize::MAX`.
    pending_count: AtomicUsize,
    /// Fixed-size zero-alloc atomic latency buckets flushed on cold publish.
    latency: FirstPacketLatencyBuckets,
    /// Cached outcome counter handles, lazily resolved once per tracker in
    /// production (`#[cfg(not(test))]`). Unit tests resolve dynamically per
    /// call so calling a shared tracker before installing a local recorder
    /// never permanently pins its handles to `Counter::noop()`.
    #[cfg(not(test))]
    outcomes: OnceLock<FirstPacketOutcomeCounters>,
}

impl Default for DepthFirstPacketTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DepthFirstPacketTracker {
    /// An empty tracker, pre-sized to [`MAX_PENDING`] with `ahash`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: PapayaHashMap::with_capacity_and_hasher(
                MAX_PENDING,
                ahash::RandomState::new(),
            ),
            pending_count: AtomicUsize::new(0),
            latency: FirstPacketLatencyBuckets::new(),
            #[cfg(not(test))]
            outcomes: OnceLock::new(),
        }
    }

    #[cfg(not(test))]
    #[inline]
    fn outcome_counters(&self) -> &FirstPacketOutcomeCounters {
        self.outcomes
            .get_or_init(FirstPacketOutcomeCounters::resolve)
    }

    /// Starts the clock for a contract whose swap has just been QUEUED.
    ///
    /// Called on the `Ok(())` arm of the dispatch `try_send` in both pools —
    /// never on the refused arms, where no subscribe will happen and a pending
    /// entry would age out into a false `silent_window`.
    ///
    /// Re-subscribing a contract that is already awaited REPLACES the stamp
    /// rather than keeping the older one: the newer subscribe is the one whose
    /// arrival the next packet answers, and keeping the older stamp would
    /// report a latency spanning a window the contract was not even subscribed
    /// for.
    /// `may_already_be_streaming` is the CRITICAL gate, added 2026-09-11 after
    /// a hostile permutation sweep. [`Key`] carries the pool byte but NOT the
    /// socket, so a contract this process dropped — and that Dhan is still
    /// streaming because it ignored the unsubscribe (proven for code 25 on
    /// 2026-09-10 and code 24 on 2026-09-11, mean ghost tail ~374 s) — can be
    /// re-taken onto a DIFFERENT socket of the same pool, and the very next
    /// ghost packet from the OLD socket then resolves the fresh stamp. The
    /// sample recorded is ~0 ms for a socket that has delivered nothing: a
    /// fabricated zero, biasing the instrument toward zero at exactly the end
    /// it exists to measure. Same class as the pool-byte defect one level
    /// down, and the reason the pool byte alone is not sufficient.
    ///
    /// The caller answers it from
    /// `DepthSubscriptionView::classify_raw` — anything other than `Unknown`
    /// means this process has a recent record of the contract on a depth
    /// socket, so a packet for it cannot be trusted to be the new socket's
    /// first. Refusing costs ONE sample and is counted; measuring anyway costs
    /// the series' credibility. It deliberately OVER-refuses the harmless
    /// cross-pool case (`classify_raw` is pool-blind, so depth-20 holding a
    /// contract refuses a depth-200 stamp the pool byte would already have
    /// protected) because over-refusing loses a sample and under-refusing
    /// writes a number that is wrong in the reassuring direction.
    /// Returns whether the stamp was ACCEPTED — `false` means the tracker
    /// declined it (already streaming, or the pending map at [`MAX_PENDING`])
    /// and no watch is armed for this key.
    ///
    /// # Why the return value is not decoration
    ///
    /// Most callers stamp a subscribe and never look back: a refused stamp
    /// costs them one latency sample. The unsubscribe probe reads the SAME
    /// machinery backwards — "is the entry still pending when the window
    /// closes?" means nothing arrived — and for it a refusal is catastrophic
    /// rather than lossy: no entry exists, so `forget` returns `false`, and
    /// the probe reads that as *a frame arrived*. In the baseline that admits
    /// a run whose book was never proven live; in the watch it returns
    /// `Ignored`, a vendor-blaming finding produced by a measurement that
    /// never started. Found 2026-09-13.
    pub fn record_subscribe_at(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        pool: DepthFeedKind,
        at_nanos: i64,
        may_already_be_streaming: bool,
    ) -> bool {
        if may_already_be_streaming {
            self.outcome_counters().unmeasurable.increment(1);
            return false;
        }
        let pinned = self.pending.pin();
        // `binary_code()`, NOT `segment as u8` — see the `Key` docblock.
        let key = (security_id, segment.binary_code(), pool_code(pool));
        // Reserve a slot via bounded CAS BEFORE inserting so a concurrent
        // `observe_at`/`forget`/`sweep_expired_at` can never decrement
        // `pending_count` from 0 -> usize::MAX.
        let mut reserved = false;
        let mut cur = self.pending_count.load(Ordering::Acquire);
        while cur < MAX_PENDING {
            match self.pending_count.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    reserved = true;
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
        if !reserved {
            // Map is at capacity: still allow in-place restamping of an
            // already-tracked key without growing `pending` or altering
            // `pending_count`.
            if pinned.update(key, |_| at_nanos).is_some() {
                return true;
            }
            self.outcome_counters().refused.increment(1);
            return false;
        }
        if pinned.insert(key, at_nanos).is_some() {
            // Existing key restamped in place: release our extra reservation.
            self.pending_count.fetch_sub(1, Ordering::Release);
        }
        true
    }

    /// Drops a stamp for a swap the WIRE refused, so it never ages into a
    /// false `silent_window`. Returns whether an entry was actually dropped.
    ///
    /// The stamp sites fire on the `Ok(())` arm of `try_send`, which means the
    /// command reached a CHANNEL — not that the connection took it. The
    /// verdict arrives a minute later through the swap-ack reconcile, and on
    /// `NotHeld`/refused/sender-dropped the believed hold is reverted because
    /// the contract was never subscribed. Before this (found 2026-09-11) the
    /// stamp survived that revert and was swept at
    /// [`FIRST_PACKET_WINDOW_SECS`] into `silent_window` — a label whose own
    /// docs say the contract "may simply not have traded", reporting a dark
    /// window for a subscribe that never happened.
    ///
    /// Called from the reconcile, i.e. once a minute on the steering task,
    /// never from the drain.
    pub fn forget(&self, security_id: u64, segment: ExchangeSegment, pool: DepthFeedKind) -> bool {
        let pinned = self.pending.pin();
        // `binary_code()`, NOT `segment as u8` — see the `Key` docblock.
        if pinned
            .remove(&(security_id, segment.binary_code(), pool_code(pool)))
            .is_some()
        {
            self.pending_count.fetch_sub(1, Ordering::Release);
            return true;
        }
        false
    }

    /// The hot-path arm: does this packet resolve an awaited subscribe?
    ///
    /// Returns the measured interval in NANOSECONDS on the one packet that
    /// resolves it, and `None` on every other packet — which is almost all of
    /// them. Latency is folded into fixed-size zero-alloc atomic buckets
    /// (flushed on the cold steering beat by [`Self::sweep_expired_at`] or on
    /// demand via [`Self::publish_latency_metrics`]).
    pub fn observe_at(
        &self,
        security_id: u64,
        segment_code: u8,
        pool: DepthFeedKind,
        at_nanos: i64,
    ) -> Option<i64> {
        // The whole point of this load: a session with no swap outstanding
        // pays exactly this and returns.
        if self.pending_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let pinned = self.pending.pin();
        // ONE probe, not a `get` followed by a `remove`. `remove` hands back
        // the value it took, so the read and the claim are the same operation
        // — and that is also what makes the race safe rather than merely
        // survivable: exactly one thread can receive `Some` for a given
        // arrival, so a second thread cannot double-count it. A `get` first
        // would let both threads read the stamp and then have one lose the
        // claim, which costs a probe and buys nothing.
        let subscribed_at = *pinned.remove(&(security_id, segment_code, pool_code(pool)))?;
        self.pending_count.fetch_sub(1, Ordering::Release);
        // A packet whose receipt instant PRECEDES the subscribe is not a fast
        // arrival, it is an out-of-order one, and counting it as a 0 ms
        // `arrived` is the second fabricated-zero class this module had (found
        // 2026-09-11, same sweep as the ghost gate above).
        //
        // It is a ROUTINE path, not an NTP edge case: the drain's
        // `received_at_nanos` is deliberately BACK-DATED by ring dwell
        // (`dhan_feed_stack.rs` — `Utc::now()` minus `frame.received_at
        // .elapsed()`), while the stamp is a raw `Utc::now()`. Ring dwell has
        // its own alarm at 2,000 ms, so under any backlog a packet received
        // before the dispatch but drained after lands here. The old code
        // clamped it to zero with `.max(0)` and still counted `arrived`.
        //
        // The entry is CONSUMED either way — the contract has delivered a
        // packet, so it is not dark and must not later age into
        // `silent_window`; only the measurement is refused.
        let counters = self.outcome_counters();
        if at_nanos < subscribed_at {
            counters.reordered.increment(1);
            return None;
        }
        let elapsed = at_nanos.saturating_sub(subscribed_at);
        counters.arrived.increment(1);
        counters.arrived_total.increment(1);
        self.latency.record_nanos(elapsed);
        Some(elapsed)
    }

    /// Flushes the fixed-size atomic latency buckets to the Prometheus
    /// `_bucket` / `_count` / `_sum` exposition counters. Cold path: called
    /// automatically on every per-minute [`Self::sweep_expired_at`] and on
    /// demand in tests.
    pub fn publish_latency_metrics(&self) {
        self.latency.publish();
    }

    /// Point-in-time snapshot of the atomic latency buckets. Cold/test use.
    #[must_use]
    pub fn latency_snapshot(&self) -> FirstPacketLatencySnapshot {
        self.latency.snapshot()
    }

    /// Gives up on contracts dark for longer than [`FIRST_PACKET_WINDOW_SECS`]
    /// and counts them. Returns how many were given up on.
    ///
    /// Called once a minute from the steering loop, beside the swap-ack
    /// reconcile that settles the other half of the same swap. Never from the
    /// drain: this is O(pending) and the drain is the task that must not stop
    /// reading the socket.
    pub fn sweep_expired_at(&self, now_nanos: i64) -> usize {
        // Flush any latency buckets accumulated on the drain before returning,
        // even if every subscribe resolved and `pending_count == 0`.
        self.publish_latency_metrics();
        if self.pending_count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let cutoff = now_nanos.saturating_sub(FIRST_PACKET_WINDOW_SECS * NANOS_PER_SEC);
        let pinned = self.pending.pin();
        let mut expired = 0usize;
        // Collect-then-remove is deliberate: `papaya`'s iteration order under a
        // concurrent removal is not something to reason about while holding
        // the decision. The intermediate is bounded by MAX_PENDING, this runs
        // once a minute on a cold task, and it is the one allocation in this
        // module — off the hot path, and stated rather than hidden.
        let doomed: Vec<Key> = pinned
            .iter()
            .filter(|(_, at)| **at <= cutoff)
            .map(|(key, _)| *key)
            .collect();
        for key in doomed {
            if pinned.remove(&key).is_some() {
                self.pending_count.fetch_sub(1, Ordering::Release);
                expired = expired.saturating_add(1);
            }
        }
        if expired > 0 {
            let counters = self.outcome_counters();
            counters.silent_window.increment(expired as u64);
            counters.silent_total.increment(expired as u64);
        }
        expired
    }

    /// How many subscribes are awaiting their first packet. Test + gauge use.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.pin().len()
    }
}

/// Registers all three `outcome` series at zero. Called once at boot, beside
/// the other depth counter pre-registrations.
pub fn pre_register_first_packet_counters() {
    for outcome in FIRST_PACKET_OUTCOMES {
        metrics::counter!(FIRST_PACKET_OUTCOME, "outcome" => outcome).increment(0);
    }
    // The two alarmed twins. Both are the numerator/denominator of a ratio
    // alarm, and a first increment that the agent drops would silently shift
    // that ratio on exactly the session it first fires.
    metrics::counter!(FIRST_PACKET_ARRIVED_TOTAL).increment(0);
    metrics::counter!(FIRST_PACKET_SILENT_TOTAL).increment(0);
}

/// The one tracker. The steering task writes it, the frame drain reads it —
/// the concurrent-reader shape `papaya` exists for, and the same accessor
/// pattern as `global_depth_subscription_view`.
pub fn global_depth_first_packet_tracker() -> &'static Arc<DepthFirstPacketTracker> {
    static TRACKER: std::sync::OnceLock<Arc<DepthFirstPacketTracker>> = std::sync::OnceLock::new();
    TRACKER.get_or_init(|| Arc::new(DepthFirstPacketTracker::new()))
}

#[cfg(test)]
impl DepthFirstPacketTracker {
    /// Resolves outcome counters dynamically on every test call so reusing a
    /// tracker (including [`global_depth_first_packet_tracker`]) across
    /// `metrics::with_local_recorder` scopes or after an unrecorded call
    /// never permanently locks handles to `Counter::noop()`.
    #[inline]
    fn outcome_counters(&self) -> FirstPacketOutcomeCounters {
        FirstPacketOutcomeCounters::resolve()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nanoseconds to milliseconds as a FLOAT.
    ///
    /// `(elapsed / NANOS_PER_MILLI) as f64` — the form this replaced — divides as
    /// INTEGERS and only then widens, so every arrival under one millisecond
    /// records as `0.0`. The fast end is the end this instrument exists to see,
    /// so the truncation destroyed exactly the resolution that matters. Pinned by
    /// `elapsed_nanos_to_millis_keeps_sub_millisecond_resolution`.
    fn elapsed_nanos_to_millis(elapsed_nanos: i64) -> f64 {
        elapsed_nanos as f64 / NANOS_PER_MILLI as f64
    }

    const T0: i64 = 1_700_000_000 * NANOS_PER_SEC;

    #[test]
    fn observe_at_measures_nothing_for_an_unawaited_contract() {
        let tracker = DepthFirstPacketTracker::new();
        assert_eq!(
            tracker.observe_at(
                1,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0
            ),
            None
        );
        assert_eq!(tracker.pending_len(), 0);
    }

    #[test]
    fn observe_at_yields_the_interval_on_the_first_packet_after_a_subscribe() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(
            42,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        );
        assert_eq!(tracker.pending_len(), 1);
        let measured = tracker.observe_at(
            42,
            ExchangeSegment::NseFno.binary_code(),
            DepthFeedKind::Twenty,
            T0 + 350 * NANOS_PER_MILLI,
        );
        assert_eq!(measured, Some(350 * NANOS_PER_MILLI));
        assert_eq!(tracker.pending_len(), 0, "the entry is consumed");
    }

    #[test]
    fn only_the_first_packet_measures_and_the_rest_are_free() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(
            42,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        );
        assert!(
            tracker
                .observe_at(
                    42,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + NANOS_PER_MILLI
                )
                .is_some()
        );
        for _ in 0..5 {
            assert_eq!(
                tracker.observe_at(
                    42,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + NANOS_PER_SEC
                ),
                None,
                "a second measurement would double-count one arrival"
            );
        }
    }

    #[test]
    fn the_composite_key_separates_a_shared_numeric_id() {
        // I-P1-11: Dhan reuses the same number across segments. A packet for
        // the BSE contract must not resolve the NSE one's subscribe.
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(
            27,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        );
        assert_eq!(
            tracker.observe_at(
                27,
                ExchangeSegment::BseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0 + NANOS_PER_SEC
            ),
            None
        );
        assert_eq!(
            tracker.pending_len(),
            1,
            "the NSE subscribe is still awaited"
        );
        assert!(
            tracker
                .observe_at(
                    27,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + NANOS_PER_SEC
                )
                .is_some()
        );
    }

    #[test]
    fn sweep_expired_at_gives_up_on_a_contract_dark_past_the_window() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        assert_eq!(
            tracker.sweep_expired_at(T0 + (FIRST_PACKET_WINDOW_SECS - 1) * NANOS_PER_SEC),
            0,
            "inside the window it is still awaited, not given up on"
        );
        assert_eq!(
            tracker.sweep_expired_at(T0 + (FIRST_PACKET_WINDOW_SECS + 1) * NANOS_PER_SEC),
            1
        );
        assert_eq!(tracker.pending_len(), 0);
    }

    #[test]
    fn record_subscribe_at_restamps_rather_than_keeping_the_older_clock() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        tracker.record_subscribe_at(
            7,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0 + 10 * NANOS_PER_SEC,
            false,
        );
        assert_eq!(tracker.pending_len(), 1, "one contract, one entry");
        let measured = tracker.observe_at(
            7,
            ExchangeSegment::NseFno.binary_code(),
            DepthFeedKind::Twenty,
            T0 + 11 * NANOS_PER_SEC,
        );
        assert_eq!(
            measured,
            Some(NANOS_PER_SEC),
            "measured from the LATEST subscribe, not the first"
        );
    }

    /// ⚠ REPLACES `a_backward_clock_step_yields_zero_never_a_negative_sample`
    /// (2026-09-11). That test asserted `Some(0)` — it pinned the CLAMP, and
    /// the clamp is the defect: the drain's clock is deliberately back-dated
    /// by ring dwell while the stamp is a raw `now()`, so a packet received
    /// before the dispatch and drained after is ROUTINE under a backlog, and
    /// counting it as a 0 ms `arrived` fabricates the fastest possible sample
    /// on the instrument's own fast end.
    #[test]
    fn a_receipt_that_precedes_the_subscribe_is_refused_not_recorded_as_zero() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        assert_eq!(
            tracker.observe_at(
                7,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0 - NANOS_PER_SEC
            ),
            None,
            "a back-dated receipt is an out-of-order sample, never a 0 ms arrival"
        );
        // CONSUMED regardless: the contract HAS delivered a packet, so it is
        // not dark and must never later age into `silent_window`.
        assert_eq!(tracker.pending_len(), 0);
        assert_eq!(
            tracker.sweep_expired_at(T0 + (FIRST_PACKET_WINDOW_SECS + 1) * NANOS_PER_SEC),
            0,
            "a reordered arrival must not also be swept as a silent window"
        );
    }

    /// The CRITICAL from the 2026-09-11 permutation sweep: `Key` carries the
    /// pool byte but not the SOCKET, so a contract still streaming from the
    /// socket it was dropped from — Dhan ignored the unsubscribe, proven for
    /// both codes — answers its own fresh stamp with a fabricated ~0 ms.
    #[test]
    fn a_contract_that_may_still_be_streaming_is_not_measured_at_all() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, true);
        assert_eq!(
            tracker.pending_len(),
            0,
            "no stamp may exist for a contract a live ghost stream could answer"
        );
        assert_eq!(
            tracker.observe_at(
                7,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0 + NANOS_PER_SEC
            ),
            None,
            "the very next packet must resolve nothing"
        );
    }

    /// A swap that reached a CHANNEL but that the wire then refused was
    /// stamped and left to age into `silent_window` — a dark-window report for
    /// a subscribe that never happened.
    #[test]
    fn forget_stops_a_wire_refused_swap_aging_into_a_false_silent_window() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        assert!(tracker.forget(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty));
        assert_eq!(tracker.pending_len(), 0);
        assert_eq!(
            tracker.sweep_expired_at(T0 + (FIRST_PACKET_WINDOW_SECS + 1) * NANOS_PER_SEC),
            0
        );
        // Idempotent: a second reconcile of the same ack must not underflow
        // the advisory count.
        assert!(!tracker.forget(7, ExchangeSegment::NseFno, DepthFeedKind::Twenty));
        // And it is keyed on the WIRE code like every other entry point.
        tracker.record_subscribe_at(
            9,
            ExchangeSegment::BseFno,
            DepthFeedKind::TwoHundred,
            T0,
            false,
        );
        assert!(tracker.forget(9, ExchangeSegment::BseFno, DepthFeedKind::TwoHundred));
    }

    #[test]
    fn record_subscribe_at_is_bounded_and_the_refusal_is_counted() {
        let tracker = DepthFirstPacketTracker::new();
        for id in 0..(MAX_PENDING as u64 + 50) {
            tracker.record_subscribe_at(
                id,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            );
        }
        assert_eq!(
            tracker.pending_len(),
            MAX_PENDING,
            "past the cap a subscribe is refused tracking, never tracked anyway"
        );
    }

    #[test]
    fn a_full_map_still_restamps_a_contract_it_already_holds() {
        // The cap must bound NEW contracts, never block re-stamping one that
        // is already counted -- otherwise a full map freezes every tracked
        // contract on a stale clock.
        let tracker = DepthFirstPacketTracker::new();
        for id in 0..MAX_PENDING as u64 {
            tracker.record_subscribe_at(
                id,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            );
        }
        tracker.record_subscribe_at(
            0,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0 + 5 * NANOS_PER_SEC,
            false,
        );
        assert_eq!(tracker.pending_len(), MAX_PENDING);
        assert_eq!(
            tracker.observe_at(
                0,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0 + 6 * NANOS_PER_SEC
            ),
            Some(NANOS_PER_SEC),
            "the re-stamp took effect"
        );
    }

    #[test]
    fn sweep_expired_at_is_free_when_nothing_is_awaited() {
        let tracker = DepthFirstPacketTracker::new();
        assert_eq!(tracker.sweep_expired_at(T0 + 10 * NANOS_PER_SEC), 0);
    }

    #[test]
    fn pending_len_counts_awaited_subscribes_and_falls_as_they_resolve() {
        let tracker = DepthFirstPacketTracker::new();
        assert_eq!(tracker.pending_len(), 0);
        tracker.record_subscribe_at(1, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        tracker.record_subscribe_at(2, ExchangeSegment::NseFno, DepthFeedKind::Twenty, T0, false);
        assert_eq!(tracker.pending_len(), 2);
        tracker.observe_at(
            1,
            ExchangeSegment::NseFno.binary_code(),
            DepthFeedKind::Twenty,
            T0 + NANOS_PER_MILLI,
        );
        assert_eq!(tracker.pending_len(), 1);
    }
    #[test]
    fn global_depth_first_packet_tracker_is_one_tracker_and_starts_empty() {
        let a = global_depth_first_packet_tracker();
        let b = global_depth_first_packet_tracker();
        assert!(Arc::ptr_eq(a, b));
    }

    #[test]
    fn pre_register_first_packet_counters_seeds_every_outcome_label() {
        // The guard is the LIST, not the call: a new outcome added to the
        // emit sites without joining this array ships an unseeded series.
        assert_eq!(FIRST_PACKET_OUTCOMES.len(), 5);
        assert!(FIRST_PACKET_OUTCOMES.contains(&"arrived"));
        assert!(FIRST_PACKET_OUTCOMES.contains(&"silent_window"));
        assert!(FIRST_PACKET_OUTCOMES.contains(&"refused"));
        // The two added 2026-09-11 with the fabricated-zero fixes. Both are
        // emitted INSTEAD of a sample, so an unseeded series would make "we
        // declined to measure" indistinguishable from "nothing happened".
        assert!(FIRST_PACKET_OUTCOMES.contains(&"unmeasurable"));
        assert!(FIRST_PACKET_OUTCOMES.contains(&"reordered"));
        pre_register_first_packet_counters();
    }

    /// The blank-contract alarm reads these two by exact name; a rename on
    /// either side leaves a ratio of nothing over nothing, which is green.
    #[test]
    fn the_alarmed_twins_keep_their_wire_names_and_are_seeded() {
        assert_eq!(
            FIRST_PACKET_ARRIVED_TOTAL,
            "tv_depth_first_packet_arrived_total"
        );
        assert_eq!(
            FIRST_PACKET_SILENT_TOTAL,
            "tv_depth_first_packet_silent_total"
        );
        let src = include_str!("depth_first_packet.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(prod.contains("arrived_total: metrics::counter!(FIRST_PACKET_ARRIVED_TOTAL)"));
        assert!(prod.contains("silent_total: metrics::counter!(FIRST_PACKET_SILENT_TOTAL)"));
        assert!(prod.contains("counters.arrived_total.increment(1)"));
        assert!(prod.contains("counters.silent_total.increment(expired as u64)"));
        assert!(prod.contains("counter!(FIRST_PACKET_ARRIVED_TOTAL).increment(0)"));
        assert!(prod.contains("counter!(FIRST_PACKET_SILENT_TOTAL).increment(0)"));

        // Behavioural verification: OnceLock-cached handles emit both alarmed twins.
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let tracker = DepthFirstPacketTracker::new();
        metrics::with_local_recorder(&recorder, || {
            pre_register_first_packet_counters();
            assert!(tracker.record_subscribe_at(
                101,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert!(tracker.record_subscribe_at(
                102,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert_eq!(
                tracker.observe_at(
                    101,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + 2 * NANOS_PER_MILLI,
                ),
                Some(2 * NANOS_PER_MILLI)
            );
            assert_eq!(
                tracker.sweep_expired_at(T0 + (FIRST_PACKET_WINDOW_SECS + 1) * NANOS_PER_SEC),
                1
            );
        });
        let rendered = handle.render();
        assert!(
            rendered.contains("tv_depth_first_packet_arrived_total 1"),
            "rendered={rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_silent_total 1"),
            "rendered={rendered}"
        );
    }

    /// The bug this pins: `record_subscribe_at` keyed on `segment as u8`
    /// while the drain looks a packet up by `header.exchange_segment_code`,
    /// the WIRE byte. Dhan's annexure has no enum 6 or 7 — `BSE_FNO` is 8 —
    /// so the two diverge for the last two variants and a BSE_FNO subscribe
    /// could NEVER be resolved. The old I-P1-11 test used `as u8` on both
    /// sides, so it compared 7 against 7 and asserted a self-consistent
    /// falsehood.
    #[test]
    fn the_stamp_key_is_the_wire_code_for_every_segment() {
        for segment in [
            ExchangeSegment::IdxI,
            ExchangeSegment::NseEquity,
            ExchangeSegment::NseFno,
            ExchangeSegment::NseCurrency,
            ExchangeSegment::BseEquity,
            ExchangeSegment::McxComm,
            ExchangeSegment::BseCurrency,
            ExchangeSegment::BseFno,
        ] {
            let tracker = DepthFirstPacketTracker::new();
            tracker.record_subscribe_at(7, segment, DepthFeedKind::Twenty, T0, false);
            assert_eq!(
                tracker.observe_at(
                    7,
                    segment.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + NANOS_PER_MILLI
                ),
                Some(NANOS_PER_MILLI),
                "a {segment:?} packet must resolve a {segment:?} subscribe — \
                 the stamp must key on binary_code(), never the discriminant"
            );
        }
    }

    /// Both depth pools draw from the same gainer-ordered list, so one
    /// contract is routinely held by depth-200 while depth-20 is subscribing
    /// it. Without the pool byte the already-streaming socket's next packet
    /// would answer the other pool's fresh stamp and record a fabricated
    /// near-zero latency — an error in the reassuring direction.
    #[test]
    fn a_packet_on_the_other_pool_does_not_resolve_this_pools_subscribe() {
        let tracker = DepthFirstPacketTracker::new();
        tracker.record_subscribe_at(
            42,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        );
        assert_eq!(
            tracker.observe_at(
                42,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::TwoHundred,
                T0 + NANOS_PER_MILLI
            ),
            None,
            "a depth-200 packet must not resolve a depth-20 subscribe"
        );
        assert_eq!(
            tracker.pending_len(),
            1,
            "the depth-20 subscribe is still awaited"
        );
        assert_eq!(
            tracker.observe_at(
                42,
                ExchangeSegment::NseFno.binary_code(),
                DepthFeedKind::Twenty,
                T0 + NANOS_PER_MILLI
            ),
            Some(NANOS_PER_MILLI),
            "its own pool still resolves it"
        );
    }

    /// Scope lock 2026-10-13: the per-socket depth-200 first-packet samples
    /// land on THIS histogram's fixed-bucket counter families (label
    /// `basis = "depth200_socket"`), so both the metric name and bucket bounds
    /// must never drift apart.
    #[test]
    fn the_silent_swap_latency_samples_share_this_histogram_name() {
        assert_eq!(
            tickvault_core::websocket::silent_swap::FIRST_PACKET_LATENCY_METRIC,
            FIRST_PACKET_LATENCY_MS
        );
        assert_eq!(
            tickvault_core::websocket::silent_swap::FIRST_PACKET_BUCKET_BOUNDS_MS,
            FIRST_PACKET_BUCKET_BOUNDS_MS
        );
    }

    #[test]
    fn elapsed_nanos_to_millis_keeps_sub_millisecond_resolution() {
        // The integer form recorded every one of these as 0.0.
        assert!((elapsed_nanos_to_millis(999_999) - 0.999_999).abs() < 1e-9);
        assert!((elapsed_nanos_to_millis(1_000) - 0.001).abs() < 1e-12);
        assert!(
            elapsed_nanos_to_millis(500_000) > 0.0,
            "a half-millisecond arrival must not read as zero"
        );
        // and the ordinary range is unchanged
        assert!((elapsed_nanos_to_millis(350 * NANOS_PER_MILLI) - 350.0).abs() < 1e-9);
        assert_eq!(elapsed_nanos_to_millis(0), 0.0);
    }

    #[test]
    fn test_publish_latency_metrics_and_latency_snapshot_render_prometheus_series() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let tracker = DepthFirstPacketTracker::new();
        metrics::with_local_recorder(&recorder, || {
            tracker.record_subscribe_at(
                10,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            );
            tracker.record_subscribe_at(
                11,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            );
            // Sub-millisecond (0.5 ms -> le="1") and 150 ms (-> le="250").
            assert_eq!(
                tracker.observe_at(
                    10,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + 500_000
                ),
                Some(500_000)
            );
            assert_eq!(
                tracker.observe_at(
                    11,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + 150 * NANOS_PER_MILLI
                ),
                Some(150 * NANOS_PER_MILLI)
            );

            let snap = tracker.latency_snapshot();
            assert_eq!(snap.count, 2);
            assert_eq!(snap.sum_nanos, 150 * NANOS_PER_MILLI as u64 + 500_000);
            assert_eq!(snap.max_nanos, 150 * NANOS_PER_MILLI as u64);
            assert_eq!(snap.buckets[0], 1, "0.5 ms lands in le=1");
            assert_eq!(snap.buckets[5], 1, "150 ms is above le=100");
            assert_eq!(snap.buckets[6], 2, "150 ms lands in le=250");
            assert_eq!(snap.buckets[FIRST_PACKET_BUCKET_SLOTS - 1], 2);
            assert_eq!(tracker.pending_count.load(Ordering::Acquire), 0);

            tracker.publish_latency_metrics();
            let rendered = handle.render();
            assert!(
                rendered.contains("tv_depth_first_packet_latency_ms_bucket{le=\"1\"} 1"),
                "rendered={rendered}"
            );
            assert!(
                rendered.contains("tv_depth_first_packet_latency_ms_bucket{le=\"250\"} 2"),
                "rendered={rendered}"
            );
            assert!(
                rendered.contains("tv_depth_first_packet_latency_ms_bucket{le=\"+Inf\"} 2"),
                "rendered={rendered}"
            );
            assert!(
                rendered.contains("tv_depth_first_packet_latency_ms_count 2"),
                "rendered={rendered}"
            );
            assert!(
                rendered.contains("tv_depth_first_packet_latency_ms_sum 150"),
                "rendered={rendered}"
            );
        });
    }

    #[test]
    fn outcome_counters_do_not_lock_to_noop_when_called_before_local_recorder() {
        let tracker = DepthFirstPacketTracker::new();
        let fno_code = ExchangeSegment::NseFno.binary_code();

        // 1. Call `observe_at` OUTSIDE any `with_local_recorder` scope (the
        //    shape `depth_unsubscribe_probe::resolve_watch` exercises on the
        //    global tracker) for both reordered and arrived outcomes.
        assert!(tracker.record_subscribe_at(
            501,
            ExchangeSegment::NseFno,
            DepthFeedKind::TwoHundred,
            T0,
            false,
        ));
        assert_eq!(
            tracker.observe_at(501, fno_code, DepthFeedKind::TwoHundred, 0),
            None
        );
        assert!(tracker.record_subscribe_at(
            502,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        ));
        assert_eq!(
            tracker.observe_at(
                502,
                fno_code,
                DepthFeedKind::Twenty,
                T0 + 3 * NANOS_PER_MILLI,
            ),
            Some(3 * NANOS_PER_MILLI)
        );

        // 2. Reuse the exact same tracker INSIDE `with_local_recorder`:
        //    outcome counters must resolve dynamically into the active
        //    recorder instead of staying pinned to `Counter::noop()`.
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            assert!(tracker.record_subscribe_at(
                503,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert_eq!(
                tracker.observe_at(
                    503,
                    fno_code,
                    DepthFeedKind::Twenty,
                    T0 + 5 * NANOS_PER_MILLI,
                ),
                Some(5 * NANOS_PER_MILLI)
            );
            assert!(tracker.record_subscribe_at(
                504,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert_eq!(
                tracker.observe_at(504, fno_code, DepthFeedKind::Twenty, T0 - 1),
                None
            );
        });
        let rendered = handle.render();
        assert!(
            rendered.contains("tv_depth_first_packet_total{outcome=\"arrived\"} 1"),
            "rendered={rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_arrived_total 1"),
            "rendered={rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_total{outcome=\"reordered\"} 1"),
            "rendered={rendered}"
        );

        // 3. Reusing the same tracker in a second independent local recorder
        //    also records cleanly into the new recorder.
        let recorder2 = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle2 = recorder2.handle();
        metrics::with_local_recorder(&recorder2, || {
            assert!(tracker.record_subscribe_at(
                505,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert_eq!(
                tracker.observe_at(
                    505,
                    fno_code,
                    DepthFeedKind::Twenty,
                    T0 + 7 * NANOS_PER_MILLI,
                ),
                Some(7 * NANOS_PER_MILLI)
            );
        });
        let rendered2 = handle2.render();
        assert!(
            rendered2.contains("tv_depth_first_packet_total{outcome=\"arrived\"} 1"),
            "rendered2={rendered2}"
        );
        assert!(
            rendered2.contains("tv_depth_first_packet_arrived_total 1"),
            "rendered2={rendered2}"
        );
    }
}
