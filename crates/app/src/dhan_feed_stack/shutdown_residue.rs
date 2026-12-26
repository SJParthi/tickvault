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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SendError, TryRecvError, TrySendError};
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
pub struct BatchResidue {
    /// Batches held (the one in flight plus every one still queued).
    pub batches: u64,
    /// Rows in those batches.
    pub rows: u64,
    /// Rows in batches that carry at least one row with no WAL record (an
    /// upper bound, see the module header). The rest are replayed from the
    /// WAL on the next boot.
    pub unbacked_rows: u64,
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

/// Bit mask for the row count packed into [`InFlight`]'s single `AtomicU64`.
/// Bit 63 carries `unbacked`; the low 63 bits carry `rows` (up to `i64::MAX`,
/// matching [`residue_fields`]'s saturating ceiling) so `(rows, unbacked)` is
/// written and observed atomically with zero cross-field tear.
const IN_FLIGHT_ROWS_MASK: u64 = i64::MAX as u64;
const IN_FLIGHT_UNBACKED_BIT: u64 = 1_u64 << 63;

/// The batch a writer thread is currently working on, packed into one atomic.
#[derive(Debug, Default)]
struct InFlight {
    packed: AtomicU64,
}

impl InFlight {
    #[inline]
    fn store(&self, rows: u64, unbacked: bool) {
        let clamped_rows = rows.min(IN_FLIGHT_ROWS_MASK);
        let flag = if unbacked { IN_FLIGHT_UNBACKED_BIT } else { 0 };
        self.packed.store(clamped_rows | flag, Ordering::Release);
    }

    #[inline]
    fn clear(&self) {
        self.packed.store(0, Ordering::Release);
    }

    #[inline]
    fn load(&self) -> (u64, bool) {
        let raw = self.packed.load(Ordering::Acquire);
        (
            raw & IN_FLIGHT_ROWS_MASK,
            (raw & IN_FLIGHT_UNBACKED_BIT) != 0,
        )
    }
}

/// Bounded `try_lock` spin retries in [`OffloadQueue::abandoned_residue`] so a
/// shutdown call never reports false `None` (`-1, -1, -1`) if a worker or
/// producer is momentarily inside its ~50 ns push/pop critical section.
const ABANDONED_LOCK_SPIN_ATTEMPTS: u32 = 64;

/// State guarded by `OffloadQueue::queue`.
struct OffloadInner<T> {
    /// Bounded ring buffer of queued batches.
    buf: VecDeque<T>,
    /// Fixed capacity of `buf` (`>= 1`).
    cap: usize,
    /// Set once the sole consumer or last sender has dropped, or `close()` was
    /// called.
    closed: bool,
    /// Optional upstream `mpsc::Receiver<T>` for storage writers whose
    /// `split_*_offload` still returns an `mpsc::Receiver<T>`. Moved out ONLY
    /// while the worker parks in `rx.recv()` (with the mutex unlocked) and
    /// restored before `next()` returns — zero detached relay threads and zero
    /// mutex-held blocking receives.
    rx: Option<Receiver<T>>,
    /// `true` while `rx` is checked out onto a worker's stack during `next()`.
    /// While `true`, `abandoned_residue()` cannot inspect `rx` and returns
    /// `None` (`(-1, -1, -1)`) instead of a false `(0, 0, 0)` all-clear.
    rx_checked_out: bool,
}

/// Shared direct bounded channel core owned by [`OffloadSender`],
/// [`OffloadQueue`], and non-consuming [`OffloadResidueHandle`] observers.
struct OffloadShared<T> {
    queue: Mutex<OffloadInner<T>>,
    not_empty: Condvar,
    not_full: Condvar,
    senders: AtomicUsize,
}

impl<T> OffloadShared<T> {
    #[inline]
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, OffloadInner<T>> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close_all(&self) {
        let mut guard = self.lock_inner();
        guard.closed = true;
        drop(guard);
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }

