//! What the frame drain and its writer threads still held at shutdown
//! (plan item J2, 2026-10-26).
//!
//! Two counting gaps, both on the shutdown path only, never per tick.
//!
//! 1. **The frame ring.** The drain's shutdown arm used to `break` and drop the
//!    ring receiver with frames still queued. A WAL-backed frame is replayed on
//!    the next boot, so it is deferred, not lost; a frame the WAL refused
//!    (`wal_backed == false`) exists only in that queue, so dropping it was a
//!    loss with no counter and no coded line. The drain now keeps folding until
//!    the ring is empty or [`SHUTDOWN_RING_TAIL_BUDGET`] passes, and whatever is
//!    still queued then is counted here: backed frames on
//!    [`SHUTDOWN_RING_DEFERRED_COUNTER`], unbacked ones on
//!    `tv_ticks_lost_total{source="shutdown_ring_unbacked"}`.
//!
//! 2. **The tick and depth writer and rescue threads.** (The depth pair joined
//!    on 2026-11-07: inline-depth `market_depth_book` rows from a frame the WAL
//!    refused had the same gap.) An abandoned thread counted `+1`
//!    per event, never rows, so the rows of an unbacked batch it was holding
//!    reached no row-level loss counter. Each thread now takes batches through
//!    an [`OffloadQueue`] that records the batch it holds (rows, and whether any
//!    row has no WAL record) under the queue lock, and the shutdown join, on
//!    abandonment, reads that record plus every batch still queued
//!    ([`OffloadQueue::abandoned_residue`]).
//!
//! # Honest limits
//!
//! - A batch flags "some row has no WAL record", not how many, so
//!   `unbacked_rows` counts every row of a flagged batch: an upper bound.
//! - An abandoned thread is detached, not stopped. If it finishes its write
//!   before the process exits, rows counted lost here did land (errs toward
//!   loss, never toward a false all-clear).
//! - Closing the frame ring rejects subsequent admissions. Previously
//!   accepted frames still depend on WAL write/flush or their live fold.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info};

/// `tv_ticks_lost_total` source for frames the WAL refused that were still in
/// the ring when the drain stopped.
pub(super) const SHUTDOWN_RING_UNBACKED_SOURCE: &str = "shutdown_ring_unbacked";

/// `tv_ticks_lost_total` source for unbacked rows the tick rescue thread still
/// held when the shutdown gave up on it.
pub(super) const RESCUE_ABANDONED_SOURCE: &str = "rescue_abandoned";

/// `tv_ticks_lost_total` source for unbacked rows the tick writer thread still
/// held when the shutdown gave up on it.
pub(super) const WRITER_ABANDONED_SOURCE: &str = "writer_abandoned";

/// `tv_ticks_lost_total` source for unbacked inline-depth rows the depth
/// writer thread still held when the shutdown gave up on it (2026-11-07, the
/// depth twin of [`WRITER_ABANDONED_SOURCE`]). Rows are in the depth writer's
/// `pending` unit: one per level row, one per staged level for array rows.
pub(super) const DEPTH_WRITER_ABANDONED_SOURCE: &str = "depth_writer_abandoned";

/// `tv_ticks_lost_total` source for unbacked inline-depth rows the depth
/// rescue thread still held when the shutdown gave up on it (2026-11-07).
pub(super) const DEPTH_RESCUE_ABANDONED_SOURCE: &str = "depth_rescue_abandoned";

/// WAL-backed frames still in the ring when the drain stopped. Not a loss: the
/// next boot's WAL replay folds them. Local `/metrics` only.
pub(super) const SHUTDOWN_RING_DEFERRED_COUNTER: &str = "tv_dhan_feed_shutdown_ring_deferred_total";

/// How long the drain keeps folding queued frames after the shutdown signal.
///
/// Taken from the slack in `main`'s lane budget (30 s) left over the offload
/// grace (12 s) plus the pre-join margin (two ILP timeouts, 10 s): 8 s. Two of
/// those 8 s go here; the test `the_ring_tail_budget_fits_the_lane_budget`
/// re-reads `main.rs` so the sum cannot drift past the budget unseen.
pub(super) const SHUTDOWN_RING_TAIL_BUDGET_SECS: u64 = 2;

