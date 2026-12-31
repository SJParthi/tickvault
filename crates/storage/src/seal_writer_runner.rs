//! Wave 6 Sub-PR #1 item 1.2f.4 — sealed-candle writer-runner orchestrator.
//!
//! Bundles the three pieces shipped by items 1.2a–1.2f.3 into one
//! struct with a single sync `run_one_cycle` entry point that the
//! eventual tokio loop (item 1.2f.5) will call on a timer:
//!
//! - **Producer side**: [`SealSender`] (a bounded `crossbeam_channel`) —
//!   the future aggregator hot path uses this to enqueue seals via
//!   `try_send` (non-blocking on overflow).
//! - **Consumer side** (this struct):
//!   - the matching `crossbeam_channel::Receiver<BufferedSeal>` — drained
//!     non-blockingly via `try_recv`.
//!   - [`SealAbsorptionPipeline`] — owned, single-threaded, holds the
//!     local ring + spill + DLQ.
//!   - [`ShadowCandleWriter`] — owned, single-threaded, holds the
//!     ILP `Sender` + buffer.
//!
//! ## Why an mpsc + a separate ring (two queues)?
//!
//! Mirrors `tick_persistence::TickPersistenceWriter`:
//! - The `mpsc` is the **thread-safe wire** between the aggregator
//!   hot path (zero-alloc, `&AtomicCell`) and the writer task (cold
//!   path, allowed to allocate). `try_send` is non-blocking and NEVER
//!   waits on I/O.
//!
//!   **Corrected 2026-08-19:** this line read "if the channel is full,
//!   the producer drops and increments a Prom counter". That was an
//!   accurate description of a policy the operator has overruled —
//!   *"never ever drop any ticks irrespective of any worst case"*. A
//!   refused seal now goes through [`SealOverflow`] to the SAME spill →
//!   DLQ tiers the ring uses, so the only remaining loss requires the
//!   data volume to be unwritable.
//! - The `SealRing` (inside the pipeline) is a **local single-threaded
//!   buffer** owned by the writer task. It absorbs bursts when the
//!   ILP send is briefly slow, and on overflow cascades to disk
//!   spill → NDJSON DLQ (the locked L-C1 cascade).
//!
//! The two-tier setup means the aggregator's hot path is never
//! coupled to ILP latency, and the writer task never blocks the
//! producer.
//!
//! ## What this slice ships
//!
//! - [`SealWriterRunner`] struct.
//! - [`SealWriterRunner::new`] / [`SealWriterRunner::for_test`].
//! - [`SealWriterRunner::sender`] — clone-able producer-side handle
//!   for the future aggregator wiring.
//! - [`SealWriterRunner::run_one_cycle`] — drain mpsc into pipeline,
//!   then drain pipeline via `drain_once`, return aggregated
//!   [`CycleOutcome`].
//! - [`CycleOutcome`] — wraps `submitted_from_mpsc` + a [`DrainOutcome`].
//! - 11 unit tests covering every happy + degraded path.
//!
//! ## What this slice does NOT ship
//!
//! - `tokio::spawn` long-running task with interval timer +
//!   cancellation token (item 1.2f.5).
//! - Reconnect throttle for `ShadowCandleWriter` (item 1.2f.5).
//! - Boot wiring + Prom counter increments (item 1.4).

use tickvault_trading::candles::BufferedSeal;

/// The producer side of the sealed-candle hand-off queue (audit N2,
/// 2026-10-04).
///
/// A bounded `crossbeam_channel` (array flavour), not a tokio `mpsc`: the
/// tokio channel grows its buffer in 32-slot blocks as items queue, so under
/// a backlog a `try_send` on the frame drain allocated. The array channel
/// allocates all [`SEAL_MPSC_CAPACITY`] slots once, when the runner is built,
/// and `try_send` never allocates after that. `try_send` and `try_recv` are
/// non-blocking and O(1), as before.
pub type SealSender = crossbeam_channel::Sender<BufferedSeal>;

/// The refusal a full or disconnected [`SealSender`] returns; it carries the
/// seal back (`into_inner`). Re-exported so producers in other crates name
/// the queue's own type rather than depending on `crossbeam_channel`.
pub use crossbeam_channel::TrySendError as SealTrySendError;

use crate::seal_absorption::{SealAbsorptionPipeline, SubmitOutcome};
use crate::seal_dlq::SealDlqWriter;
use crate::seal_spill::SealSpillWriter;
use crate::seal_writer_task::{
    BootDrainOutcome, DrainOutcome, MidSessionReplay, ReplayOutcome, STAGED_AT_BOOT_LEDGER_MAX,
    drain_once_reusing, drain_recovered_seals_for_replay, note_staged_copies_at_boot,
};
use crate::shadow_candle_writer::ShadowCandleWriter;

/// Production spill directory, derived through the public `SealSpillWriter`
/// API so this module never duplicates the path literal (a drifted copy
/// would silently recover from the wrong directory — i.e. recover nothing).
pub(crate) fn production_spill_dir() -> std::path::PathBuf {
    SealSpillWriter::new()
        .spill_path(0)
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}

/// Production DLQ directory — same derivation as [`production_spill_dir`].
pub(crate) fn production_dlq_dir() -> std::path::PathBuf {
    SealDlqWriter::new()
        .dlq_path(0)
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}

/// Wave 6 Sub-PR #1 item 1.4c — process-global mpsc Sender that any
/// producer (e.g. the future aggregator task that subscribes to the
/// tick broadcast in `crates/app/src/main.rs`) can clone to push
/// `BufferedSeal`s into the writer task without threading a Sender
/// through every layer of the boot sequence.
///
/// Mirrors the `GLOBAL_QUESTDB_CONFIG` pattern shipped earlier in
/// this crate — `OnceLock` is set ONCE at boot (right before the
/// writer task is spawned) and read-only thereafter.
///
/// If the bridge is `None` (i.e. the writer task failed to construct,
/// or boot has not progressed far enough), producers should treat
/// this as "seals discarded" — log a `tv_seal_producer_no_bridge_total`
/// counter increment per call site and continue. The legacy
/// `candles_1s` path is still feeding production trading; only the
/// new shadow-table pipeline goes dark.
static GLOBAL_SEAL_SENDER: std::sync::OnceLock<SealSender> = std::sync::OnceLock::new();

/// Install the global seal Sender. Idempotent — returns `true` on
/// first install; subsequent calls return `false` and do NOT replace
/// the existing sender (matches `set_global_questdb_config`).
///
/// Caller (typically the boot sequence in `main.rs`) MUST call this
/// BEFORE moving the `SealWriterRunner` into its `tokio::spawn` block,
/// because `runner.sender()` becomes inaccessible after the move.
pub fn set_global_seal_sender(sender: SealSender) -> bool {
    GLOBAL_SEAL_SENDER.set(sender).is_ok()
}

/// Installs a queue whose reader throws every sealed candle away, for an
/// offline tool that folds ticks only to rebuild table rows (Quote 68 step 5,
/// `tv-raw-rebuild-check`): with no queue at all a sealed bar would go to the
/// disk spill of whatever folder the tool runs in. Never called by the app.
/// Returns `false` when a queue is already installed or the reader thread
/// could not start; nothing is discarded then.
// TEST-EXEMPT: sets the process-wide queue once; a test doing it would discard every other test's sealed candles.
pub fn install_discarding_seal_sender() -> bool {
    let (tx, rx) = crossbeam_channel::bounded::<BufferedSeal>(SEAL_MPSC_CAPACITY);
    let spawned = std::thread::Builder::new()
        .name("tv-seal-discard".to_owned())
        .spawn(move || while rx.recv().is_ok() {});
    spawned.is_ok() && set_global_seal_sender(tx)
}

/// Read-only accessor for the global seal Sender. Returns `None`
/// until the boot path installs one.
///
/// Producers clone the returned sender (mpsc Senders are cheap to
/// clone) and call `try_send(seal)` on the clone. `try_send` is
/// non-blocking by design.
///
/// **A refused seal must NEVER be discarded.** Operator directive
/// 2026-08-19: *"never ever drop any ticks irrespective of any worst case"*
/// and *"never dropped or dleetd dude just mvoe it to db and s3 right?"*.
/// The doc here used to say the seal "is dropped and the producer increments
/// `tv_seal_producer_mpsc_full_total`" — that was a truthful description of
/// a policy the operator has now overruled. Route the refusal through
/// [`global_seal_overflow`] instead; only a seal that fails BOTH the spill
/// and the DLQ is genuinely lost, and that case fires AGGREGATOR-DROP-01.
#[must_use]
pub fn global_seal_sender() -> Option<&'static SealSender> {
    GLOBAL_SEAL_SENDER.get()
}

/// Where a seal goes when the writer channel will not take it.
///
/// The producer path (`try_send` on the bounded mpsc) can refuse a seal for
/// two reasons — the channel is full because the writer has fallen behind, or
/// no writer was ever installed. Before 2026-08-19 both outcomes incremented a
/// counter and threw the sealed candle away. This type is the durable
/// alternative: the SAME tier-2 → tier-3 cascade the absorption pipeline uses
/// for ring overflow, reachable from the producer side.
///
/// It deliberately holds `Arc`s of the pipeline's OWN writers rather than
/// constructing its own, so a producer-side escalation lands in the same
/// spill file the boot drain reads back. See
/// [`crate::seal_absorption::SealAbsorptionPipeline::spill_handle`].
pub struct SealOverflow {
    spill: std::sync::Arc<crate::seal_spill::SealSpillWriter>,
    dlq: std::sync::Arc<crate::seal_dlq::SealDlqWriter>,
    /// The seal disk floor (audit PR L, L2): checked before the inline
    /// cascade writes, and shared with the escalation thread, which checks
    /// it once per batch. Until 2026-10-26 neither checked it, so below
    /// 4 GiB free the drain's refused seals still went to disk.
    floor: std::sync::Arc<crate::seal_absorption::SealDiskFloor>,
    /// Bounded hand-off to the dedicated escalation thread.
    ///
    /// `None` until [`Self::split_escalation_offload`] runs, and `None` is the
    /// pre-2026-08-28 behaviour: every escalation is a synchronous disk write
    /// on whatever task called it. Once installed, an escalation costs a
    /// channel `try_send` and the disk work happens on `tv-seal-escalate`.
    offload: Option<std::sync::mpsc::SyncSender<SealEscalationItem>>,
    /// Seals handed to the escalation thread and not yet written (audit
    /// PR15). One relaxed add per queued seal, one subtract per written run.
    /// Read at shutdown so an abandoned queue reports how many seals it held,
    /// not merely that it held some.
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Pre-resolved counter handles for the two per-tick outcomes.
    ///
    /// [`Self::escalate`] is reached from the per-tick fold closure on the
    /// frame-drain task, and this repository bans the bare `metrics::counter!`
    /// macro there: `multi_tf_aggregator` calls the fold "the one place a bare
    /// `counter!` macro must never appear", and `DrainCounters` documents why
    /// — the macro builds a `Key` and takes a sharded-registry lock on every
    /// call, where a resolved handle is a plain atomic add. Both names are
    /// compile-time `&'static str` and neither carries a label, so the handle
    /// set is enumerable up front with no cardinality hiding in it.
    ///
    /// Honest magnitude: the macro's arm here is the NON-allocating one, so
    /// this is not the `record_ws_lag` defect class. What is removed is a hash
    /// plus a registry lock per refused seal — and a refusal burst is exactly
    /// when the drain can least afford them (measured 2026-08-20:
    /// `spilled: 541,519` in one session).
    queued: metrics::Counter,
    inline_fallback: metrics::Counter,
    /// Milliseconds the caller spent inside the inline fallback (audit
    /// PR40d). Timed on the REFUSED arm only; the queued arm reads no clock.
    inline_wait_ms: metrics::Counter,
    /// Inline waits of at least [`SEAL_INLINE_WAIT_PAGE_MS`].
    inline_stall: metrics::Counter,
    /// Throttle and window state for the `AGGREGATOR-STALL-01` line.
    stall_report: InlineStallReport,
}

/// Bounded depth of the escalation hand-off queue.
///
/// **DERIVED from `SEAL_BUFFER_CAPACITY` since 2026-09-27 (audit PR15).** It
/// was 4,096. A refused seal reaches this queue only when the 250,000-deep
/// seal channel in front of the writer is itself full, and the one burst
/// that fills that channel is the close force-seal: `AGGREGATOR_MAX_SLOTS ×
/// TF_COUNT` seals at once. At 4,096 the queue held under 2% of such a
/// burst, so a burst that met a slow disk ran the rest of its refusals
/// through the inline cascade — a file write on the frame-drain task, the
/// defect this queue exists to prevent. Sized to one whole burst, the queue
/// can take every refusal of that burst while the disk does nothing at all.
///
/// **Cost, stated plainly:** `std::sync::mpsc::sync_channel` allocates its
/// slots up front, so this is committed memory, not lazy: 250,000 slots of
/// one [`SealEscalationItem`] plus a stamp each, ~36 MB, the same order as
/// the seal ring and the channel in front of it (0.1% of the 32 GiB host).
///
/// **Shutdown:** the thread writes up to [`SEAL_ESCALATION_BATCH`] records
/// per `write(2)`, so a full queue drains in ~245 writes, ~32 MB. That fits
/// the 5 s `SEAL_ESCALATION_SHUTDOWN_BUDGET_SECS` at 10 ms per write or at a
/// degraded 20 MB/s, pinned by
/// `the_queue_depth_is_drainable_inside_the_shutdown_budget`. It does NOT fit
/// when the disk refuses the batch: the seals then go to the DLQ one record
/// at a time, and whatever is still queued at the deadline is counted as
/// abandoned at shutdown. Since PR17 the thread also syncs the day file:
/// a full queue keeps every batch full, so it syncs at most once a second
/// plus once at exit, about 6 extra `sync_data` calls inside the budget.
///
/// Overflow is still NOT a loss: a full queue falls back to the inline
/// cascade, degraded rather than lossy. Past one full burst of refusals
/// against a stalled disk there are only three choices — block the drain,
/// drop the seal, or grow without bound — and the inline write is the
/// least bad; `tv_seal_escalation_inline_fallback_total` counts it.
pub const SEAL_ESCALATION_QUEUE_DEPTH: usize = tickvault_trading::candles::SEAL_BUFFER_CAPACITY;

/// Most records the escalation thread writes with one `write(2)`.
///
/// 1,024 records × 128 bytes = 128 KiB per write. Batching is what lets one
/// thread keep up with a full burst: one syscall per record was the old
/// cost, and at a degraded disk that alone could not drain a 250,000-deep
/// queue inside the shutdown budget.
pub const SEAL_ESCALATION_BATCH: usize = 1_024;

/// How often the escalation thread wakes to re-check its stop flag while the
/// queue is empty.
const SEAL_ESCALATION_STOP_POLL: std::time::Duration = std::time::Duration::from_millis(100); // APPROVED: this IS the named constant the rule asks for

/// Longest the escalation thread lets written seals sit unsynced while a
/// burst keeps the queue full (PR17). A batch that empties the queue is
/// synced at once.
const SEAL_ESCALATION_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1); // APPROVED: this IS the named constant the rule asks for

/// Seals handed to the escalation thread (the happy path once installed).
pub const SEAL_ESCALATION_QUEUED_COUNTER: &str = "tv_seal_escalation_queued_total";

/// Seals the queue would not take, escalated inline on the caller's task.
/// Non-zero means the escalation thread is behind — the caller paid the disk
/// write itself, which is the pre-offload behaviour, not a loss.
pub const SEAL_ESCALATION_INLINE_FALLBACK_COUNTER: &str =
    "tv_seal_escalation_inline_fallback_total";

/// Seals BOTH disk tiers refused, on the escalation thread. Every one of
/// these also fires `AGGREGATOR-DROP-01` through the caller-supplied
/// `on_lost` hook — this counter exists so the deferred loss is countable
/// separately from the inline one, since the caller was told `Queued`.
pub const SEAL_ESCALATION_LOST_COUNTER: &str = "tv_seal_escalation_lost_total";

/// The same count as [`SEAL_ESCALATION_LOST_COUNTER`], readable by the
/// process: a metrics counter cannot be read back.
static ESCALATION_SEALS_LOST: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Seals the escalation thread has lost in this process. The shutdown reads
/// it before and after that thread's last drain, so its summary and the crash
/// marker name them. O(1).
#[must_use]
pub fn escalation_seals_lost() -> usize {
    ESCALATION_SEALS_LOST.load(std::sync::atomic::Ordering::Acquire)
}

/// Counts one seal the escalation thread lost. Off the frame drain.
fn note_escalation_seal_lost() {
    ESCALATION_SEALS_LOST.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    metrics::counter!(SEAL_ESCALATION_LOST_COUNTER).increment(1);
}

/// Seals still queued when the shutdown budget expired. The thread was
/// abandoned and those seals died with the process.
pub const SEAL_ESCALATION_ABANDONED_COUNTER: &str = "tv_seal_escalation_abandoned_total";

/// Milliseconds callers spent writing a refused seal themselves (audit PR40d).
///
/// Only the inline fallback adds to it, so a zero means the drain never paid
/// for a disk write; a rising value is the wait the operator chose to accept
/// (noise-lock §2.7) instead of dropping the seal or growing memory.
pub const SEAL_ESCALATION_INLINE_WAIT_MS_COUNTER: &str = "tv_seal_escalation_inline_wait_ms_total";

/// Inline waits of at least [`SEAL_INLINE_WAIT_PAGE_MS`] (audit PR40d).
pub const SEAL_ESCALATION_INLINE_STALL_COUNTER: &str = "tv_seal_escalation_inline_stall_total";

/// An inline wait this long pages as `AGGREGATOR-STALL-01`.
///
/// One second of a paused socket read is ~5,000 packets at the measured
/// envelope. NOT measured-optimal: no session has reached the inline arm since
/// the queue was sized to a full close burst, so the value sits where a pause is
/// unambiguously bad (noise-lock §2.7, "NOT claimed").
pub const SEAL_INLINE_WAIT_PAGE_MS: u64 = 1_000;

/// At most one `AGGREGATOR-STALL-01` line per this many seconds. A disk that
/// stays slow would otherwise log once per refused seal — up to a whole close
/// burst of lines, each written to the same struggling disk.
pub const SEAL_INLINE_STALL_LOG_EVERY_SECS: i64 = 60;

/// Window state for the throttled `AGGREGATOR-STALL-01` line (audit PR40d).
///
/// Every field is an atomic so the report stays `&self`: the overflow lives in
/// a process-wide `OnceLock`. Waits inside one window are folded into the next
/// line as a count and a maximum, so throttling hides no stall.
struct InlineStallReport {
    /// Monotonic second of the last emitted line; `i64::MIN` before the first.
    last_logged_secs: std::sync::atomic::AtomicI64,
    /// Stalls since the last emitted line, this one included.
    stalls: std::sync::atomic::AtomicU64,
    /// Longest stall since the last emitted line.
    max_waited_ms: std::sync::atomic::AtomicU64,
}