    fn try_send(&self, item: T) -> Result<(), TrySendError<T>> {
        let mut guard = self.lock_inner();
        if guard.closed {
            return Err(TrySendError::Disconnected(item));
        }
        if guard.buf.len() >= guard.cap {
            return Err(TrySendError::Full(item));
        }
        guard.buf.push_back(item);
        drop(guard);
        self.not_empty.notify_one();
        Ok(())
    }

    fn send(&self, item: T) -> Result<(), SendError<T>> {
        let mut guard = self.lock_inner();
        while !guard.closed && guard.buf.len() >= guard.cap {
            guard = self
                .not_full
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if guard.closed {
            return Err(SendError(item));
        }
        guard.buf.push_back(item);
        drop(guard);
        self.not_empty.notify_one();
        Ok(())
    }

    fn abandoned_residue(
        &self,
        in_flight: &InFlight,
        measure: fn(&T) -> (u64, bool),
    ) -> Option<BatchResidue> {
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
        if guard.rx_checked_out {
            return None;
        }
        let mut residue = BatchResidue::default();
        let (in_flight_rows, in_flight_unbacked) = in_flight.load();
        if in_flight_rows > 0 {
            residue.note(in_flight_rows, in_flight_unbacked);
        }
        let mut drained_any = false;
        while let Some(batch) = guard.buf.pop_front() {
            drained_any = true;
            let (rows, unbacked) = (measure)(&batch);
            residue.note(rows, unbacked);
        }
        if let Some(ref rx) = guard.rx {
            while let Ok(batch) = rx.try_recv() {
                let (rows, unbacked) = (measure)(&batch);
                residue.note(rows, unbacked);
            }
        }
        drop(guard);
        if drained_any {
            self.not_full.notify_all();
        }
        Some(residue)
    }
}

/// Producer handle for a direct bounded [`OffloadQueue`].
///
/// Cloning adds a live sender; dropping the last sender closes the queue and
/// wakes every waiting consumer and producer on both `not_empty` and `not_full`.
pub struct OffloadSender<T> {
    shared: Arc<OffloadShared<T>>,
}

impl<T> Clone for OffloadSender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for OffloadSender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.close_all();
        }
    }
}

impl<T> OffloadSender<T> {
    /// Non-blocking bounded enqueue. O(1), zero allocation after ring creation.
    pub fn try_send(&self, item: T) -> Result<(), TrySendError<T>> {
        self.shared.try_send(item)
    }

    /// Blocking bounded enqueue. Parks on `not_full` (releasing the queue
    /// mutex) until a slot frees or the queue closes.
    pub fn send(&self, item: T) -> Result<(), SendError<T>> {
        self.shared.send(item)
    }

    /// Explicitly closes the channel and wakes all waiters on `not_empty` and
    /// `not_full`.
    pub fn close(&self) {
        self.shared.close_all();
    }
}

/// Non-consuming, `Clone`-able shutdown/monitoring handle for an
/// [`OffloadQueue`], obtained via [`OffloadQueue::residue_handle`].
///
/// Holding or cloning this handle does NOT keep the consumer side open: when
/// the sole consuming [`OffloadQueue`] drops (normal exit or worker panic),
/// producers are immediately woken and receive `Disconnected`, while this
/// handle can still read any remaining queued + in-flight residue via
/// [`Self::abandoned_residue`].
pub struct OffloadResidueHandle<T> {
    shared: Arc<OffloadShared<T>>,
    in_flight: Arc<InFlight>,
    measure: fn(&T) -> (u64, bool),
}

impl<T> Clone for OffloadResidueHandle<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            in_flight: Arc::clone(&self.in_flight),
            measure: self.measure,
        }
    }
}

impl<T> OffloadResidueHandle<T> {
    /// Closes the queue and wakes all threads parked on `not_empty` and
    /// `not_full`. Already-queued batches remain drainable via
    /// [`OffloadQueue::next`] or [`Self::abandoned_residue`].
    pub fn close(&self) {
        self.shared.close_all();
    }