/// [`SHUTDOWN_RING_TAIL_BUDGET_SECS`] as a `Duration`.
pub(super) const SHUTDOWN_RING_TAIL_BUDGET: Duration =
    Duration::from_secs(SHUTDOWN_RING_TAIL_BUDGET_SECS);

/// Puts every new loss series on the wire at zero, so an absent series is
/// never read as a healthy one (the same reason as the drain's own seeding).
pub(super) fn seed_shutdown_loss_baselines() {
    for source in [
        SHUTDOWN_RING_UNBACKED_SOURCE,
        RESCUE_ABANDONED_SOURCE,
        WRITER_ABANDONED_SOURCE,
        DEPTH_WRITER_ABANDONED_SOURCE,
        DEPTH_RESCUE_ABANDONED_SOURCE,
    ] {
        metrics::counter!("tv_ticks_lost_total", "source" => source).increment(0);
    }
    metrics::counter!(SHUTDOWN_RING_DEFERRED_COUNTER).increment(0);
}

/// Frames left in the ring, split by whether the WAL holds them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct RingResidue {
    /// The WAL holds these; the next boot replays them.
    pub(super) backed: u64,
    /// The WAL refused these; dropping them loses them.
    pub(super) unbacked: u64,
}

impl RingResidue {
    /// Counts one frame.
    pub(super) fn note(&mut self, wal_backed: bool) {
        if wal_backed {
            self.backed = self.backed.saturating_add(1);
        } else {
            self.unbacked = self.unbacked.saturating_add(1);
        }
    }

    /// True when nothing was left.
    pub(super) const fn is_empty(&self) -> bool {
        self.backed == 0 && self.unbacked == 0
    }
}

/// Takes every frame still queued, at most `limit` (a socket still delivering
/// cannot keep this loop running), and counts it. `on_frame` sees each frame
/// first, so the caller can release its ring byte reservation.
pub(super) fn drain_ring_residue<T>(
    mut try_recv: impl FnMut() -> Option<T>,
    limit: usize,
    mut on_frame: impl FnMut(&T) -> bool,
) -> RingResidue {
    let mut residue = RingResidue::default();
    for _ in 0..limit {
        let Some(frame) = try_recv() else {
            break;
        };
        residue.note(on_frame(&frame));
    }
    residue
}

/// Reports what [`drain_ring_residue`] found. Silent when nothing was left.
pub(super) fn report_ring_residue(residue: RingResidue) {
    if residue.is_empty() {
        return;
    }
    metrics::counter!(SHUTDOWN_RING_DEFERRED_COUNTER).increment(residue.backed);
    if residue.unbacked > 0 {
        metrics::counter!("tv_ticks_lost_total", "source" => SHUTDOWN_RING_UNBACKED_SOURCE)
            .increment(residue.unbacked);
        error!(
            code = ErrorCode::WsSpill02FrameDropped.code_str(),
            source = SHUTDOWN_RING_UNBACKED_SOURCE,
            frames_lost = residue.unbacked,
            frames_deferred = residue.backed,
            "Dhan live feed: {} frame(s) the WAL had refused were still in the frame ring \
             when the drain stopped — they existed nowhere else and are LOST; {} WAL-backed \
             frame(s) left with them are replayed on the next boot",
            residue.unbacked,
            residue.backed
        );
    } else {
        info!(
            frames_deferred = residue.backed,
            "Dhan live feed: {} WAL-backed frame(s) were still in the frame ring when the \
             drain stopped — the next boot's WAL replay folds them, nothing is lost",
            residue.backed
        );
    }
}

/// Batches an abandoned writer thread still held.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct BatchResidue {
    /// Batches held (the one in flight plus every one still queued).
    pub(super) batches: u64,
    /// Rows in those batches.
    pub(super) rows: u64,
    /// Rows in batches that carry at least one row with no WAL record (an
    /// upper bound, see the module header). The rest are replayed from the
    /// WAL on the next boot.
    pub(super) unbacked_rows: u64,
}