impl InlineStallReport {
    fn new() -> Self {
        Self {
            last_logged_secs: std::sync::atomic::AtomicI64::new(i64::MIN),
            stalls: std::sync::atomic::AtomicU64::new(0),
            max_waited_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Record one stall. Returns `Some((stalls, max_waited_ms))` when this
    /// call owns the next line, with the window's totals taken and reset.
    ///
    /// O(1): three atomic operations and at most one compare-exchange. The
    /// compare-exchange makes the line single-owner if two callers stall at
    /// once; the loser's stall stays counted for the next line.
    fn record(&self, waited_ms: u64, now_secs: i64) -> Option<(u64, u64)> {
        use std::sync::atomic::Ordering::Relaxed;
        self.stalls.fetch_add(1, Relaxed);
        self.max_waited_ms.fetch_max(waited_ms, Relaxed);
        let last = self.last_logged_secs.load(Relaxed);
        let due =
            last == i64::MIN || now_secs.saturating_sub(last) >= SEAL_INLINE_STALL_LOG_EVERY_SECS;
        if !due
            || self
                .last_logged_secs
                .compare_exchange(last, now_secs, Relaxed, Relaxed)
                .is_err()
        {
            return None;
        }
        Some((
            self.stalls.swap(0, Relaxed),
            self.max_waited_ms.swap(0, Relaxed),
        ))
    }
}

/// Put all six escalation series on the wire at zero when the escalation
/// subsystem is installed.
///
/// # Why a built handle is not enough — measured, not assumed
///
/// A `cloudwatch list-metrics` sweep on 2026-08-29 compared the EMF selector
/// against the live account: the selector names 104 metrics, the account held
/// 86, and the original four of these were among the names that had **never published a
/// single datapoint**. The CloudWatch agent computes a counter as the delta
/// between consecutive samples and drops the first sample of a series it has
/// never seen, so a counter that is never incremented is never published.
///
/// The consequence is not a missing chart. **An absent series is
/// indistinguishable from a healthy zero one**, so "no seals were ever lost"
/// and "the escalation path was never installed" looked identical, and an
/// alarm placed over one of these would sit in `OK` forever and could never
/// fire. Seeding separates those two answers permanently.
///
/// # Why here, and not at boot for everything at once
///
/// Called from [`SealWriterRunner::split_escalation_offload`], which is the
/// one place the escalation subsystem is installed. A central boot-time
/// seeder would publish a confident zero for a subsystem that is not running
/// — positive evidence of health for work nothing is doing, which is a worse
/// false-OK than the silence it replaces.
fn register_escalation_baseline() {
    // Deferred loss: BOTH disk tiers refused on the escalation thread. The
    // caller was already told `Queued`, so this is the only place that loss
    // is countable.
    metrics::counter!(SEAL_ESCALATION_LOST_COUNTER).increment(0);
    // Seals still queued when the shutdown budget expired — they died with
    // the process. Emitted from the app's shutdown path, but it belongs to
    // this subsystem, so it is seeded with it.
    metrics::counter!(SEAL_ESCALATION_ABANDONED_COUNTER).increment(0);
    // The two healthy outcomes. Seeded alongside the loss pair on purpose:
    // `lost` alone cannot be read without knowing whether anything was ever
    // queued, and an absent denominator makes a zero numerator meaningless.
    metrics::counter!(SEAL_ESCALATION_QUEUED_COUNTER).increment(0);
    metrics::counter!(SEAL_ESCALATION_INLINE_FALLBACK_COUNTER).increment(0);
    // How long the fallback made the caller wait, and how often that wait
    // crossed the page threshold (audit PR40d).
    metrics::counter!(SEAL_ESCALATION_INLINE_WAIT_MS_COUNTER).increment(0);
    metrics::counter!(SEAL_ESCALATION_INLINE_STALL_COUNTER).increment(0);
}

/// One refused seal on its way to the durable tier.
///
/// `SerializedSeal` is `Copy` and fixed-size, so moving it into the channel
/// allocates nothing — the point of serialising on the caller's side rather
/// than sending the `BufferedSeal` is that the expensive part (the disk
/// write) is what moves, not the cheap part.
#[derive(Clone, Copy, Debug)]
pub struct SealEscalationItem {
    seal: crate::seal_spill::SerializedSeal,
    now_unix_secs: i64,
}

/// Receiving half of the escalation hand-off — owned by the dedicated
/// `tv-seal-escalate` OS thread.
pub struct SealEscalationSink {
    rx: std::sync::mpsc::Receiver<SealEscalationItem>,
    /// The escalator's seal disk floor, checked once per IST-day run (audit
    /// PR L, L2).
    floor: std::sync::Arc<crate::seal_absorption::SealDiskFloor>,
    spill: std::sync::Arc<crate::seal_spill::SealSpillWriter>,
    dlq: std::sync::Arc<crate::seal_dlq::SealDlqWriter>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl SealEscalationSink {
    /// The flag that asks the thread to drain and exit. Take a clone BEFORE
    /// moving the sink into the thread — afterwards it is unreachable, which
    /// is precisely the defect the WAL spill writer carried until 2026-08-28.
    #[must_use]
    pub fn stop_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.stop)
    }

    /// How many handed-over seals the thread has not yet written (audit PR15).
    /// Take a clone before moving the sink into its thread, like
    /// [`Self::stop_flag`]; shutdown reads it to count an abandoned queue.
    #[must_use]
    pub fn pending_count(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        std::sync::Arc::clone(&self.pending)
    }

    /// Write one batch: one `write(2)` per run of records that share an IST
    /// day (a batch straddles midnight at most once), and on a failed write
    /// every record of that run the spill did NOT keep goes to the DLQ, one
    /// line each (deep audit DA-14: the whole records that landed before the
    /// failure stay in the spill and are not written again).
    ///
    /// A seal the DLQ also refuses reaches `on_lost`, which is the page. The
    /// failed batch write cut its torn tail back to the last whole record, or
    /// set the file aside when it could not (see
    /// [`crate::seal_spill::SealSpillWriter::append_seals`]), so no record of
    /// the run is left half-written in the spill.
    ///
    /// Returns how many spill writes it made: one per IST-day run, so 1 for
    /// almost every batch and 2 for one that straddles midnight (audit PR40c).
    fn write_batch<F>(
        &self,
        batch: &[SealEscalationItem],
        scratch: &mut Vec<u8>,
        on_lost: &F,
    ) -> usize
    where
        F: Fn(&crate::seal_spill::SerializedSeal),
    {
        let mut spill_writes = 0usize;
        let mut start = 0;
        while start < batch.len() {
            let day = crate::seal_spill::ist_day_number(batch[start].now_unix_secs);
            let mut end = start + 1;
            while end < batch.len()
                && crate::seal_spill::ist_day_number(batch[end].now_unix_secs) == day
            {
                end += 1;
            }
            let run = &batch[start..end];
            // Audit PR L, L2 (2026-10-26): the seal disk floor, once per run, as
            // the writer pipeline checks it per seal. Below it nothing in the
            // run is written: each seal is counted on the floor counter and
            // reported lost through `on_lost`, the AGGREGATOR-DROP-01 page.
            let run_bytes = (run.len() * crate::seal_spill::SEAL_SPILL_RECORD_SIZE) as u64;
            if !self.floor.has_room_for_seals(
                run_bytes,
                run.len() as u64,
                crate::seal_absorption::mono_secs(),
            ) {
                for item in run {
                    self.floor
                        .note_refusal(item.seal.security_id, item.seal.exchange_segment_code);
                    note_escalation_seal_lost();
                    on_lost(&item.seal);
                }
                self.spill.note_escalation_finished(run.len());
                start = end;
                continue;
            }
            self.floor.note_cleared();
            spill_writes += 1;
            let written = self.spill.append_seals(
                run.iter().map(|item| &item.seal),
                scratch,
                run[0].now_unix_secs,
            );
            let run_written = run.len();
            if let Err(failure) = written {
                // Straight to the DLQ: the spill just refused the batch, and
                // retrying it per record would pay a reopen per seal on a
                // failing disk — the case most likely to hold a full queue at
                // shutdown, where every syscall counts against the budget.
                //
                // Deep audit DA-14: only the seals AFTER the ones the spill
                // kept. A full disk takes what fits; those records stay in
                // the spill, and sending them to the DLQ as well (on the same
                // full volume, as larger records) only turned seals that were
                // safe into reported losses.
                let kept = failure.kept.min(run.len());
                for item in &run[kept..] {
                    if self.spill.holds_a_fuller_copy(&item.seal) {
                        continue;
                    }
                    let record = crate::seal_dlq::SealDlqRecord::from(&item.seal);
                    if self.dlq.append_record(&record, item.now_unix_secs).is_ok() {
                        // Z6: a fuller copy committed later must be mirrored
                        // to the spill, so the boot drain ends on it.
                        self.spill.note_dead_lettered(&item.seal);
                    } else {
                        note_escalation_seal_lost();
                        on_lost(&item.seal);
                    }
                }
            }
            // Written, sent to the DLQ or reported lost: either way no longer
            // waiting in the queue. Through the spill (Z6), which raises its
            // finished count before lowering the pending one, so its ledger
            // never forgets a bar an older queued copy could still reach.
            self.spill.note_escalation_finished(run_written);
            start = end;
        }
        spill_writes
    }

    /// Syncs the spill day file and every DLQ day file this thread (or the
    /// drain's inline fallback) wrote since the last sync (PR17; the DLQ
    /// since 2026-10-04). Off the drain, off both append locks.
    fn sync_written(&self) {
        self.spill.sync_open_file();
        self.dlq.sync_written();
    }

    /// Syncs the day file once more before the thread exits, when the last
    /// batch was full and so was not synced on its own (PR17).
    fn final_sync(&self, unsynced: bool, summary: &mut SealEscalationRunSummary) {
        if unsynced {
            self.sync_written();
            summary.syncs += 1;
        }
    }

    /// Drain the queue until the sender is gone, or until the stop flag is set
    /// AND the queue is empty.
    ///
    /// `on_lost` is called for a seal both disk tiers refused. It exists as a
    /// callback rather than a direct call because the paging path
    /// (`AGGREGATOR-DROP-01`) lives in the app crate, above this one.
    ///
    /// Returns what the thread did (audit PR40c), so a test can prove the
    /// batching by counting writes rather than only checking where the
    /// records landed. The production thread discards it.
    pub fn run<F>(self, on_lost: F) -> SealEscalationRunSummary
    where
        F: Fn(&crate::seal_spill::SerializedSeal),
    {
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::RecvTimeoutError;
        let mut summary = SealEscalationRunSummary::default();
        // Reused across batches: after the first full batch neither grows.
        let mut batch: Vec<SealEscalationItem> = Vec::with_capacity(SEAL_ESCALATION_BATCH);
        let mut scratch: Vec<u8> =
            Vec::with_capacity(SEAL_ESCALATION_BATCH * crate::seal_spill::SEAL_SPILL_RECORD_SIZE);
        // PR17: the day file is synced after a batch that empties the queue,
        // and at least once a second under a sustained burst, so a seal the
        // spill holds reaches the device within about a second. The drain
        // never syncs: only this thread does.
        let mut unsynced = false;
        let mut last_sync = std::time::Instant::now();
        loop {
            match self.rx.recv_timeout(SEAL_ESCALATION_STOP_POLL) {
                Ok(first) => {
                    // Take whatever else is already queued, up to one batch.
                    // `try_recv` never waits, so a lone refusal is written at
                    // once rather than held back for company.
                    batch.clear();
                    batch.push(first);
                    while batch.len() < SEAL_ESCALATION_BATCH {
                        match self.rx.try_recv() {
                            Ok(item) => batch.push(item),
                            Err(_) => break,
                        }
                    }
                    summary.batches += 1;
                    summary.records += batch.len();
                    summary.spill_writes += self.write_batch(&batch, &mut scratch, &on_lost);
                    unsynced = true;
                    if batch.len() < SEAL_ESCALATION_BATCH
                        || last_sync.elapsed() >= SEAL_ESCALATION_SYNC_INTERVAL
                    {
                        self.sync_written();
                        summary.syncs += 1;
                        unsynced = false;
                        last_sync = std::time::Instant::now();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Only exit on an EMPTY queue: a pending item always
                    // returns `Ok` above, so a stop request can never cut the
                    // drain short.
                    if self.stop.load(Ordering::Acquire) {
                        self.final_sync(unsynced, &mut summary);
                        return summary;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.final_sync(unsynced, &mut summary);
                    return summary;
                }
            }
        }
    }
}

/// What one run of the escalation thread did (audit PR40c).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SealEscalationRunSummary {
    /// Batches taken off the queue, each at most [`SEAL_ESCALATION_BATCH`].
    pub batches: usize,
    /// Seals in those batches.
    pub records: usize,
    /// Spill writes made: one per batch, plus one for a batch that straddles
    /// IST midnight. Each is one `append_seals` call, i.e. one `write(2)`.
    pub spill_writes: usize,
    /// `sync_data` calls on the spill day file (PR17): one after each batch
    /// that empties the queue, at least one a second under a burst, and one
    /// at exit when the last batch was not yet synced.
    pub syncs: usize,
}

/// What happened to a seal the writer channel refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverflowOutcome {
    /// Written to the binary spill file. Recovered by the boot drain.
    Spilled,
    /// Spill failed; written to the NDJSON DLQ as recoverable text.
    DlqWritten,
    /// Handed to the escalation thread, which owns the disk write from here.
    ///
    /// **Honest boundary:** this says the seal reached a bounded, in-memory
    /// queue drained by a thread whose only job is to write it — NOT that it
    /// is on disk yet. A seal that both disk tiers later refuse still fires
    /// `AGGREGATOR-DROP-01` from the thread, so the operator page is not lost;
    /// what the caller cannot know synchronously is which of its own
    /// rescued/lost counters the seal belonged in. That split is deliberately
    /// traded for keeping the disk off the fold path, and
    /// [`SEAL_ESCALATION_LOST_COUNTER`] is where the deferred losses land.
    Queued,
    /// Both disk tiers failed. THE SEAL IS LOST — the caller MUST fire
    /// `AGGREGATOR-DROP-01` (Critical, paged). This is the only remaining
    /// path by which a sealed candle can disappear, and it requires the data
    /// volume to be unwritable.
    Lost,
}

impl SealOverflow {
    /// Build an escalator over an existing pipeline's writers.
    ///
    /// The queued-seal count is the spill writer's own (audit PR40a, Z6), so
    /// [`SealWriterRunner::unwritten_seals`] counts the escalation queue
    /// without a handle to the thread, and the spill ledger can tell whether
    /// an older copy of a bar may still be on its way to the spill. Every
    /// escalator over one spill shares that one count.
    #[must_use]
    pub fn new(
        spill: std::sync::Arc<crate::seal_spill::SealSpillWriter>,
        dlq: std::sync::Arc<crate::seal_dlq::SealDlqWriter>,
    ) -> Self {
        let pending = spill.escalation_pending();
        let floor = std::sync::Arc::new(crate::seal_absorption::SealDiskFloor::new(
            spill.spill_dir().to_path_buf(),
        ));
        Self {
            floor,
            spill,
            dlq,
            offload: None,
            pending,
            queued: metrics::counter!(SEAL_ESCALATION_QUEUED_COUNTER),
            inline_fallback: metrics::counter!(SEAL_ESCALATION_INLINE_FALLBACK_COUNTER),
            inline_wait_ms: metrics::counter!(SEAL_ESCALATION_INLINE_WAIT_MS_COUNTER),
            inline_stall: metrics::counter!(SEAL_ESCALATION_INLINE_STALL_COUNTER),
            stall_report: InlineStallReport::new(),
        }
    }

    /// Move the disk work off the caller's task.
    ///
    /// **The defect this closes (found 2026-08-28).** Every one of the three
    /// `escalate_refused_seal` call sites in `dhan_feed_stack` runs on the
    /// frame-drain task — the per-tick fold, the 5-second catch-up sweep, and
    /// the close force-seal. So a refused seal charged the drain a
    /// `SealSpillWriter` mutex acquisition plus a `write(2)`, and on spill
    /// failure a `create_dir_all`, an `open`, a `serde_json::to_string` HEAP
    /// ALLOCATION and four more syscalls — on the one thread that empties the
    /// socket. Dhan skips a slow consumer forward to "the latest available
    /// state" with no sequence number, so stalling that thread loses ticks
    /// UPSTREAM, invisibly.
    ///
    /// It is not a rare path either. The mutex this took is the same one the
    /// seal writer holds on every ring eviction: measured on the prod box
    /// 2026-08-20, `spilled: 541,519` in a single session with the ring at
    /// 598,976/600,000 — its capacity at the time, 25,000 × TF_COUNT=24; the
    /// 2026-09-19 nine-frame collapse took that derived ceiling to 225,000 and
    /// `M10` becoming a native frame on 2026-09-22 took it to 250,000, so
    /// re-read the constant rather than this dated pair. A producer-side
    /// escalation queues behind all of that.
    ///
    /// Idempotent by construction — a second call replaces the sender, so the
    /// boot path installs exactly one. Returns the receiving half; the caller
    /// spawns the thread.
    pub fn split_escalation_offload(&mut self) -> SealEscalationSink {
        let (tx, rx) = std::sync::mpsc::sync_channel(SEAL_ESCALATION_QUEUE_DEPTH);
        self.offload = Some(tx);
        register_escalation_baseline();
        SealEscalationSink {
            rx,
            floor: std::sync::Arc::clone(&self.floor),
            spill: std::sync::Arc::clone(&self.spill),
            dlq: std::sync::Arc::clone(&self.dlq),
            stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending: std::sync::Arc::clone(&self.pending),
        }
    }

    /// The two-tier cascade itself: spill first (binary, compact, drained on
    /// boot), DLQ second (NDJSON, recoverable as text by a human).
    ///
    /// Shared verbatim by the caller's fallback arm and the escalation thread
    /// so the two can never drift into different durability semantics.
    ///
    /// Audit PR L, L2 (2026-10-26): the seal disk floor first, as the writer
    /// pipeline does. Below it nothing is written and the seal is `Lost`,
    /// counted on `tv_seal_floor_refused_total` with one coded line per
    /// episode, so the caller's AGGREGATOR-DROP-01 page has its reason.
    fn escalate_inline(
        floor: &crate::seal_absorption::SealDiskFloor,
        spill: &crate::seal_spill::SealSpillWriter,
        dlq: &crate::seal_dlq::SealDlqWriter,
        serialised: &crate::seal_spill::SerializedSeal,
        now_unix_secs: i64,
    ) -> OverflowOutcome {
        if !floor.has_room(
            crate::seal_spill::SEAL_SPILL_RECORD_SIZE as u64,
            crate::seal_absorption::mono_secs(),
        ) {
            floor.note_refusal(serialised.security_id, serialised.exchange_segment_code);
            return OverflowOutcome::Lost;
        }
        floor.note_cleared();
        if spill.append_seal(serialised, now_unix_secs).is_ok() {
            return OverflowOutcome::Spilled;
        }
        let record = crate::seal_dlq::SealDlqRecord::from(serialised);
        if dlq.append_record(&record, now_unix_secs).is_ok() {
            // Z6: recorded so a fuller copy committed later is mirrored to
            // the spill. One more spill-lock probe, on a path that has just
            // paid two file writes.
            spill.note_dead_lettered(serialised);
            return OverflowOutcome::DlqWritten;
        }
        OverflowOutcome::Lost
    }

    /// Account for one inline fallback's wait (audit PR40d, noise-lock §2.7).
    ///
    /// Adds the wait to [`SEAL_ESCALATION_INLINE_WAIT_MS_COUNTER`]. A wait of at
    /// least [`SEAL_INLINE_WAIT_PAGE_MS`] also counts as a stall and, at most
    /// once per [`SEAL_INLINE_STALL_LOG_EVERY_SECS`], logs `AGGREGATOR-STALL-01`,
    /// which pages. The line carries the window's stall count and longest wait,
    /// so a throttled stall is folded in, never hidden.
    ///
    /// Reached only from the refused arm, which has already paid a disk write;
    /// the `error!` formatting allocates, and is throttled for that reason.
    fn note_inline_wait(&self, waited: std::time::Duration, outcome: OverflowOutcome) {
        let waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        self.inline_wait_ms.increment(waited_ms);
        if waited_ms < SEAL_INLINE_WAIT_PAGE_MS {
            return;
        }
        self.inline_stall.increment(1);
        // Real elapsed time (2026-12-24), not the bar's own time.
        let now_secs = crate::seal_absorption::mono_secs();
        if let Some((stalls, max_waited_ms)) = self.stall_report.record(waited_ms, now_secs) {
            report_inline_stall(waited_ms, stalls, max_waited_ms, outcome);
        }
    }