    /// Reads the batch in flight plus every batch still queued (draining them),
    /// or returns `None` (`-1, -1, -1`) when the lock stays contended or an
    /// upstream `mpsc::Receiver` is currently checked out onto a worker stack.
    pub fn abandoned_residue(&self) -> Option<BatchResidue> {
        self.shared.abandoned_residue(&self.in_flight, self.measure)
    }
}

/// A writer thread's sole consuming bounded queue, paired with
/// [`OffloadResidueHandle`] (via [`OffloadQueue::residue_handle`]) so an
/// abandoned thread's batches can be counted in rows with ZERO blind window.
///
/// Deliberately non-`Clone`: dropping the sole worker handle unconditionally
/// closes the queue (`close_all`), waking all blocked `send()` producers with
/// `Disconnected` even while shutdown/monitoring holds an
/// [`OffloadResidueHandle`].
///
/// The thread takes each batch with [`OffloadQueue::next`], which records it as
/// in flight before the lock is released, and clears it with
/// [`OffloadQueue::finished`]. When the queue is empty, `next` parks on
/// `not_empty` (releasing the queue mutex while idle: 0 Hz idle wakeups,
/// microsecond wake latency, zero detached relay threads, and uncontended
/// [`OffloadQueue::abandoned_residue`]).
pub struct OffloadQueue<T> {
    shared: Arc<OffloadShared<T>>,
    in_flight: Arc<InFlight>,
    measure: fn(&T) -> (u64, bool),
}

impl<T> Drop for OffloadQueue<T> {
    fn drop(&mut self) {
        self.shared.close_all();
    }
}