impl BatchResidue {
    /// Counts one batch of `rows` rows.
    pub(super) fn note(&mut self, rows: u64, unbacked: bool) {
        self.batches = self.batches.saturating_add(1);
        self.rows = self.rows.saturating_add(rows);
        if unbacked {
            self.unbacked_rows = self.unbacked_rows.saturating_add(rows);
        }
    }
}

/// The batch a writer thread is working on, written under the queue lock.
#[derive(Debug, Default)]
struct InFlight {
    rows: AtomicU64,
    /// `u64::from(bool)`; 1 when the batch carries an unbacked row.
    unbacked: AtomicU64,
}

/// Bounded staging capacity inside [`OffloadQueue`]. Kept at 1 so upstream
/// `sync_channel` backpressure and spare-buffer ceilings remain tight while
/// [`Condvar::wait`] releases the mutex whenever the worker parks.
const OFFLOAD_QUEUE_BUFFER_CAP: usize = 1;

/// Bounded wait in [`OffloadQueue::abandoned_residue`] for an active relay
/// thread parked on `not_full` to complete its non-blocking `rx.try_recv()`
/// sweep into the staging buffer.
const ABANDONED_RELAY_DRAIN_WAIT_MS: u64 = 50;
const ABANDONED_RELAY_DRAIN_WAIT: Duration = Duration::from_millis(ABANDONED_RELAY_DRAIN_WAIT_MS);

/// Bounded `try_lock` spin retries in [`OffloadQueue::abandoned_residue`] so a
/// shutdown call never reports false `None` (`-1, -1, -1`) if a worker or relay
/// is momentarily inside its ~50 ns push/pop critical section.
const ABANDONED_LOCK_SPIN_ATTEMPTS: u32 = 64;

/// State guarded by `OffloadQueue::queue`.
struct QueueInner<T> {
    /// Bounded staging queue + closed flag (`(VecDeque<T>, bool)`).
    buf: (VecDeque<T>, bool),
    /// Upstream `mpsc::Receiver`, held inline until `next()` first parks on an
    /// empty channel (or if relay spawning is refused).
    rx: Option<Receiver<T>>,
    /// True while a blocking relay thread owns `rx`.
    relay_active: bool,
    /// True while the relay thread is parked in blocking `rx.recv()`.
    relay_in_recv: bool,
    /// Set by `abandoned_residue()` to wake a relay parked on `not_full` so it
    /// sweeps remaining non-blocking `rx.try_recv()` items into `buf.0`.
    abandoned: bool,
}

/// A writer thread's queue, shared with the shutdown join so an abandoned
/// thread's batches can be counted in rows.
///
/// The thread takes each batch with [`OffloadQueue::next`], which records it as
/// in flight before the lock is released, and clears it with
/// [`OffloadQueue::finished`]. When the channel is empty, `next` parks on a
/// [`Condvar`] (releasing the queue mutex while idle: 0 Hz idle wakeups,
/// microsecond wake latency, and uncontended [`OffloadQueue::abandoned_residue`]).
/// One uncontended lock per batch, on the writer thread, never on the frame
/// drain.
pub(super) struct OffloadQueue<T> {
    queue: Arc<Mutex<QueueInner<T>>>,
    not_empty: Arc<Condvar>,
    not_full: Arc<Condvar>,
    relay_done: Arc<Condvar>,
    in_flight: Arc<InFlight>,
    measure: fn(&T) -> (u64, bool),
}

impl<T> Clone for OffloadQueue<T> {
    fn clone(&self) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            not_empty: Arc::clone(&self.not_empty),
            not_full: Arc::clone(&self.not_full),
            relay_done: Arc::clone(&self.relay_done),
            in_flight: Arc::clone(&self.in_flight),
            measure: self.measure,
        }
    }
}