    /// Escalate one refused seal to the durable tier. Never blocks on the
    /// network, never awaits, and never panics.
    ///
    /// # What this does to the caller's task — stated exactly (2026-09-01)
    ///
    /// This doc used to end "and — once the offload is installed — never
    /// touches the filesystem on the caller's task". That was FALSE, and
    /// false in the reassuring direction, which is the class this repository
    /// treats as a defect in its own right.
    ///
    /// With the offload installed there are TWO arms, not one:
    ///
    /// * `try_send` **accepted** — the common case. The caller pays a channel
    ///   send and one atomic increment; the disk work happens on
    ///   `tv-seal-escalate`. No filesystem syscall on the caller.
    /// * `try_send` **refused** (`Full`: the escalation thread is behind;
    ///   `Disconnected`: it died) — the caller runs [`Self::escalate_inline`]
    ///   ITSELF. That takes the [`crate::seal_spill::SealSpillWriter`] mutex
    ///   and does a blocking `write(2)`, and if the spill fails it also does
    ///   `create_dir_all`, an `open`, a `serde_json::to_string` HEAP
    ///   ALLOCATION and further syscalls for the DLQ record — all on the
    ///   frame-drain task, the one thread that empties the socket.
    ///
    /// The fallback is DELIBERATE and must not be removed: the seal is still
    /// in hand at that point, so the choice is "as slow as it was before the
    /// offload existed" versus "lost". Degraded beats lossy. What was missing
    /// was not a different policy but an honest statement of the policy, plus
    /// a way to know how often it fires — [`SEAL_ESCALATION_INLINE_FALLBACK_COUNTER`]
    /// is that number, and before it existed the frequency was Unknown.
    ///
    /// Since audit PR15 the queue holds one whole close burst, so the refused
    /// arm needs a full burst of refusals against a disk that has stopped
    /// writing. When it does fire, its inline write also waits for the spill
    /// lock, which the escalation thread holds for one batch write.
    ///
    /// **The bound on that wait is BYTES, not TIME (corrected in audit
    /// PR40c).** The lock is held for one write of at most 128 KiB, but a
    /// write to a disk that has stopped answering does not return, so the
    /// caller's wait lasts as long as the stall does: seconds on a slow
    /// device, unbounded on a hung one. This note used to call the wait
    /// "known, bounded", which was true of its size and false of its length.
    /// No seal is lost while it waits; the cost is the frame drain, which
    /// stops FOLDING for the same time.
    ///
    /// ⚠ CORRECTED 2026-10-13 (deep audit DA-14, tail HOT-2): this said the
    /// drain "stops emptying the socket". It does not: the socket read tasks
    /// are separate and keep reading. Each frame is queued to the frame log
    /// (WAL) at receipt and then put in the frame ring, which holds
    /// `FRAME_RING_CAPACITY` frames and `FRAME_RING_MAX_BYTES` (about 13 s at
    /// the 5,000 frames/s envelope, Assumed from the ring's own doc). Past
    /// that, frames are shed from the ring and kept in the frame log for a
    /// later refold, so their candles arrive late, not never. The limit that
    /// matters is the shared disk: the frame log lives on the same data
    /// volume, so a stall long enough to hold this wait also stalls the frame
    /// log writer, and once its queue is full a frame neither tier takes is
    /// lost (counted and paged as WS-SPILL-02). Not measured: how long a disk
    /// stall the two queues together absorb on the production volume.
    ///
    /// With NO offload installed (pre-2026-08-28 shape, and every unit test
    /// that does not call `split_escalation_offload`) every escalation is the
    /// inline cascade.
    ///
    /// `now_unix_secs` is passed in rather than read from the clock for the
    /// same reason the absorption pipeline takes it (locked decision L-H7):
    /// this runs inside the per-tick fold, and a clock syscall per seal is a
    /// hot-path cost the design does not accept.
    pub fn escalate(&self, seal: &BufferedSeal, now_unix_secs: i64) -> OverflowOutcome {
        let serialised = crate::seal_spill::SerializedSeal::from(seal);
        if let Some(tx) = self.offload.as_ref() {
            let item = SealEscalationItem {
                seal: serialised,
                now_unix_secs,
            };
            // Counted BEFORE the send: the thread may write and subtract the
            // seal before `try_send` even returns, and counting after would
            // let the subtraction run first and wrap the counter.
            self.pending
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match tx.try_send(item) {
                Ok(()) => {
                    self.queued.increment(1);
                    return OverflowOutcome::Queued;
                }
                // Full: the thread is behind. Disconnected: it died. Either
                // way the seal is still in hand, so it takes the inline route
                // rather than being dropped — degraded, never lossy.
                Err(
                    std::sync::mpsc::TrySendError::Full(item)
                    | std::sync::mpsc::TrySendError::Disconnected(item),
                ) => {
                    self.pending
                        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                    self.inline_fallback.increment(1);
                    // Timed here and ONLY here (audit PR40d): this is the arm
                    // that makes the caller wait on the disk. The queued arm
                    // above reads no clock.
                    let started = std::time::Instant::now();
                    // Audit M10: the write blocks, so the tokio worker is
                    // moved aside first, as the tick writer does for its
                    // inline spill. The drain still waits for the write; the
                    // other tasks on its worker do not.
                    let outcome = crate::off_worker::off_worker(|| {
                        Self::escalate_inline(
                            &self.floor,
                            &self.spill,
                            &self.dlq,
                            &item.seal,
                            item.now_unix_secs,
                        )
                    });
                    self.note_inline_wait(started.elapsed(), outcome);
                    return outcome;
                }
            }
        }
        crate::off_worker::off_worker(|| {
            Self::escalate_inline(
                &self.floor,
                &self.spill,
                &self.dlq,
                &serialised,
                now_unix_secs,
            )
        })
    }
}

/// The `AGGREGATOR-STALL-01` line itself, out of line so the refused arm's
/// common case (a short wait) carries none of its formatting code.
#[cold]
#[inline(never)]
fn report_inline_stall(waited_ms: u64, stalls: u64, max_waited_ms: u64, outcome: OverflowOutcome) {
    tracing::error!(
        code = tickvault_common::error_code::ErrorCode::AggregatorStall01InlineWait.code_str(),
        waited_ms,
        stalls,
        max_waited_ms,
        threshold_ms = SEAL_INLINE_WAIT_PAGE_MS,
        outcome = ?outcome,
        "the live feed waited on a stalled disk: the escalation queue was full or its \
         thread had died, so the frame drain wrote a refused candle to disk itself and \
         stopped folding frames until the disk answered. The socket readers kept reading \
         into the frame ring, which sheds to the frame log once full (those candles come \
         later from the refold). No candle was lost unless outcome is Lost (that also \
         fires AGGREGATOR-DROP-01); a frame is lost only if the frame log, on the same \
         disk, also refuses it (WS-SPILL-02). Check df -h /data and the disk's health."
    );
}

static GLOBAL_SEAL_OVERFLOW: std::sync::OnceLock<SealOverflow> = std::sync::OnceLock::new();

/// Install the process-wide overflow escalator. Idempotent, matching
/// [`set_global_seal_sender`] — first call wins, later calls return `false`
/// and change nothing.
///
/// The boot path MUST install this in the same place it installs the sender.
/// A sender without an escalator is the pre-2026-08-19 behaviour: refusals
/// become losses.
pub fn set_global_seal_overflow(overflow: SealOverflow) -> bool {
    GLOBAL_SEAL_OVERFLOW.set(overflow).is_ok()
}

/// Read-only accessor for the overflow escalator. `None` until boot installs
/// one — a producer seeing `None` has no durable tier available and its only
/// honest option is to count the seal as lost and fire AGGREGATOR-DROP-01.
#[must_use]
pub fn global_seal_overflow() -> Option<&'static SealOverflow> {
    GLOBAL_SEAL_OVERFLOW.get()
}

/// Bounded mpsc capacity for the producer→consumer wire.
///
/// DERIVED from [`SEAL_BUFFER_CAPACITY`], not a literal, since
/// 2026-08-12. The previous `200_000` carried the comment "absorbs the
/// IST-midnight burst (~99K seals across 11K instruments × 9 TFs)" —
/// which described a universe that no longer exists and was
/// arithmetically FALSE at the configured ceiling.
///
/// This channel sits IN FRONT OF the ring. `force_seal_all` emits
/// `AGGREGATOR_MAX_SLOTS × TF_COUNT` = 25,000 × 10 = **250,000** seals
/// in one burst, and every one of them must pass through here before it
/// can reach the ring's three absorbing tiers. At 200,000 the channel
/// force-dropped the remainder on `try_send` — counter-only, no log line,
/// no alarm — every midnight, while the ring behind it was correctly sized
/// for the full burst and sat mostly empty. The shortfall was **400,000**
/// when this was written at TF_COUNT=24; at today's TF_COUNT=10 the burst is
/// 250,000, so a literal 200_000 would drop 50,000 today.
/// The number moved; the DEFECT is that a literal cannot follow it, which is
/// why this constant is derived.
///
/// That is the exact drift class `SEAL_BUFFER_CAPACITY` was derived to
/// prevent on 2026-08-10; the ring was fixed and the channel in front of
/// it was missed, so the bound simply moved one hop upstream. Deriving
/// BOTH from the same inputs closes it: change `AGGREGATOR_MAX_SLOTS` or
/// `TF_COUNT` and both follow, and the ratchet below fails the build if
/// they ever diverge again.
///
/// Cost at the derived value: **⚠ CHANGED 2026-10-04 (audit N2)** — the
/// queue is now a pre-sized `crossbeam_channel` array ([`SealSender`]), so
/// every slot is allocated and written once when the runner is built: about
/// 250,000 × (8 + `size_of::<BufferedSeal>()`, at most 176 B, asserted at
/// compile time in `seal_ring.rs`) ≤ **46 MB resident from boot**,
/// where the tokio channel it replaced was ~0 at rest and grew to ~42 MB only
/// during a burst, allocating as it grew (on the frame drain's `try_send`).
/// 0.13% of the r8g.xlarge 32 GiB host (operator Quote 13, 2026-08-08); no
/// AWS cost, the instance is unchanged.
pub const SEAL_MPSC_CAPACITY: usize = tickvault_trading::candles::SEAL_BUFFER_CAPACITY;

/// Outcome of one [`SealWriterRunner::run_one_cycle`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CycleOutcome {
    /// Number of seals drained from the mpsc into the pipeline this
    /// cycle (i.e. submitted via `pipeline.submit`). Counts ALL
    /// outcomes — buffered, spilled, dlq, dropped.
    pub submitted_from_mpsc: usize,
    /// Of the submitted seals, how many landed in the pipeline ring
    /// (happy path).
    pub mpsc_submit_buffered: usize,
    /// Of the submitted seals, how many overflowed the ring and
    /// escalated to spill.
    pub mpsc_submit_spilled: usize,
    /// Of the submitted seals, how many overflowed spill and went
    /// to DLQ.
    pub mpsc_submit_dlq: usize,
    /// Of the submitted seals, how many were truly dropped (all 3
    /// tiers failed). Caller MUST fire `error!(code = AGGREGATOR-DROP-01)`
    /// per the runbook for each.
    pub mpsc_submit_dropped: usize,
    /// Of `mpsc_submit_dropped`, how many were refused at the seal disk
    /// floor rather than lost to two failed writes (deep audit DA-14). A
    /// subset: the dropped total and its page are unchanged.
    pub mpsc_submit_dropped_below_floor: usize,
    /// Drain-side outcome from `drain_once` (ring → ILP buffer →
    /// flush, with rescue cascade on flush failure).
    pub drain: DrainOutcome,
    /// Seals still held in memory when the shutdown drain stopped: the ring
    /// plus the writer channel (audit CONC-2, 2026-10-11). Set only by the
    /// shutdown drain; a normal cycle leaves it 0 and
    /// [`Self::accumulate`] does not touch it. Main counts it as lost when
    /// it marks the crash marker at shutdown.
    pub final_residue: usize,
}

impl CycleOutcome {
    /// `true` if NOTHING happened this cycle (mpsc empty, ring empty).
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.submitted_from_mpsc == 0 && self.drain.is_idle()
    }

    /// Seals lost this cycle: on the way in, or while rescuing a failed
    /// flush. The first group alone left a rescue loss out of the shutdown
    /// summary and its crash marker (audit 2026-12-24).
    #[must_use]
    pub const fn seals_dropped(&self) -> usize {
        self.mpsc_submit_dropped
            .saturating_add(self.drain.rescued_dropped)
    }

    /// Of [`Self::seals_dropped`], how many were refused at the seal disk
    /// floor, with nothing written.
    #[must_use]
    pub const fn seals_dropped_below_floor(&self) -> usize {
        self.mpsc_submit_dropped_below_floor
            .saturating_add(self.drain.rescued_dropped_below_floor)
    }

    /// Folds another cycle's outcome into this one.
    ///
    /// Used by the shutdown drain, which runs cycles until the ring empties
    /// and must return the TOTAL — a caller shown only the last cycle would
    /// see an idle outcome and read a successful multi-cycle drain as nothing
    /// having happened.
    ///
    /// # Complexity
    /// O(1) — six saturating adds plus the drain's own.
    pub const fn accumulate(&mut self, other: &Self) {
        self.submitted_from_mpsc = self
            .submitted_from_mpsc
            .saturating_add(other.submitted_from_mpsc);
        self.mpsc_submit_buffered = self
            .mpsc_submit_buffered
            .saturating_add(other.mpsc_submit_buffered);
        self.mpsc_submit_spilled = self
            .mpsc_submit_spilled
            .saturating_add(other.mpsc_submit_spilled);
        self.mpsc_submit_dlq = self.mpsc_submit_dlq.saturating_add(other.mpsc_submit_dlq);
        self.mpsc_submit_dropped = self
            .mpsc_submit_dropped
            .saturating_add(other.mpsc_submit_dropped);
        self.mpsc_submit_dropped_below_floor = self
            .mpsc_submit_dropped_below_floor
            .saturating_add(other.mpsc_submit_dropped_below_floor);
        self.drain.accumulate(&other.drain);
    }
}

/// Owns the consumer-side machinery: the mpsc receiver, the
/// absorption pipeline, and the ILP writer. The future
/// `tokio::spawn`'d task (item 1.2f.5) takes this by value and calls
/// [`Self::run_one_cycle`] on a timer.
pub struct SealWriterRunner {
    /// Cloneable producer-side handle. The future aggregator wiring
    /// holds clones of this; this struct holds the receiver.
    sender: SealSender,
    /// Consumer-side mpsc receiver. Drained non-blockingly per cycle.
    receiver: crossbeam_channel::Receiver<BufferedSeal>,
    /// Owned absorption pipeline (local ring + spill + DLQ).
    pipeline: SealAbsorptionPipeline,
    /// Owned ILP writer.
    writer: ShadowCandleWriter,
    /// Max seals to drain from ring → ILP per cycle. Bounded so a
    /// catastrophic burst doesn't monopolise the writer task.
    max_drain_per_cycle: usize,
    /// Spill directory this runner's pipeline writes to. Retained so the
    /// boot-time recovery drain reads back from the SAME directory the
    /// rescue path spills into (the pipeline owns its writers privately).
    spill_dir: std::path::PathBuf,
    /// DLQ directory — same reasoning as `spill_dir`.
    dlq_dir: std::path::PathBuf,
    /// The pipeline's own spill writer, shared with the escalation thread.
    /// The mid-session replay stages the live file under its append lock.
    spill: std::sync::Arc<SealSpillWriter>,
    /// Mid-session replay of the spill (audit PR15).
    replay: MidSessionReplay,
    /// Seals queued to the escalation thread and not yet on disk: the spill
    /// writer's own count, which the [`SealOverflow`] that [`Self::overflow`]
    /// builds shares (audit PR40a, Z6).
    escalation_pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The cycle second (`now_unix_secs`) of the live cycle's last flush;
    /// `None` before the first. Paces the live flush ([`seal_flush_due`]).
    last_live_flush: Option<i64>,
    /// The live drain's rescue buffer, kept across cycles so a flush
    /// allocates nothing (see [`drain_once_reusing`]). Holds the capacity of
    /// the largest batch drained, at most `max_drain_per_cycle` seals (it grows
    /// by `reserve_exact`, never by doubling).
    drain_scratch: Vec<BufferedSeal>,
    /// Replay steps skipped by cycles that held live seals in the ring
    /// ([`seal_flush_due`]), at most [`SEAL_REPLAY_MAX_STEPS_PER_CYCLE`] - 1.
    /// Taken by the next cycle that leaves the ring empty.
    replay_steps_owed: usize,
    /// Per-cycle wall-clock budget for owed replay catch-up steps (production
    /// default strictly [`SEAL_REPLAY_CATCH_UP_BUDGET`] = 100 ms; overridable
    /// in unit tests so TSan/ASan/slow-CI runs test the catch-up math
    /// deterministically).
    replay_catch_up_budget: std::time::Duration,
}

/// Most replay steps one writer cycle takes: its own, plus the nine that a
/// second of held cycles (one live flush a second, ten cycles) skipped.
const SEAL_REPLAY_MAX_STEPS_PER_CYCLE: usize = 10;

/// A cycle starts no further owed replay step once its replay has run this
/// long (one writer cycle), so live seals wait at most this plus one step.
const SEAL_REPLAY_CATCH_UP_BUDGET_MS: u64 = 100;
const SEAL_REPLAY_CATCH_UP_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(SEAL_REPLAY_CATCH_UP_BUDGET_MS);

/// Outcome of [`SealWriterRunner::try_run_non_blocking_cycle_with_replay`].
pub(crate) enum FastCycleOutcome {
    /// The entire paced cycle + replay step completed purely in memory with
    /// zero disk I/O, network I/O, or blocking mutex acquisition.
    Done(CycleOutcome, ReplayOutcome),
    /// Blocking work may be required; carries any seals already drained into
    /// the ring before a concurrent burst exceeded the non-blocking bound so
    /// the caller can fold them into the `block_in_place` cycle outcome.
    NeedsBlocking(CycleOutcome),
}

/// Seals waiting in the ring at which the live cycle flushes at once,
/// whatever the time since its last flush. A quarter of
/// `SEAL_MAX_DRAIN_PER_CYCLE` (16,384), so a boundary burst still drains at
/// full speed and the ring (250,000) never backs up behind the hold.
pub const SEAL_FLUSH_MIN_SEALS: usize = 4_096;

/// The live cycle flushes at most once per cycle second (the loop passes the
/// wall clock, so at most once a second, a hold under a second), unless
/// [`SEAL_FLUSH_MIN_SEALS`] are waiting.
///
/// MEASURED 2026-10-21: the cycle flushed every 100 ms whatever it held, so
/// in the ~4 minutes after a 15-minute mark (bars sealing tick by tick, then
/// the catch-up sweep at +240 s) `candles_15m` took up to ~2,400 tiny
/// commits into ONE timestamp group (every row of a boundary shares the
/// bucket-start `ts`). QuestDB fell 1,351 transactions behind on that table
/// at 11:50 IST and the ingest shed turned on. Holding for a second cuts the
/// commit count up to tenfold; a bar reaches QuestDB at most a second later
/// (against a 240 s catch-up margin). Seals wait IN THE RING, so they count
/// as unwritten and keep the whole rescue, spill and DLQ path. Judged on the
/// cycle's own second, so a clock step either way flushes at once.
///
/// Whether the live cycle should flush now. Pure, O(1).
#[must_use]
pub fn seal_flush_due(ring_len: usize, last_flush_secs: Option<i64>, now_unix_secs: i64) -> bool {
    ring_len >= SEAL_FLUSH_MIN_SEALS || last_flush_secs.is_none_or(|last| last != now_unix_secs)
}

impl SealWriterRunner {
    /// Production constructor. Connects the writer to QuestDB ILP
    /// (lazy — see [`ShadowCandleWriter::new`] for disconnect
    /// behaviour) and creates an mpsc with [`SEAL_MPSC_CAPACITY`].
    pub fn new(
        questdb_config: &tickvault_common::config::QuestDbConfig,
        max_drain_per_cycle: usize,
    ) -> anyhow::Result<Self> {
        Self::new_with_encoder(
            questdb_config,
            max_drain_per_cycle,
            crate::tick_ilp::TickIlpEncoder::Library,
        )
    }

    /// [`Self::new`] with the candle writer's ILP encoder chosen by
    /// `[tick_storage] own_ilp_encoder` (default off: the library), the same
    /// switch as the tick writer.
    ///
    /// # Errors
    /// The candle writer could not be built.
    pub fn new_with_encoder(
        questdb_config: &tickvault_common::config::QuestDbConfig,
        max_drain_per_cycle: usize,
        encoder: crate::tick_ilp::TickIlpEncoder,
    ) -> anyhow::Result<Self> {
        let writer = ShadowCandleWriter::new_with_encoder(questdb_config, encoder)?;
        let pipeline = SealAbsorptionPipeline::new();
        let spill = pipeline.spill_handle();
        let (sender, receiver) = crossbeam_channel::bounded(SEAL_MPSC_CAPACITY);
        Ok(Self {
            sender,
            receiver,
            pipeline,
            writer,
            max_drain_per_cycle,
            spill_dir: production_spill_dir(),
            dlq_dir: production_dlq_dir(),
            replay: MidSessionReplay::default(),
            escalation_pending: spill.escalation_pending(),
            last_live_flush: None,
            drain_scratch: Vec::new(),
            replay_steps_owed: 0,
            replay_catch_up_budget: SEAL_REPLAY_CATCH_UP_BUDGET,
            spill,
        })
    }