impl<T: Send + 'static> OffloadQueue<T> {
    /// Builds a direct bounded `(OffloadSender<T>, OffloadQueue<T>)` ring of
    /// fixed capacity `cap.max(1)`, with zero detached relay threads and a
    /// single lock covering `in_flight` + every queued batch.
    #[must_use]
    pub fn bounded(cap: usize, measure: fn(&T) -> (u64, bool)) -> (OffloadSender<T>, Self) {
        let cap = cap.max(1);
        let shared = Arc::new(OffloadShared {
            queue: Mutex::new(OffloadInner {
                buf: VecDeque::with_capacity(cap),
                cap,
                closed: false,
                rx: None,
                rx_checked_out: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            senders: AtomicUsize::new(1),
        });
        let sender = OffloadSender {
            shared: Arc::clone(&shared),
        };
        let queue = Self {
            shared,
            in_flight: Arc::new(InFlight::default()),
            measure,
        };
        (sender, queue)
    }

    /// Wraps an existing `mpsc::Receiver<T>` for storage writers whose
    /// `split_*_offload` returns `mpsc::Receiver<T>`. `measure` returns a
    /// batch's rows and whether any of them has no WAL record.
    ///
    /// Releases the mutex before parking on an empty channel and spawns ZERO
    /// detached relay threads.
    #[must_use]
    pub fn new(rx: Receiver<T>, measure: fn(&T) -> (u64, bool)) -> Self {
        let shared = Arc::new(OffloadShared {
            queue: Mutex::new(OffloadInner {
                buf: VecDeque::new(),
                cap: 1,
                closed: false,
                rx: Some(rx),
                rx_checked_out: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            senders: AtomicUsize::new(0),
        });
        Self {
            shared,
            in_flight: Arc::new(InFlight::default()),
            measure,
        }
    }

    /// Creates a `Clone`-able non-consuming handle for shutdown residue
    /// inspection and explicit `close()`, without keeping the consumer open.
    #[must_use]
    pub fn residue_handle(&self) -> OffloadResidueHandle<T> {
        OffloadResidueHandle {
            shared: Arc::clone(&self.shared),
            in_flight: Arc::clone(&self.in_flight),
            measure: self.measure,
        }
    }

    #[inline]
    fn record_in_flight(&self, batch: &T) {
        let (rows, unbacked) = (self.measure)(batch);
        self.in_flight.store(rows, unbacked);
    }

    /// Non-blocking bounded enqueue directly onto this queue's ring.
    pub fn try_send(&self, item: T) -> Result<(), TrySendError<T>> {
        self.shared.try_send(item)
    }

    /// Blocking bounded enqueue directly onto this queue's ring.
    pub fn send(&self, item: T) -> Result<(), SendError<T>> {
        self.shared.send(item)
    }

    /// Closes the queue and wakes all threads parked on `not_empty` and
    /// `not_full`. Already-queued batches remain drainable via [`Self::next`]
    /// or [`Self::abandoned_residue`].
    pub fn close(&self) {
        self.shared.close_all();
    }

    /// Waits for the next batch; `None` once the queue is closed and empty.
    /// The batch is recorded as in flight before the lock is released, so
    /// [`Self::abandoned_residue`] never sees it in neither place.
    ///
    /// Parks on `Condvar::wait` when idle, releasing the queue mutex so idle
    /// workers incur 0 Hz wakeups, wake in microseconds on arrival, and never
    /// contend with shutdown's [`Self::abandoned_residue`].
    pub fn next(&self) -> Option<T> {
        let mut guard = self.shared.lock_inner();
        loop {
            if let Some(batch) = guard.buf.pop_front() {
                self.record_in_flight(&batch);
                drop(guard);
                self.shared.not_full.notify_one();
                return Some(batch);
            }
            if let Some(rx) = guard.rx.take() {
                guard.rx_checked_out = true;
                match rx.try_recv() {
                    Ok(batch) => {
                        guard.rx = Some(rx);
                        guard.rx_checked_out = false;
                        self.record_in_flight(&batch);
                        drop(guard);
                        self.shared.not_empty.notify_one();
                        return Some(batch);
                    }
                    Err(TryRecvError::Disconnected) => {
                        guard.rx_checked_out = false;
                        guard.closed = true;
                        drop(guard);
                        self.shared.not_empty.notify_all();
                        self.shared.not_full.notify_all();
                        return None;
                    }
                    Err(TryRecvError::Empty) => {
                        if guard.closed {
                            guard.rx = Some(rx);
                            guard.rx_checked_out = false;
                            drop(guard);
                            self.shared.not_empty.notify_one();
                            return None;
                        }
                        // Release the mutex BEFORE blocking in `rx.recv()`:
                        // 0 Hz idle wakeups, zero detached relay threads, and
                        // `abandoned_residue()` sees `rx_checked_out == true`
                        // and returns honest `None` (`-1, -1, -1`).
                        drop(guard);
                        let received = rx.recv();
                        guard = self.shared.lock_inner();
                        match received {
                            Ok(batch) => {
                                guard.rx = Some(rx);
                                guard.rx_checked_out = false;
                                self.record_in_flight(&batch);
                                drop(guard);
                                self.shared.not_empty.notify_one();
                                return Some(batch);
                            }
                            Err(_) => {
                                guard.rx_checked_out = false;
                                guard.closed = true;
                                drop(guard);
                                self.shared.not_empty.notify_all();
                                self.shared.not_full.notify_all();
                                return None;
                            }
                        }
                    }
                }
            }
            if guard.closed {
                return None;
            }
            guard = self
                .shared
                .not_empty
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// The batch from the last [`Self::next`] is done (landed or rescued).
    pub fn finished(&self) {
        self.in_flight.clear();
    }

    /// What the thread still holds: the batch in flight plus every batch
    /// still queued, which this call takes (and drops: the process is
    /// exiting, and a dropped rescue batch keeps its watermark floor, so its
    /// backed rows stay replayable). `None` when the lock stays contended for
    /// the entire bounded spin window or an upstream `mpsc::Receiver` is
    /// currently checked out, so the queue cannot be read.
    ///
    /// For direct bounded queues ([`Self::bounded`]), every queued batch sits
    /// in the same mutex-guarded ring as `in_flight` updates, so this call
    /// drains `in_flight` + every queued batch atomically in one lock with
    /// ZERO blind window.
    pub fn abandoned_residue(&self) -> Option<BatchResidue> {
        self.shared.abandoned_residue(&self.in_flight, self.measure)
    }
}

/// Concise aliases for `dhan_feed_stack.rs` shutdown residue fields.
pub(super) type TickFlushResidue =
    OffloadResidueHandle<tickvault_storage::tick_persistence::FlushBatch>;
pub(super) type TickRescueResidue =
    OffloadResidueHandle<tickvault_storage::tick_persistence::RescueBatch>;
pub(super) type DepthFlushResidue =
    OffloadResidueHandle<tickvault_storage::depth_persistence::DepthFlushBatch>;
pub(super) type DepthRescueResidue =
    OffloadResidueHandle<tickvault_storage::depth_persistence::DepthRescueBatch>;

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
        let held = queue.shared.queue.lock().unwrap();
        assert!(queue.abandoned_residue().is_none());
        drop(held);
        assert!(queue.abandoned_residue().is_some());
    }

    #[test]
    fn offload_queue_survives_a_poisoned_lock() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(2);
        let queue = OffloadQueue::new(rx, measure_pair);
        let poisoner = queue.residue_handle();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.shared.queue.lock().unwrap();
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
        // Direct bounded queue: an idle worker parked in `not_empty.wait()`
        // releases the mutex with `rx_checked_out == false`, so
        // `abandoned_residue()` never starves and returns exact `(0, 0, 0)`.
        let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(4, measure_pair);
        let handle = queue.residue_handle();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let seen = Arc::new(Mutex::new(Vec::<(u64, bool)>::new()));
        let seen_w = Arc::clone(&seen);

        let worker = std::thread::spawn(move || {
            entered_w.store(true, Ordering::Release);
            while let Some(batch) = queue.next() {
                seen_w.lock().expect("seen").push(batch);
                queue.finished();
            }
        });

        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(15));
        for _ in 0..10 {
            let residue = handle
                .abandoned_residue()
                .expect("idle bounded worker in next() must never starve abandoned_residue()");
            assert_eq!(residue, BatchResidue::default());
            assert_eq!(residue_fields(Some(residue)), (0, 0, 0));
        }

        // Worker wakes immediately on new batches, finishes them, and exits
        // cleanly on channel close.
        let wake_start = std::time::Instant::now();
        tx.send((12, true)).expect("send 1");
        tx.send((8, false)).expect("send 2");
        drop(tx);
        worker.join().expect("worker exits on channel close");
        assert!(
            wake_start.elapsed() < Duration::from_secs(1),
            "wake + exit should complete promptly"
        );
        assert_eq!(*seen.lock().expect("seen"), vec![(12, true), (8, false)]);
        assert_eq!(
            handle.abandoned_residue().expect("drained"),
            BatchResidue::default()
        );
    }

    #[test]
    fn test_wave43_offload_queue_condvar_stalled_worker_sweeps_full_channel_residue() {
        let (tx, queue_rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
        let queue = OffloadQueue::new(queue_rx, measure_pair);
        let handle = queue.residue_handle();
        let (got_first_tx, got_first_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);

        // Worker parks idle first, takes batch 1, then stalls as if wedged on QuestDB.
        let worker = std::thread::spawn(move || {
            let first = queue.next().expect("batch 1");
            assert_eq!(first, (10, true));
            let _ = got_first_tx.send(());
            let _ = release_rx.recv();
            queue.finished();
        });

        std::thread::sleep(Duration::from_millis(15));
        // While the worker is parked inside `rx.recv()`, `rx` is checked out:
        // `abandoned_residue()` must return `None` (`-1, -1, -1`), never a
        // false `(0, 0, 0)` all-clear.
        assert_eq!(handle.abandoned_residue(), None);
        assert_eq!(residue_fields(handle.abandoned_residue()), (-1, -1, -1));

        tx.send((10, true)).expect("send 1");
        got_first_rx
            .recv()
            .expect("worker holding batch 1 in flight");

        // Queue 3 more batches behind the stalled worker and close the producer.
        tx.send((20, false)).expect("send 2");
        tx.send((5, true)).expect("send 3");
        tx.send((7, true)).expect("send 4");
        drop(tx);

        // Shutdown abandonment counts batch 1 (in flight) + batches 2, 3, 4
        // atomically without any relay thread.
        let residue = handle
            .abandoned_residue()
            .expect("abandoned_residue must succeed uncontended once rx is restored");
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

    #[test]
    fn test_offload_queue_residue_handle_drop_wakes_producer_and_mpsc_close_before_next() {
        // Holding cloned residue handles does NOT prevent worker drop from
        // closing the queue and waking blocked producers.
        let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(1, measure_pair);
        let handle = queue.residue_handle();
        let handle_clone = handle.clone();
        tx.send((11, true)).expect("fill cap=1");
        let blocked = std::thread::spawn(move || tx.send((22, true)));
        std::thread::sleep(Duration::from_millis(10));
        drop(queue);
        assert_eq!(blocked.join().expect("join"), Err(SendError((22, true))));
        assert_eq!(
            handle_clone
                .abandoned_residue()
                .expect("residue after drop"),
            BatchResidue {
                batches: 1,
                rows: 11,
                unbacked_rows: 11,
            }
        );

        // Explicit `close()` on an `mpsc`-backed queue before `next()` drains
        // queued items and returns `None` without blocking in `rx.recv()`.
        let (mpsc_tx, mpsc_rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
        let mpsc_queue = OffloadQueue::new(mpsc_rx, measure_pair);
        let mpsc_handle = mpsc_queue.residue_handle();
        mpsc_tx.send((5, true)).expect("queued before close");
        mpsc_handle.close();
        assert_eq!(mpsc_queue.next(), Some((5, true)));
        mpsc_queue.finished();
        assert_eq!(mpsc_queue.next(), None);
        assert_eq!(
            mpsc_handle.abandoned_residue().expect("rx restored"),
            BatchResidue::default()
        );
        drop(mpsc_tx);
    }

    #[test]
    fn test_offload_queue_bounded_try_send_send_next_finished_and_close() {
        let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(2, measure_pair);
        tx.try_send((10, true)).expect("slot 1");
        queue.try_send((20, false)).expect("slot 2");
        assert_eq!(tx.try_send((30, true)), Err(TrySendError::Full((30, true))));

        // Blocking `send` wakes when a consumer takes a slot via `next()`.
        let tx_bg = tx.clone();
        let producer = std::thread::spawn(move || tx_bg.send((30, true)));
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(queue.next(), Some((10, true)));
        producer.join().expect("producer").expect("send 3");
        queue.finished();

        // Explicit `close()` rejects new pushes while preserving already-queued items.
        queue.close();
        assert_eq!(
            tx.try_send((99, false)),
            Err(TrySendError::Disconnected((99, false)))
        );
        assert_eq!(queue.send((99, false)), Err(SendError((99, false))));
        assert_eq!(queue.next(), Some((20, false)));
        queue.finished();
        assert_eq!(queue.next(), Some((30, true)));
        queue.finished();
        assert_eq!(queue.next(), None);

        // Dropping the last receiver wakes a producer blocked in `send()`.
        let (tx2, queue2) = OffloadQueue::<(u64, bool)>::bounded(1, measure_pair);
        tx2.send((1, false)).expect("fill cap=1");
        let blocked = std::thread::spawn(move || tx2.send((2, true)));
        std::thread::sleep(Duration::from_millis(10));
        drop(queue2);
        assert_eq!(blocked.join().expect("join"), Err(SendError((2, true))));

        // Sender `close()` wakes a worker parked in `next()`.
        let (tx3, queue3) = OffloadQueue::<(u64, bool)>::bounded(1, measure_pair);
        let parked = std::thread::spawn(move || queue3.next());
        std::thread::sleep(Duration::from_millis(10));
        tx3.close();
        assert_eq!(parked.join().expect("join"), None);
    }
}