fn relay_loop<T>(
    queue: Arc<Mutex<QueueInner<T>>>,
    not_empty: Arc<Condvar>,
    not_full: Arc<Condvar>,
    relay_done: Arc<Condvar>,
) {
    let mut guard = match queue.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(rx) = guard.rx.take() else {
        guard.relay_active = false;
        relay_done.notify_all();
        return;
    };
    loop {
        // Wait until the bounded VecDeque has room (or abandonment requests a
        // non-blocking sweep) BEFORE calling `rx.recv()`, so no batch is ever
        // hidden on this thread's stack while the worker is stalled.
        while guard.buf.0.len() >= OFFLOAD_QUEUE_BUFFER_CAP && !guard.abandoned {
            guard = match not_full.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        if guard.abandoned {
            while let Ok(batch) = rx.try_recv() {
                guard.buf.0.push_back(batch);
            }
            guard.buf.1 = true;
            guard.relay_active = false;
            not_empty.notify_all();
            relay_done.notify_all();
            return;
        }
        guard.relay_in_recv = true;
        drop(guard);

        let received = rx.recv();

        guard = match queue.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.relay_in_recv = false;
        match received {
            Ok(batch) => {
                guard.buf.0.push_back(batch);
                not_empty.notify_one();
            }
            Err(_) => {
                guard.buf.1 = true;
                guard.relay_active = false;
                not_empty.notify_all();
                relay_done.notify_all();
                return;
            }
        }
    }
}

impl<T: Send + 'static> OffloadQueue<T> {
    /// Wraps a receiver. `measure` returns a batch's rows and whether any of
    /// them has no WAL record.
    pub(super) fn new(rx: Receiver<T>, measure: fn(&T) -> (u64, bool)) -> Self {
        Self {
            queue: Arc::new(Mutex::new(QueueInner {
                buf: (VecDeque::with_capacity(OFFLOAD_QUEUE_BUFFER_CAP), false),
                rx: Some(rx),
                relay_active: false,
                relay_in_recv: false,
                abandoned: false,
            })),
            not_empty: Arc::new(Condvar::new()),
            not_full: Arc::new(Condvar::new()),
            relay_done: Arc::new(Condvar::new()),
            in_flight: Arc::new(InFlight::default()),
            measure,
        }
    }

    fn record_in_flight(&self, batch: &T) {
        let (rows, unbacked) = (self.measure)(batch);
        self.in_flight.rows.store(rows, Ordering::Release);
        self.in_flight
            .unbacked
            .store(u64::from(unbacked), Ordering::Release);
    }

    fn spawn_relay(&self) -> bool {
        let queue = Arc::clone(&self.queue);
        let not_empty = Arc::clone(&self.not_empty);
        let not_full = Arc::clone(&self.not_full);
        let relay_done = Arc::clone(&self.relay_done);
        std::thread::Builder::new()
            // APPROVED: one relay thread name per offload queue on first park (cold), never per frame
            .name(String::from("tv-offload-relay"))
            .spawn(move || relay_loop(queue, not_empty, not_full, relay_done))
            .is_ok()
    }

    /// Waits for the next batch; `None` once the producer closed the queue and
    /// it is empty. The batch is recorded as in flight before the lock is
    /// released, so the join never sees it in neither place.
    ///
    /// Parks on `Condvar::wait` when idle, releasing `self.queue` so idle
    /// workers incur 0 Hz wakeups, wake in microseconds on arrival, and never
    /// contend with shutdown's [`Self::abandoned_residue`].
    pub(super) fn next(&self) -> Option<T> {
        let mut guard = match self.queue.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if let Some(batch) = guard.buf.0.pop_front() {
                self.not_full.notify_one();
                self.record_in_flight(&batch);
                return Some(batch);
            }
            if let Some(ref rx) = guard.rx {
                match rx.try_recv() {
                    Ok(batch) => {
                        self.record_in_flight(&batch);
                        return Some(batch);
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        guard.buf.1 = true;
                        guard.rx = None;
                        return None;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        if !guard.relay_active {
                            if self.spawn_relay() {
                                guard.relay_active = true;
                            } else if let Some(ref rx_fallback) = guard.rx {
                                return match rx_fallback.recv() {
                                    Ok(batch) => {
                                        self.record_in_flight(&batch);
                                        Some(batch)
                                    }
                                    Err(_) => {
                                        guard.buf.1 = true;
                                        guard.rx = None;
                                        None
                                    }
                                };
                            }
                        }
                    }
                }
            }
            if guard.buf.1 {
                return None;
            }
            guard = match self.not_empty.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    /// The batch from the last [`Self::next`] is done (landed or rescued).
    pub(super) fn finished(&self) {
        self.in_flight.rows.store(0, Ordering::Release);
        self.in_flight.unbacked.store(0, Ordering::Release);
    }

    /// What the thread still holds: the batch in flight plus every batch
    /// still queued, which this call takes (and drops: the process is
    /// exiting, and a dropped rescue batch keeps its watermark floor, so its
    /// backed rows stay replayable). `None` when the lock stays contended for
    /// the entire bounded spin window, so the queue cannot be read.
    pub(super) fn abandoned_residue(&self) -> Option<BatchResidue> {
        let mut acquired = None;
        for _ in 0..ABANDONED_LOCK_SPIN_ATTEMPTS {
            match self.queue.try_lock() {
                Ok(guard) => {
                    acquired = Some(guard);
                    break;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    acquired = Some(poisoned.into_inner());
                    break;
                }
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        }
        let mut guard = acquired?;
        let mut residue = BatchResidue::default();
        let in_flight_rows = self.in_flight.rows.load(Ordering::Acquire);
        if in_flight_rows > 0 {
            residue.note(
                in_flight_rows,
                self.in_flight.unbacked.load(Ordering::Acquire) != 0,
            );
        }
        while let Some(batch) = guard.buf.0.pop_front() {
            let (rows, unbacked) = (self.measure)(&batch);
            residue.note(rows, unbacked);
        }
        if let Some(ref rx) = guard.rx {
            while let Ok(batch) = rx.try_recv() {
                let (rows, unbacked) = (self.measure)(&batch);
                residue.note(rows, unbacked);
            }
            return Some(residue);
        }
        // If the relay thread is parked on `not_full` (stalled worker with a
        // full queue), wake it to sweep remaining `rx.try_recv()` items into
        // `buf.0` within a bounded wait so every queued batch is counted.
        if guard.relay_active && !guard.relay_in_recv {
            guard.abandoned = true;
            self.not_full.notify_all();
            let deadline = std::time::Instant::now() + ABANDONED_RELAY_DRAIN_WAIT;
            while guard.relay_active && !guard.relay_in_recv {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = match self.relay_done.wait_timeout(guard, rem) {
                    Ok(pair) => pair,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
            while let Some(batch) = guard.buf.0.pop_front() {
                let (rows, unbacked) = (self.measure)(&batch);
                residue.note(rows, unbacked);
            }
        }
        Some(residue)
    }
}

/// [`OffloadQueue`] measure for the depth writer queue: rows in the writer's
/// `pending` unit (levels for array rows, staged levels included) and whether
/// any has no WAL record. O(1).
pub(super) fn measure_depth_flush(
    b: &tickvault_storage::depth_persistence::DepthFlushBatch,
) -> (u64, bool) {
    (b.rows() as u64, b.has_unbacked_rows())
}

/// [`OffloadQueue`] measure for the depth rescue queue. O(1).
pub(super) fn measure_depth_rescue(
    b: &tickvault_storage::depth_persistence::DepthRescueBatch,
) -> (u64, bool) {
    (b.rows() as u64, b.has_unbacked_rows())
}

/// Counts an abandoned thread's unbacked rows on `tv_ticks_lost_total`.
/// `source` is one of the `*_ABANDONED_SOURCE` constants; the caller's coded
/// line carries [`residue_fields`].
pub(super) fn count_abandoned_rows(source: &'static str, residue: Option<BatchResidue>) {
    if let Some(r) = residue
        && r.unbacked_rows > 0
    {
        // The caller's coded `error!` (HOT-PATH-02) names these rows.
        metrics::counter!("tv_ticks_lost_total", "source" => source).increment(r.unbacked_rows);
    }
}

/// The three numbers a coded abandonment line carries; `-1` each when the
/// queue could not be read.
pub(super) fn residue_fields(residue: Option<BatchResidue>) -> (i64, i64, i64) {
    residue.map_or((-1, -1, -1), |r| {
        (
            i64::try_from(r.batches).unwrap_or(i64::MAX),
            i64::try_from(r.rows).unwrap_or(i64::MAX),
            i64::try_from(r.unbacked_rows).unwrap_or(i64::MAX),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_residue_splits_backed_from_unbacked() {
        let frames = [true, false, true, true, false];
        let mut iter = frames.iter().copied();
        let residue = drain_ring_residue(|| iter.next(), usize::MAX, |b| *b);
        assert_eq!(
            residue,
            RingResidue {
                backed: 3,
                unbacked: 2
            }
        );
        assert!(!residue.is_empty());
    }

    #[test]
    fn ring_residue_empty_ring_is_empty() {
        let residue = drain_ring_residue(|| None::<bool>, 10, |b| *b);
        assert!(residue.is_empty());
    }

    #[test]
    fn ring_residue_stops_at_the_limit_on_an_endless_source() {
        let mut calls = 0_u64;
        let residue = drain_ring_residue(
            || {
                calls += 1;
                Some(false)
            },
            4,
            |b| *b,
        );
        assert_eq!(
            residue.unbacked, 4,
            "a socket still delivering cannot hold the drain"
        );
        assert_eq!(calls, 4);
    }

    #[test]
    fn ring_residue_on_frame_sees_every_frame() {
        let mut seen = 0;
        let mut iter = [true, true].into_iter();
        let _ = drain_ring_residue(
            || iter.next(),
            8,
            |b| {
                seen += 1;
                *b
            },
        );
        assert_eq!(
            seen, 2,
            "every drained frame must have its ring budget released"
        );
    }

    #[test]
    fn report_ring_residue_handles_all_three_shapes() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            // Shape 1: empty residue is a silent no-op (no counters registered/incremented).
            report_ring_residue(RingResidue::default());
            let after_empty = handle.render();
            assert!(
                !after_empty.contains(SHUTDOWN_RING_DEFERRED_COUNTER),
                "empty residue must not emit deferred counter: {after_empty}"
            );
            assert!(
                !after_empty.contains("tv_ticks_lost_total"),
                "empty residue must not emit lost counter: {after_empty}"
            );

            // Shape 2: backed-only residue increments deferred by 2 and leaves lost untouched.
            report_ring_residue(RingResidue {
                backed: 2,
                unbacked: 0,
            });
            let after_backed = handle.render();
            assert!(
                after_backed.contains(&format!("{SHUTDOWN_RING_DEFERRED_COUNTER} 2")),
                "expected deferred == 2 after backed-only shape: {after_backed}"
            );
            assert!(
                !after_backed.contains(SHUTDOWN_RING_UNBACKED_SOURCE),
                "backed-only shape must not emit shutdown_ring_unbacked loss: {after_backed}"
            );

            // Shape 3: mixed residue adds +1 deferred (total 3) and +3 unbacked loss.
            report_ring_residue(RingResidue {
                backed: 1,
                unbacked: 3,
            });
            let after_mixed = handle.render();
            assert!(
                after_mixed.contains(&format!("{SHUTDOWN_RING_DEFERRED_COUNTER} 3")),
                "expected deferred == 3 after mixed shape: {after_mixed}"
            );
            assert!(
                after_mixed.contains(&format!(
                    "tv_ticks_lost_total{{source=\"{SHUTDOWN_RING_UNBACKED_SOURCE}\"}} 3"
                )),
                "expected shutdown_ring_unbacked loss == 3 after mixed shape: {after_mixed}"
            );
        });
    }

    #[test]
    fn batch_residue_counts_unbacked_rows_only_for_flagged_batches() {
        let mut r = BatchResidue::default();
        r.note(100, false);
        r.note(40, true);
        r.note(0, true);
        assert_eq!(
            r,
            BatchResidue {
                batches: 3,
                rows: 140,
                unbacked_rows: 40
            }
        );
    }

    #[test]
    fn batch_residue_saturates_instead_of_wrapping() {
        let mut r = BatchResidue::default();
        r.note(u64::MAX, true);
        r.note(5, true);
        assert_eq!(r.rows, u64::MAX);
        assert_eq!(r.unbacked_rows, u64::MAX);
    }

    fn measure_pair(b: &(u64, bool)) -> (u64, bool) {
        *b
    }

    #[test]
    fn offload_queue_counts_in_flight_plus_queued_after_close() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(8);
        let queue = OffloadQueue::new(rx, measure_pair);
        tx.send((10, true)).unwrap();
        tx.send((20, false)).unwrap();
        tx.send((5, true)).unwrap();
        drop(tx);
        // The thread took the first batch and is stuck writing it.
        let first = queue.next().unwrap();
        assert_eq!(first, (10, true));
        let residue = queue.abandoned_residue().unwrap();
        assert_eq!(
            residue,
            BatchResidue {
                batches: 3,
                rows: 35,
                unbacked_rows: 15
            }
        );
    }

    #[test]
    fn offload_queue_finished_batch_is_not_counted() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
        let queue = OffloadQueue::new(rx, measure_pair);
        tx.send((7, true)).unwrap();
        drop(tx);
        let _ = queue.next().unwrap();
        queue.finished();
        assert_eq!(queue.abandoned_residue().unwrap(), BatchResidue::default());
        assert!(
            queue.next().is_none(),
            "a closed, empty queue ends the thread loop"
        );
    }

    #[test]
    fn offload_queue_reports_unknown_while_the_lock_is_held() {
        let (_tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(1);
        let queue = OffloadQueue::new(rx, measure_pair);
        let held = queue.queue.lock().unwrap();
        assert!(queue.abandoned_residue().is_none());
        drop(held);
        assert!(queue.abandoned_residue().is_some());
    }

    #[test]
    fn offload_queue_survives_a_poisoned_lock() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(2);
        let queue = OffloadQueue::new(rx, measure_pair);
        let poisoner = queue.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.queue.lock().unwrap();
            panic!("poison the queue lock");
        })
        .join();
        tx.send((3, true)).unwrap();
        assert_eq!(queue.abandoned_residue().unwrap().unbacked_rows, 3);
        tx.send((4, false)).unwrap();
        assert_eq!(queue.next(), Some((4, false)));
    }

    #[test]
    fn count_abandoned_rows_and_fields_cover_known_and_unknown() {
        count_abandoned_rows(RESCUE_ABANDONED_SOURCE, None);
        count_abandoned_rows(
            WRITER_ABANDONED_SOURCE,
            Some(BatchResidue {
                batches: 1,
                rows: 9,
                unbacked_rows: 9,
            }),
        );
        assert_eq!(residue_fields(None), (-1, -1, -1));
        assert_eq!(
            residue_fields(Some(BatchResidue {
                batches: 2,
                rows: 30,
                unbacked_rows: 12
            })),
            (2, 30, 12)
        );
        seed_shutdown_loss_baselines();
    }

    /// The ring tail and drain thread teardown spend part of `main`'s lane
    /// budget, so offload grace + pre-join margin + tail + drain teardown must
    /// still fit. `main.rs`'s constants are private, so they are read from
    /// source (one scan of `main.rs` through `std::fs`, not `include_str!`,
    /// matching the house budget rule).
    #[test]
    fn the_ring_tail_budget_fits_the_lane_budget() {
        let main_rs = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .expect("main.rs must be readable");
        let budget: u64 = main_rs
            .split_once("const DHAN_LANE_SHUTDOWN_FLUSH_BUDGET_SECS: u64 = ")
            .and_then(|(_, rest)| rest.split_once(';'))
            .and_then(|(n, _)| n.trim().parse().ok())
            .expect("main.rs must declare the lane shutdown flush budget");
        let margin = 2 * tickvault_storage::depth_persistence::ILP_REQUEST_TIMEOUT_SECS;
        assert!(
            super::super::OFFLOAD_SHUTDOWN_GRACE_SECS
                + margin
                + SHUTDOWN_RING_TAIL_BUDGET_SECS
                + crate::drain_thread::DRAIN_THREAD_TEARDOWN_BUDGET_SECS
                <= budget,
            "the ring tail + drain teardown no longer fits main's lane budget ({budget} s)"
        );
    }

    #[test]
    fn test_wave43_offload_queue_abandoned_residue_never_starved_by_idle_worker() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
        let queue = OffloadQueue::new(rx, measure_pair);
        let worker_q = queue.clone();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let seen = Arc::new(Mutex::new(Vec::<(u64, bool)>::new()));
        let seen_w = Arc::clone(&seen);

        let worker = std::thread::spawn(move || {
            entered_w.store(true, Ordering::Release);
            while let Some(batch) = worker_q.next() {
                seen_w.lock().expect("seen").push(batch);
                worker_q.finished();
            }
        });

        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // Let the worker park on Condvar::wait on an empty open channel.
        // Because Condvar::wait releases the mutex while parked,
        // `abandoned_residue()` never contends and never returns `(-1, -1, -1)`.
        std::thread::sleep(Duration::from_millis(15));
        for _ in 0..10 {
            let residue = queue
                .abandoned_residue()
                .expect("idle worker in next() must never starve abandoned_residue() into None");
            assert_eq!(residue, BatchResidue::default());
            assert_eq!(residue_fields(Some(residue)), (0, 0, 0));
        }

        // Worker wakes immediately via Condvar on new batches, finishes them,
        // and exits cleanly on channel close.
        let wake_start = std::time::Instant::now();
        tx.send((12, true)).expect("send 1");
        tx.send((8, false)).expect("send 2");
        drop(tx);
        worker.join().expect("worker exits on channel close");
        assert!(
            wake_start.elapsed() < Duration::from_secs(1),
            "condvar wake + exit should complete promptly"
        );
        assert_eq!(*seen.lock().expect("seen"), vec![(12, true), (8, false)]);
        assert_eq!(
            queue.abandoned_residue().expect("drained"),
            BatchResidue::default()
        );
    }

    #[test]
    fn test_wave43_offload_queue_condvar_stalled_worker_sweeps_full_channel_residue() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
        let queue = OffloadQueue::new(rx, measure_pair);
        let worker_q = queue.clone();
        let (got_first_tx, got_first_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);

        // Worker parks idle first (activating the Condvar relay), takes batch 1,
        // then stalls as if wedged on QuestDB.
        let worker = std::thread::spawn(move || {
            let first = worker_q.next().expect("batch 1");
            assert_eq!(first, (10, true));
            let _ = got_first_tx.send(());
            let _ = release_rx.recv();
            worker_q.finished();
        });

        // Let worker park on Condvar::wait first so the relay thread owns `rx`.
        std::thread::sleep(Duration::from_millis(15));
        tx.send((10, true)).expect("send 1");
        got_first_rx
            .recv()
            .expect("worker holding batch 1 in flight");

        // Now queue 3 more batches behind the stalled worker (1 staged in the
        // bounded VecDeque + 2 buffered in sync_channel) and close the producer.
        tx.send((20, false)).expect("send 2");
        tx.send((5, true)).expect("send 3");
        tx.send((7, true)).expect("send 4");
        drop(tx);

        // Wait briefly for relay to stage batch 2 into bounded VecDeque and park on `not_full`.
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        while std::time::Instant::now() < deadline {
            let g = queue.queue.lock().expect("lock");
            if g.buf.0.len() == OFFLOAD_QUEUE_BUFFER_CAP && !g.relay_in_recv {
                break;
            }
            drop(g);
            std::thread::sleep(Duration::from_millis(1));
        }
        {
            let g = queue.queue.lock().expect("lock");
            assert!(
                g.buf.0.len() <= OFFLOAD_QUEUE_BUFFER_CAP,
                "staging VecDeque must stay bounded at {OFFLOAD_QUEUE_BUFFER_CAP}"
            );
        }

        // Shutdown abandonment must count batch 1 (in flight) + batch 2 (VecDeque)
        // + batches 3 & 4 (swept from sync_channel by the relay).
        let residue = queue
            .abandoned_residue()
            .expect("abandoned_residue must succeed uncontended");
        assert_eq!(
            residue,
            BatchResidue {
                batches: 4,
                rows: 42,
                unbacked_rows: 22,
            }
        );

        let _ = release_tx.send(());
        worker.join().expect("worker exits");
    }
}