    /// Test constructor — builds the same machinery but with the
    /// disconnected `ShadowCandleWriter::for_test()` writer and
    /// caller-supplied spill / DLQ directories. The `mpsc` capacity
    /// can be tuned for overflow-test scenarios.
    #[must_use]
    // TEST-EXEMPT: test-only construction helper used by every test in this module (idle, mpsc-fed, drain rescue, mpsc overflow → ring overflow → spill cascade). Separate name-matched test would be redundant.
    pub fn for_test(
        spill_dir: std::path::PathBuf,
        dlq_dir: std::path::PathBuf,
        ring_capacity: usize,
        mpsc_capacity: usize,
        max_drain_per_cycle: usize,
    ) -> Self {
        Self::with_writer_for_test(
            ShadowCandleWriter::for_test(),
            spill_dir,
            dlq_dir,
            ring_capacity,
            mpsc_capacity,
            max_drain_per_cycle,
        )
    }

    /// [`Self::for_test`] with a caller-built writer, so a test can point a
    /// REAL `ShadowCandleWriter` at a fake database (audit PR40c).
    fn with_writer_for_test(
        writer: ShadowCandleWriter,
        spill_dir: std::path::PathBuf,
        dlq_dir: std::path::PathBuf,
        ring_capacity: usize,
        mpsc_capacity: usize,
        max_drain_per_cycle: usize,
    ) -> Self {
        let pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            ring_capacity,
            spill_dir.clone(),
            dlq_dir.clone(),
        );
        let spill = pipeline.spill_handle();
        let (sender, receiver) = crossbeam_channel::bounded(mpsc_capacity);
        Self {
            sender,
            receiver,
            pipeline,
            writer,
            max_drain_per_cycle,
            spill_dir,
            dlq_dir,
            replay: MidSessionReplay::default(),
            escalation_pending: spill.escalation_pending(),
            last_live_flush: None,
            drain_scratch: Vec::new(),
            replay_steps_owed: 0,
            replay_catch_up_budget: SEAL_REPLAY_CATCH_UP_BUDGET,
            spill,
        }
    }

    /// Boot-time recovery drain: reads back every orphaned spill / DLQ file
    /// and re-ingests it into QuestDB. Called ONCE by the writer loop before
    /// its drain ticker starts.
    ///
    /// Without this, seals rescued to disk during a QuestDB outage were never
    /// read back by anything — see the module docs on
    /// [`crate::seal_writer_task::drain_recovered_seals`].
    ///
    /// DA-13a review: a file flushed while the QuestDB WAL-suspension watcher
    /// is expected or running is handed to this runner's mid-session replay,
    /// which archives it only after the watcher confirms it, instead of being
    /// archived on the bare 2xx.
    pub fn boot_drain(&mut self) -> BootDrainOutcome {
        let outcome = drain_recovered_seals_for_replay(
            &mut self.writer,
            &self.spill_dir,
            &self.dlq_dir,
            self.max_drain_per_cycle,
            &mut self.replay,
        );
        // What stayed on disk is read again later in this process: the ledger
        // must know it before the first live flush (2026-12-24).
        note_staged_copies_at_boot(&self.spill, &self.spill_dir, STAGED_AT_BOOT_LEDGER_MAX);
        outcome
    }

    /// Spill directory this runner recovers from (test observability).
    #[must_use]
    pub fn spill_dir(&self) -> &std::path::Path {
        &self.spill_dir
    }

    /// DLQ directory this runner recovers from (test observability).
    #[must_use]
    pub fn dlq_dir(&self) -> &std::path::Path {
        &self.dlq_dir
    }

    /// Cloneable producer-side handle. The future aggregator passes
    /// these clones into the per-instrument cell hot-path so the
    /// `try_send(seal)` call can fire from any thread without blocking.
    #[must_use]
    pub fn sender(&self) -> SealSender {
        self.sender.clone()
    }

    /// The producer-side overflow escalator for THIS runner's disk tiers.
    ///
    /// Boot installs the result via [`set_global_seal_overflow`] alongside
    /// [`set_global_seal_sender`], and must do so BEFORE moving the runner
    /// into its `tokio::spawn` — same constraint, same reason, so the two
    /// installs belong on adjacent lines.
    #[must_use]
    pub fn overflow(&self) -> SealOverflow {
        SealOverflow::new(self.pipeline.spill_handle(), self.pipeline.dlq_handle())
    }

    /// Currently buffered ring depth (item observed by future
    /// `tv_seal_ring_depth` Prom gauge).
    #[must_use]
    pub fn ring_len(&self) -> usize {
        self.pipeline.ring_len()
    }

    /// Seals waiting in the writer channel that no cycle has taken yet
    /// (audit CONC-2, 2026-10-11). The shutdown drain reads it beside
    /// [`Self::ring_len`]: a seal sent while a cycle flushes lands here after
    /// that cycle's `try_recv` already saw the channel empty, so an empty
    /// ring alone does not mean nothing is left.
    ///
    /// # Complexity
    /// O(1): `crossbeam_channel::Receiver::len` on a bounded channel reads
    /// two indices. No allocation.
    #[must_use]
    pub fn queued_seals(&self) -> usize {
        self.receiver.len()
    }

    /// Sealed candles this process holds in memory and has not yet written
    /// anywhere durable (audit PR40a): the writer channel, the ring, and the
    /// escalation queue in front of the spill. A crash (abort, out of memory,
    /// hard kill) loses exactly these.
    ///
    /// Not included, and stated so the bound is honest: the seals of the
    /// cycle in progress, popped from the ring into the ILP buffer and not
    /// yet flushed (at most [`Self::max_drain_per_cycle`]), which exist only
    /// between two samples.
    ///
    /// # Complexity
    /// O(1): three length reads (`crossbeam_channel::Receiver::len` on a
    /// bounded channel reads two indices, not a walk).
    #[must_use]
    pub fn unwritten_seals(&self) -> usize {
        self.receiver
            .len()
            .saturating_add(self.pipeline.ring_len())
            .saturating_add(
                self.escalation_pending
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
    }

    /// Configured max-drain bound per cycle.
    #[must_use]
    pub const fn max_drain_per_cycle(&self) -> usize {
        self.max_drain_per_cycle
    }

    /// One full producer→consumer→ILP cycle:
    /// 1. Drain every pending mpsc message (non-blocking
    ///    `try_recv` loop) into the pipeline via `pipeline.submit`.
    ///    Counts the submit outcome by tier.
    /// 2. Call `drain_once` on the pipeline → ILP buffer → flush,
    ///    with rescue cascade on flush failure.
    /// 3. Return the combined [`CycleOutcome`].
    ///
    /// Synchronous despite using a tokio mpsc receiver because
    /// `try_recv` is a non-blocking sync method. The future tokio
    /// loop in 1.2f.5 wraps this in `tokio::time::interval`.
    pub fn run_one_cycle(&mut self, now_unix_secs: i64) -> CycleOutcome {
        self.run_one_cycle_paced(now_unix_secs, false)
    }

    /// [`Self::run_one_cycle`] with the live flush paced when `paced`: if
    /// [`seal_flush_due`] says no, the queue moves into the ring and nothing
    /// is flushed.
    fn run_one_cycle_paced(&mut self, now_unix_secs: i64, paced: bool) -> CycleOutcome {
        let mut outcome = CycleOutcome::default();

        // Step 1: drain mpsc → pipeline.submit
        self.take_channel(&mut outcome, now_unix_secs);

        // Step 2: drain pipeline → ILP buffer → flush, when due.
        let due = !paced
            || seal_flush_due(
                self.pipeline.ring_len(),
                self.last_live_flush,
                now_unix_secs,
            );
        if due {
            outcome.drain = drain_once_reusing(
                &mut self.pipeline,
                &mut self.writer,
                self.max_drain_per_cycle,
                now_unix_secs,
                &mut self.drain_scratch,
            );
            if outcome.drain.ring_seals_popped > 0 {
                self.last_live_flush = Some(now_unix_secs);
            }
        }

        // Step 3: sync whatever this cycle (or the escalation thread, or the
        // drain's inline fallback) wrote to the spill or the DLQ. A no-op
        // without a write since the last sync.
        self.pipeline.sync_escalated();

        outcome
    }

    /// Step 1 of a cycle: every seal waiting in the channel goes to
    /// `pipeline.submit`, counted by tier. O(queued), no allocation.
    fn take_channel(&mut self, outcome: &mut CycleOutcome, now_unix_secs: i64) {
        loop {
            match self.receiver.try_recv() {
                Ok(seal) => {
                    outcome.submitted_from_mpsc += 1;
                    match self.pipeline.submit(seal, now_unix_secs) {
                        SubmitOutcome::Buffered => outcome.mpsc_submit_buffered += 1,
                        SubmitOutcome::Spilled => outcome.mpsc_submit_spilled += 1,
                        SubmitOutcome::DlqWritten => outcome.mpsc_submit_dlq += 1,
                        SubmitOutcome::Dropped(_) => outcome.mpsc_submit_dropped += 1,
                        SubmitOutcome::DroppedBelowFloor(_) => {
                            outcome.mpsc_submit_dropped += 1;
                            outcome.mpsc_submit_dropped_below_floor += 1;
                        }
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }
    }

    /// The shutdown drain after a failed flush (audit PR L, L2): take the
    /// channel into the ring as a cycle does, then send every seal the ring
    /// holds straight to the spill (DLQ, then a counted drop, as any rescue),
    /// without another flush. A database that just failed one flush would
    /// cost up to one more failed cycle (about 27 s) per `max_drain` seals,
    /// and the drain has 45 s for all of them.
    ///
    /// # Complexity
    /// O(seals held), one spill append each, then one sync. No flush.
    pub fn rescue_held_to_spill(&mut self, now_unix_secs: i64) -> CycleOutcome {
        let mut outcome = CycleOutcome::default();
        self.take_channel(&mut outcome, now_unix_secs);
        outcome.drain = crate::seal_writer_task::rescue_ring(&mut self.pipeline, now_unix_secs);
        self.pipeline.sync_escalated();
        outcome
    }

    /// One live cycle, then the mid-session replay (audit PR15): one step,
    /// plus the steps skipped by the cycles that held live seals since the
    /// ring was last empty (at most `SEAL_REPLAY_MAX_STEPS_PER_CYCLE` in
    /// all, and none started past `SEAL_REPLAY_CATCH_UP_BUDGET`).
    ///
    /// The writer loop's tick calls this; the shutdown drain calls
    /// [`Self::run_one_cycle`] alone, so a stopping process never starts
    /// re-reading the spill. The replay runs only after the live drain has
    /// emptied the ring and the database has flushed cleanly for
    /// [`crate::seal_writer_task::SEAL_REPLAY_HEALTHY_SECS`].
    pub fn run_one_cycle_with_replay(
        &mut self,
        now_unix_secs: i64,
    ) -> (CycleOutcome, ReplayOutcome) {
        // The live flush is paced ([`seal_flush_due`]); a held cycle takes
        // the queue into the ring and flushes nothing, which the replay gate
        // reads as neutral. The shutdown drain calls `run_one_cycle`, which
        // always flushes.
        let cycle = self.run_one_cycle_paced(now_unix_secs, true);
        self.replay.observe(&cycle.drain, now_unix_secs);
        // Audit PR41b: the QuestDB watcher's word closes the gate on a
        // suspect table and reopens it without live traffic.
        let files_rewound = self.replay.observe_probe(
            crate::seal_writer_task::ReplayProbe::current(),
            now_unix_secs,
        );
        let ring_is_empty = self.pipeline.ring_len() == 0;
        let started = std::time::Instant::now();
        let mut replay = self.replay.step(
            &mut self.writer,
            &self.spill,
            &self.spill_dir,
            ring_is_empty,
            now_unix_secs,
        );
        if ring_is_empty {
            // The held seals are committed, so replaying behind them keeps
            // the live-first order the empty-ring rule exists for. Stops at
            // the first step that failed or committed nothing, at the time
            // budget, or when a live burst is waiting.
            let mut owed = std::mem::take(&mut self.replay_steps_owed);
            let mut go_on = replay.may_continue();
            while go_on
                && owed > 0
                && started.elapsed() < self.replay_catch_up_budget
                && self.queued_seals() < SEAL_FLUSH_MIN_SEALS
            {
                let step = self.replay.step(
                    &mut self.writer,
                    &self.spill,
                    &self.spill_dir,
                    true,
                    now_unix_secs,
                );
                owed -= 1;
                go_on = step.may_continue();
                replay.absorb(step);
            }
        } else if cycle.drain.ring_seals_popped == 0 {
            // Held by the pacing, not by a backlog the drain is still working
            // through.
            self.replay_steps_owed =
                (self.replay_steps_owed + 1).min(SEAL_REPLAY_MAX_STEPS_PER_CYCLE - 1);
        }
        replay.files_rewound += files_rewound;
        (cycle, replay)
    }

    /// Attempts to run one paced cycle + replay step strictly in memory,
    /// without disk I/O, network I/O, or blocking mutex acquisition, so idle
    /// and paced-hold 10 Hz ticks skip `tokio::task::block_in_place`.
    ///
    /// Conservative: returns [`FastCycleOutcome::NeedsBlocking`] if ANY
    /// condition could touch disk, network, or a contended spill/DLQ lock.
    pub(crate) fn try_run_non_blocking_cycle_with_replay(
        &mut self,
        now_unix_secs: i64,
    ) -> FastCycleOutcome {
        if self.pipeline.has_pending_sync() {
            return FastCycleOutcome::NeedsBlocking(CycleOutcome::default());
        }
        let probe = crate::seal_writer_task::ReplayProbe::current();
        let ring_len = self.pipeline.ring_len();
        let queued = self.receiver.len();

        // Case 1: completely idle (ring empty and channel empty right now).
        // Any seal pushed concurrently nanoseconds later belongs to the next
        // 100 ms tick (identical to `try_recv` seeing `Empty` nanoseconds
        // before `try_send`), so neither flush nor escalation can happen.
        if ring_len == 0 && queued == 0 {
            if self.replay.step_may_block(probe, true, now_unix_secs) {
                return FastCycleOutcome::NeedsBlocking(CycleOutcome::default());
            }
            let cycle = CycleOutcome::default();
            let replay = self.finish_non_blocking_replay(probe, &cycle, true, now_unix_secs);
            return FastCycleOutcome::Done(cycle, replay);
        }

        // Case 2: paced live hold — time-based flush is NOT due, and draining
        // queued seals stays strictly below both `SEAL_FLUSH_MIN_SEALS` (no
        // burst flush) and `ring_capacity` (no eviction to disk).
        let due_if_unchanged = seal_flush_due(ring_len, self.last_live_flush, now_unix_secs);
        let max_non_blocking = SEAL_FLUSH_MIN_SEALS
            .min(self.pipeline.ring_capacity())
            .saturating_sub(1);
        if due_if_unchanged || max_non_blocking == 0 {
            return FastCycleOutcome::NeedsBlocking(CycleOutcome::default());
        }
        if self.replay.step_may_block(probe, false, now_unix_secs) {
            return FastCycleOutcome::NeedsBlocking(CycleOutcome::default());
        }

        let mut outcome = CycleOutcome::default();
        while self.pipeline.ring_len() < max_non_blocking {
            match self.receiver.try_recv() {
                Ok(seal) => {
                    outcome.submitted_from_mpsc += 1;
                    // `ring_len < max_non_blocking < ring_capacity`, so the
                    // ring always buffers in RAM without escalating to disk.
                    if matches!(
                        self.pipeline.submit(seal, now_unix_secs),
                        SubmitOutcome::Buffered
                    ) {
                        outcome.mpsc_submit_buffered += 1;
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty)
                | Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }
        // If draining filled the ring to `max_non_blocking` while more seals
        // are still queued, hand off to `block_in_place` immediately so burst
        // flushes and ring-overflow escalations run off the async worker.
        if self.pipeline.ring_len() >= max_non_blocking && !self.receiver.is_empty() {
            return FastCycleOutcome::NeedsBlocking(outcome);
        }
        let ring_is_empty = self.pipeline.ring_len() == 0;
        let replay = self.finish_non_blocking_replay(probe, &outcome, ring_is_empty, now_unix_secs);
        FastCycleOutcome::Done(outcome, replay)
    }

    /// Pure in-memory replay tail matching [`Self::run_one_cycle_with_replay`]
    /// once [`MidSessionReplay::step_may_block`] has proven `step` cannot block.
    fn finish_non_blocking_replay(
        &mut self,
        probe: crate::seal_writer_task::ReplayProbe,
        cycle: &CycleOutcome,
        ring_is_empty: bool,
        now_unix_secs: i64,
    ) -> ReplayOutcome {
        self.replay.observe(&cycle.drain, now_unix_secs);
        let files_rewound = self.replay.observe_probe(probe, now_unix_secs);
        let mut replay = self.replay.step(
            &mut self.writer,
            &self.spill,
            &self.spill_dir,
            ring_is_empty,
            now_unix_secs,
        );
        if ring_is_empty {
            let _ = std::mem::take(&mut self.replay_steps_owed);
        } else if cycle.drain.ring_seals_popped == 0 {
            self.replay_steps_owed =
                (self.replay_steps_owed + 1).min(SEAL_REPLAY_MAX_STEPS_PER_CYCLE - 1);
        }
        replay.files_rewound += files_rewound;
        replay
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::PathBuf;
    use tickvault_common::feed::Feed;
    use tickvault_trading::candles::{LiveCandleState, TfIndex};

    impl SealWriterRunner {
        /// Override the per-cycle replay catch-up wall-clock budget in unit tests
        /// so TSan/ASan/slow-CI runs test catch-up math deterministically without
        /// changing the 100 ms production default.
        fn with_replay_catch_up_budget_for_test(mut self, budget: std::time::Duration) -> Self {
            self.replay_catch_up_budget = budget;
            self
        }
    }

    fn temp_pair(name: &str) -> (PathBuf, PathBuf) {
        let mut spill = std::env::temp_dir();
        let mut dlq = std::env::temp_dir();
        spill.push(format!(
            "tickvault-seal-runner-spill-{}-{}",
            name,
            std::process::id()
        ));
        dlq.push(format!(
            "tickvault-seal-runner-dlq-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&spill);
        let _ = std::fs::remove_dir_all(&dlq);
        std::fs::create_dir_all(&spill).expect("spill dir");
        std::fs::create_dir_all(&dlq).expect("dlq dir");
        (spill, dlq)
    }

    fn cleanup(spill: &PathBuf, dlq: &PathBuf) {
        let _ = std::fs::remove_dir_all(spill);
        let _ = std::fs::remove_dir_all(dlq);
    }

    fn jan1_noon_utc() -> i64 {
        chrono::Utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .expect("valid")
            .timestamp()
    }

    fn mk_seal(sid: u64, seg: u8, tf: TfIndex, bucket: u32, close: f64) -> BufferedSeal {
        let mut state = LiveCandleState::empty();
        state.bucket_start_ist_secs = bucket;
        state.open = 100.0;
        state.high = 105.0;
        state.low = 99.0;
        state.close = close;
        state.volume = 1234;
        state.bucket_start_cumulative = 1000;
        state.oi = 50_000;
        state.tick_count = 5;
        state.close_pct_from_prev_day = 1.5;
        state.net_volume_signed = -4_242;
        state.net_volume_classified = true;
        state.total_buy_qty = 89_600;
        state.total_sell_qty = 4_800;
        BufferedSeal::new(sid, seg, tf, state, Feed::Dhan)
    }

    #[test]
    fn test_run_one_cycle_idle_when_mpsc_and_ring_both_empty() {
        let (spill, dlq) = temp_pair("idle");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let outcome = runner.run_one_cycle(jan1_noon_utc());
        assert!(outcome.is_idle());
        assert_eq!(outcome.submitted_from_mpsc, 0);
        assert!(outcome.drain.is_idle());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_run_one_cycle_drains_mpsc_into_pipeline() {
        // Producer pushes 3 seals via the sender; one cycle drains
        // them into the pipeline → ring (happy path before flush).
        let (spill, dlq) = temp_pair("drain-mpsc");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        for i in 0..3 {
            let s = mk_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            );
            tx.try_send(s).expect("try_send");
        }
        let outcome = runner.run_one_cycle(jan1_noon_utc());
        assert_eq!(outcome.submitted_from_mpsc, 3);
        assert_eq!(outcome.mpsc_submit_buffered, 3);
        assert_eq!(outcome.mpsc_submit_spilled, 0);
        // Drain side: writer is disconnected → all 3 land on spill
        // via the rescue cascade.
        assert_eq!(outcome.drain.ring_seals_popped, 3);
        assert_eq!(outcome.drain.rescued_to_spill, 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_run_one_cycle_syncs_what_the_outage_cascade_wrote() {
        // 2026-10-04: seals the writer task spilled or dead-lettered while
        // QuestDB was down reached the page cache only. Every cycle now syncs
        // what tiers 2 and 3 wrote since the last one.
        let (spill, dlq) = temp_pair("cycle-syncs");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let now = jan1_noon_utc();
        let outcome = runner
            .pipeline
            .rescue_in_flight(mk_seal(13, 0, TfIndex::M1, 34_200, 101.5), now);
        assert_eq!(outcome, SubmitOutcome::Spilled);
        assert!(
            runner.pipeline.spill_handle().has_unsynced_writes(),
            "the spill holds an unsynced seal before the cycle"
        );
        let dlq_writer = runner.pipeline.dlq_handle();
        dlq_writer
            .append_record(
                &crate::seal_dlq::SealDlqRecord::from(&crate::seal_spill::SerializedSeal::from(
                    &mk_seal(25, 0, TfIndex::M1, 34_260, 99.0),
                )),
                now,
            )
            .unwrap_or_else(|err| panic!("dlq append: {err}"));
        assert!(dlq_writer.has_unsynced_writes());
        let cycle = runner.run_one_cycle(now);
        assert!(cycle.is_idle(), "{cycle:?}");
        assert!(
            !runner.pipeline.spill_handle().has_unsynced_writes(),
            "the cycle must sync the spill"
        );
        assert!(
            !dlq_writer.has_unsynced_writes(),
            "the cycle must sync the DLQ"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_run_one_cycle_mpsc_overflows_ring_into_spill() {
        // Ring capacity 2, mpsc capacity 8 → 5 seals submitted means
        // ring overflows by 3 → 3 evicted to spill BEFORE the drain
        // step runs.
        let (spill, dlq) = temp_pair("ring-overflow");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 2, 8, 16);
        let tx = runner.sender();
        for i in 0..5 {
            tx.try_send(mk_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            ))
            .expect("try_send");
        }
        let outcome = runner.run_one_cycle(jan1_noon_utc());
        assert_eq!(outcome.submitted_from_mpsc, 5);
        // First 2 buffered, next 3 spilled-on-overflow during submit
        assert_eq!(outcome.mpsc_submit_buffered, 2);
        assert_eq!(outcome.mpsc_submit_spilled, 3);
        // Then drain pops the 2 buffered → flush fails → rescue to spill
        assert_eq!(outcome.drain.ring_seals_popped, 2);
        assert_eq!(outcome.drain.rescued_to_spill, 2);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_sender_is_cloneable_and_independent() {
        // The sender clone semantics matter: aggregator hot path
        // hands clones into per-instrument cells. Each clone must
        // produce events on the SAME consumer.
        let (spill, dlq) = temp_pair("sender-clone");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx_a = runner.sender();
        let tx_b = runner.sender();
        tx_a.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("a");
        tx_b.try_send(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0))
            .expect("b");
        let outcome = runner.run_one_cycle(jan1_noon_utc());
        assert_eq!(outcome.submitted_from_mpsc, 2);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_sender_try_send_returns_full_when_mpsc_capacity_exhausted() {
        // mpsc capacity 2 → 3rd try_send must error with `Full`.
        let (spill, dlq) = temp_pair("mpsc-full");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 2, 16);
        let tx = runner.sender();
        let s1 = mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        tx.try_send(s1).expect("ok 1");
        tx.try_send(s2).expect("ok 2");
        let result = tx.try_send(s3);
        match result {
            Err(SealTrySendError::Full(returned)) => {
                assert_eq!(returned.security_id, 51);
                assert_eq!(returned.state.close, 300.0);
            }
            other => panic!("expected Full, got {other:?}"),
        }
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_run_one_cycle_repeated_drains_continue_to_work() {
        // Three cycles: push, drain, push, drain, push, drain. Each
        // cycle MUST process the latest seals; pipeline state carries
        // over across cycles.
        let (spill, dlq) = temp_pair("repeated");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let now = jan1_noon_utc();

        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("ok");
        let o1 = runner.run_one_cycle(now);
        assert_eq!(o1.submitted_from_mpsc, 1);
        assert_eq!(o1.drain.ring_seals_popped, 1);

        tx.try_send(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0))
            .expect("ok");
        tx.try_send(mk_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0))
            .expect("ok");
        let o2 = runner.run_one_cycle(now);
        assert_eq!(o2.submitted_from_mpsc, 2);
        assert_eq!(o2.drain.ring_seals_popped, 2);

        let o3 = runner.run_one_cycle(now);
        assert!(o3.is_idle(), "third cycle has nothing to do");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_max_drain_per_cycle_caps_drain_step() {
        // mpsc submits 5, ring buffers 5 (capacity 16),
        // max_drain_per_cycle = 2 → only 2 drained per cycle.
        let (spill, dlq) = temp_pair("max-drain-cap");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 2);
        let tx = runner.sender();
        for i in 0..5 {
            tx.try_send(mk_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            ))
            .expect("ok");
        }
        let outcome = runner.run_one_cycle(jan1_noon_utc());
        assert_eq!(outcome.submitted_from_mpsc, 5);
        assert_eq!(outcome.drain.ring_seals_popped, 2);
        // 3 seals remain in ring for the next cycle.
        assert_eq!(runner.ring_len(), 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_cycle_outcome_default_is_idle() {
        let o = CycleOutcome::default();
        assert!(o.is_idle());
        assert_eq!(o.submitted_from_mpsc, 0);
    }

    #[test]
    fn test_cycle_outcome_is_idle_returns_false_when_mpsc_submitted() {
        let o = CycleOutcome {
            submitted_from_mpsc: 1,
            mpsc_submit_buffered: 1,
            ..CycleOutcome::default()
        };
        assert!(!o.is_idle());
    }

    #[test]
    fn test_cycle_outcome_is_idle_returns_false_when_drain_active() {
        let o = CycleOutcome {
            drain: DrainOutcome {
                ring_seals_popped: 1,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        assert!(!o.is_idle());
    }

    /// Audit CONC-2: `queued_seals` reads the writer channel, not the ring.
    #[test]
    fn test_queued_seals_reads_the_channel_not_the_ring() {
        let (spill, dlq) = temp_pair("queued-seals");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 0);
        let tx = runner.sender();
        for i in 0..3u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_000_000 + i * 60, 100.0))
                .expect("queued");
        }
        assert_eq!(runner.queued_seals(), 3);
        assert_eq!(runner.ring_len(), 0);
        // A cycle with no drain budget moves the channel into the ring.
        let _ = runner.run_one_cycle(1_716_000_000);
        assert_eq!(runner.queued_seals(), 0);
        assert_eq!(runner.ring_len(), 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_escalation_seals_lost_moves_with_every_counted_loss() {
        let before = escalation_seals_lost();
        note_escalation_seal_lost();
        assert!(escalation_seals_lost() > before);
    }

    /// Audit CONC-2: `final_residue` is a shutdown-only figure; folding cycles
    /// together never changes it.
    #[test]
    fn test_cycle_outcome_accumulate_leaves_final_residue_alone() {
        let mut total = CycleOutcome::default();
        let other = CycleOutcome {
            submitted_from_mpsc: 2,
            final_residue: 9,
            ..CycleOutcome::default()
        };
        total.accumulate(&other);
        assert_eq!(total.submitted_from_mpsc, 2);
        assert_eq!(total.final_residue, 0);
    }

    // Regression (2026-12-24): the shutdown summary and the crash marker read
    // only the seals dropped on the way in, so candles lost while rescuing
    // the held ring were left out and the record said nothing was lost.
    #[test]
    fn test_regression_seals_dropped_and_seals_dropped_below_floor_count_rescue_losses() {
        let rescue_loss = CycleOutcome {
            drain: DrainOutcome {
                rescued_dropped: 5,
                rescued_dropped_below_floor: 4,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        let mut total = CycleOutcome {
            mpsc_submit_dropped: 2,
            mpsc_submit_dropped_below_floor: 1,
            ..CycleOutcome::default()
        };
        total.accumulate(&rescue_loss);
        assert_eq!(rescue_loss.seals_dropped(), 5);
        assert_eq!(total.seals_dropped(), 7);
        assert_eq!(total.seals_dropped_below_floor(), 5);
    }

    #[test]
    fn test_max_drain_per_cycle_accessor() {
        let (spill, dlq) = temp_pair("max-drain-accessor");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 7);
        assert_eq!(runner.max_drain_per_cycle(), 7);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_seal_mpsc_capacity_constant_pinned() {
        // The mpsc sits IN FRONT OF the ring: every seal must pass
        // through it before it can reach the ring's three absorbing
        // tiers, so a channel smaller than the ring silently relocates
        // the drop one hop upstream of every absorption mechanism.
        //
        // This test used to pin the literal 200_000. That literal was
        // correct when written and became a 400,000-seal-per-midnight
        // drop the moment the ring was derived (2026-08-10) and TF_COUNT
        // moved 21 -> 24 — and the pin PASSED throughout, because it
        // asserted the stale value rather than the relationship. Pinning
        // the RELATIONSHIP is what makes the drift impossible.
        assert_eq!(
            SEAL_MPSC_CAPACITY,
            tickvault_trading::candles::SEAL_BUFFER_CAPACITY,
            "the producer->consumer mpsc must be at least the ring's capacity, \
             or force_seal_all drops the difference before any absorbing tier sees it"
        );
    }

    #[test]
    fn test_seal_mpsc_capacity_absorbs_a_whole_force_seal_burst() {
        // The concrete failure this closes: force_seal_all emits
        // AGGREGATOR_MAX_SLOTS x TF_COUNT seals in a single yield at the
        // IST day boundary. Anything less than that here is a guaranteed
        // per-midnight loss with a counter but no log and no alarm.
        let burst = tickvault_trading::candles::multi_tf_aggregator::AGGREGATOR_MAX_SLOTS
            * tickvault_trading::candles::tf_index::TF_COUNT;
        assert!(
            SEAL_MPSC_CAPACITY >= burst,
            "mpsc capacity {SEAL_MPSC_CAPACITY} < one force_seal_all burst {burst} — \
             {} seals would be dropped every IST midnight",
            burst.saturating_sub(SEAL_MPSC_CAPACITY)
        );
    }

    // -----------------------------------------------------------------------
    // Wave 6 Sub-PR #1 item 1.4c — global seal-sender accessor tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_global_seal_sender_before_install_returns_none_no_panic() {
        // Note: the OnceLock is process-global. Other tests in this
        // mod may have installed a sender. We assert "Option<...>"
        // type — either None (clean test run) or Some (after another
        // test installed it). The accessor signature is the contract;
        // null-before-install is a property of OnceLock itself, not
        // our wrapper.
        let _: Option<&'static SealSender> = global_seal_sender();
    }

    #[test]
    fn test_set_global_seal_sender_is_idempotent() {
        // The OnceLock semantics: only the FIRST set() succeeds.
        // Subsequent calls return Err (we wrap as `false`).
        let (tx_a, _rx_a) = crossbeam_channel::bounded::<BufferedSeal>(8);
        let (tx_b, _rx_b) = crossbeam_channel::bounded::<BufferedSeal>(8);
        let first = set_global_seal_sender(tx_a);
        let second = set_global_seal_sender(tx_b);
        // First MAY be true (if no prior install) OR false (if another
        // test installed). Second MUST be false (idempotency).
        assert!(
            !(first && second),
            "set_global_seal_sender MUST be idempotent — both calls returning true violates the contract"
        );
    }

    // ---------------------------------------------------------------
    // SealOverflow — the producer-side durable tier (2026-08-19)
    //
    // Operator directive: "never ever drop any ticks irrespective of any
    // worst case" / "never dropped or dleetd dude just mvoe it to db and s3
    // right?". Before these, a seal the writer channel refused was counted
    // and discarded.
    // ---------------------------------------------------------------

    #[test]
    fn test_seal_overflow_escalate_spills_a_refused_seal_to_disk() {
        let (spill, dlq) = temp_pair("overflow-spill");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let overflow = runner.overflow();

        let outcome =
            overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200, 101.5), jan1_noon_utc());

        assert_eq!(
            outcome,
            OverflowOutcome::Spilled,
            "a refused seal must reach the spill tier, not a counter"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_seal_overflow_writes_into_the_runners_own_spill_dir() {
        // The point of sharing the pipeline's writer handles rather than
        // building fresh ones: a producer-side rescue has to land where the
        // BOOT DRAIN will read it back. A rescue into a directory nobody
        // drains is a slower way of losing the candle.
        let (spill, dlq) = temp_pair("overflow-same-dir");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let overflow = runner.overflow();

        assert_eq!(
            overflow.escalate(&mk_seal(25, 0, TfIndex::M1, 34_260, 99.0), jan1_noon_utc()),
            OverflowOutcome::Spilled
        );

        let wrote_something = std::fs::read_dir(&spill)
            .expect("spill dir readable")
            .filter_map(Result::ok)
            .any(|e| e.metadata().map(|m| m.len() > 0).unwrap_or(false));
        assert!(
            wrote_something,
            "the escalated seal must be on disk in the runner's OWN spill dir ({}), \
             which is the directory boot_drain reads",
            spill.display()
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_seal_overflow_falls_through_to_dlq_when_spill_is_unwritable() {
        // Tier-2 failure must escalate, never terminate. Pointing the spill at
        // a path that cannot be a directory is the cheapest honest way to make
        // the append fail without root or a full disk.
        let (spill, dlq) = temp_pair("overflow-dlq");
        let mut blocked = spill.clone();
        blocked.push("not-a-dir");
        std::fs::write(&blocked, b"x").expect("write blocker file");
        let mut inner = blocked.clone();
        inner.push("spill-here");

        let overflow = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                inner,
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );

        let outcome =
            overflow.escalate(&mk_seal(51, 0, TfIndex::M1, 34_320, 77.7), jan1_noon_utc());
        assert_eq!(
            outcome,
            OverflowOutcome::DlqWritten,
            "an unwritable spill must fall through to the DLQ, not lose the seal"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_seal_overflow_reports_lost_only_when_both_tiers_fail() {
        // `Lost` is the ONLY remaining path by which a sealed candle can
        // disappear, and it must require BOTH disk tiers to refuse — that is
        // what makes AGGREGATOR-DROP-01 mean "the volume is unwritable"
        // rather than "the writer was busy".
        let (spill, dlq) = temp_pair("overflow-lost");
        let mut blocker = spill.clone();
        blocker.push("blocked");
        std::fs::write(&blocker, b"x").expect("write blocker file");

        let mut spill_inner = blocker.clone();
        spill_inner.push("nested");
        let mut dlq_inner = blocker.clone();
        dlq_inner.push("nested-dlq");

        let overflow = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill_inner,
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq_inner,
            )),
        );

        assert_eq!(
            overflow.escalate(&mk_seal(21, 0, TfIndex::M1, 34_380, 12.0), jan1_noon_utc()),
            OverflowOutcome::Lost,
            "both tiers refusing is the only honest Lost"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_global_seal_overflow_is_none_before_install_no_panic() {
        // Mirrors the sender's own contract test. A producer that sees `None`
        // has no durable tier and must count the seal as lost rather than
        // claiming a rescue that did not happen.
        let _: Option<&'static SealOverflow> = global_seal_overflow();
    }

    #[test]
    fn test_set_global_seal_overflow_is_idempotent() {
        // Mirrors `test_set_global_seal_sender_is_idempotent`. Idempotency is
        // the safety property: a second install must NOT swap the durable tier
        // out from under producers that already hold the first one, or a
        // rescued seal would land in a directory the boot drain never reads.
        let (spill, dlq) = temp_pair("overflow-idempotent");
        let a = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill.clone(),
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );
        let b = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill.clone(),
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );
        let first = set_global_seal_overflow(a);
        let second = set_global_seal_overflow(b);
        assert!(
            !(first && second),
            "set_global_seal_overflow MUST be idempotent — both calls returning true \
             would mean a later install can replace the tier producers already hold"
        );
        cleanup(&spill, &dlq);
    }

    // ---------------------------------------------------------------
    // Escalation offload — taking the disk off the frame-drain task
    // (2026-08-28)
    //
    // All three `escalate_refused_seal` call sites in `dhan_feed_stack` run
    // on the drain: the per-tick fold, the 5-second catch-up sweep, and the
    // close force-seal. Each was paying a spill-writer mutex plus a
    // `write(2)` there — and, on spill failure, a `create_dir_all`, an
    // `open`, a `serde_json::to_string` heap allocation and four more
    // syscalls. That thread is the only one emptying the socket, and Dhan
    // skips a slow consumer forward with no sequence number, so stalling it
    // loses ticks upstream where no counter of ours can see them.
    // ---------------------------------------------------------------

    #[test]
    fn test_split_escalation_offload_queues_instead_of_writing_on_the_caller() {
        let (spill, dlq) = temp_pair("escalate-queues");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        // Hold the sink so the receiver stays alive; do NOT run it, so
        // nothing can have reached disk by the time we assert.
        let _sink = overflow.split_escalation_offload();

        let outcome =
            overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200, 101.5), jan1_noon_utc());

        assert_eq!(
            outcome,
            OverflowOutcome::Queued,
            "with the offload installed the caller must hand the seal over, not write it"
        );
        let wrote_something = std::fs::read_dir(&spill)
            .map(|d| {
                d.filter_map(Result::ok)
                    .any(|e| e.metadata().map(|m| m.len() > 0).unwrap_or(false))
            })
            .unwrap_or(false);
        assert!(
            !wrote_something,
            "nothing may reach disk on the caller's task — that is the whole point of the \
             offload, and a file here means the drain is still paying for the write"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_full_queue_falls_back_inline_and_never_drops_the_seal() {
        // The bounded queue is a shock absorber, not a bin. When it is full
        // the seal is still in hand, so it takes the old inline route:
        // degraded to the pre-offload cost, never lossy.
        let (spill, dlq) = temp_pair("escalate-full");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let _sink = overflow.split_escalation_offload(); // never drained

        let now = jan1_noon_utc();
        for i in 0..SEAL_ESCALATION_QUEUE_DEPTH {
            let seal = mk_seal(13, 0, TfIndex::M1, 34_200 + i as u32, 101.5);
            assert_eq!(
                overflow.escalate(&seal, now),
                OverflowOutcome::Queued,
                "the queue must accept its full declared depth before falling back"
            );
        }
        // One past the cap.
        let outcome = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 99_999, 101.5), now);
        assert_eq!(
            outcome,
            OverflowOutcome::Spilled,
            "a full queue must escalate INLINE — a refusal here would be the silent drop the \
             whole no-drop policy exists to prevent"
        );
        cleanup(&spill, &dlq);
    }

    /// The per-tick path may not use the bare `metrics::counter!` MACRO.
    ///
    /// `escalate` is reached from the fold closure on the frame-drain task.
    /// `multi_tf_aggregator` calls that closure "the one place a bare
    /// `counter!` macro must never appear" and `DrainCounters` explains why:
    /// the macro builds a `Key` and takes a sharded-registry lock, where a
    /// resolved handle is an atomic add. A behavioural test cannot see the
    /// difference — both increment the same series — so the only thing that
    /// can hold this is a source scan.
    #[test]
    fn escalate_increments_pre_resolved_handles_not_the_counter_macro() {
        let src = include_str!("seal_writer_runner.rs");
        let start = src
            .find("pub fn escalate(&self, seal: &BufferedSeal")
            .expect("escalate must exist");
        // Bound the scan at the next top-level item rather than a byte count
        // — a fixed window silently stops covering the function the moment a
        // line is added to it, which is the class of guard that reads green
        // while the thing it guards drifts out from under it.
        let end = src[start..]
            .find("static GLOBAL_SEAL_OVERFLOW")
            .expect("escalate must be followed by the GLOBAL_SEAL_OVERFLOW item");
        let body = &src[start..start + end];
        assert!(
            !body.contains("metrics::counter!"),
            "bare metrics::counter! inside escalate — it runs on the frame-drain task; \
             resolve the handle once and increment the handle"
        );
        assert!(
            body.contains("self.queued.increment(1)")
                && body.contains("self.inline_fallback.increment(1)"),
            "both per-tick outcomes must increment a pre-resolved handle"
        );
    }

    /// The doc on `escalate` must describe the fallback arm truthfully.
    ///
    /// It previously ended "never touches the filesystem on the caller's
    /// task", which is false whenever `try_send` returns `Full` or
    /// `Disconnected` — the arm two tests below this one exercise on purpose.
    /// A comment that is wrong in the REASSURING direction is treated here as
    /// a defect in its own right, so it is pinned rather than trusted.
    #[test]
    fn the_escalate_doc_does_not_claim_a_filesystem_free_caller() {
        let src = include_str!("seal_writer_runner.rs");
        let start = src
            .find("/// Escalate one refused seal to the durable tier")
            .expect("the escalate doc must exist");
        // The SUMMARY line is what a reader skims, so the claim must be gone
        // from there specifically. The correction below it quotes the old
        // sentence verbatim on purpose — a whole-file scan would flag the
        // record of the fix as the defect it records.
        let summary_len = src[start..]
            .find("# What this does to the caller's task")
            .expect("the doc must carry the caller-cost section");
        assert!(
            !src[start..start + summary_len].contains("never touches the filesystem"),
            "the escalate summary re-asserted a claim the Full/Disconnected arm contradicts"
        );
        let doc = &src[start..start + 2_400];
        for phrase in [
            "escalate_inline",
            "write(2)",
            "frame-drain task",
            "SEAL_ESCALATION_INLINE_FALLBACK_COUNTER",
        ] {
            assert!(
                doc.contains(phrase),
                "the escalate doc must name {phrase} so the fallback's real cost and its \
                 frequency signal are both stated"
            );
        }
    }

    /// A full queue must still MOVE the fallback counter, not just spill.
    ///
    /// The sibling test below asserts the seal reaches disk; this asserts the
    /// operator can find out how often that happened. Without the counter the
    /// fallback's frequency is Unknown, which is exactly what an earlier
    /// review could not answer.
    #[test]
    fn the_inline_fallback_is_counted_so_its_frequency_is_knowable() {
        let (spill, dlq) = temp_pair("escalate-fallback-counted");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let _sink = overflow.split_escalation_offload(); // never drained

        let now = jan1_noon_utc();
        for i in 0..SEAL_ESCALATION_QUEUE_DEPTH {
            let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i as u32, 101.5), now);
        }
        assert_eq!(
            overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 99_998, 101.5), now),
            OverflowOutcome::Spilled
        );
        assert_eq!(
            SEAL_ESCALATION_INLINE_FALLBACK_COUNTER, "tv_seal_escalation_inline_fallback_total",
            "the fallback series name is the operator-facing contract; renaming it silently \
             would leave any alarm over it permanently in OK"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_disconnected_sink_falls_back_inline_rather_than_losing_the_seal() {
        // The thread-spawn-failure shape: the sink (and its receiver) is
        // dropped, so every `try_send` returns `Disconnected`. Boot logs this
        // loudly; behaviour must degrade to the inline cascade, not to a
        // discard.
        let (spill, dlq) = temp_pair("escalate-disconnected");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        drop(overflow.split_escalation_offload());

        assert_eq!(
            overflow.escalate(&mk_seal(25, 0, TfIndex::M1, 34_260, 99.0), jan1_noon_utc()),
            OverflowOutcome::Spilled,
            "a dead escalation thread must not turn a rescue into a loss"
        );
        cleanup(&spill, &dlq);
    }

    /// Audit PR40d: the operator chose to accept the stalled-disk wait and
    /// make it loud. A caller that waits on a held spill lock for longer than
    /// the page threshold must still spill the seal, and must record the wait
    /// as a stall that owns the next `AGGREGATOR-STALL-01` line.
    #[test]
    fn a_stalled_disk_on_the_fallback_is_timed_and_recorded_as_a_stall() {
        let (spill, dlq) = temp_pair("escalate-stalled-disk");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        // A dead escalation thread: every `try_send` refuses, so the caller
        // takes the inline arm, the one that waits on the disk.
        drop(overflow.split_escalation_offload());

        let held = std::time::Duration::from_millis(SEAL_INLINE_WAIT_PAGE_MS + 200);
        let spill_writer = std::sync::Arc::clone(&overflow.spill);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            spill_writer.with_appends_paused(|| {
                entered_tx.send(()).expect("test channel open");
                std::thread::sleep(held);
                ((), false)
            });
        });
        entered_rx.recv().expect("the holder took the spill lock");

        let now = jan1_noon_utc();
        let started = std::time::Instant::now();
        let outcome = overflow.escalate(&mk_seal(25, 0, TfIndex::M1, 34_260, 99.0), now);
        let waited = started.elapsed();
        holder.join().expect("holder must not panic");

        assert_eq!(
            outcome,
            OverflowOutcome::Spilled,
            "the wait must never cost the seal"
        );
        assert!(
            waited >= std::time::Duration::from_millis(SEAL_INLINE_WAIT_PAGE_MS),
            "the test did not actually hold the caller for the page threshold: {waited:?}"
        );
        assert_ne!(
            overflow
                .stall_report
                .last_logged_secs
                .load(std::sync::atomic::Ordering::Relaxed),
            i64::MIN,
            "a wait past the threshold must claim the AGGREGATOR-STALL-01 line"
        );
        assert_eq!(
            overflow
                .stall_report
                .stalls
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the line took the window's stall count, so the window restarts at zero"
        );
        cleanup(&spill, &dlq);
    }

    /// A short inline wait is timed but is not a stall and claims no line.
    #[test]
    fn a_quick_fallback_is_timed_but_never_claims_the_stall_line() {
        let (spill, dlq) = temp_pair("escalate-quick-fallback");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        drop(overflow.split_escalation_offload());

        let outcome =
            overflow.escalate(&mk_seal(25, 0, TfIndex::M1, 34_260, 99.0), jan1_noon_utc());
        assert_eq!(outcome, OverflowOutcome::Spilled);
        assert_eq!(
            overflow
                .stall_report
                .last_logged_secs
                .load(std::sync::atomic::Ordering::Relaxed),
            i64::MIN,
            "a sub-threshold wait must not page"
        );
        cleanup(&spill, &dlq);
    }

    /// The stall line is throttled to one per `SEAL_INLINE_STALL_LOG_EVERY_SECS`
    /// and folds every stall inside the window into the next line, so the
    /// throttle hides a stall's count and length from nobody.
    #[test]
    fn inline_stall_report_throttles_and_folds_the_window_into_the_next_line() {
        let report = InlineStallReport::new();
        assert_eq!(
            report.record(1_500, 100),
            Some((1, 1_500)),
            "the first stall logs at once"
        );
        assert_eq!(
            report.record(2_000, 110),
            None,
            "inside the window: folded, not logged"
        );
        assert_eq!(report.record(1_200, 159), None, "still inside the window");
        assert_eq!(
            report.record(1_100, 100 + SEAL_INLINE_STALL_LOG_EVERY_SECS),
            Some((3, 2_000)),
            "the next line carries the three stalls since the last and the longest of them"
        );
        assert_eq!(
            report.record(1_000, 170),
            None,
            "a new window started at the last line"
        );
    }

    /// A clock that steps backwards must not open a second line inside the
    /// window, and must not wedge the report shut either.
    #[test]
    fn inline_stall_report_survives_a_backwards_clock_step() {
        let report = InlineStallReport::new();
        assert!(report.record(1_500, 1_000).is_some());
        assert_eq!(
            report.record(1_500, 900),
            None,
            "a backwards step is inside the window"
        );
        assert!(
            report
                .record(1_500, 1_000 + SEAL_INLINE_STALL_LOG_EVERY_SECS)
                .is_some(),
            "time moving forward again reopens the line"
        );
    }

    /// The names and threshold the §2.7 alarm and runbook depend on.
    #[test]
    fn the_inline_wait_page_threshold_and_names_are_pinned() {
        assert_eq!(SEAL_INLINE_WAIT_PAGE_MS, 1_000);
        assert_eq!(SEAL_INLINE_STALL_LOG_EVERY_SECS, 60);
        assert_eq!(
            SEAL_ESCALATION_INLINE_WAIT_MS_COUNTER,
            "tv_seal_escalation_inline_wait_ms_total"
        );
        assert_eq!(
            SEAL_ESCALATION_INLINE_STALL_COUNTER,
            "tv_seal_escalation_inline_stall_total"
        );
        assert_eq!(
            tickvault_common::error_code::ErrorCode::AggregatorStall01InlineWait.code_str(),
            "AGGREGATOR-STALL-01"
        );
    }

    /// The clock is read on the refused inline arm only: the queued arm, the
    /// common case, stays a channel send and one atomic add (noise-lock §2.7
    /// REJECT row "reads the clock on the normal queued path").
    #[test]
    fn escalate_reads_the_clock_only_on_the_refused_arm() {
        let src = include_str!("seal_writer_runner.rs");
        let start = src
            .find("pub fn escalate(&self, seal: &BufferedSeal")
            .expect("escalate exists");
        // Bounded at the next item, the same way the handle scan above is:
        // a literal closing-brace marker would unbalance the brace-depth
        // tracker the banned-pattern hook uses to skip this test module.
        let end = src[start..]
            .find("fn report_inline_stall(")
            .expect("escalate must be followed by report_inline_stall");
        let body = &src[start..start + end];
        let clock = body
            .find("Instant::now()")
            .expect("the refused arm is timed");
        let refused = body
            .find("TrySendError::Full(item)")
            .expect("the refused arm exists");
        assert_eq!(
            body.matches("Instant::now()").count(),
            1,
            "one clock read only"
        );
        assert!(
            clock > refused,
            "the clock read must sit inside the refused arm"
        );
    }

    #[test]
    fn the_escalation_thread_writes_every_seal_it_was_handed() {
        let (spill, dlq) = temp_pair("escalate-thread-writes");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();
        let handle = std::thread::spawn(move || sink.run(|_| {}));

        let now = jan1_noon_utc();
        for i in 0..64u32 {
            assert_eq!(
                overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i, 101.5), now),
                OverflowOutcome::Queued
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        handle.join().expect("escalation thread must not panic");

        let bytes: u64 = std::fs::read_dir(&spill)
            .expect("spill dir readable")
            .filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum();
        assert_eq!(
            bytes,
            64 * crate::seal_spill::SEAL_SPILL_RECORD_SIZE as u64,
            "the thread must land exactly the 64 records it was handed — a short file is the \
             deferred-loss case this offload must never introduce"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_stop_flag_never_cuts_a_pending_drain_short() {
        // The shutdown contract: stop means "drain and exit", not "exit".
        // Set the flag BEFORE the thread ever runs, with a full queue behind
        // it — every record must still land. A `try_recv`-based loop that
        // checked the flag first would fail this, which is exactly the
        // detached-writer defect the WAL spill carried until 2026-08-28.
        let (spill, dlq) = temp_pair("escalate-stop-drains");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();

        let now = jan1_noon_utc();
        for i in 0..32u32 {
            assert_eq!(
                overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i, 101.5), now),
                OverflowOutcome::Queued
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        sink.run(|_| {});

        let bytes: u64 = std::fs::read_dir(&spill)
            .expect("spill dir readable")
            .filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum();
        assert_eq!(
            bytes,
            32 * crate::seal_spill::SEAL_SPILL_RECORD_SIZE as u64,
            "a stop request must drain the queue first — anything less is a silent loss at \
             every shutdown"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn the_thread_reports_a_seal_both_disk_tiers_refused() {
        // The caller was told `Queued`, so the AGGREGATOR-DROP-01 page can
        // only come from here. If this callback stopped firing, a genuinely
        // lost candle would leave no page at all — strictly worse than the
        // inline version it replaced.
        let (spill, dlq) = temp_pair("escalate-thread-lost");
        // Make BOTH tiers unwritable: a plain file where a directory belongs.
        cleanup(&spill, &dlq);
        std::fs::write(&spill, b"not a directory").expect("write blocker");
        std::fs::write(&dlq, b"not a directory").expect("write blocker");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();

        assert_eq!(
            overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200, 101.5), jan1_noon_utc()),
            OverflowOutcome::Queued
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&lost);
        sink.run(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

        assert_eq!(
            lost.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "a seal both tiers refused must reach the on_lost hook — that hook IS the page"
        );
        let _ = std::fs::remove_file(&spill);
        let _ = std::fs::remove_file(&dlq);
    }

    /// Deep audit DA-14: a batch the spill took only part of keeps what
    /// fitted. Only the seals after those go to the DLQ, so with the DLQ
    /// also unwritable only they are reported lost.
    #[test]
    fn test_regression_da14_partly_written_batch_reports_only_the_rest_lost() {
        let (spill, dlq) = temp_pair("da14-batch-partial");
        let _ = std::fs::remove_dir_all(&dlq);
        std::fs::write(&dlq, b"not a directory").expect("block the DLQ");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();
        for i in 0..4u32 {
            assert_eq!(
                overflow.escalate(
                    &mk_seal(13 + u64::from(i), 0, TfIndex::M1, 34_200, 101.5),
                    jan1_noon_utc()
                ),
                OverflowOutcome::Queued
            );
        }
        // Two and a half records fit, then the disk refuses.
        runner
            .pipeline
            .spill_handle()
            .fail_batch_writes_after_for_test(
                crate::seal_spill::SEAL_SPILL_RECORD_SIZE as u64 * 2 + 64,
            );
        stop.store(true, std::sync::atomic::Ordering::Release);
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&lost);
        let summary = sink.run(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(summary.records, 4);
        assert_eq!(
            lost.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the two seals that fitted are on disk; only the other two are lost"
        );
        let on_disk = runner
            .pipeline
            .spill_handle()
            .read_all(jan1_noon_utc())
            .expect("read spill");
        assert_eq!(on_disk.len(), 2);
        let _ = std::fs::remove_dir_all(&spill);
        let _ = std::fs::remove_file(&dlq);
    }

    #[test]
    fn the_queue_depth_is_drainable_inside_the_shutdown_budget() {
        // Arithmetic pin, not a wall-clock measurement (audit PR15 rewrite).
        // The thread writes up to SEAL_ESCALATION_BATCH records per write(2),
        // so a full queue costs ceil(depth / batch) writes. Two independent
        // degraded-disk models must BOTH fit the 5s budget: a slow syscall
        // (10ms per write, whatever its size) and a slow device (20 MB/s).
        // Raising the depth or shrinking the batch without raising the budget
        // (which the systemd guard would then catch) makes the shutdown drain
        // unable to finish, and an undrained bounded queue at exit is a loss.
        const DEGRADED_WRITE_MICROS: usize = 10_000;
        const DEGRADED_BYTES_PER_SEC: usize = 20 * 1_000_000;
        const BUDGET_MICROS: usize = 5 * 1_000_000;
        let writes = SEAL_ESCALATION_QUEUE_DEPTH.div_ceil(SEAL_ESCALATION_BATCH);
        assert!(
            writes * DEGRADED_WRITE_MICROS < BUDGET_MICROS,
            "{writes} batched writes cannot drain inside the 5s \
             SEAL_ESCALATION_SHUTDOWN_BUDGET_SECS at a degraded 10ms/write. Raise the \
             budget in main.rs (and the systemd TimeoutStopSec the guard derives from it), \
             raise SEAL_ESCALATION_BATCH, or lower the depth."
        );
        let bytes = SEAL_ESCALATION_QUEUE_DEPTH * crate::seal_spill::SEAL_SPILL_RECORD_SIZE;
        let micros = bytes * 1_000 / (DEGRADED_BYTES_PER_SEC / 1_000);
        assert!(
            micros < BUDGET_MICROS,
            "{bytes} queued bytes cannot drain inside the 5s budget at a degraded 20 MB/s"
        );
        // Both degradations at once: every write pays the slow syscall AND
        // the slow device. ~2.2 s + ~1.4 s = ~3.6 s, still inside 5 s.
        assert!(
            writes * DEGRADED_WRITE_MICROS + micros < BUDGET_MICROS,
            "the combined slow-syscall + slow-device model does not fit the 5s budget"
        );
    }

    /// Reads every record of every `.bin` file in `dir`, in name order.
    fn read_spill_records(
        dir: &std::path::Path,
    ) -> Vec<(String, crate::seal_spill::SerializedSeal)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .expect("spill dir readable")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("bin"))
            .collect();
        files.sort();
        let mut out = Vec::new();
        for path in files {
            let bytes = std::fs::read(&path).expect("spill file readable");
            assert_eq!(
                bytes.len() % crate::seal_spill::SEAL_SPILL_RECORD_SIZE,
                0,
                "a batched write must never leave a torn record"
            );
            let name = path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned();
            for chunk in bytes.chunks(crate::seal_spill::SEAL_SPILL_RECORD_SIZE) {
                let seal = crate::seal_spill::SerializedSeal::from_bytes(chunk)
                    .expect("every batched record decodes");
                out.push((name.clone(), seal));
            }
        }
        out
    }

    #[test]
    fn the_escalation_thread_batches_a_burst_and_writes_every_record_in_order() {
        // Audit PR15: more than four batches' worth, queued before the thread
        // runs, so the thread really takes them SEAL_ESCALATION_BATCH at a time.
        let (spill, dlq) = temp_pair("escalate-batched-burst");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();

        let total = SEAL_ESCALATION_BATCH * 4 + 7;
        let now = jan1_noon_utc();
        for i in 0..total {
            assert_eq!(
                overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i as u32, 101.5), now),
                OverflowOutcome::Queued
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let summary = sink.run(|_| {});

        // Audit PR40c: prove the batching itself, not only where the records
        // landed. Everything was queued before the thread ran, so it must take
        // four full batches and one of seven, and make exactly one spill write
        // per batch. A per-record writer would report `total` writes here.
        assert_eq!(
            summary,
            SealEscalationRunSummary {
                batches: 5,
                records: total,
                spill_writes: 5,
                syncs: summary.syncs,
            },
            "a queued burst must be written SEAL_ESCALATION_BATCH records per write"
        );
        // Audit PR40c-f: `spill_writes` is counted by this thread per call it
        // makes; the spill counts at the disk call itself, so a spill that
        // wrote each record separately would show `total` here.
        assert_eq!(
            overflow.spill.disk_writes_for_test(),
            5,
            "each batch must reach the disk in exactly one write"
        );
        // PR17: the last batch (7 records) empties the queue, so it is always
        // synced; a full batch is synced only once a second has passed, which
        // depends on the disk, so only the bounds are pinned.
        assert!(
            (1..=summary.batches).contains(&summary.syncs),
            "the burst must be synced at least once and at most once per batch, got {}",
            summary.syncs
        );

        let records = read_spill_records(&spill);
        assert_eq!(
            records.len(),
            total,
            "every queued seal must land exactly once"
        );
        for (i, (_, seal)) in records.iter().enumerate() {
            assert_eq!(
                seal.bucket_start_ist_secs,
                34_200 + i as u32,
                "records must land in the order they were queued"
            );
        }
        cleanup(&spill, &dlq);
    }

    #[test]
    fn the_escalation_thread_writes_a_lone_refusal_at_once_as_its_own_batch() {
        // Audit PR40c: the thread never waits for company. A seal that
        // arrives alone is one batch and one write, and a second one that
        // arrives after the thread has written the first is another.
        let (spill, dlq) = temp_pair("escalate-lone-refusal");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();
        let pending = sink.pending_count();
        let thread = std::thread::spawn(move || sink.run(|_| {}));

        let now = jan1_noon_utc();
        for i in 0..2u32 {
            assert_eq!(
                overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i, 101.5), now),
                OverflowOutcome::Queued
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while pending.load(std::sync::atomic::Ordering::Acquire) != 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the thread never wrote a lone seal"
                );
                std::thread::yield_now();
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let summary = thread.join().expect("escalation thread must not panic");
        assert_eq!(
            summary,
            SealEscalationRunSummary {
                batches: 2,
                records: 2,
                spill_writes: 2,
                syncs: 2,
            }
        );
        assert_eq!(read_spill_records(&spill).len(), 2);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_batch_that_straddles_ist_midnight_files_each_record_under_its_own_day() {
        let (spill, dlq) = temp_pair("escalate-batch-midnight");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();

        // IST midnight of 2026-01-02 is 18:30 UTC on 2026-01-01.
        let midnight = chrono::Utc
            .with_ymd_and_hms(2026, 1, 1, 18, 30, 0)
            .single()
            .expect("valid")
            .timestamp();
        for i in 0..3u32 {
            let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 100 + i, 1.0), midnight - 1);
        }
        for i in 0..5u32 {
            let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 200 + i, 1.0), midnight);
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let summary = sink.run(|_| {});
        assert_eq!(
            (summary.batches, summary.spill_writes),
            (1, 2),
            "one batch across midnight is two writes, one per day's file"
        );

        let records = read_spill_records(&spill);
        let day1 = records
            .iter()
            .filter(|(n, _)| n.contains("2026-01-01"))
            .count();
        let day2 = records
            .iter()
            .filter(|(n, _)| n.contains("2026-01-02"))
            .count();
        assert_eq!((day1, day2), (3, 5), "one batch, two days, two files");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_failed_batch_write_falls_back_to_the_dlq_record_by_record() {
        // The spill tier is dead (a plain file where its directory belongs),
        // the DLQ is fine: every record of the batch must reach the DLQ and
        // none may be reported lost.
        let (spill, dlq) = temp_pair("escalate-batch-fallback");
        let _ = std::fs::remove_dir_all(&spill);
        std::fs::write(&spill, b"not a directory").expect("write blocker");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let stop = sink.stop_flag();

        let now = jan1_noon_utc();
        for i in 0..10u32 {
            let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i, 101.5), now);
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&lost);
        sink.run(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

        assert_eq!(lost.load(std::sync::atomic::Ordering::Relaxed), 0);
        let lines: usize = std::fs::read_dir(&dlq)
            .expect("dlq dir readable")
            .filter_map(Result::ok)
            .map(|e| {
                std::fs::read_to_string(e.path())
                    .unwrap_or_default()
                    .lines()
                    .count()
            })
            .sum();
        assert_eq!(
            lines, 10,
            "every record of the failed batch must reach the DLQ"
        );
        let _ = std::fs::remove_file(&spill);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn run_one_cycle_with_replay_never_replays_while_the_database_cannot_flush() {
        // The test writer is permanently disconnected, so every live flush
        // fails: the health gate can never open and the spilled seals must
        // stay exactly where they are, however long the loop runs.
        let (spill, dlq) = temp_pair("cycle-with-replay-unhealthy");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let t0 = jan1_noon_utc();
        for i in 0..3u32 {
            tx.try_send(mk_seal(
                13,
                0,
                TfIndex::M1,
                1_716_023_700 + i,
                100.0 + f64::from(i),
            ))
            .expect("try_send");
        }
        let (cycle, replay) = runner.run_one_cycle_with_replay(t0);
        assert_eq!(cycle.drain.rescued_to_spill, 3, "{cycle:?}");
        assert!(replay.is_idle());
        for step in 1..=20 {
            let (_, replay) = runner.run_one_cycle_with_replay(t0 + step * 60);
            assert!(replay.is_idle(), "no replay without a clean flush");
        }
        assert_eq!(
            read_spill_records(&spill).len(),
            3,
            "the spilled seals stay in the live file"
        );
        assert!(!spill.join("replaying").exists());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn seal_flush_due_flushes_on_size_a_new_second_or_the_first_seal() {
        let t = 1_800_000_000;
        assert!(
            seal_flush_due(1, None, t),
            "the first seal after start flushes at once"
        );
        assert!(!seal_flush_due(1, Some(t), t), "same second: held");
        assert!(!seal_flush_due(SEAL_FLUSH_MIN_SEALS - 1, Some(t), t));
        assert!(
            seal_flush_due(SEAL_FLUSH_MIN_SEALS, Some(t), t),
            "a burst never waits"
        );
        assert!(seal_flush_due(1, Some(t), t + 1), "a new second flushes");
        assert!(
            seal_flush_due(1, Some(t), t - 5),
            "a clock stepped back flushes"
        );
    }

    /// Regression (2026-10-21, `candles_15m` 1,351 transactions behind): the
    /// live cycle flushed every 100 ms. Now seals that arrive in the same
    /// second as a flush wait in the ring (still counted unwritten) and go
    /// together in the next second.
    #[test]
    fn test_regression_live_cycle_holds_seals_until_the_next_second() {
        let (spill, dlq) = temp_pair("cycle-paced-hold");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let t0 = jan1_noon_utc();
        let send = |n: u32, base: u32| {
            for i in 0..n {
                tx.try_send(mk_seal(
                    13,
                    0,
                    TfIndex::M15,
                    1_716_023_700 + base + i,
                    100.0,
                ))
                .expect("try_send");
            }
        };
        send(2, 0);
        let (first, _) = runner.run_one_cycle_with_replay(t0);
        assert_eq!(
            first.drain.ring_seals_popped, 2,
            "the first seal flushes at once"
        );
        send(2, 10);
        let (held, _) = runner.run_one_cycle_with_replay(t0);
        assert_eq!(
            held.drain.ring_seals_popped, 0,
            "same second: held, not flushed"
        );
        assert_eq!(held.submitted_from_mpsc, 2, "but moved into the ring");
        assert!(
            runner.unwritten_seals() >= 2,
            "held seals still count as unwritten"
        );
        let (later, _) = runner.run_one_cycle_with_replay(t0 + 1);
        assert_eq!(
            later.drain.ring_seals_popped, 2,
            "the next second they go together"
        );
        // The shutdown drain never holds.
        send(1, 20);
        let forced = runner.run_one_cycle(t0 + 1);
        assert_eq!(
            forced.drain.ring_seals_popped, 1,
            "run_one_cycle always flushes"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn the_pending_count_tracks_queued_seals_until_the_thread_writes_them() {
        let (spill, dlq) = temp_pair("escalate-pending-count");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let pending = sink.pending_count();
        let stop = sink.stop_flag();
        let now = jan1_noon_utc();
        for i in 0..10u32 {
            let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 34_200 + i, 1.0), now);
        }
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 10);
        stop.store(true, std::sync::atomic::Ordering::Release);
        sink.run(|_| {});
        assert_eq!(
            pending.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "every written seal must leave the pending count"
        );
        // A refused send never counts: the queue is gone, so this goes inline.
        let _ = overflow.escalate(&mk_seal(13, 0, TfIndex::M1, 99, 1.0), now);
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn the_queue_holds_one_whole_close_burst() {
        // Audit PR15: the queue is sized to the one burst that can fill the
        // seal channel in front of it, so every refusal of that burst is
        // queued instead of written on the frame drain.
        assert_eq!(
            SEAL_ESCALATION_QUEUE_DEPTH,
            tickvault_trading::candles::SEAL_BUFFER_CAPACITY
        );
        assert!(SEAL_ESCALATION_QUEUE_DEPTH >= SEAL_MPSC_CAPACITY);
    }

    // -----------------------------------------------------------------------
    // Outage and recovery against a real writer (audit PR40c)
    // -----------------------------------------------------------------------

    /// A stand-in for QuestDB's ILP-over-HTTP endpoint. While `outage` is set
    /// it answers every write with 503, so the real writer's flush fails the
    /// way it does when the database is down. Otherwise it answers 204 and
    /// keeps the rows it acknowledged: only rows the database said it took
    /// count as written.
    struct FakeIlpServer {
        port: u16,
        outage: std::sync::Arc<std::sync::atomic::AtomicBool>,
        acked_rows: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    fn spawn_fake_ilp_server() -> FakeIlpServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake ILP server");
        let port = listener.local_addr().expect("local addr").port();
        let outage = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acked_rows = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (thread_outage, thread_rows) = (
            std::sync::Arc::clone(&outage),
            std::sync::Arc::clone(&acked_rows),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let outage = std::sync::Arc::clone(&thread_outage);
                let rows = std::sync::Arc::clone(&thread_rows);
                std::thread::spawn(move || serve_fake_ilp_connection(stream, &outage, &rows));
            }
        });
        FakeIlpServer {
            port,
            outage,
            acked_rows,
        }
    }

    /// One keep-alive connection: read each request (fixed length or
    /// chunked body), answer it, and record the body's rows on a 204.
    fn serve_fake_ilp_connection(
        mut stream: std::net::TcpStream,
        outage: &std::sync::atomic::AtomicBool,
        rows: &std::sync::Mutex<Vec<String>>,
    ) {
        use std::io::{BufRead, Read, Write};
        let Ok(read_half) = stream.try_clone() else {
            return;
        };
        let mut reader = std::io::BufReader::new(read_half);
        loop {
            let mut content_length = 0usize;
            let mut chunked = false;
            let mut expect_continue = false;
            let mut saw_request_line = false;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let line = line.trim_end();
                if line.is_empty() {
                    if saw_request_line {
                        break;
                    }
                    continue;
                }
                saw_request_line = true;
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                } else if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                    chunked = true;
                } else if lower.starts_with("expect:") && lower.contains("100-continue") {
                    expect_continue = true;
                }
            }
            if expect_continue {
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
            let mut body = Vec::new();
            if chunked {
                loop {
                    let mut size_line = String::new();
                    if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let size = usize::from_str_radix(
                        size_line.trim().split(';').next().unwrap_or("0"),
                        16,
                    )
                    .unwrap_or(0);
                    let mut chunk = vec![0u8; size + 2];
                    if reader.read_exact(&mut chunk).is_err() {
                        return;
                    }
                    if size == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..size]);
                }
            } else {
                body.resize(content_length, 0);
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
            }
            let response: &[u8] = if outage.load(std::sync::atomic::Ordering::Acquire) {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
            } else {
                if let Ok(mut acked) = rows.lock() {
                    acked.extend(
                        String::from_utf8_lossy(&body)
                            .lines()
                            .filter(|l| !l.is_empty())
                            .map(str::to_string),
                    );
                }
                b"HTTP/1.1 204 No Content\r\n\r\n"
            };
            if stream.write_all(response).is_err() {
                return;
            }
        }
    }

    /// IST-epoch seconds of 09:30:00 on Thursday 2026-09-24, inside the
    /// session window the writer enforces.
    fn session_bucket(offset_secs: u32) -> u32 {
        let base = chrono::NaiveDate::from_ymd_opt(2026, 9, 24)
            .and_then(|d| d.and_hms_opt(9, 30, 0))
            .expect("valid IST time")
            .and_utc()
            .timestamp();
        u32::try_from(base).expect("fits u32") + offset_secs
    }

    static PR40C_TABLES_KEYED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    #[test]
    fn chaos_a_database_outage_spills_every_seal_and_recovery_replays_each_once() {
        let fake = spawn_fake_ilp_server();
        let down = |yes: bool| fake.outage.store(yes, std::sync::atomic::Ordering::Release);
        down(true);
        assert_an_outage_spills_and_replays_each_seal_once(
            "chaos-outage-recovery",
            fake.port,
            12,
            || down(false),
            || fake.acked_rows.lock().expect("rows").clone(),
        );
    }

    /// 2026-12-24: the same outage and recovery against a database that breaks
    /// in the middle of a write instead of answering 503. `outage_cycles` is
    /// small where the database freezes: one refused flush then costs the
    /// writer four tries of 5 s each.
    fn assert_a_broken_write_loses_no_seal(
        fault: crate::faulty_questdb::Fault,
        outage_cycles: usize,
    ) {
        let broken = crate::faulty_questdb::FaultyQuestDb::start(fault);
        assert_an_outage_spills_and_replays_each_seal_once(
            &format!("chaos-{fault:?}"),
            broken.port(),
            outage_cycles,
            || broken.heal(),
            || {
                broken
                    .acked()
                    .iter()
                    .flat_map(|body| {
                        String::from_utf8_lossy(body)
                            .lines()
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .collect()
            },
        );
        assert!(
            broken.faults_met() >= outage_cycles,
            "{fault:?}: every outage flush must have met the fault"
        );
    }

    #[test]
    fn chaos_a_database_frozen_after_reading_the_candles_loses_no_seal() {
        assert_a_broken_write_loses_no_seal(crate::faulty_questdb::Fault::FreezeAfterBody, 1);
    }

    #[test]
    fn chaos_a_database_frozen_halfway_through_the_candles_loses_no_seal() {
        assert_a_broken_write_loses_no_seal(crate::faulty_questdb::Fault::FreezeMidBody, 1);
    }

    #[test]
    fn chaos_a_connection_cut_halfway_through_the_candles_loses_no_seal() {
        assert_a_broken_write_loses_no_seal(crate::faulty_questdb::Fault::CutMidBody, 6);
    }

    /// Runs `outage_cycles` flushes against a database at `port` that is
    /// already failing, calls `recover`, and checks every seal is
    /// acknowledged exactly once in `acked_rows`.
    fn assert_an_outage_spills_and_replays_each_seal_once(
        tag: &str,
        port: u16,
        outage_cycles: usize,
        recover: impl Fn(),
        acked_rows: impl Fn() -> Vec<String>,
    ) {
        // Audit PR40c: the replay tests use a fake sink, so none of them
        // proves the REAL writer puts spilled seals back in the database. Here
        // the real `ShadowCandleWriter` speaks real ILP over HTTP to a fake
        // endpoint that goes down and comes back:
        //   1. outage: every flush is refused, so every seal goes to the spill;
        //   2. recovery: live seals flush again, the health gate opens after
        //      sixty clean seconds, and the mid-session replay re-sends the
        //      spilled seals through the same writer;
        //   3. every seal, live or spilled, is acknowledged EXACTLY once and
        //      the spill ends empty with its file archived.
        let config = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        let writer = ShadowCandleWriter::new(&config)
            .expect("writer builds")
            .with_keyed_for_test(&PR40C_TABLES_KEYED);
        let (spill, dlq) = temp_pair(tag);
        let mut runner =
            SealWriterRunner::with_writer_for_test(writer, spill.clone(), dlq.clone(), 64, 64, 64);
        let tx = runner.sender();
        let mut now = jan1_noon_utc();
        let mut expected: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
        let mut next_offset = 0u32;
        let mut send = |count: u32, expected: &mut std::collections::BTreeSet<i64>| {
            for _ in 0..count {
                let bucket = session_bucket(next_offset);
                next_offset += 1;
                tx.try_send(mk_seal(13, 0, TfIndex::M1, bucket, 101.5))
                    .expect("channel has room");
                expected.insert(i64::from(bucket) * 1_000_000_000);
            }
        };

        // 1. Outage.
        const OUTAGE_SEALS_PER_CYCLE: u32 = 50;
        let mut spilled = 0usize;
        let mut to_dlq = 0usize;
        for _ in 0..outage_cycles {
            send(OUTAGE_SEALS_PER_CYCLE, &mut expected);
            let (cycle, replay) = runner.run_one_cycle_with_replay(now);
            assert!(!cycle.drain.flushed_ok, "the database is down");
            assert!(replay.is_idle(), "nothing replays into a failing database");
            spilled += cycle.drain.rescued_to_spill;
            to_dlq += cycle.drain.rescued_to_dlq;
            now += 1;
        }
        let outage_seals = outage_cycles * OUTAGE_SEALS_PER_CYCLE as usize;
        assert_eq!(
            spilled, outage_seals,
            "every refused seal went to the spill ({to_dlq} went to the DLQ instead: the \
             spill refuses below SEAL_ESCALATION_MIN_FREE_BYTES of free disk)"
        );
        assert!(
            acked_rows().is_empty(),
            "nothing was acknowledged during the outage"
        );

        // 2. Recovery: one live seal a second until the spill is drained.
        recover();
        let mut reingested = 0usize;
        let mut archived = 0usize;
        for _ in 0..600 {
            send(1, &mut expected);
            let (cycle, replay) = runner.run_one_cycle_with_replay(now);
            assert!(cycle.drain.flushed_ok, "the database is back");
            reingested += replay.seals_reingested;
            archived += replay.files_archived;
            now += 1;
            if reingested == outage_seals && archived >= 1 {
                break;
            }
        }
        assert_eq!(
            reingested, outage_seals,
            "the replay re-sent every spilled seal"
        );
        assert!(archived >= 1, "the replayed file was archived");
        let live_left = std::fs::read_dir(&spill)
            .expect("spill dir")
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("bin"))
            .count();
        assert_eq!(live_left, 0, "no spill file is left to replay");

        // 3. Exactly once.
        let acked = acked_rows();
        let mut seen: std::collections::BTreeMap<i64, usize> = std::collections::BTreeMap::new();
        for row in &acked {
            let ts: i64 = row
                .rsplit(' ')
                .next()
                .and_then(|t| t.parse().ok())
                .expect("every ILP row ends with its timestamp");
            *seen.entry(ts).or_default() += 1;
        }
        let twice: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
        assert!(
            twice.is_empty(),
            "rows acknowledged more than once: {twice:?}"
        );
        let got: std::collections::BTreeSet<i64> = seen.keys().copied().collect();
        assert_eq!(got, expected, "every seal acknowledged, none invented");
        cleanup(&spill, &dlq);
    }

    /// Regression (2026-12-24): with live seals arriving in every cycle the
    /// paced ring is empty once a second, and the replay took one step of 512
    /// then, a tenth of the documented ~5,000 a second.
    #[test]
    fn test_regression_replay_keeps_its_rate_while_live_seals_are_held() {
        const STEP: usize = crate::seal_writer_task::SEAL_REPLAY_SEALS_PER_CYCLE;
        const SECONDS: usize = 5;
        const SPILLED: u32 = 6_000;
        let fake = spawn_fake_ilp_server();
        let config = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: fake.port,
            pg_port: 1,
            ilp_port: 1,
        };
        let writer = ShadowCandleWriter::new(&config)
            .expect("writer builds")
            .with_keyed_for_test(&PR40C_TABLES_KEYED);
        let (spill, dlq) = temp_pair("replay-rate-held");
        let mut runner = SealWriterRunner::with_writer_for_test(
            writer,
            spill.clone(),
            dlq.clone(),
            8_192,
            8_192,
            8_192,
        )
        .with_replay_catch_up_budget_for_test(std::time::Duration::from_secs(60));
        let tx = runner.sender();
        let mut now = jan1_noon_utc();
        let mut next_offset = 0u32;
        let mut send = |count: u32| {
            for _ in 0..count {
                let bucket = session_bucket(next_offset);
                next_offset += 1;
                tx.try_send(mk_seal(13, 0, TfIndex::M1, bucket, 101.5))
                    .expect("channel has room");
            }
        };

        // One refused flush puts the backlog in the spill.
        fake.outage
            .store(true, std::sync::atomic::Ordering::Release);
        send(SPILLED);
        let (cycle, _) = runner.run_one_cycle_with_replay(now);
        assert_eq!(cycle.drain.rescued_to_spill, SPILLED as usize);
        fake.outage
            .store(false, std::sync::atomic::Ordering::Release);

        // One flush a second until the health gate opens.
        let mut reingested = 0usize;
        for _ in 0..120 {
            now += 1;
            send(1);
            reingested = runner.run_one_cycle_with_replay(now).1.seals_reingested;
            if reingested > 0 {
                break;
            }
        }
        assert_eq!(reingested, STEP, "nothing was held yet: one step");

        // Ten cycles a second, a live seal in each. The first cycle of a
        // second flushes and replays; the other nine hold their seal.
        let mut in_window = 0usize;
        for _ in 0..=SECONDS {
            now += 1;
            for tick in 0..10 {
                send(1);
                let (cycle, replay) = runner.run_one_cycle_with_replay(now);
                assert!(replay.seals_reingested <= SEAL_REPLAY_MAX_STEPS_PER_CYCLE * STEP);
                if tick > 0 {
                    assert_eq!(cycle.drain.ring_seals_popped, 0, "held");
                    assert_eq!(replay.seals_reingested, 0, "live first");
                }
                in_window += replay.seals_reingested;
            }
        }
        assert!(
            in_window > (SECONDS + 1) * STEP,
            "{in_window} seals in {} s: the held cycles' steps were lost",
            SECONDS + 1
        );
        cleanup(&spill, &dlq);
    }

    /// Companion to `test_regression_replay_keeps_its_rate_while_live_seals_are_held`:
    /// verifies the production default stays strictly 100 ms and a zero catch-up
    /// budget deterministically caps owed catch-up to 1 replay step per cycle.
    #[test]
    fn test_replay_catch_up_budget_zero_caps_catch_up_to_one_step() {
        const STEP: usize = crate::seal_writer_task::SEAL_REPLAY_SEALS_PER_CYCLE;
        const SPILLED: u32 = 6_000;
        assert_eq!(
            SEAL_REPLAY_CATCH_UP_BUDGET,
            std::time::Duration::from_millis(100),
            "production default must stay strictly 100 ms"
        );
        let fake = spawn_fake_ilp_server();
        let config = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: fake.port,
            pg_port: 1,
            ilp_port: 1,
        };
        let writer = ShadowCandleWriter::new(&config)
            .expect("writer builds")
            .with_keyed_for_test(&PR40C_TABLES_KEYED);
        let (spill, dlq) = temp_pair("replay-budget-zero");
        let default_runner = SealWriterRunner::with_writer_for_test(
            writer,
            spill.clone(),
            dlq.clone(),
            8_192,
            8_192,
            8_192,
        );
        assert_eq!(
            default_runner.replay_catch_up_budget, SEAL_REPLAY_CATCH_UP_BUDGET,
            "runner must default to SEAL_REPLAY_CATCH_UP_BUDGET"
        );
        let mut runner =
            default_runner.with_replay_catch_up_budget_for_test(std::time::Duration::ZERO);
        let tx = runner.sender();
        let mut now = jan1_noon_utc();
        let mut next_offset = 0u32;
        let mut send = |count: u32| {
            for _ in 0..count {
                let bucket = session_bucket(next_offset);
                next_offset += 1;
                tx.try_send(mk_seal(13, 0, TfIndex::M1, bucket, 101.5))
                    .expect("channel has room");
            }
        };

        fake.outage
            .store(true, std::sync::atomic::Ordering::Release);
        send(SPILLED);
        let (cycle, _) = runner.run_one_cycle_with_replay(now);
        assert_eq!(cycle.drain.rescued_to_spill, SPILLED as usize);
        fake.outage
            .store(false, std::sync::atomic::Ordering::Release);

        let mut reingested = 0usize;
        for _ in 0..120 {
            now += 1;
            send(1);
            reingested = runner.run_one_cycle_with_replay(now).1.seals_reingested;
            if reingested > 0 {
                break;
            }
        }
        assert_eq!(reingested, STEP, "gate opened with 1 step");

        // Accumulate 9 owed steps during held ticks of this second.
        for _ in 1..10 {
            send(1);
            let (cycle, replay) = runner.run_one_cycle_with_replay(now);
            assert_eq!(cycle.drain.ring_seals_popped, 0, "held");
            assert_eq!(replay.seals_reingested, 0, "live first");
        }
        assert_eq!(runner.replay_steps_owed, 9);

        // Next second flushes and replays: with Duration::ZERO catch-up budget,
        // `started.elapsed() < Duration::ZERO` is always false, capping replay
        // strictly to the 1 primary step.
        now += 1;
        send(1);
        let (_, replay) = runner.run_one_cycle_with_replay(now);
        assert_eq!(
            replay.seals_reingested, STEP,
            "zero catch-up budget must cap replay to 1 step even with 9 steps owed"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_try_run_non_blocking_cycle_with_replay_handles_idle_paced_and_blocking() {
        let (spill, dlq) = temp_pair("fast-cycle-non-blocking");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let now = jan1_noon_utc();

        // Prime probe state once so replay has observed the current probe.
        let _ = runner.run_one_cycle_with_replay(now);

        // Completely idle + unhealthy replay: provably non-blocking.
        match runner.try_run_non_blocking_cycle_with_replay(now) {
            FastCycleOutcome::Done(cycle, replay) => {
                assert!(cycle.is_idle());
                assert!(replay.is_idle());
            }
            FastCycleOutcome::NeedsBlocking(_) => {
                panic!("idle unhealthy runner with no pending sync must take non-blocking path");
            }
        }

        // Idle runner with replay distrust pending (`step_may_block(probe, true, ..)` == true)
        // must hand off to block_in_place so the replay step can distrust commits.
        let current_probe = crate::seal_writer_task::ReplayProbe::current();
        let changed_probe = crate::seal_writer_task::ReplayProbe {
            suspect: !current_probe.suspect,
            suspect_episodes: current_probe.suspect_episodes.wrapping_add(1),
            ..current_probe
        };
        runner.replay.observe_probe(changed_probe, now);
        assert!(
            matches!(
                runner.try_run_non_blocking_cycle_with_replay(now),
                FastCycleOutcome::NeedsBlocking(_)
            ),
            "idle runner with blocking replay step must require block_in_place"
        );
        // Clear distrust_pending via a blocking cycle while still idle.
        let _ = runner.run_one_cycle_with_replay(now);

        // First flush of the second with a seal in channel: flush IS due -> NeedsBlocking.
        tx.try_send(mk_seal(13, 0, TfIndex::M1, session_bucket(0), 100.0))
            .expect("send");
        assert!(
            matches!(
                runner.try_run_non_blocking_cycle_with_replay(now),
                FastCycleOutcome::NeedsBlocking(_)
            ),
            "flush-due cycle with queued seal must run via block_in_place"
        );

        // Run the blocking cycle so `last_live_flush = Some(now)` and sync completes.
        let _ = runner.run_one_cycle_with_replay(now);
        assert!(!runner.pipeline.has_pending_sync());

        // Same second, small batch (< ring_capacity - 1 and < SEAL_FLUSH_MIN_SEALS):
        // paced hold drains channel into ring purely in memory.
        tx.try_send(mk_seal(13, 0, TfIndex::M1, session_bucket(1), 101.0))
            .expect("send");
        tx.try_send(mk_seal(13, 0, TfIndex::M1, session_bucket(2), 102.0))
            .expect("send");
        match runner.try_run_non_blocking_cycle_with_replay(now) {
            FastCycleOutcome::Done(cycle, replay) => {
                assert_eq!(cycle.submitted_from_mpsc, 2);
                assert_eq!(cycle.mpsc_submit_buffered, 2);
                assert_eq!(cycle.drain.ring_seals_popped, 0, "held by pacing");
                assert!(replay.is_idle());
                assert_eq!(runner.ring_len(), 2);
            }
            FastCycleOutcome::NeedsBlocking(_) => {
                panic!("paced hold well below ring capacity must take non-blocking path");
            }
        }

        // Paced hold with replay distrust pending (`step_may_block(probe, false, ..)` == true)
        // must hand off to block_in_place even while seals are held below cap.
        runner.replay.observe_probe(changed_probe, now);
        assert!(
            matches!(
                runner.try_run_non_blocking_cycle_with_replay(now),
                FastCycleOutcome::NeedsBlocking(_)
            ),
            "paced hold with replay distrust pending must require block_in_place"
        );
        // Clear distrust_pending during the same second (seals stay held in ring).
        let _ = runner.run_one_cycle_with_replay(now);
        assert_eq!(runner.ring_len(), 2);

        // Queue enough seals in the same second to fill the ring to `max_non_blocking` (15)
        // with one seal still waiting in the channel -> hands off partial outcome to block_in_place.
        for i in 0..14u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, session_bucket(10 + i), 105.0))
                .expect("send burst");
        }
        match runner.try_run_non_blocking_cycle_with_replay(now) {
            FastCycleOutcome::NeedsBlocking(partial) => {
                assert_eq!(partial.submitted_from_mpsc, 13);
                assert_eq!(partial.mpsc_submit_buffered, 13);
                assert_eq!(runner.ring_len(), 15);
                assert_eq!(runner.queued_seals(), 1);
            }
            FastCycleOutcome::Done(_, _) => {
                panic!("burst reaching max_non_blocking with more queued must require blocking");
            }
        }

        // Next second with seals held in ring: flush IS due -> NeedsBlocking.
        assert!(
            matches!(
                runner.try_run_non_blocking_cycle_with_replay(now + 1),
                FastCycleOutcome::NeedsBlocking(_)
            ),
            "next-second flush with seals in ring must require blocking"
        );

        // Pending spill sync must conservatively require blocking even when idle.
        let _ = runner.run_one_cycle_with_replay(now + 1);
        let rec = crate::seal_spill::SerializedSeal::from(&mk_seal(
            13,
            0,
            TfIndex::M1,
            session_bucket(3),
            103.0,
        ));
        runner.spill.append_seal(&rec, now + 1).expect("spill");
        assert!(
            matches!(
                runner.try_run_non_blocking_cycle_with_replay(now + 1),
                FastCycleOutcome::NeedsBlocking(_)
            ),
            "pending spill sync must force block_in_place"
        );
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // Z6 — an older copy never lands after a fuller one committed live
    // -----------------------------------------------------------------------

    /// One copy of the same 1-minute bar with `ticks` ticks.
    fn z6_copy(ticks: u32) -> BufferedSeal {
        // A real day: the candle writer leaves out a bar of any other date.
        let mut seal = mk_seal(13, 2, TfIndex::M1, session_bucket(0), 99.0);
        seal.state.tick_count = ticks;
        seal
    }

    /// Point the spill directory at a regular file so every spill write
    /// fails, as on a dead disk.
    fn z6_block_spill(spill: &std::path::Path) {
        let _ = std::fs::remove_dir_all(spill);
        std::fs::write(spill, b"not a directory").expect("block the spill dir");
    }

    fn z6_unblock_spill(spill: &std::path::Path) {
        std::fs::remove_file(spill).expect("unblock");
        std::fs::create_dir_all(spill).expect("spill dir");
    }

    /// A spill file the boot drain could not send is known to the ledger
    /// before the first live flush, so a fuller live commit outlives it.
    #[test]
    fn test_boot_drain_tells_the_ledger_what_it_left_staged() {
        let (spill, dlq) = temp_pair("boot-left-staged");
        let now = jan1_noon_utc();
        SealSpillWriter::with_spill_dir_for_test(spill.clone())
            .append_seal(&crate::seal_spill::SerializedSeal::from(&z6_copy(4)), now)
            .expect("spill by the previous process");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        assert_eq!(runner.boot_drain().files_left_pending, 1);
        assert_eq!(runner.pipeline.note_live_commits(&[z6_copy(5)], now), 1);
        assert!(runner.spill.replay_is_superseded(&z6_copy(4)));
        cleanup(&spill, &dlq);
    }

    /// Path B: the original is still in the escalation queue when its amend
    /// commits live. The old ledger had nothing on disk to compare with, so
    /// the escalation thread then wrote the original into the spill, and the
    /// next replay put it over the amend.
    #[test]
    fn test_regression_z6_original_in_escalation_queue_is_not_written_after_live_amend() {
        let (spill, dlq) = temp_pair("z6-path-b");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let now = jan1_noon_utc();

        assert_eq!(overflow.escalate(&z6_copy(4), now), OverflowOutcome::Queued);
        assert_eq!(
            runner.unwritten_seals(),
            1,
            "the runner and the spill share one queue count"
        );
        // The amend commits live while the original waits in the queue.
        assert_eq!(runner.pipeline.note_live_commits(&[z6_copy(5)], now), 0);

        drop(overflow);
        let summary = sink.run(|_| panic!("no seal may be lost"));
        assert_eq!(summary.records, 1);
        assert_eq!(runner.unwritten_seals(), 0);
        let on_disk = runner.spill.read_all(now).expect("read spill");
        assert!(
            on_disk.iter().all(|seal| seal.tick_count >= 5),
            "the queued original reached the spill after its amend committed: {on_disk:?}"
        );
        cleanup(&spill, &dlq);
    }

    /// Path C, inline: the original went to the dead-letter file (the spill
    /// was down). The old ledger never saw dead-letter writes, so the amend
    /// committed later was not mirrored and the boot drain, reading the
    /// dead-letter file, ended on the original.
    #[test]
    fn test_regression_z6_dead_lettered_original_mirrors_live_amend() {
        let (spill, dlq) = temp_pair("z6-path-c-inline");
        z6_block_spill(&spill);
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let overflow = runner.overflow();
        let now = jan1_noon_utc();
        assert_eq!(
            overflow.escalate(&z6_copy(4), now),
            OverflowOutcome::DlqWritten
        );

        z6_unblock_spill(&spill);
        assert_eq!(runner.pipeline.note_live_commits(&[z6_copy(5)], now), 1);
        let on_disk = runner.spill.read_all(now).expect("read spill");
        assert_eq!(on_disk.len(), 1);
        assert_eq!(
            on_disk[0].tick_count, 5,
            "the amend is on disk for the boot drain"
        );
        cleanup(&spill, &dlq);
    }

    /// Path C through the escalation thread: a batch the spill refuses goes
    /// to the dead-letter file record by record, and each is recorded.
    #[test]
    fn test_regression_z6_escalation_thread_dead_letter_mirrors_live_amend() {
        let (spill, dlq) = temp_pair("z6-path-c-thread");
        z6_block_spill(&spill);
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        let now = jan1_noon_utc();
        assert_eq!(overflow.escalate(&z6_copy(4), now), OverflowOutcome::Queued);
        drop(overflow);
        sink.run(|_| panic!("the dead-letter file is writable"));
        assert_eq!(runner.unwritten_seals(), 0);

        z6_unblock_spill(&spill);
        assert_eq!(runner.pipeline.note_live_commits(&[z6_copy(5)], now), 1);
        let on_disk = runner.spill.read_all(now).expect("read spill");
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].tick_count, 5);
        cleanup(&spill, &dlq);
    }

    /// Audit PR L, L2: the shutdown drain's spill path takes the channel and
    /// the ring to disk through `rescue_ring`, and never flushes.
    #[test]
    fn test_rescue_held_to_spill_uses_rescue_ring_and_never_flushes() {
        let (spill, dlq) = temp_pair("rescue-held");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 2);
        let tx = runner.sender();
        for i in 0..5u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_767_225_600 + i * 60, 100.0))
                .expect("queued");
        }
        let outcome = runner.rescue_held_to_spill(jan1_noon_utc());
        assert_eq!(outcome.submitted_from_mpsc, 5);
        assert_eq!(
            outcome.drain.ring_seals_popped, 0,
            "nothing went to the writer"
        );
        assert!(!outcome.drain.flushed_ok);
        assert_eq!(
            outcome.drain.rescued_to_spill, 5,
            "all five spilled, not two"
        );
        assert_eq!(runner.unwritten_seals(), 0);
        assert_eq!(
            runner
                .spill
                .read_all(jan1_noon_utc())
                .expect("read spill")
                .len(),
            5
        );
        cleanup(&spill, &dlq);
    }

    /// A fixed 1 GiB free-space answer for an unshared escalator's floor,
    /// below the 4 GiB seal floor (audit PR L, L2).
    fn below_the_seal_floor(overflow: &mut SealOverflow) {
        std::sync::Arc::get_mut(&mut overflow.floor)
            .expect("the floor is not shared before split_escalation_offload")
            .set_free_probe_for_test(|_| Some(1024 * 1024 * 1024));
    }

    /// The escalator holds only each bar's own time, which jumps back and
    /// forth between timeframes. Timing the probe throttle by it probed the
    /// disk for nearly every refused seal.
    #[test]
    fn test_regression_alternating_bar_times_share_one_disk_probe() {
        static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let (spill, dlq) = temp_pair("floor-mono-throttle");
        let mut overflow = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill.clone(),
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );
        std::sync::Arc::get_mut(&mut overflow.floor)
            .expect("the floor is not shared yet")
            .set_free_probe_for_test(|_| {
                PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(1024 * 1024 * 1024)
            });
        let started = std::time::Instant::now();
        let now = jan1_noon_utc();
        for i in 0..100 {
            let bar_time = if i % 2 == 0 { now } else { now - 120 };
            assert_eq!(
                overflow.escalate(&mk_seal(21, 0, TfIndex::M1, 34_380, 12.0), bar_time),
                OverflowOutcome::Lost
            );
        }
        let allowed = 2 + started.elapsed().as_secs() / 5;
        let probes = PROBES.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            (1..=allowed).contains(&probes),
            "{probes} probes for one burst, at most {allowed} expected"
        );
        cleanup(&spill, &dlq);
    }

    /// Regression: 2026-10-26 (audit PR L, L2) — the producer-side
    /// escalator's inline cascade wrote the spill with no disk floor, unlike
    /// the writer pipeline. Bites: without the check this escalation returns
    /// `Spilled` and the spill holds the seal.
    #[test]
    fn test_regression_inline_escalation_refuses_below_the_seal_floor() {
        let (spill, dlq) = temp_pair("pr-l-inline-floor");
        let mut overflow = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill.clone(),
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );
        below_the_seal_floor(&mut overflow);
        let now = jan1_noon_utc();
        assert_eq!(
            overflow.escalate(&mk_seal(21, 0, TfIndex::M1, 34_380, 12.0), now),
            OverflowOutcome::Lost,
            "below the floor nothing is written and the seal is reported lost"
        );
        assert!(
            overflow.spill.read_all(now).expect("read spill").is_empty(),
            "the floor refuses before the spill"
        );
        assert!(
            std::fs::read_dir(&dlq).map_or(0, |d| d.count()) == 0,
            "and before the DLQ"
        );
        cleanup(&spill, &dlq);
    }

    /// Regression: 2026-10-26 (audit PR L, L2) — the escalation thread wrote
    /// each batch with no disk floor. Bites: without the check the batch is
    /// in the spill and `on_lost` is never called.
    #[test]
    fn test_regression_escalation_thread_refuses_below_the_seal_floor() {
        let (spill, dlq) = temp_pair("pr-l-thread-floor");
        let mut overflow = SealOverflow::new(
            std::sync::Arc::new(crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(
                spill.clone(),
            )),
            std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
                dlq.clone(),
            )),
        );
        below_the_seal_floor(&mut overflow);
        let sink = overflow.split_escalation_offload();
        let pending = sink.pending_count();
        let now = jan1_noon_utc();
        for i in 0..3u32 {
            assert_eq!(
                overflow.escalate(&mk_seal(21, 0, TfIndex::M1, 34_380 + i * 60, 12.0), now),
                OverflowOutcome::Queued
            );
        }
        let spill_writer = std::sync::Arc::clone(&overflow.spill);
        drop(overflow);
        let lost = std::sync::atomic::AtomicUsize::new(0);
        let lost_before = escalation_seals_lost();
        let _ = sink.run(|_| {
            lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(lost.into_inner(), 3, "each refused seal is reported lost");
        // At least: other tests in this process lose seals too.
        assert!(
            escalation_seals_lost() >= lost_before + 3,
            "the shutdown reads the loss from here"
        );
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(
            spill_writer.read_all(now).expect("read spill").is_empty(),
            "nothing was written below the floor"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_production_dlq_dir_resolves_non_empty_path() {
        let dir = production_dlq_dir();
        assert!(
            !dir.as_os_str().is_empty(),
            "production_dlq_dir must be non-empty"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wave42_chaos_h3_dlq_fallback_skips_superseded_seal() {
        use std::os::unix::fs::PermissionsExt;
        let (spill_dir, dlq_dir) = temp_pair("wave42-chaos-h3-dlq-superseded");
        let day1 = jan1_noon_utc();
        let day2 = day1 + 86_400;

        let spill = std::sync::Arc::new(
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill_dir.clone()),
        );
        let dlq = std::sync::Arc::new(crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(
            dlq_dir.clone(),
        ));

        // Spill already holds a fuller copy (tick_count = 10) for (13, 0, M1, 34_200).
        let mut fuller_bs = mk_seal(13, 0, TfIndex::M1, 34_200, 105.0);
        fuller_bs.state.tick_count = 10;
        let fuller = crate::seal_spill::SerializedSeal::from(&fuller_bs);
        spill.append_seal(&fuller, day1).expect("seed fuller copy");

        // Make spill_dir read-only so rotating to day2 fails append_seals.
        std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o555))
            .expect("chmod 555");

        let mut weaker_bs = mk_seal(13, 0, TfIndex::M1, 34_200, 101.0);
        weaker_bs.state.tick_count = 2;
        let weaker = crate::seal_spill::SerializedSeal::from(&weaker_bs);
        let unrelated =
            crate::seal_spill::SerializedSeal::from(&mk_seal(25, 0, TfIndex::M1, 34_260, 200.0));

        let mut overflow =
            SealOverflow::new(std::sync::Arc::clone(&spill), std::sync::Arc::clone(&dlq));
        let sink = overflow.split_escalation_offload();
        assert_eq!(overflow.escalate(&weaker_bs, day2), OverflowOutcome::Queued);
        assert_eq!(
            overflow.escalate(&mk_seal(25, 0, TfIndex::M1, 34_260, 200.0), day2),
            OverflowOutcome::Queued
        );
        drop(overflow);

        let _ = sink.run(|_| {});

        // Restore permissions before asserting / cleaning up.
        std::fs::set_permissions(&spill_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");

        assert!(spill.holds_a_fuller_copy(&weaker));
        let dlq_files: Vec<_> = std::fs::read_dir(&dlq_dir)
            .expect("read dlq dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "ndjson"))
            .collect();
        assert_eq!(
            dlq_files.len(),
            1,
            "one DLQ file written for unrelated seal"
        );
        let dlq_content = std::fs::read_to_string(&dlq_files[0]).expect("read dlq");
        let lines: Vec<&str> = dlq_content.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "Chaos H3: superseded seal must be skipped in DLQ fallback loop"
        );
        let parsed: crate::seal_dlq::SealDlqRecord =
            serde_json::from_str(lines[0]).expect("parse dlq line");
        assert_eq!(parsed.security_id, unrelated.security_id);
        cleanup(&spill_dir, &dlq_dir);
    }
}
