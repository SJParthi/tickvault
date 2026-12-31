//! Wave 6 Sub-PR #1 item 1.2e — sealed-candle 3-tier absorption pipeline.
//!
//! Orchestrator façade that wires the three already-merged absorbing
//! tiers (locked decision **L-C1**) into one infallible `submit()`
//! entry point:
//!
//! ```text
//!   submit(seal)
//!         │
//!         ▼
//!   Tier 1 — SealRing  (in-memory FIFO, capacity SEAL_BUFFER_CAPACITY)
//!   if accepted → SubmitOutcome::Buffered
//!   if full → drop-OLDEST returns evicted seal → fall through to tier 2
//!         │
//!         ▼
//!   Tier 2 — SealSpillWriter  (binary 128-byte fixed records on disk)
//!   if append succeeds → SubmitOutcome::Spilled
//!   if append fails (disk full / permission / I/O error) → fall through
//!         │
//!         ▼
//!   Tier 3 — SealDlqWriter  (NDJSON, recoverable text)
//!   if append succeeds → SubmitOutcome::DlqWritten
//!   if append fails → SubmitOutcome::Dropped(seal)
//!     ↳ caller MUST fire `error!(code = ErrorCode::AggregatorDrop01.code_str(), …)`
//!       per AGGREGATOR-DROP-01 runbook (`.claude/rules/project/wave-6-error-codes.md`).
//! ```
//!
//! ## What this slice ships
//!
//! - [`SealAbsorptionPipeline`] — owns the 3 tiers, exposes `submit()`,
//!   `pop_oldest()`, `drain_all()`, observability accessors.
//! - [`SubmitOutcome`] — explicit success/escalation/loss enum so the
//!   future writer task (item 1.2f) can branch on outcome and emit
//!   the right Prometheus counter labels:
//!   `tv_seal_absorption_total{tier="ring"|"spill"|"dlq"|"dropped"}`.
//! - 18 unit tests covering: pure-buffer happy path, ring-overflow
//!   spill happy path, spill-fail-then-DLQ escalation, DLQ-fail-then-drop
//!   triple failure, FIFO drain order, I-P1-11 segment isolation
//!   through eviction, idempotent shutdown drain.
//!
//! ## What this slice does NOT ship
//!
//! - The async writer task that DRAINS the ring and ILP-sends to the
//!   `candles_*_shadow` tables — item 1.2f.
//! - Boot wiring + `mpsc::Sender<BufferedSeal>` channel from the
//!   aggregator hot path — item 1.4.
//! - Prometheus counter increments — wired by item 1.2f when the
//!   async task lands (this slice exposes outcome-counting accessors so
//!   the future task / a unit test can drive the metric).
//!
//! ## Why not return Result<...>
//!
//! The whole point of L-C1 is that the producer (the aggregator hot
//! path) NEVER blocks on I/O. `submit()` is therefore infallible by
//! design: every absorption failure escalates one tier deeper, and
//! the worst case `SubmitOutcome::Dropped` is a typed value, not a
//! propagated error. A `Result` would force every aggregator call
//! site to handle a failure that the design already absorbs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

use tickvault_trading::candles::{BufferOutcome, BufferedSeal, SealRing};

use crate::seal_dlq::{SealDlqRecord, SealDlqWriter};
use crate::seal_spill::{SEAL_SPILL_RECORD_SIZE, SealSpillWriter, SerializedSeal};
use crate::tick_persistence::{
    BlindWritePolicy, DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES, SPILL_MIN_FREE_HEADROOM_BYTES,
    SpillFloorVerdict, classify_spill_floor, spill_free_bytes,
};

/// Free-space floor for the seal ESCALATION CHAIN — spill AND DLQ together.
///
/// # Why the check lives here and not in `append_seal`
///
/// An adversarial review found seal spill to be the one writer on the volume
/// with no free-space floor, no byte cap and no size-based prune, and
/// recommended mirroring the depth tier's floor inside `append_seal`. That
/// would have been a NO-OP for disk pressure: a spill `Err` escalates to the
/// DLQ, which writes to `data/dlq/` on the SAME volume with a LARGER record
/// and a `warn!` per seal. The bytes would move, not stop. The decision
/// therefore governs both tiers, once, before either is attempted.
///
/// # Where 4 GiB sits, and why
///
/// The volume already has a priority ladder, and this completes it:
///
/// | tier | floor | rationale |
/// |---|---|---|
/// | depth | 16 GiB | record-only, ~24x the tick row volume — refuse first |
/// | **seals** | **4 GiB** | derived candles: above depth, below ticks |
/// | ticks | 2 GiB | decision-critical — refuse last |
///
/// Const-asserted below, so the ladder cannot be inverted by editing one
/// number in isolation.
pub const SEAL_ESCALATION_MIN_FREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

const _: () = assert!(
    SEAL_ESCALATION_MIN_FREE_BYTES > SPILL_MIN_FREE_HEADROOM_BYTES
        && SEAL_ESCALATION_MIN_FREE_BYTES < DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES,
    "the seal escalation floor must sit strictly between the tick floor and \
     the depth floor: seals are derived candles, more valuable than depth \
     rows and less valuable than the ticks they are derived from"
);

/// Minimum gap between free-space probes, in seconds.
///
/// `spill_free_bytes` makes a `statvfs` call (a forked `df` until
/// 2026-10-12), and a ring-overflow episode or a failed flush calls
/// `escalate_evicted` in a tight burst, so the answer is cached for this long.
///
/// ⚠ CORRECTED 2026-10-13 (deep audit DA-14, HOT-8): this said
/// `escalate_evicted` "is reachable from the FRAME-DRAIN task". It is not.
/// The pipeline is owned by [`crate::seal_writer_runner::SealWriterRunner`]
/// and runs on the seal writer loop under `block_in_place`; the frame drain
/// reaches the disk for a candle only through
/// [`crate::seal_writer_runner::SealOverflow::escalate`], whose inline
/// fallback is documented, timed and counted there. The throttle still
/// matters: a burst of a thousand escalations costs one probe, not a
/// thousand.
const SEAL_DISK_PROBE_INTERVAL_SECS: i64 = 5;

/// Label value of `tv_spill_free_probe_blind_total` for a seal escalation
/// written without a free-space answer (deep audit DA-14). The tick and depth
/// values are seeded by `seed_spill_free_probe_blind_counters`; this one is
/// seeded with them.
pub const SEAL_BLIND_PROBE_TIER: &str = "seal";

/// Free bytes of the volume holding `dir`, probing the deepest EXISTING
/// ancestor (deep audit DA-14).
///
/// `statvfs` on a path that does not exist fails, and the spill directory is
/// created lazily by the first append, so probing it directly made the floor
/// BLIND (fail open, uncounted) for every escalation until the first spill
/// had created it — exactly the first seconds of a disk-full episode on a
/// box whose spill folder was never needed before. The ancestor sits on the
/// same mount unless something is mounted at the missing path itself, which
/// cannot be, since it does not exist. O(path depth) `exists` checks plus one
/// `statvfs`; called at most once per [`SEAL_DISK_PROBE_INTERVAL_SECS`].
#[must_use]
pub fn seal_free_bytes(dir: &Path) -> Option<u64> {
    let mut probe = dir;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => return spill_free_bytes(Path::new(".")),
        }
    }
    spill_free_bytes(probe)
}

/// Outcome of [`SealAbsorptionPipeline::submit`]. Maps 1:1 to the
/// counter label `tv_seal_absorption_total{tier=...}` the async writer
/// task (item 1.2f) emits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SubmitOutcome {
    /// Tier 1 happy path — seal accepted into the ring, no eviction.
    Buffered,
    /// Tier 1 overflow → evicted seal escalated to tier 2 (binary spill).
    /// The new seal is now in the ring; the old seal is on disk.
    Spilled,
    /// Tier 2 escalation failed → evicted seal escalated to tier 3
    /// (NDJSON DLQ). The new seal is in the ring; the old seal is in
    /// the DLQ as recoverable text.
    DlqWritten,
    /// All three tiers failed — the evicted seal is unrecoverable.
    /// Caller MUST fire `error!(code = ErrorCode::AggregatorDrop01.code_str(), …)`
    /// per AGGREGATOR-DROP-01 runbook. Carries the lost seal for
    /// forensic logging (the operator should inspect host disk/memory
    /// state before deciding how to recover).
    Dropped(BufferedSeal),
    /// Not attempted: free space was below [`SEAL_ESCALATION_MIN_FREE_BYTES`],
    /// so neither the spill nor the DLQ was written (deep audit DA-14). The
    /// seal is lost exactly as with [`Self::Dropped`] and the caller pages
    /// the same way; the separate variant is so the page can say WHY instead
    /// of claiming "ring, spill and DLQ all failed" when nothing failed.
    DroppedBelowFloor(BufferedSeal),
}

/// The free-space floor seal escalation passes before it writes the spill or
/// the DLQ (deep audit DA-14). Its own type since 2026-10-26 (audit PR L, L2):
/// the writer pipeline checked it, but the producer-side escalator
/// ([`crate::seal_writer_runner::SealOverflow`]) and its thread wrote the
/// same spill and DLQ with no floor at all, so below 4 GiB free a refused
/// seal from the frame drain still went to disk while the writer's own were
/// refused. Throttled, so a burst costs one `statvfs` per
/// [`SEAL_DISK_PROBE_INTERVAL_SECS`].
pub struct SealDiskFloor {
    /// Directory whose volume is probed (the spill directory).
    dir: PathBuf,
    /// Cached free-space verdict for the escalation floor.
    ///
    /// `u64::MAX` is the BLIND sentinel: the probe failed, or has never run.
    /// Blind means ALLOW (see `has_room`), so the sentinel is the
    /// safe initial value — a pipeline that has not probed yet never refuses.
    last_free_bytes: AtomicU64,
    /// Second of the last probe, on the caller's clock. `i64::MIN` forces the first call
    /// to probe rather than trusting the sentinel above.
    last_probe_secs: AtomicI64,
    /// The free-space probe. [`seal_free_bytes`] in production; a test swaps
    /// in a fixed answer so the refuse arm can be driven without filling a
    /// disk. A plain `fn` pointer: no allocation, one indirect call per probe.
    free_probe: fn(&Path) -> Option<u64>,
    /// Edge latch of the floor-refusal episode (deep audit DA-14): set by the
    /// first refusal, cleared by the next escalation the floor lets through.
    /// One coded line opens an episode and one closes it, instead of an
    /// uncoded `warn!` per refused seal.
    floor_refusing: AtomicBool,
    /// Seals refused at the floor in the current episode, for the closing
    /// line.
    floor_refused_in_episode: AtomicU64,
}

/// Whole seconds of the process's monotonic clock, for throttles on paths that
/// hold only a bar's time. O(1).
pub(crate) fn mono_secs() -> i64 {
    const NANOS_PER_SEC: u64 = 1_000_000_000;
    i64::try_from(crate::wal_applied_watermark::mono_nanos() / NANOS_PER_SEC).unwrap_or(i64::MAX)
}

impl SealDiskFloor {
    /// A floor over the volume holding `dir`, not yet probed (blind, so the
    /// first escalation probes). O(1).
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            last_free_bytes: AtomicU64::new(u64::MAX),
            last_probe_secs: AtomicI64::new(i64::MIN),
            free_probe: seal_free_bytes,
            floor_refusing: AtomicBool::new(false),
            floor_refused_in_episode: AtomicU64::new(0),
        }
    }

    /// Is there room on the volume to escalate at all?
    ///
    /// THROTTLED: `spill_free_bytes` makes a `statvfs` call (a forked `df` until 2026-10-12), and this is reachable from
    /// the frame drain, so the answer is cached for
    /// [`SEAL_DISK_PROBE_INTERVAL_SECS`]. A burst of a thousand escalations
    /// inside one second costs ONE probe, not a thousand processes.
    ///
    /// FAILS OPEN when the probe cannot answer, matching the TICK tier and
    /// deliberately unlike depth: a seal that is refused here is a CANDLE
    /// that exists nowhere else, so one failed free-space probe must never be able to
    /// start discarding candles. Depth can afford the opposite default
    /// because a depth row is a record, not a decision input.
    /// [`Self::has_room`] for a group of `seals` records written together
    /// (plan item US1-C): a write made with no free-space answer is counted
    /// once per seal it carries, as the per-seal path counted it. O(1).
    pub(crate) fn has_room_for_seals(
        &self,
        payload_len: u64,
        seals: u64,
        now_unix_secs: i64,
    ) -> bool {
        self.has_room_counting(payload_len, seals, now_unix_secs)
    }

    pub(crate) fn has_room(&self, payload_len: u64, now_unix_secs: i64) -> bool {
        self.has_room_counting(payload_len, 1, now_unix_secs)
    }

    fn has_room_counting(&self, payload_len: u64, seals: u64, now_unix_secs: i64) -> bool {
        let free = self.free_bytes_throttled(now_unix_secs);
        match classify_spill_floor(
            free,
            payload_len,
            SEAL_ESCALATION_MIN_FREE_BYTES,
            BlindWritePolicy::FailOpen,
        ) {
            SpillFloorVerdict::Allow => true,
            SpillFloorVerdict::AllowProbeFailed => {
                // Deep audit DA-14: a seal written without a free-space
                // answer is counted, as the tick tier's blind writes are.
                // A literal label value (2026-10-30 O(1) sweep): the `SEAL_BLIND_PROBE_TIER`
                // const took the macro's allocating label arm on every call.
                // Pinned equal to the const by a test.
                metrics::counter!("tv_spill_free_probe_blind_total", "tier" => "seal")
                    .increment(seals);
                true
            }
            SpillFloorVerdict::RefuseNoRoom | SpillFloorVerdict::RefuseProbeFailed => false,
        }
    }

    /// Free bytes, from the cache unless a probe is due.
    ///
    /// `now_secs` only has to be ONE clock per floor. The producer-side
    /// escalator passes [`mono_secs`] (2026-12-24): it used to pass each bar's
    /// own time, which goes back and forth between timeframes, so a probe ran
    /// for nearly every refused seal.
    ///
    /// A probe is due when [`SEAL_DISK_PROBE_INTERVAL_SECS`] have passed since
    /// the last one, OR when the clock now reads EARLIER than the last probe
    /// (deep audit DA-14). Before, a backward clock step froze the cached
    /// verdict until the clock caught up with the stamp: a step back of one
    /// hour taken right after a probe that read the disk below the floor kept
    /// refusing every seal for that hour, whatever was freed meanwhile.
    pub(crate) fn free_bytes_throttled(&self, now_unix_secs: i64) -> Option<u64> {
        let last = self.last_probe_secs.load(Ordering::Relaxed);
        let due = now_unix_secs < last
            || now_unix_secs.saturating_sub(last) >= SEAL_DISK_PROBE_INTERVAL_SECS;
        if due {
            // Store the probe TIME before the value: a concurrent caller that
            // sees the new time and the old value re-uses a verdict at most
            // one interval stale, which is the same guarantee a single
            // caller gets. The inverse order could let every racing caller
            // decide it is due and probe in lockstep.
            self.last_probe_secs.store(now_unix_secs, Ordering::Relaxed);
            let probed = (self.free_probe)(&self.dir);
            self.last_free_bytes
                .store(probed.unwrap_or(u64::MAX), Ordering::Relaxed);
            probed
        } else {
            match self.last_free_bytes.load(Ordering::Relaxed) {
                u64::MAX => None,
                bytes => Some(bytes),
            }
        }
    }

    /// Counts one floor refusal and, on the first of an episode, logs it.
    /// O(1): one counter add, two atomics; the coded line runs once per
    /// episode, never per seal.
    pub(crate) fn note_refusal(&self, security_id: u64, exchange_segment_code: u8) {
        // Each refusal is also a drop, counted on the paged
        // `tv_seal_writer_drain_dropped_total`; this counter says WHY. Local
        // `/metrics` only (no EMF name, no alarm), registered at 0 at boot.
        metrics::counter!("tv_seal_floor_refused_total").increment(1);
        self.floor_refused_in_episode
            .fetch_add(1, Ordering::Relaxed);
        if !self.floor_refusing.swap(true, Ordering::Relaxed) {
            let free_bytes = match self.last_free_bytes.load(Ordering::Relaxed) {
                u64::MAX => None,
                bytes => Some(bytes),
            };
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "seal_floor_refused",
                security_id,
                exchange_segment_code,
                ?free_bytes,
                floor_bytes = SEAL_ESCALATION_MIN_FREE_BYTES,
                "sealed candles are being refused at the disk floor: free space is below \
                 the seal floor, so neither the spill nor the DLQ is written (both are on \
                 the same volume as QuestDB). Every refused candle is lost and counted on \
                 tv_seal_floor_refused_total; this line opens the episode and one info \
                 line closes it. Free disk space on the data volume."
            );
        }
    }

    /// Closes a floor-refusal episode when an escalation is let through.
    /// One relaxed load in the common case.
    pub(crate) fn note_cleared(&self) {
        if self.floor_refusing.load(Ordering::Relaxed)
            && self.floor_refusing.swap(false, Ordering::Relaxed)
        {
            let refused = self.floor_refused_in_episode.swap(0, Ordering::Relaxed);
            info!(
                source = "seal_floor_refused",
                refused,
                "seal escalation is writing to disk again: free space is back above the seal \
                 floor; candles refused in the episode: refused"
            );
        }
    }

    /// Test hook: replace the free-space probe with a fixed answer.
    #[cfg(test)]
    // TEST-EXEMPT: test-only hook, used by the DA-14 floor regression tests in this module and in seal_writer_task
    pub(crate) fn set_free_probe_for_test(&mut self, probe: fn(&Path) -> Option<u64>) {
        self.free_probe = probe;
    }
}

/// Most seals one batch rescue writes in a single spill `write(2)` (plan item
/// US1-C, 2026-11-24): 512 × 128 B = 64 KiB per write. Small enough that the
/// spill lock, which the frame drain's inline fallback also takes, is held for
/// about 0.2 ms per group (review finding: a 16,384-seal write held it for
/// milliseconds); large enough that the per-seal cost is near its floor
/// (`us1c_rescue_cost_per_seal`). The shutdown ring rescue
/// ([`crate::seal_writer_task::rescue_ring`]) pops the ring in groups of this
/// size too.
pub const RESCUE_BATCH_MAX_SEALS: usize = 512;

/// The per-seal results of one [`SealAbsorptionPipeline::rescue_in_flight_batch`]
/// call, in the same four classes [`SubmitOutcome`] reports one by one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RescueBatchOutcome {
    /// Kept by the spill (written, or a fuller copy was already held).
    pub spilled: usize,
    /// Written to the dead-letter files.
    pub dlq_written: usize,
    /// Refused by both tiers (the caller pages AGGREGATOR-DROP-01).
    pub dropped: usize,
    /// Refused at the seal disk floor, nothing written (also in `dropped`).
    pub dropped_below_floor: usize,
}

/// Reused buffers of the batch rescue (plan item US1-C). Cold path: they grow
/// on the first failed flush and keep that capacity for the runner's life.
#[derive(Debug, Default)]
struct RescueScratch {
    /// The run, converted to the spill's record type.
    serialized: Vec<SerializedSeal>,
    /// The run's record bytes, one `write(2)`.
    bytes: Vec<u8>,
    /// Seals popped from the ring at shutdown, one chunk at a time.
    popped: Vec<BufferedSeal>,
    /// The bars of the current group, to find a bar written twice.
    bars: std::collections::HashSet<(u64, u8, usize, usize, u32)>,
}

/// Edge latch for one failing escalation tier (2026-10-30 O(1) sweep).
///
/// A tier-2 spill write that fails (EIO, read-only volume, quota) used to log
/// one `warn!` per seal, Debug-formatting the error chain each time: up to
/// `SEAL_MAX_DRAIN_PER_CYCLE` lines per failed 100 ms cycle for the whole
/// outage, the shape the floor-refusal branch already closed in DA-14. Now the
/// first failure of an episode logs, the rest are counted, and the episode
/// closes with the count on the first of: the next seal that tier accepts, the
/// next nonempty live candle flush returning `Ok` (`note_clean_flush`), or,
/// for the DLQ episode only, the next seal the spill accepts (the DLQ is then no longer
/// reached). "Accepts" includes a seal the spill skips because it already
/// holds a fuller copy of that bar, so an episode can end on a seal that
/// wrote nothing; the next real failure then opens a new episode and logs.
/// An empty flush after refused rows does not end the episode. A nonempty
/// successful flush proves HTTP acceptance, not WAL application or recovery
/// of the failed disk tier.
/// O(1): one relaxed add and one relaxed swap per failure, one relaxed load
/// per success in the common case.
/// No allocation outside the one line per episode edge.
#[derive(Debug, Default)]
struct FailureEpisode {
    failing: AtomicBool,
    failed_in_episode: AtomicU64,
}

impl FailureEpisode {
    /// Counts one failure. True only for the first failure of an episode.
    fn open(&self) -> bool {
        self.failed_in_episode.fetch_add(1, Ordering::Relaxed);
        !self.failing.swap(true, Ordering::Relaxed)
    }

    /// Closes the episode on a success. `Some(failures in the episode)` only
    /// when an episode was open; one relaxed load otherwise.
    fn close(&self) -> Option<u64> {
        if self.failing.load(Ordering::Relaxed) && self.failing.swap(false, Ordering::Relaxed) {
            Some(self.failed_in_episode.swap(0, Ordering::Relaxed))
        } else {
            None
        }
    }
}

/// Three-tier absorption pipeline for sealed candles.
///
/// Single-threaded by design — the future writer task (item 1.2f)
/// owns the pipeline; producers push via a tokio `mpsc` channel
/// ahead of it. NO concurrent `submit()` calls.
pub struct SealAbsorptionPipeline {
    ring: SealRing,
    /// `Arc` since 2026-08-19 so the SAME writer instance can be shared with
    /// the producer-side overflow escalator (`seal_writer_runner`).
    ///
    /// Sharing the INSTANCE, not just the directory, is the point.
    /// `SealSpillWriter` caches an open append handle behind its own
    /// `Mutex`; two independent writers pointed at one day-file would each
    /// hold their own handle and interleave `write` calls with no shared
    /// lock, which is how a spilled seal becomes a half-written NDJSON line.
    /// One instance means one mutex serialises every append, from either
    /// side.
    spill: Arc<SealSpillWriter>,
    /// Same reasoning as `spill`. The DLQ writer is stateless today, so this
    /// is defensive rather than load-bearing — but it keeps the two tiers
    /// symmetric so a future cached handle on the DLQ side cannot
    /// reintroduce the split-writer hazard silently.
    dlq: Arc<SealDlqWriter>,
    /// The free-space floor every escalation of this pipeline passes (deep
    /// audit DA-14). Its own type since 2026-10-26 (audit PR L, L2) so the
    /// producer-side escalator and its thread check the same floor.
    floor: SealDiskFloor,
    /// Tier-2 (spill) failure episode: one log line per episode, not per
    /// seal (2026-10-30 O(1) sweep).
    spill_failure: FailureEpisode,
    /// Tier-3 (DLQ) failure episode, latched the same way.
    dlq_failure: FailureEpisode,
    /// Reused buffers for [`Self::rescue_in_flight_batch`] (plan item US1-C).
    /// Empty until the first rescue; cleared, never shrunk, after each use,
    /// so they hold at most one chunk ([`RESCUE_BATCH_MAX_SEALS`] seals).
    rescue_scratch: RescueScratch,
    /// What the live drain did in the current candle-table suspicion episode.
    pub(crate) candle_episode: crate::candle_sink_view::CandleEpisodeNotes,
    /// Pre-resolved handle for `tv_seal_drain_cap_saturated_total`, lazily
    /// cached per pipeline so saturated drain cycles perform zero registry
    /// lookups while preserving `metrics::with_local_recorder` test isolation.
    pub(crate) drain_cap_saturated: Option<metrics::Counter>,
}

impl SealAbsorptionPipeline {
    /// Production constructor. Uses the locked
    /// `SEAL_BUFFER_CAPACITY` ring + `data/spill/` + `data/dlq/`.
    #[must_use]
    pub fn new() -> Self {
        let spill = Arc::new(SealSpillWriter::new());
        let mut pipeline = Self {
            ring: SealRing::new(),
            floor: SealDiskFloor::new(spill.spill_dir().to_path_buf()),
            spill,
            dlq: Arc::new(SealDlqWriter::new()),
            spill_failure: FailureEpisode::default(),
            dlq_failure: FailureEpisode::default(),
            rescue_scratch: RescueScratch::default(),
            candle_episode: crate::candle_sink_view::CandleEpisodeNotes::default(),
            drain_cap_saturated: None,
        };
        pipeline.prefault_ring();
        // Plan item US1-C: map the spill ledger table now, so the first rescue
        // of an outage pays no page fault per bar. Here, not in
        // `SealSpillWriter::new`, which path-lookup helpers also call.
        pipeline.spill.prefault_ledger();
        pipeline
    }

    /// Test constructor. Tests inject isolated `tempdir` paths so they
    /// can run in parallel without filesystem contention.
    #[must_use]
    // TEST-EXEMPT: test-only helper used as construction source by every test in this module (ring-overflow, spill-fail, DLQ-fail, drain, FIFO ordering scenarios all build via this factory).
    pub fn with_dirs_for_test(spill_dir: PathBuf, dlq_dir: PathBuf) -> Self {
        Self {
            ring: SealRing::new(),
            floor: SealDiskFloor::new(spill_dir.clone()),
            spill: Arc::new(SealSpillWriter::with_spill_dir_for_test(spill_dir)),
            dlq: Arc::new(SealDlqWriter::with_dlq_dir_for_test(dlq_dir)),
            spill_failure: FailureEpisode::default(),
            dlq_failure: FailureEpisode::default(),
            rescue_scratch: RescueScratch::default(),
            candle_episode: crate::candle_sink_view::CandleEpisodeNotes::default(),
            drain_cap_saturated: None,
        }
    }

    /// Test constructor with a custom ring capacity to make
    /// overflow-cascade tests deterministic without populating the
    /// production-sized ring. Honours the same temp-dir pattern.
    #[must_use]
    // TEST-EXEMPT: test-only helper used by overflow / spill-fail / DLQ cascade tests to make ring overflow deterministic without pushing 200K seals.
    pub fn with_capacity_and_dirs_for_test(
        ring_capacity: usize,
        spill_dir: PathBuf,
        dlq_dir: PathBuf,
    ) -> Self {
        Self {
            ring: SealRing::with_capacity(ring_capacity),
            floor: SealDiskFloor::new(spill_dir.clone()),
            spill: Arc::new(SealSpillWriter::with_spill_dir_for_test(spill_dir)),
            dlq: Arc::new(SealDlqWriter::with_dlq_dir_for_test(dlq_dir)),
            spill_failure: FailureEpisode::default(),
            dlq_failure: FailureEpisode::default(),
            rescue_scratch: RescueScratch::default(),
            candle_episode: crate::candle_sink_view::CandleEpisodeNotes::default(),
            drain_cap_saturated: None,
        }
    }

    /// The tier-2 writer, shareable. Handed to the producer-side overflow
    /// escalator so a seal refused by the writer channel lands in the SAME
    /// spill file this pipeline drains on boot — not a second one nobody
    /// reads.
    #[must_use]
    pub fn spill_handle(&self) -> Arc<SealSpillWriter> {
        Arc::clone(&self.spill)
    }

    /// The tier-3 writer, shareable. Same reasoning as [`Self::spill_handle`].
    #[must_use]
    pub fn dlq_handle(&self) -> Arc<SealDlqWriter> {
        Arc::clone(&self.dlq)
    }

    /// Non-blocking check for whether [`Self::sync_escalated`] has any pending
    /// spill or DLQ sync (or lock contention). O(1).
    pub(crate) fn has_pending_sync(&self) -> bool {
        self.spill.has_pending_sync() || self.dlq.has_pending_sync()
    }

    /// Syncs what tiers 2 and 3 wrote since the last call: the spill day
    /// file, the DLQ day files, and any directory entry they created
    /// (2026-10-04: seals spilled while QuestDB was down were written to
    /// the page cache only). The seal writer task calls this after every
    /// cycle, off the frame drain; with nothing written it is two locks and
    /// a few atomic swaps, no syscall. Returns `true` when both syncs
    /// succeeded or had nothing to do.
    pub fn sync_escalated(&self) -> bool {
        let spill = self.spill.sync_open_file();
        let dlq = self.dlq.sync_written();
        spill && dlq
    }

    /// Producer entry point. Infallible by design — every absorption
    /// failure escalates one tier deeper. Worst case returns
    /// [`SubmitOutcome::Dropped`] carrying the lost seal, or
    /// [`SubmitOutcome::DroppedBelowFloor`] when free space is below the seal
    /// floor and nothing was written (deep audit DA-14).
    ///
    /// `now_unix_secs` is the UTC unix timestamp used to derive the
    /// IST-date filename for the spill / DLQ files (per locked
    /// decision **L-H7** — NEVER `Utc::now()` on the hot path; the
    /// caller passes the wall-clock).
    pub fn submit(&mut self, seal: BufferedSeal, now_unix_secs: i64) -> SubmitOutcome {
        match self.ring.try_buffer(seal) {
            BufferOutcome::Buffered => SubmitOutcome::Buffered,
            BufferOutcome::DroppedOldest(evicted) => self.escalate_evicted(evicted, now_unix_secs),
        }
    }

    /// Rescue path for a seal that left the ring (was popped by the
    /// writer task) but FAILED to flush via ILP. Walks the SAME
    /// tier-2 → tier-3 cascade as ring overflow, BYPASSING the ring
    /// (the seal was already drained from there).
    ///
    /// Used by the future writer task slice (item 1.2f.3+) when
    /// `ShadowCandleWriter::flush()` returns `Err`. The popped seals
    /// have already left the ring so we do NOT want to re-buffer them
    /// (would invert FIFO order); instead we walk straight to disk
    /// spill, escalating to DLQ then `Dropped` if the lower tiers
    /// also fail.
    ///
    /// Returns the same [`SubmitOutcome`] enum as [`Self::submit`] —
    /// `Buffered` is impossible (we skip the ring), so the caller
    /// will only ever observe `Spilled` / `DlqWritten` / `Dropped` /
    /// `DroppedBelowFloor` (deep audit DA-14: refused at the seal disk floor,
    /// nothing written).
    pub fn rescue_in_flight(&self, seal: BufferedSeal, now_unix_secs: i64) -> SubmitOutcome {
        self.escalate_evicted(seal, now_unix_secs)
    }

    /// [`Self::rescue_in_flight`] for a run of seals, one spill `write(2)` per
    /// group of at most [`RESCUE_BATCH_MAX_SEALS`] (plan item US1-C,
    /// 2026-11-24). Drains `seals`, keeping its capacity.
    ///
    /// Same tiers, same records, same counts, same `Ok` contract as the
    /// per-seal path: when it returns, every seal counted `spilled` is in the
    /// page cache. Per group:
    /// - A group of one seal, a group holding two copies of the same bar, and
    ///   a group that does not fit above the disk floor take the per-seal path
    ///   unchanged. Two copies of a bar in one write would both be judged
    ///   against the ledger as it stood before the write, so an emptier copy
    ///   after a fuller one would be written where the per-seal path skipped
    ///   it, and the mid-session replay can end on the LAST copy it reads
    ///   (review finding, 2026-11-24). So the batch only ever writes groups
    ///   whose bars are distinct, and writes exactly the records the per-seal
    ///   path writes.
    /// - Otherwise one floor check for the group, then
    ///   [`SealSpillWriter::append_seals`]: the same ledger rule per seal,
    ///   the group filed under the IST day of `now_unix_secs`, and on a failed
    ///   write the whole leading records that landed are kept and a torn tail
    ///   is cut.
    /// - A seal after the kept ones whose bar the spill already holds a fuller
    ///   copy of is counted `spilled` with no write, as the per-seal path
    ///   reports it. Every other one goes to the DLQ, one record each; one the
    ///   DLQ also refuses is `dropped`.
    ///
    /// One difference from the per-seal path: after a failed group write the
    /// rest of THAT group goes to the DLQ instead of retrying the spill once
    /// per seal (deep audit DA-14's choice for the escalation thread); the
    /// next group tries the spill again. Every seal is still accounted.
    ///
    /// The group size bounds how long the spill lock is held: the frame
    /// drain's inline fallback takes the same lock, and a 16,384-seal write
    /// would hold it for milliseconds. 512 seals measured about 0.2 ms.
    ///
    /// # Complexity
    /// O(seals): per seal one conversion, one 128-byte copy and one set
    /// insert; one floor check and one `write(2)` per group; one DLQ append
    /// per seal the spill does not keep. Cold path: runs only after a candle
    /// flush failed, or at shutdown. No allocation once the scratch buffers
    /// hold one group.
    pub fn rescue_in_flight_batch(
        &mut self,
        seals: &mut Vec<BufferedSeal>,
        now_unix_secs: i64,
    ) -> RescueBatchOutcome {
        let mut outcome = RescueBatchOutcome::default();
        for group in seals.chunks(RESCUE_BATCH_MAX_SEALS) {
            self.rescue_group(group, now_unix_secs, &mut outcome);
        }
        seals.clear();
        outcome
    }

    /// One group of [`Self::rescue_in_flight_batch`].
    fn rescue_group(
        &mut self,
        group: &[BufferedSeal],
        now_unix_secs: i64,
        outcome: &mut RescueBatchOutcome,
    ) {
        if group.len() < 2 || self.group_repeats_a_bar(group) {
            for seal in group {
                Self::tally(outcome, &self.escalate_evicted(*seal, now_unix_secs));
            }
            return;
        }
        let run_bytes = (group.len() as u64).saturating_mul(SEAL_SPILL_RECORD_SIZE as u64);
        if !self
            .floor
            .has_room_for_seals(run_bytes, group.len() as u64, now_unix_secs)
        {
            // Near the floor: the exact per-seal behaviour, seal by seal.
            for seal in group {
                Self::tally(outcome, &self.escalate_evicted(*seal, now_unix_secs));
            }
            return;
        }
        self.floor.note_cleared();

        // Moved out for the call so `self` stays free to borrow; put back below.
        let mut serialized = std::mem::take(&mut self.rescue_scratch.serialized);
        let mut bytes = std::mem::take(&mut self.rescue_scratch.bytes);
        serialized.clear();
        serialized.extend(group.iter().map(SerializedSeal::from));
        let kept = match self
            .spill
            .append_seals(serialized.iter(), &mut bytes, now_unix_secs)
        {
            Ok(()) => serialized.len(),
            Err(failure) => {
                let kept = failure.kept.min(serialized.len());
                if kept > 0 {
                    // The leading records landed, as the per-seal path would
                    // have reported before the first failure.
                    self.close_spill_episode(
                        "the spill accepted a seal (written, or already held in a fuller copy)",
                    );
                    self.close_dlq_episode("the spill accepted a seal, so the DLQ is not reached");
                }
                // One failed write, counted once: the rest of the group was
                // not tried against the spill again.
                if self.spill_failure.open() {
                    let (security_id, exchange_segment_code) = group
                        .get(kept)
                        .map_or((0, 0), |s| (s.security_id, s.exchange_segment_code));
                    warn!(
                        spill_err = ?failure.error,
                        source = "seal_spill_failed",
                        security_id,
                        exchange_segment_code,
                        group = serialized.len(),
                        kept,
                        "tier-2 spill batch failed — escalating the rest of the group to the \
                         tier-3 DLQ; later spill failures of this episode are counted, not \
                         logged, until the spill accepts a seal or a nonempty live candle \
                         flush is accepted over HTTP"
                    );
                }
                kept
            }
        };
        outcome.spilled += kept;
        if kept == serialized.len() {
            self.close_spill_episode(
                "the spill accepted a seal (written, or already held in a fuller copy)",
            );
            self.close_dlq_episode("the spill accepted a seal, so the DLQ is not reached");
        }
        for (index, record) in serialized.iter().enumerate().skip(kept) {
            // A copy older than one the spill or the database already holds
            // needs no write: the per-seal path reports it `Spilled` before
            // any I/O, so it must never reach the DLQ or count as dropped.
            if self.spill.holds_a_fuller_copy(record) {
                outcome.spilled += 1;
                continue;
            }
            let dlq_record = SealDlqRecord::from(record);
            match self.dlq.append_record(&dlq_record, now_unix_secs) {
                Ok(()) => {
                    self.close_dlq_episode("a DLQ write succeeded");
                    // Z6, as in the per-seal path.
                    self.spill.note_dead_lettered(record);
                    outcome.dlq_written += 1;
                }
                Err(dlq_err) => {
                    if self.dlq_failure.open() {
                        let seal = &group[index];
                        warn!(
                            ?dlq_err,
                            source = "seal_dlq_failed",
                            security_id = seal.security_id,
                            exchange_segment_code = seal.exchange_segment_code,
                            "tier-3 DLQ also failed — caller MUST fire AGGREGATOR-DROP-01; \
                             later DLQ failures of this episode are counted, not logged, until \
                             the episode ends (one info line then gives the count)"
                        );
                    }
                    outcome.dropped += 1;
                }
            }
        }
        serialized.clear();
        bytes.clear();
        self.rescue_scratch.serialized = serialized;
        self.rescue_scratch.bytes = bytes;
    }

    /// `true` when two seals of `group` are copies of the same bar (same
    /// instrument, segment, feed, timeframe and bucket). O(group), one set
    /// insert per seal into a set reused across calls.
    fn group_repeats_a_bar(&mut self, group: &[BufferedSeal]) -> bool {
        let seen = &mut self.rescue_scratch.bars;
        seen.clear();
        group.iter().any(|seal| {
            !seen.insert((
                seal.security_id,
                seal.exchange_segment_code,
                seal.feed.index(),
                seal.tf.as_ordinal(),
                seal.state.bucket_start_ist_secs,
            ))
        })
    }
    /// Adds one per-seal result to a batch tally.
    fn tally(outcome: &mut RescueBatchOutcome, result: &SubmitOutcome) {
        match result {
            SubmitOutcome::Spilled => outcome.spilled += 1,
            SubmitOutcome::DlqWritten => outcome.dlq_written += 1,
            SubmitOutcome::Dropped(_) => outcome.dropped += 1,
            SubmitOutcome::DroppedBelowFloor(_) => {
                outcome.dropped += 1;
                outcome.dropped_below_floor += 1;
            }
            // The rescue path skips the ring, so this cannot happen.
            SubmitOutcome::Buffered => {}
        }
    }

    /// Takes the reused shutdown chunk buffer (empty, capacity kept); hand it
    /// back with [`Self::return_rescue_chunk`].
    pub(crate) fn take_rescue_chunk(&mut self) -> Vec<BufferedSeal> {
        std::mem::take(&mut self.rescue_scratch.popped)
    }

    /// Gives back the chunk buffer taken by [`Self::take_rescue_chunk`].
    pub(crate) fn return_rescue_chunk(&mut self, mut chunk: Vec<BufferedSeal>) {
        chunk.clear();
        self.rescue_scratch.popped = chunk;
    }

    /// Audit PR41a: after a live flush committed `committed`, append to the
    /// spill the fuller copy of any bucket the spill holds an older copy of,
    /// so a later replay ends on it. See
    /// [`SealSpillWriter::note_live_commits`]. Returns how many copies were
    /// appended.
    pub fn note_live_commits(&self, committed: &[BufferedSeal], now_unix_secs: i64) -> usize {
        crate::seal_recent::note_committed(committed);
        self.spill.note_live_commits(committed, now_unix_secs)
    }

    /// [`SealDiskFloor::has_room`] for this pipeline. O(1).
    pub(crate) fn has_room_to_escalate(&self, payload_len: u64, now_unix_secs: i64) -> bool {
        self.floor.has_room(payload_len, now_unix_secs)
    }

    /// [`SealDiskFloor::free_bytes_throttled`] for this pipeline's tests.
    #[cfg(test)]
    fn free_bytes_throttled(&self, now_unix_secs: i64) -> Option<u64> {
        self.floor.free_bytes_throttled(now_unix_secs)
    }

    /// Test hook: replace the free-space probe with a fixed answer.
    #[cfg(test)]
    // TEST-EXEMPT: test-only hook, used by the DA-14 floor regression tests in this module and in seal_writer_task
    pub(crate) fn set_free_probe_for_test(&mut self, probe: fn(&Path) -> Option<u64>) {
        self.floor.set_free_probe_for_test(probe);
    }

    /// Ends any open spill or DLQ failure episode after a clean candle flush
    /// (2026-10-30 review). Without it an episode whose tier never wrote
    /// again through this pipeline (QuestDB recovered first, so no later seal
    /// was escalated) stayed latched, and the next, unrelated failure logged
    /// nothing and its error was never written. Called by the live drain on
    /// a nonempty candle flush returning `Ok` (`drain_once_reusing`); an empty
    /// flush of refused rows does not qualify. This acknowledges HTTP
    /// acceptance, not WAL application or recovery of the failed disk tier.
    /// The boot drain and the mid-session replay flushes do not call it;
    /// two relaxed loads when nothing is open.
    pub(crate) fn note_clean_flush(&self) {
        self.close_spill_episode("a nonempty live candle flush was accepted over HTTP");
        self.close_dlq_episode("a nonempty live candle flush was accepted over HTTP");
    }

    /// Closes the spill failure episode, if one is open, with its count.
    fn close_spill_episode(&self, ended_by: &'static str) {
        if let Some(failed) = self.spill_failure.close() {
            info!(
                source = "seal_spill_failed",
                failed,
                ended_by,
                "sealed-candle spill failure episode ended; spill writes that failed in \
                 the episode: failed (the seals of each were sent on to the DLQ; see the DLQ episode \
                 line and the dropped count for any that did not land)"
            );
        }
    }

    /// Closes the DLQ failure episode, if one is open, with its count.
    fn close_dlq_episode(&self, ended_by: &'static str) {
        if let Some(failed) = self.dlq_failure.close() {
            info!(
                source = "seal_dlq_failed",
                failed,
                ended_by,
                "sealed-candle DLQ failure episode ended; DLQ writes that failed in the \
                 episode: failed (each of those seals was dropped and counted)"
            );
        }
    }

    /// Tier 2 + tier 3 escalation chain for an evicted seal.
    fn escalate_evicted(&self, evicted: BufferedSeal, now_unix_secs: i64) -> SubmitOutcome {
        let serialised = SerializedSeal::from(&evicted);

        // FREE-SPACE FLOOR FOR THE WHOLE CHAIN (2026-09-01).
        //
        // Checked ONCE, here, rather than inside `append_seal` — a refusal
        // there would fall through to the DLQ, which writes a LARGER record
        // to the SAME volume plus a `warn!` per seal. That is more bytes on a
        // full disk, not fewer.
        //
        // Refusing costs candles, and that is the deliberate trade: below
        // 4 GiB free, QuestDB is close to the state that on 2026-08-25
        // suspended fifteen tables and left the box unreachable over SSM.
        // The loss is LOUD — `Dropped` is what makes the caller fire
        // AGGREGATOR-DROP-01, which is alarmed.
        //
        // Deep audit DA-14: the refusal is its own outcome
        // (`DroppedBelowFloor`), counted per seal on
        // `tv_seal_floor_refused_total`, and logged ONCE per episode with a
        // code. Before, every refused seal logged an uncoded `warn!` (a ring
        // overflow at the floor is one line per seal, up to the ring's
        // capacity), and the cycle's page then said "ring+spill+DLQ all
        // failed" about seals nothing had even tried to write.
        //
        // The record length is the constant `SEAL_SPILL_RECORD_SIZE`
        // (2026-10-30 O(1) sweep): building the record with `to_bytes()` to
        // read its length ran the 124-byte CRC once more per seal, and
        // `append_seal` builds it again. Same value, same verdict.
        if !self.has_room_to_escalate(SEAL_SPILL_RECORD_SIZE as u64, now_unix_secs) {
            self.floor
                .note_refusal(evicted.security_id, evicted.exchange_segment_code);
            return SubmitOutcome::DroppedBelowFloor(evicted);
        }
        self.floor.note_cleared();
        match self.spill.append_seal(&serialised, now_unix_secs) {
            Ok(()) => {
                self.close_spill_episode(
                    "the spill accepted a seal (written, or already held in a fuller copy)",
                );
                // The chain no longer reaches tier 3, so a DLQ episode left open
                // by this spill outage ends here; a later outage that fails the
                // DLQ again then logs its own cause (2026-10-30 review).
                self.close_dlq_episode("the spill accepted a seal, so the DLQ is not reached");
                SubmitOutcome::Spilled
            }
            Err(spill_err) => {
                // One line per episode, not per seal (2026-10-30 O(1) sweep):
                // the outcome of every seal is still returned and counted by
                // the caller exactly as before.
                if self.spill_failure.open() {
                    warn!(
                        ?spill_err,
                        source = "seal_spill_failed",
                        security_id = evicted.security_id,
                        exchange_segment_code = evicted.exchange_segment_code,
                        "tier-2 spill failed — escalating to tier-3 DLQ; later spill failures \
                         of this episode are counted, not logged, until the spill accepts a seal \
                         or a nonempty live candle flush is accepted over HTTP"
                    );
                }
                let dlq_record = SealDlqRecord::from(&serialised);
                match self.dlq.append_record(&dlq_record, now_unix_secs) {
                    Ok(()) => {
                        self.close_dlq_episode("a DLQ write succeeded");
                        // Z6: the spill ledger records the dead-lettered
                        // copy, so a fuller copy committed later is mirrored
                        // to the spill and the boot drain ends on it.
                        self.spill.note_dead_lettered(&serialised);
                        SubmitOutcome::DlqWritten
                    }
                    Err(dlq_err) => {
                        if self.dlq_failure.open() {
                            warn!(
                                ?dlq_err,
                                source = "seal_dlq_failed",
                                security_id = evicted.security_id,
                                exchange_segment_code = evicted.exchange_segment_code,
                                "tier-3 DLQ also failed — caller MUST fire AGGREGATOR-DROP-01; \
                                 later DLQ failures of this episode are counted, not logged, until \
                                 the episode ends (one info line then gives the count)"
                            );
                        }
                        SubmitOutcome::Dropped(evicted)
                    }
                }
            }
        }
    }

    /// Number of seals currently buffered in tier 1 (ring). Used by
    /// the future writer task to drive the
    /// `tv_seal_ring_depth` Prometheus gauge and for observability
    /// in unit tests.
    #[must_use]
    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    /// Configured ring capacity. Used by the future writer task to
    /// emit the high-water-mark watermark gauge.
    #[must_use]
    pub fn ring_capacity(&self) -> usize {
        self.ring.capacity()
    }

    /// Write every slot of an EMPTY ring once (fill it with a placeholder
    /// seal, then pop it empty), so its memory is mapped before the first
    /// real seal. Returns the slots written; `0` (and nothing done) when the
    /// ring holds anything.
    ///
    /// # Why (owner directive 2026-10-30: per-seal p99 under 1 µs)
    /// The ring reserves `SEAL_BUFFER_CAPACITY` slots at construction, but
    /// the kernel maps a page only when it is first written, and the ring
    /// walks its whole buffer before it wraps. So the first pass of the
    /// day paid a page fault about every 23 seals (4 KiB / ~176 B): the
    /// `seal_path/take_submit` bench measured p50 61 ns, p99 1,979 ns on a
    /// fresh ring. Paying it once at boot moves no seal and changes no
    /// order: the placeholder never leaves this function.
    ///
    /// # Cost
    /// O(capacity) once (about 200,000 pushes and pops, a few milliseconds),
    /// at construction, on the writer's boot path. SPACE: makes the ring's
    /// full buffer resident from boot (~35 MB at 200,000 × 176 B), which it
    /// becomes anyway once one capacity of seals has passed through it.
    pub fn prefault_ring(&mut self) -> usize {
        if !self.ring.is_empty() {
            return 0;
        }
        let placeholder = BufferedSeal::new(
            0,
            0,
            tickvault_trading::candles::TfIndex::M1,
            tickvault_trading::candles::LiveCandleState::empty(),
            tickvault_common::feed::Feed::Dhan,
        );
        let capacity = self.ring.capacity();
        let mut written = 0usize;
        while written < capacity
            && matches!(self.ring.try_buffer(placeholder), BufferOutcome::Buffered)
        {
            written += 1;
        }
        while self.ring.pop_oldest().is_some() {}
        written
    }

    /// Pop the oldest buffered seal. Used by the future writer task
    /// (item 1.2f) to drain the ring and ILP-send to the
    /// `candles_*_shadow` tables. Returns `None` if the ring is
    /// empty.
    #[must_use]
    pub fn pop_oldest(&mut self) -> Option<BufferedSeal> {
        self.ring.pop_oldest()
    }

    /// Drain every remaining seal into the provided sink in FIFO
    /// order. Used by graceful shutdown to flush before exit.
    pub fn drain_all<F: FnMut(BufferedSeal)>(&mut self, sink: F) {
        self.ring.drain_all(sink);
    }
}

impl Default for SealAbsorptionPipeline {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tickvault_common::feed::Feed;
    use tickvault_trading::candles::{LiveCandleState, TfIndex};

    fn temp_pair(name: &str) -> (PathBuf, PathBuf) {
        let mut spill = std::env::temp_dir();
        let mut dlq = std::env::temp_dir();
        spill.push(format!(
            "tickvault-seal-pipeline-spill-{}-{}",
            name,
            std::process::id()
        ));
        dlq.push(format!(
            "tickvault-seal-pipeline-dlq-{}-{}",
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

    #[test]
    fn test_mono_secs_never_goes_back() {
        let first = mono_secs();
        assert!(first >= 0);
        assert!(mono_secs() >= first);
    }

    #[test]
    fn test_prefault_ring_writes_every_slot_and_leaves_the_ring_empty() {
        // 2026-10-30: the ring is walked once at construction so its pages
        // are mapped before the first real seal. Nothing is left behind,
        // nothing escalates, and a real seal afterwards goes through as on a
        // fresh ring.
        let (spill, dlq) = temp_pair("prefault");
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1_000,
            spill.clone(),
            dlq.clone(),
        );
        assert_eq!(pipeline.prefault_ring(), 1_000);
        assert_eq!(pipeline.ring_len(), 0);
        assert_eq!(pipeline.ring_capacity(), 1_000);
        let seal = mk_buffered_seal(7, 2, TfIndex::M1, 1_780_000_000, 101.0);
        assert!(matches!(pipeline.submit(seal, 0), SubmitOutcome::Buffered));
        // A ring that holds anything is left alone.
        assert_eq!(pipeline.prefault_ring(), 0);
        assert_eq!(pipeline.ring_len(), 1);
        assert_eq!(pipeline.pop_oldest(), Some(seal));
        assert_eq!(pipeline.pop_oldest(), None);
        // No placeholder reached the spill: nothing was escalated.
        let on_disk = std::fs::read_dir(&spill).map(|d| d.count()).unwrap_or(0);
        assert_eq!(on_disk, 0, "the prefault wrote to the spill");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_production_pipeline_is_prefaulted_at_construction() {
        // Source scan: `new()` (the production constructor) runs the prefault.
        let src = include_str!("seal_absorption.rs");
        let start = src.find("    pub fn new() -> Self {").expect("new()");
        let end = start + src[start..].find("\n    }\n").expect("end of new()");
        let body = &src[start..end];
        assert!(
            body.contains("pipeline.prefault_ring();"),
            "new() no longer prefaults the ring"
        );
    }

    /// Plan item US1-C (review finding): the spill ledger is mapped by the
    /// production PIPELINE constructor only, never by `SealSpillWriter::new`,
    /// which path-lookup helpers call every few seconds.
    #[test]
    fn test_us1c_ledger_prefault_lives_in_the_pipeline_constructor_only() {
        let src = include_str!("seal_absorption.rs");
        let start = src.find("    pub fn new() -> Self {").expect("new()");
        let end = start + src[start..].find("\n    }\n").expect("end of new()");
        assert!(src[start..end].contains("pipeline.spill.prefault_ledger();"));
        let spill = include_str!("seal_spill.rs");
        let start = spill
            .find("    pub fn new() -> Self {")
            .expect("SealSpillWriter::new()");
        let end = start + spill[start..].find("\n    }\n").expect("end of new()");
        assert!(
            !spill[start..end].contains("prefault"),
            "SealSpillWriter::new must not prefault: path helpers build writers"
        );
    }

    fn mk_buffered_seal(sid: u64, seg: u8, tf: TfIndex, bucket: u32, close: f64) -> BufferedSeal {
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
        // Carried by the spill record since v3 (2026-09-18) — it is the
        // baseline the persisted volume's SIGN is measured against. Set above
        // both closes this helper is called with so a lost baseline, which
        // decodes 0.0 and signs POSITIVE, cannot pass a round-trip by
        // agreeing with the default.
        state.bucket_open_prev_close = 24_400.0;
        // NOT carried by the record any more; set here so the round-trip test
        // below proves a replayed seal does not resurrect them.
        state.net_volume_signed = -4_242;
        state.net_volume_classified = true;
        state.total_buy_qty = 89_600;
        state.total_sell_qty = 4_800;
        BufferedSeal::new(sid, seg, tf, state, Feed::Dhan)
    }

    fn jan1_noon_utc() -> i64 {
        chrono::Utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .expect("valid")
            .timestamp()
    }

    use chrono::TimeZone;

    #[test]
    fn test_submit_returns_buffered_when_ring_has_space() {
        let (spill, dlq) = temp_pair("submit-buffered");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(4, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        assert_eq!(p.submit(s, now), SubmitOutcome::Buffered);
        assert_eq!(p.ring_len(), 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_submit_overflow_spills_evicted_seal() {
        // Fill the ring (capacity 2), then submit a 3rd → oldest
        // evicted → spill must succeed → SubmitOutcome::Spilled.
        let (spill, dlq) = temp_pair("submit-spilled");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(2, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s2, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s3, now), SubmitOutcome::Spilled);
        assert_eq!(p.ring_len(), 2);
        // Verify the evicted s1 actually landed on disk.
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = writer.read_all(now).expect("read spill");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].security_id, 13);
        assert_eq!(drained[0].close, 100.0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_submit_spill_failure_escalates_to_dlq() {
        // Force tier-2 to fail by pointing the spill dir at a
        // pre-created FILE (not a directory) so `create_dir_all` errs.
        // Tier-3 DLQ has a real dir, so escalation must succeed →
        // SubmitOutcome::DlqWritten.
        let (_unused_spill, dlq) = temp_pair("submit-dlq");
        let mut spill_as_file = std::env::temp_dir();
        spill_as_file.push(format!(
            "tickvault-seal-pipeline-spill-as-file-{}-{}",
            "submit-dlq",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_dir_all(&spill_as_file);
        // Create a *file* at this path so create_dir_all fails.
        std::fs::write(&spill_as_file, b"this is a file, not a dir").expect("create blocker");
        let mut p = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1,
            spill_as_file.clone(),
            dlq.clone(),
        );
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s2, now), SubmitOutcome::DlqWritten);
        // Verify the evicted s1 landed in the DLQ.
        let dlq_writer = SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
        let drained = dlq_writer.read_all(now).expect("read dlq");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].security_id, 13);
        assert_eq!(drained[0].close, 100.0);
        let _ = std::fs::remove_file(&spill_as_file);
        cleanup(&spill_as_file, &dlq);
    }

    #[test]
    fn test_failure_episode_opens_once_and_closes_with_its_count() {
        let episode = FailureEpisode::default();
        assert_eq!(episode.close(), None, "no episode open yet");
        assert!(episode.open(), "the first failure opens the episode");
        assert!(!episode.open(), "a second failure is counted, not logged");
        assert!(!episode.open());
        assert_eq!(episode.close(), Some(3), "the close reports every failure");
        assert_eq!(episode.close(), None, "a closed episode closes once");
        assert!(episode.open(), "the next failure opens a new episode");
        assert_eq!(episode.close(), Some(1), "the count restarts per episode");
    }

    #[test]
    fn test_repeated_spill_failures_keep_every_outcome_and_latch_one_episode() {
        // 2026-10-30 O(1) sweep: the spill-failure line is latched per
        // episode, but every seal must still reach the DLQ and report
        // DlqWritten, and the first successful spill closes the episode.
        let (_unused_spill, dlq) = temp_pair("spill-fail-latch");
        let mut spill_as_file = std::env::temp_dir();
        spill_as_file.push(format!(
            "tickvault-seal-pipeline-spill-latch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_dir_all(&spill_as_file);
        std::fs::write(&spill_as_file, b"blocker").expect("create blocker");
        let p = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1,
            spill_as_file.clone(),
            dlq.clone(),
        );
        /// Keeps a second, inert `tracing` dispatcher registered for the whole test
        /// process. While a scoped subscriber is the only registered dispatcher,
        /// tracing-core caches a callsite as `never` when a thread with no
        /// subscriber reaches it first, and the scoped subscriber then misses the
        /// line. Call before installing the scoped subscriber.
        fn keep_callsite_interest_shared() {
            static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
            ANCHOR.get_or_init(|| {
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
            });
        }

        #[derive(Clone, Default)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("capture lock")
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Capture::default();
        let sink = captured.clone();
        keep_callsite_interest_shared();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let now = jan1_noon_utc();
            for i in 0..5_u64 {
                let s = mk_buffered_seal(100 + i, 0, TfIndex::M1, 1_716_023_700, 100.0);
                assert_eq!(p.rescue_in_flight(s, now), SubmitOutcome::DlqWritten);
            }
            assert!(p.spill_failure.failing.load(Ordering::Relaxed));
            assert_eq!(p.spill_failure.failed_in_episode.load(Ordering::Relaxed), 5);
            let dlq_writer = SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
            assert_eq!(dlq_writer.read_all(now).expect("read dlq").len(), 5);
            // Clear the blocker: the next spill succeeds and closes the episode.
            std::fs::remove_file(&spill_as_file).expect("remove blocker");
            let s = mk_buffered_seal(200, 0, TfIndex::M1, 1_716_023_700, 100.0);
            assert_eq!(p.rescue_in_flight(s, now), SubmitOutcome::Spilled);
            assert!(!p.spill_failure.failing.load(Ordering::Relaxed));
            assert_eq!(p.spill_failure.failed_in_episode.load(Ordering::Relaxed), 0);
        });
        let logged = String::from_utf8(captured.0.lock().expect("capture lock").clone())
            .expect("trace text");
        assert_eq!(logged.matches("tier-2 spill failed").count(), 1);
        assert_eq!(
            logged
                .matches("sealed-candle spill failure episode ended")
                .count(),
            1
        );
        assert!(
            logged.contains("failed=5"),
            "the recovery reports every failure"
        );
        cleanup(&spill_as_file, &dlq);
    }

    #[test]
    fn test_note_clean_flush_ends_an_episode_so_the_next_failure_logs_again() {
        // 2026-10-30 review: an episode whose tier never wrote again through
        // the pipeline must still end, so a later unrelated failure opens a
        // new episode (and logs its cause) instead of staying silent.
        let (spill, dlq) = temp_pair("clean-flush-closes");
        let p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        assert!(p.spill_failure.open());
        assert!(p.dlq_failure.open());
        p.note_clean_flush();
        assert!(!p.spill_failure.failing.load(Ordering::Relaxed));
        assert!(!p.dlq_failure.failing.load(Ordering::Relaxed));
        assert_eq!(p.spill_failure.failed_in_episode.load(Ordering::Relaxed), 0);
        assert!(
            p.spill_failure.open(),
            "the next failure opens a new episode"
        );
        assert!(p.dlq_failure.open(), "the next failure opens a new episode");
        // With nothing open, a clean flush changes nothing.
        let quiet = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        quiet.note_clean_flush();
        assert!(!quiet.spill_failure.failing.load(Ordering::Relaxed));
        cleanup(&spill, &dlq);
    }

    struct OwnedFlushFixtureDir(PathBuf);

    impl OwnedFlushFixtureDir {
        fn new(tag: &str) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "tickvault-seal-live-flush-{tag}-{}-{nonce}",
                std::process::id()
            ));
            // A preexisting path is an error, never a cleanup target.
            std::fs::create_dir(&path).expect("exclusive fixture directory");
            Self(path)
        }
    }

    impl Drop for OwnedFlushFixtureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn accept_one_candle_flush(listener: std::net::TcpListener) -> Vec<u8> {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};

        const REQUEST_CAP: usize = 64 * 1024;
        let deadline = Instant::now() + Duration::from_secs(10);
        listener.set_nonblocking(true).expect("nonblocking accept");
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no production candle request");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("accept candle request: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("request read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("response write timeout");
        let mut request = Vec::with_capacity(4096);
        let mut block = [0_u8; 1024];
        let header_end = loop {
            assert!(Instant::now() < deadline, "incomplete candle request");
            let count = stream.read(&mut block).expect("read candle request");
            assert!(count > 0, "candle request ended early");
            assert!(request.len() + count <= REQUEST_CAP, "fixture request cap");
            request.extend_from_slice(&block[..count]);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_end = end + 4;
                let headers = std::str::from_utf8(&request[..header_end]).expect("HTTP headers");
                assert!(headers.starts_with("POST /write?precision=n HTTP/1.1\r\n"));
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .expect("content length")
                    .1
                    .trim()
                    .parse::<usize>()
                    .expect("numeric content length");
                assert!(length <= REQUEST_CAP - header_end, "fixture body cap");
                if request.len() == header_end + length {
                    break header_end;
                }
                assert!(
                    request.len() < header_end + length,
                    "unexpected extra bytes"
                );
            }
        };
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("acknowledge candle write");
        request.split_off(header_end)
    }

    #[test]
    fn test_live_clean_flush_rearms_failure_episodes_through_the_production_drain() {
        // The direct note_clean_flush test cannot catch a missing call from
        // the live drain. A real protocol-V1 HTTP ACK exercises that branch.
        let owned = OwnedFlushFixtureDir::new("ack");
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            4,
            owned.0.join("spill"),
            owned.0.join("dlq"),
        );
        assert!(pipeline.spill_failure.open());
        assert!(pipeline.dlq_failure.open());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("owned loopback fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let fixture = std::thread::spawn(move || accept_one_candle_flush(listener));
        let config = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        static KEYED: AtomicBool = AtomicBool::new(true);
        let mut writer = crate::shadow_candle_writer::ShadowCandleWriter::new(&config)
            .expect("production writer")
            .with_keyed_for_test(&KEYED);
        let now = jan1_noon_utc();
        let seal = mk_buffered_seal(77, 0, TfIndex::M1, 1_716_023_700, 101.0);
        assert_eq!(pipeline.submit(seal, now), SubmitOutcome::Buffered);
        let mut scratch = Vec::with_capacity(4);
        let outcome = crate::seal_writer_task::drain_once_reusing(
            &mut pipeline,
            &mut writer,
            4,
            now,
            &mut scratch,
        );
        let body =
            String::from_utf8(fixture.join().expect("fixture completed")).expect("ILP text body");
        assert!(body.starts_with("candles_1m,"), "a real candle was written");
        assert!(body.contains("security_id=77i"));
        assert_eq!(outcome.ring_seals_popped, 1);
        assert!(outcome.flushed_ok);
        assert!(!outcome.has_rescues());
        assert!(scratch.is_empty());
        assert!(!pipeline.spill_failure.failing.load(Ordering::Relaxed));
        assert!(!pipeline.dlq_failure.failing.load(Ordering::Relaxed));
        assert_eq!(
            pipeline
                .spill_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            pipeline
                .dlq_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            0
        );
        assert!(
            pipeline.spill_failure.open(),
            "later spill failure is a new episode"
        );
        assert!(
            pipeline.dlq_failure.open(),
            "later DLQ failure is a new episode"
        );
    }

    #[test]
    fn test_refused_only_live_flush_keeps_failure_episodes_open() {
        let owned = OwnedFlushFixtureDir::new("refused");
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            4,
            owned.0.join("spill"),
            owned.0.join("dlq"),
        );
        assert!(pipeline.spill_failure.open());
        assert!(pipeline.dlq_failure.open());
        let mut writer = crate::shadow_candle_writer::ShadowCandleWriter::for_test();
        let refused = mk_buffered_seal(77, 0, TfIndex::M1, 0, 101.0);
        // Establish the intended empty-success path independently of the
        // drain's outcome: this row is deliberately refused before encoding.
        writer.append_seal(&refused).expect("deliberate refusal");
        assert_eq!(writer.pending_count(), 0);
        assert_eq!(writer.buffer_byte_count(), 0);
        let now = jan1_noon_utc();
        assert_eq!(pipeline.submit(refused, now), SubmitOutcome::Buffered);
        let mut scratch = Vec::with_capacity(4);
        let outcome = crate::seal_writer_task::drain_once_reusing(
            &mut pipeline,
            &mut writer,
            4,
            now,
            &mut scratch,
        );
        assert_eq!(outcome.ring_seals_popped, 1);
        assert!(outcome.flushed_ok, "an empty flush still returns Ok");
        assert!(!outcome.has_rescues());
        assert!(scratch.is_empty());
        assert_eq!(writer.pending_count(), 0);
        assert_eq!(writer.buffer_byte_count(), 0);
        assert!(pipeline.spill_failure.failing.load(Ordering::Relaxed));
        assert!(pipeline.dlq_failure.failing.load(Ordering::Relaxed));
        assert_eq!(
            pipeline
                .spill_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            pipeline
                .dlq_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn test_failed_nonempty_live_flush_keeps_failure_episodes_open() {
        let owned = OwnedFlushFixtureDir::new("failed");
        let spill = owned.0.join("spill");
        let dlq = owned.0.join("dlq");
        std::fs::write(&spill, b"spill blocker").expect("owned spill blocker");
        std::fs::write(&dlq, b"DLQ blocker").expect("owned DLQ blocker");
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(4, spill, dlq);
        // Drive both failed tiers rather than the unrelated low-space refusal.
        pipeline.set_free_probe_for_test(|_| Some(u64::MAX));
        assert!(pipeline.spill_failure.open());
        assert!(pipeline.dlq_failure.open());
        static KEYED: AtomicBool = AtomicBool::new(true);
        // The empty test conf cannot dial any endpoint. Its bounded reconnect
        // attempts fail after a real row is appended by the production drain.
        let mut writer =
            crate::shadow_candle_writer::ShadowCandleWriter::for_test().with_keyed_for_test(&KEYED);
        let now = jan1_noon_utc();
        let seal = mk_buffered_seal(77, 0, TfIndex::M1, 1_716_023_700, 101.0);
        assert_eq!(pipeline.submit(seal, now), SubmitOutcome::Buffered);
        let mut scratch = Vec::with_capacity(4);
        let outcome = crate::seal_writer_task::drain_once_reusing(
            &mut pipeline,
            &mut writer,
            4,
            now,
            &mut scratch,
        );
        assert_eq!(outcome.ring_seals_popped, 1);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.rescued_dropped, 1);
        assert_eq!(outcome.rescued_dropped_below_floor, 0);
        assert_eq!(outcome.rescued_to_spill, 0);
        assert_eq!(outcome.rescued_to_dlq, 0);
        assert!(scratch.is_empty());
        assert_eq!(
            writer.pending_count(),
            0,
            "failed bytes are discarded after rescue"
        );
        assert_eq!(writer.buffer_byte_count(), 0);
        assert!(pipeline.spill_failure.failing.load(Ordering::Relaxed));
        assert!(pipeline.dlq_failure.failing.load(Ordering::Relaxed));
        // The original failure plus this failed rescue remain one episode.
        assert_eq!(
            pipeline
                .spill_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            2
        );
        assert_eq!(
            pipeline
                .dlq_failure
                .failed_in_episode
                .load(Ordering::Relaxed),
            2
        );
    }

    #[test]
    fn test_spill_recovery_ends_the_dlq_episode_so_a_later_double_failure_logs() {
        // 2026-10-30 review: spill+DLQ fail, the spill recovers (QuestDB still
        // down, so no clean flush), then both fail again. The second outage
        // must open a NEW DLQ episode instead of adding to the first.
        let base = std::env::temp_dir().join(format!(
            "tickvault-seal-pipeline-dlq-episode-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base dir");
        let spill_as_file = base.join("spill");
        let dlq_as_file = base.join("dlq");
        std::fs::write(&spill_as_file, b"blocker").expect("spill blocker");
        std::fs::write(&dlq_as_file, b"blocker").expect("dlq blocker");
        let p = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1,
            spill_as_file.clone(),
            dlq_as_file.clone(),
        );
        let now = jan1_noon_utc();
        let seal = |sid| mk_buffered_seal(sid, 0, TfIndex::M1, 1_716_023_700, 100.0);
        assert!(matches!(
            p.rescue_in_flight(seal(1), now),
            SubmitOutcome::Dropped(_)
        ));
        assert!(p.dlq_failure.failing.load(Ordering::Relaxed));
        // The spill recovers: the DLQ is not reached, its episode ends.
        std::fs::remove_file(&spill_as_file).expect("remove spill blocker");
        assert_eq!(p.rescue_in_flight(seal(2), now), SubmitOutcome::Spilled);
        assert!(!p.dlq_failure.failing.load(Ordering::Relaxed));
        assert_eq!(p.dlq_failure.failed_in_episode.load(Ordering::Relaxed), 0);
        // The next DLQ failure therefore opens a fresh episode (its warn logs).
        // Not driven through a real spill failure: the spill writer keeps its
        // day file open, so a blocker placed after a successful write cannot
        // make it fail again inside one test.
        assert!(
            p.dlq_failure.open(),
            "a later DLQ failure opens a new episode"
        );
        assert_eq!(p.dlq_failure.failed_in_episode.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_floor_payload_constant_equals_the_serialised_record_length() {
        // The floor check reads SEAL_SPILL_RECORD_SIZE instead of building
        // the record: the two must stay equal or the verdict would move.
        let s = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        assert_eq!(
            SerializedSeal::from(&s).to_bytes().len(),
            SEAL_SPILL_RECORD_SIZE
        );
    }

    #[test]
    fn test_blind_probe_tier_label_literal_matches_the_const() {
        // `has_room` writes the label as the literal "seal" so the metrics
        // macro takes its static arm; the const that seeds the series must
        // name the same value, and the source must keep the literal.
        assert_eq!(SEAL_BLIND_PROBE_TIER, "seal");
        let src = include_str!("seal_absorption.rs");
        let needle = concat!(
            "counter!(\"tv_spill_free_probe_blind_total\", \"tier\" => ",
            "SEAL_BLIND_PROBE_TIER"
        );
        assert!(!src.contains(needle), "the allocating const label is back");
    }

    #[test]
    fn test_submit_dlq_failure_returns_dropped_with_seal() {
        // Force BOTH tier-2 spill AND tier-3 DLQ to fail by pointing
        // each at a pre-created FILE so `create_dir_all` errs. The
        // call must return SubmitOutcome::Dropped(evicted_seal).
        let mut spill_as_file = std::env::temp_dir();
        spill_as_file.push(format!(
            "tickvault-seal-pipeline-spill-blocker-{}-{}",
            "submit-dropped",
            std::process::id()
        ));
        let mut dlq_as_file = std::env::temp_dir();
        dlq_as_file.push(format!(
            "tickvault-seal-pipeline-dlq-blocker-{}-{}",
            "submit-dropped",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_dir_all(&spill_as_file);
        let _ = std::fs::remove_file(&dlq_as_file);
        let _ = std::fs::remove_dir_all(&dlq_as_file);
        std::fs::write(&spill_as_file, b"file").expect("create spill blocker");
        std::fs::write(&dlq_as_file, b"file").expect("create dlq blocker");
        let mut p = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1,
            spill_as_file.clone(),
            dlq_as_file.clone(),
        );
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        match p.submit(s2, now) {
            SubmitOutcome::Dropped(lost) => {
                // The evicted oldest = s1 — that's what's lost.
                assert_eq!(lost.security_id, 13);
                assert_eq!(lost.state.close, 100.0);
            }
            other => panic!("expected Dropped, got {other:?}"),
        }
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_file(&dlq_as_file);
    }

    #[test]
    fn test_submit_outcomes_are_distinct() {
        // Every variant of SubmitOutcome must compare unequal to the
        // others — operator's "tv_seal_absorption_total{tier=...}"
        // counter relies on this.
        let s = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let buffered = SubmitOutcome::Buffered;
        let spilled = SubmitOutcome::Spilled;
        let dlq = SubmitOutcome::DlqWritten;
        let dropped = SubmitOutcome::Dropped(s);
        // Deep audit DA-14: the floor refusal is its own outcome, never equal
        // to a tier failure, so the page can say which one happened.
        let below_floor = SubmitOutcome::DroppedBelowFloor(mk_buffered_seal(
            13,
            0,
            TfIndex::M1,
            1_716_023_700,
            100.0,
        ));
        assert_ne!(buffered, spilled);
        assert_ne!(buffered, dlq);
        assert_ne!(buffered, dropped);
        assert_ne!(spilled, dlq);
        assert_ne!(spilled, dropped);
        assert_ne!(dlq, dropped);
        for other in [&buffered, &spilled, &dlq, &dropped] {
            assert_ne!(&below_floor, other);
        }
    }

    #[test]
    fn test_pop_oldest_returns_fifo_order() {
        let (spill, dlq) = temp_pair("pop-fifo");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..3 {
            let s = mk_buffered_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            );
            assert_eq!(p.submit(s, now), SubmitOutcome::Buffered);
        }
        assert_eq!(p.pop_oldest().expect("first").security_id, 13);
        assert_eq!(p.pop_oldest().expect("second").security_id, 14);
        assert_eq!(p.pop_oldest().expect("third").security_id, 15);
        assert!(p.pop_oldest().is_none());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_all_drains_in_fifo_order_and_empties_ring() {
        let (spill, dlq) = temp_pair("drain-fifo");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..5 {
            let s = mk_buffered_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            );
            assert_eq!(p.submit(s, now), SubmitOutcome::Buffered);
        }
        let mut collected: Vec<u64> = Vec::new();
        p.drain_all(|seal| collected.push(seal.security_id));
        assert_eq!(collected, vec![13, 14, 15, 16, 17]);
        assert_eq!(p.ring_len(), 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_all_on_empty_ring_is_noop() {
        let (spill, dlq) = temp_pair("drain-empty");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let mut count = 0;
        p.drain_all(|_| count += 1);
        assert_eq!(count, 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_overflow_evicts_oldest_not_newest() {
        // L-C1: drop-OLDEST FIFO. The evicted seal MUST be the oldest
        // (s1), not the newest (s3). Verified by inspecting the spill
        // file: s1 must be there, s2 + s3 must remain in the ring.
        let (spill, dlq) = temp_pair("evict-oldest");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(2, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        p.submit(s1, now);
        p.submit(s2, now);
        p.submit(s3, now);
        // Ring should now hold [s2, s3] in FIFO order.
        assert_eq!(p.pop_oldest().expect("first").security_id, 25);
        assert_eq!(p.pop_oldest().expect("second").security_id, 51);
        assert!(p.pop_oldest().is_none());
        // Spill should hold s1.
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = writer.read_all(now).expect("read spill");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].security_id, 13);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_overflow_distinguishes_segments_for_i_p1_11() {
        // I-P1-11: the eviction path must preserve composite key
        // (security_id, exchange_segment_code). Same security_id with
        // different segments must round-trip distinctly through tier-2
        // spill.
        let (spill, dlq) = temp_pair("evict-i-p1-11");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(2, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let seg0 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let seg1 = mk_buffered_seal(13, 1, TfIndex::M1, 1_716_024_300, 200.0);
        let filler = mk_buffered_seal(99, 0, TfIndex::M1, 1_716_024_900, 300.0);
        p.submit(seg0, now);
        p.submit(seg1, now);
        // 3rd submit evicts seg0 (oldest). Spill receives composite-key-distinct seg0.
        p.submit(filler, now);
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = writer.read_all(now).expect("read spill");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].security_id, 13);
        assert_eq!(drained[0].exchange_segment_code, 0);
        // seg1 (security_id=13, segment=1) must STILL be in the ring,
        // not collapsed with seg0.
        assert_eq!(p.ring_len(), 2);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_ring_capacity_accessor_returns_configured_value() {
        let (spill, dlq) = temp_pair("ring-capacity");
        let p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(17, spill.clone(), dlq.clone());
        assert_eq!(p.ring_capacity(), 17);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_ring_len_tracks_inserts() {
        let (spill, dlq) = temp_pair("ring-len");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        assert_eq!(p.ring_len(), 0);
        for i in 0..3 {
            let s = mk_buffered_seal(
                13 + i,
                0,
                TfIndex::M1,
                1_716_023_700 + i as u32,
                100.0 + i as f64,
            );
            p.submit(s, now);
        }
        assert_eq!(p.ring_len(), 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_default_pipeline_uses_production_dirs() {
        let p = SealAbsorptionPipeline::default();
        // Ring capacity must match the locked constant.
        assert_eq!(
            p.ring_capacity(),
            tickvault_trading::candles::SEAL_BUFFER_CAPACITY
        );
    }

    #[test]
    fn test_new_pipeline_uses_production_dirs() {
        let p = SealAbsorptionPipeline::new();
        assert_eq!(
            p.ring_capacity(),
            tickvault_trading::candles::SEAL_BUFFER_CAPACITY
        );
    }

    #[test]
    fn test_repeated_submit_after_overflow_keeps_spilling() {
        // After the first overflow, every subsequent submit on a
        // capacity-1 ring must continue to evict-and-spill, NOT silently
        // succeed without spilling.
        let (spill, dlq) = temp_pair("repeated-spill");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s2, now), SubmitOutcome::Spilled);
        assert_eq!(p.submit(s3, now), SubmitOutcome::Spilled);
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = writer.read_all(now).expect("read spill");
        assert_eq!(drained.len(), 2);
        // First evicted = s1; second evicted = s2.
        assert_eq!(drained[0].security_id, 13);
        assert_eq!(drained[1].security_id, 25);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_submit_preserves_seal_payload_through_spill_round_trip() {
        // The full LiveCandleState must round-trip from BufferedSeal → ring →
        // eviction → spill file → on-disk SerializedSeal record without field
        // loss — the SIGN BASELINE included, since record format v3.
        //
        // ⚠ CORRECTED 2026-09-18 — this comment used to say the opposite, and
        // said it at length: that `bucket_open_prev_close` is "DELIBERATELY not
        // carried", that the field is "DEAD — no production code reads it", and
        // that "if a future change gives it a real reader, this assertion fails
        // and the record needs the field back."
        //
        // That future change is here. The 2026-09-18 directive made the
        // persisted `volume` SIGNED, and the sign is derived from
        // `close < bucket_open_prev_close` — so the field has a production
        // reader (`LiveCandleState::signed_volume`) and the record carries it
        // again at bytes 80..88, exactly where v1 had it. The prediction was
        // right and the test is re-blessed rather than loosened.
        //
        // What is NOT carried now is the pair that displaced it:
        // `net_volume_signed` / `net_volume_classified` left the record at v3
        // because the column they fed was deleted. The fixture sets them, so a
        // round-trip that quietly kept carrying them would fail this equality
        // — which is the same protection the old comment described, pointed at
        // the other field.
        let (spill, dlq) = temp_pair("preserve-fields");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M15, 1_716_023_700, 102.5);
        let filler = mk_buffered_seal(99, 0, TfIndex::M1, 1_716_024_300, 200.0);
        p.submit(s1, now);
        p.submit(filler, now);
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = writer.read_all(now).expect("read");
        let recovered = drained[0]
            .try_into_buffered_seal()
            .expect("valid tf_ordinal");

        // Whole-struct equality against an expectation with only the retired
        // pair cleared: every other field, the baseline included, still has to
        // match exactly.
        let mut expected = s1;
        expected.state.net_volume_signed = 0;
        expected.state.net_volume_classified = false;
        assert_eq!(recovered, expected);
        assert_eq!(
            recovered.state.bucket_open_prev_close, 24_400.0,
            "the sign baseline survived the ring → spill → disk → replay chain"
        );
        assert_eq!(
            recovered.state.signed_volume(),
            -1234,
            "and it still signs the bar, so a rescued sell bar comes back a sell bar"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_all_after_overflow_returns_only_currently_resident_seals() {
        // After overflow has evicted s1 to spill, drain_all must return
        // s2 + s3 only — NOT the evicted s1 (which is now on disk).
        let (spill, dlq) = temp_pair("drain-after-overflow");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(2, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        p.submit(s1, now);
        p.submit(s2, now);
        p.submit(s3, now);
        let mut collected: Vec<u64> = Vec::new();
        p.drain_all(|seal| collected.push(seal.security_id));
        assert_eq!(collected, vec![25, 51]);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_pipeline_dropped_outcome_carries_correct_seal_identity() {
        // When the cascade fully fails, the SubmitOutcome::Dropped
        // payload must be the EVICTED seal (s1, the oldest), NOT the
        // newly-inserted seal (s2, which is now in the ring).
        let mut spill_as_file = std::env::temp_dir();
        spill_as_file.push(format!(
            "tickvault-seal-pipeline-spill-id-blocker-{}-{}",
            "dropped-identity",
            std::process::id()
        ));
        let mut dlq_as_file = std::env::temp_dir();
        dlq_as_file.push(format!(
            "tickvault-seal-pipeline-dlq-id-blocker-{}-{}",
            "dropped-identity",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_dir_all(&spill_as_file);
        let _ = std::fs::remove_file(&dlq_as_file);
        let _ = std::fs::remove_dir_all(&dlq_as_file);
        std::fs::write(&spill_as_file, b"file").expect("blocker");
        std::fs::write(&dlq_as_file, b"file").expect("blocker");
        let mut p = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            1,
            spill_as_file.clone(),
            dlq_as_file.clone(),
        );
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        p.submit(s1, now);
        let outcome = p.submit(s2, now);
        match outcome {
            SubmitOutcome::Dropped(lost) => {
                // The OLDEST (s1) was evicted; that's what must be
                // reported as lost — NOT s2 (which is now buffered).
                assert_eq!(lost, s1);
                assert_ne!(lost, s2);
            }
            other => panic!("expected Dropped, got {other:?}"),
        }
        // s2 must still be in the ring.
        assert_eq!(p.ring_len(), 1);
        let _ = std::fs::remove_file(&spill_as_file);
        let _ = std::fs::remove_file(&dlq_as_file);
    }

    #[test]
    fn test_spill_handle_and_dlq_handle_share_the_pipelines_own_writers() {
        // Sharing the INSTANCE is the contract, not the directory: two
        // independent spill writers on one day-file each cache their own
        // append handle behind their own mutex and interleave partial writes.
        let dir = std::env::temp_dir().join(format!("tv-handle-share-{}", std::process::id()));
        let spill_dir = dir.join("spill");
        let dlq_dir = dir.join("dlq");
        std::fs::create_dir_all(&spill_dir).expect("spill dir");
        std::fs::create_dir_all(&dlq_dir).expect("dlq dir");

        let pipeline =
            SealAbsorptionPipeline::with_dirs_for_test(spill_dir.clone(), dlq_dir.clone());
        let a = pipeline.spill_handle();
        let b = pipeline.spill_handle();
        assert!(
            Arc::ptr_eq(&a, &b),
            "spill_handle must hand out the SAME writer, not a clone of its configuration"
        );
        let d1 = pipeline.dlq_handle();
        let d2 = pipeline.dlq_handle();
        assert!(
            Arc::ptr_eq(&d1, &d2),
            "dlq_handle must hand out the SAME writer for the same reason"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- escalation free-space floor (2026-09-01) ---------------------
    //
    // Seal spill was the ONE writer on the volume with no free-space floor,
    // no byte cap and no size prune. Found by adversarial review; the review
    // also proposed the fix that does not work (a floor inside `append_seal`,
    // which only redirects the bytes to the DLQ on the same volume).

    #[test]
    fn the_seal_floor_sits_between_the_tick_and_depth_floors() {
        // The const assert above enforces this at compile time; this test
        // states the ORDERING in the language of the ladder, so a reader who
        // changes one number sees why the other two constrain it.
        assert!(
            SEAL_ESCALATION_MIN_FREE_BYTES > SPILL_MIN_FREE_HEADROOM_BYTES,
            "seals must be refused BEFORE ticks: a tick is a decision input, \
             a seal is derived from ticks"
        );
        assert!(
            SEAL_ESCALATION_MIN_FREE_BYTES < DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES,
            "depth must be refused BEFORE seals: depth is record-only and \
             carries ~24x the row volume"
        );
    }

    #[test]
    fn has_room_to_escalate_fails_open_when_the_probe_cannot_answer() {
        // A probe that cannot answer. (Before DA-14 this used a missing
        // directory; the probe now reads its nearest existing ancestor, so a
        // missing directory is no longer blind and the failure is injected.)
        // Blind must ALLOW here — unlike depth — because a refused seal is a
        // candle that exists nowhere else, and one failed free-space probe must never be
        // able to start discarding candles.
        let mut missing = std::env::temp_dir();
        missing.push(format!(
            "tickvault-seal-floor-absent-{}-{}",
            std::process::id(),
            "blind"
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let dlq = missing.join("dlq");
        let mut pipeline = SealAbsorptionPipeline::with_dirs_for_test(missing.clone(), dlq);
        pipeline.set_free_probe_for_test(|_| None);
        assert!(
            pipeline.has_room_to_escalate(128, 1_000),
            "a blind probe must fail OPEN for the seal tier"
        );
    }

    #[test]
    fn has_room_to_escalate_refuses_when_the_floor_cannot_be_left_behind() {
        let (spill, dlq) = temp_pair("floor-refuse");
        let pipeline = SealAbsorptionPipeline::with_dirs_for_test(spill, dlq);
        // A payload so large that `payload + floor` cannot fit on any real
        // volume. This exercises the REFUSE arm deterministically without
        // needing to actually fill a disk.
        assert!(
            !pipeline.has_room_to_escalate(u64::MAX / 2, 2_000),
            "a write that cannot leave the floor behind must be refused"
        );
        // And an ordinary 128-byte seal on a working volume must still land.
        assert!(
            pipeline.has_room_to_escalate(128, 2_000),
            "the floor must not refuse an ordinary seal on a healthy volume — \
             a floor that always refuses is not a floor, it is an outage"
        );
    }

    #[test]
    fn the_free_space_probe_is_throttled_so_a_burst_costs_one_probe() {
        // `spill_free_bytes` makes a `statvfs` call (a forked `df` until 2026-10-12), and this path is reachable from the
        // frame drain. An unthrottled probe would spawn a process per seal
        // during exactly the burst it exists to survive.
        let (spill, dlq) = temp_pair("floor-throttle");
        let pipeline = SealAbsorptionPipeline::with_dirs_for_test(spill, dlq);

        assert!(pipeline.has_room_to_escalate(128, 10_000));
        let first = pipeline.floor.last_probe_secs.load(Ordering::Relaxed);
        assert_eq!(first, 10_000, "the first call must probe");

        // Inside the interval: the stamp must NOT move, i.e. no new fork.
        for t in 10_001..10_000 + SEAL_DISK_PROBE_INTERVAL_SECS {
            assert!(pipeline.has_room_to_escalate(128, t));
            assert_eq!(
                pipeline.floor.last_probe_secs.load(Ordering::Relaxed),
                first,
                "a call {t} seconds in must reuse the cached verdict"
            );
        }

        // At the interval boundary it probes again.
        assert!(pipeline.has_room_to_escalate(128, 10_000 + SEAL_DISK_PROBE_INTERVAL_SECS));
        assert_eq!(
            pipeline.floor.last_probe_secs.load(Ordering::Relaxed),
            10_000 + SEAL_DISK_PROBE_INTERVAL_SECS,
            "the cache must expire after the interval, or a disk that filled \
             up mid-session would never be noticed"
        );
    }

    /// Names the host precondition the escalation tests silently depend on.
    ///
    /// Added 2026-09-01 after `cargo test -p tickvault-storage` produced 30
    /// failures on a container with 520 MB free. Every one of them read
    /// `left: 0, right: 1` — because below [`SEAL_ESCALATION_MIN_FREE_BYTES`]
    /// the escalation chain correctly REFUSES to spill, so nothing is there to
    /// drain. The code was right and the disk was full, but nothing said so.
    ///
    /// This is the inverse of the false-OK this repository keeps retiring: a
    /// false RED, which is just as corrosive because it teaches people to
    /// re-run until green. One test that names both numbers turns thirty
    /// opaque failures into a one-line diagnosis.
    ///
    /// It asserts a REAL precondition rather than skipping: a skip would be a
    /// silent pass, and the whole point is to be loud.
    #[test]
    fn seal_escalation_tests_require_free_disk_and_say_so_when_they_do_not() {
        let dir = std::env::temp_dir();
        let Some(free) = spill_free_bytes(&dir) else {
            // A blind probe is not a test failure — the escalation path itself
            // fails OPEN here, so the suite is still meaningful.
            return;
        };
        assert!(
            free >= SEAL_ESCALATION_MIN_FREE_BYTES,
            "HOST PRECONDITION UNMET, not a code defect: this volume has {free} \
             bytes free but the seal escalation floor is {floor} bytes \
             (SEAL_ESCALATION_MIN_FREE_BYTES). Below that floor the chain \
             REFUSES to spill by design, so escalation tests see an empty spill \
             file and fail as `left: 0, right: 1` with no hint of why. Free up \
             disk (`cargo clean` usually does it) and re-run — do NOT change \
             the floor to make tests pass.",
            free = free,
            floor = SEAL_ESCALATION_MIN_FREE_BYTES,
        );
    }

    /// Z6, path C: a ring eviction the spill refused went to the dead-letter
    /// file. The spill ledger records it, so the amend committed later is
    /// mirrored to the spill and the boot drain ends on it.
    #[test]
    fn test_regression_z6_evicted_seal_dead_lettered_mirrors_live_amend() {
        let (spill, dlq) = temp_pair("z6-evicted-dlq");
        std::fs::remove_dir_all(&spill).expect("remove spill dir");
        std::fs::write(&spill, b"not a directory").expect("block the spill dir");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let mut original = mk_buffered_seal(13, 2, TfIndex::M1, 34_260, 99.0);
        original.state.tick_count = 4;
        let mut amended = original;
        amended.state.tick_count = 5;
        assert_eq!(p.submit(original, now), SubmitOutcome::Buffered);
        assert_eq!(
            p.submit(mk_buffered_seal(25, 2, TfIndex::M1, 34_260, 99.0), now),
            SubmitOutcome::DlqWritten
        );

        std::fs::remove_file(&spill).expect("unblock");
        std::fs::create_dir_all(&spill).expect("spill dir");
        assert_eq!(p.note_live_commits(&[amended], now), 1);
        let on_disk = p.spill_handle().read_all(now).expect("read spill");
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].tick_count, 5);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_sync_escalated_syncs_what_both_tiers_wrote() {
        let (spill, dlq) = temp_pair("sync-escalated");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        assert!(p.sync_escalated(), "nothing written: nothing to do");
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s2, now), SubmitOutcome::Spilled);
        let record =
            crate::seal_dlq::SealDlqRecord::from(&crate::seal_spill::SerializedSeal::from(
                &mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0),
            ));
        p.dlq_handle()
            .append_record(&record, now)
            .expect("dlq append");
        assert!(p.spill_handle().has_unsynced_writes());
        assert!(p.dlq_handle().has_unsynced_writes());
        assert!(p.has_pending_sync());

        assert!(p.sync_escalated(), "both syncs succeed");
        assert!(!p.spill_handle().has_unsynced_writes());
        assert!(!p.dlq_handle().has_unsynced_writes());
        assert!(!p.has_pending_sync());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_has_pending_sync_tracks_spill_and_dlq() {
        let (spill, dlq) = temp_pair("has-pending-sync");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        assert!(!p.has_pending_sync(), "fresh pipeline has nothing to sync");
        assert!(!p.spill_handle().has_pending_sync());
        assert!(!p.dlq_handle().has_pending_sync());

        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        assert_eq!(p.submit(s2, now), SubmitOutcome::Spilled);
        assert!(p.spill_handle().has_pending_sync());
        assert!(p.has_pending_sync());
        assert!(p.sync_escalated());
        assert!(!p.has_pending_sync());

        let record =
            crate::seal_dlq::SealDlqRecord::from(&crate::seal_spill::SerializedSeal::from(
                &mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0),
            ));
        p.dlq_handle()
            .append_record(&record, now)
            .expect("dlq append");
        assert!(p.dlq_handle().has_pending_sync());
        assert!(p.has_pending_sync());
        assert!(p.sync_escalated());
        assert!(!p.has_pending_sync());
        cleanup(&spill, &dlq);
    }

    // ---- deep audit DA-14: the candle disk floor says why ----------------

    const LOW_FREE: u64 = 1024 * 1024 * 1024; // 1 GiB, below the 4 GiB floor
    const HIGH_FREE: u64 = 64 * 1024 * 1024 * 1024; // 64 GiB, well above it

    /// A ring eviction refused at the floor is `DroppedBelowFloor`, not the
    /// `Dropped` that means "spill and DLQ both failed", and the episode
    /// latch opens on it and closes on the next escalation let through.
    #[test]
    fn test_regression_da14_floor_refusal_is_its_own_outcome_and_closes() {
        let (spill, dlq) = temp_pair("da14-floor-outcome");
        let mut p =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(1, spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(LOW_FREE));
        let now = jan1_noon_utc();
        let s1 = mk_buffered_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0);
        let s2 = mk_buffered_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0);
        let s3 = mk_buffered_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0);
        assert_eq!(p.submit(s1, now), SubmitOutcome::Buffered);
        match p.submit(s2, now) {
            SubmitOutcome::DroppedBelowFloor(lost) => assert_eq!(lost.security_id, 13),
            other => panic!("a floor refusal must say so, got {other:?}"),
        }
        assert!(
            p.floor.floor_refusing.load(Ordering::Relaxed),
            "the episode opened"
        );
        assert_eq!(p.floor.floor_refused_in_episode.load(Ordering::Relaxed), 1);
        // Nothing was written: the floor refuses before either tier.
        let writer = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        assert!(writer.read_all(now).expect("read spill").is_empty());

        // Space comes back; the next probe (one interval later) lets the
        // eviction through and closes the episode.
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        let later = now + SEAL_DISK_PROBE_INTERVAL_SECS;
        assert_eq!(p.submit(s3, later), SubmitOutcome::Spilled);
        assert!(
            !p.floor.floor_refusing.load(Ordering::Relaxed),
            "the episode closed"
        );
        assert_eq!(p.floor.floor_refused_in_episode.load(Ordering::Relaxed), 0);
        cleanup(&spill, &dlq);
    }

    /// A backward clock step must not freeze a cached "below the floor"
    /// verdict until the clock catches up with the last probe.
    #[test]
    fn test_regression_da14_backward_clock_step_probes_again() {
        let (spill, dlq) = temp_pair("da14-clock-step");
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(LOW_FREE));
        assert!(
            !p.has_room_to_escalate(128, 10_000),
            "below the floor: refused"
        );
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        // The clock stepped back an hour. The disk now has room, and the
        // floor must see it rather than reuse the verdict stamped at 10_000.
        assert!(
            p.has_room_to_escalate(128, 10_000 - 3_600),
            "a clock that reads earlier than the last probe must probe again"
        );
        cleanup(&spill, &dlq);
    }

    /// Plan item US1-C: the shutdown chunk buffer is handed out empty and
    /// taken back emptied, keeping its capacity for the next rescue.
    #[test]
    fn test_take_rescue_chunk_and_return_rescue_chunk_keep_the_capacity() {
        let (spill, dlq) = temp_pair("rescue-chunk");
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        let mut chunk = p.take_rescue_chunk();
        assert!(chunk.is_empty());
        chunk.push(us1c_seal(1, 1_716_023_700, 1, 100.0));
        chunk.reserve(64);
        let capacity = chunk.capacity();
        p.return_rescue_chunk(chunk);
        let again = p.take_rescue_chunk();
        assert!(again.is_empty(), "returned emptied");
        assert_eq!(again.capacity(), capacity, "capacity kept");
        cleanup(&spill, &dlq);
    }

    /// Plan item US1-C: `prefault_ledger` touches the whole ledger table and
    /// leaves the writer as a fresh one (a later bar is still written).
    #[test]
    fn test_prefault_ledger_touches_the_table_and_changes_no_answer() {
        let (spill, dlq) = temp_pair("prefault-ledger");
        let p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        assert!(
            p.spill_handle().prefault_ledger() >= crate::seal_spill::SEAL_SPILL_LEDGER_CAPACITY
        );
        let seal = SerializedSeal::from(&us1c_seal(5, 1_716_023_700, 3, 100.0));
        assert!(!p.spill_handle().holds_a_fuller_copy(&seal));
        p.spill_handle()
            .append_seal(&seal, jan1_noon_utc())
            .expect("write");
        assert_eq!(
            p.spill_handle().disk_writes_for_test(),
            1,
            "written, not skipped"
        );
        cleanup(&spill, &dlq);
    }

    /// Plan item US1-C: a group fits above the floor only if all of it does;
    /// a free-space answer at exactly floor + group passes, one byte less
    /// refuses.
    #[test]
    fn test_has_room_for_seals_needs_room_for_the_whole_group() {
        fn exact(_: &Path) -> Option<u64> {
            Some(SEAL_ESCALATION_MIN_FREE_BYTES + 512 * SEAL_SPILL_RECORD_SIZE as u64)
        }
        let (spill, dlq) = temp_pair("floor-group");
        let mut floor = SealDiskFloor::new(spill.clone());
        floor.set_free_probe_for_test(exact);
        let group = 512 * SEAL_SPILL_RECORD_SIZE as u64;
        assert!(floor.has_room_for_seals(group, 512, 5_000));
        assert!(!floor.has_room_for_seals(group + 1, 512, 5_000));
        floor.set_free_probe_for_test(|_| None);
        // A blind probe lets the group through (fail open), as one seal.
        assert!(floor.has_room_for_seals(group, 512, 5_000 + SEAL_DISK_PROBE_INTERVAL_SECS));
        cleanup(&spill, &dlq);
    }

    /// Audit PR L, L2: the floor as its own type opens an episode on the
    /// first refusal and closes it on the next pass, and caches its probe.
    #[test]
    fn test_seal_disk_floor_note_refusal_note_cleared_and_free_bytes_throttled() {
        let (spill, dlq) = temp_pair("floor-type");
        let mut floor = SealDiskFloor::new(spill.clone());
        floor.set_free_probe_for_test(|_| Some(LOW_FREE));
        assert!(!floor.has_room(128, 5_000), "below the floor");
        assert_eq!(floor.free_bytes_throttled(5_001), Some(LOW_FREE), "cached");
        floor.note_refusal(13, 2);
        floor.note_refusal(13, 2);
        assert!(floor.floor_refusing.load(Ordering::Relaxed));
        assert_eq!(floor.floor_refused_in_episode.load(Ordering::Relaxed), 2);
        floor.note_cleared();
        assert!(!floor.floor_refusing.load(Ordering::Relaxed));
        assert_eq!(floor.floor_refused_in_episode.load(Ordering::Relaxed), 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_set_free_probe_for_test_replaces_the_probe() {
        let (spill, dlq) = temp_pair("da14-probe-hook");
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(7));
        assert_eq!(p.free_bytes_throttled(1_000), Some(7));
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_seal_free_bytes_answers_for_an_existing_dir() {
        assert!(seal_free_bytes(&std::env::temp_dir()).is_some());
    }

    /// The production probe reads the nearest existing ancestor, so a spill
    /// folder not created yet does not make the floor blind.
    #[test]
    fn test_regression_da14_probe_of_a_missing_spill_dir_is_not_blind() {
        let mut missing = std::env::temp_dir();
        missing.push(format!(
            "tickvault-da14-missing-{}/spill/seals",
            std::process::id()
        ));
        assert!(!missing.exists());
        assert!(
            seal_free_bytes(&missing).is_some(),
            "a spill folder that does not exist yet must be probed through its \
             nearest existing ancestor, not read as a failed probe"
        );
        let p = SealAbsorptionPipeline::with_dirs_for_test(missing.clone(), missing.join("dlq"));
        // The verdict depends on this host's free space; only the probe's
        // blindness is under test.
        let _ = p.has_room_to_escalate(128, 1_000);
        assert_ne!(
            p.floor.last_free_bytes.load(Ordering::Relaxed),
            u64::MAX,
            "the pipeline's own probe of a missing spill folder must not be blind"
        );
    }

    // ---- plan item US1-C: the batch rescue ---------------------------------

    /// A seal with a chosen tick count, so the spill ledger's "fuller copy"
    /// rule has something to compare.
    fn us1c_seal(sid: u64, bucket: u32, ticks: u32, close: f64) -> BufferedSeal {
        let mut seal = mk_buffered_seal(sid, 1, TfIndex::M1, bucket, close);
        seal.state.tick_count = ticks;
        seal.state.volume = u64::from(ticks) * 10;
        seal
    }

    fn us1c_bytes(writer_dir: &Path, now: i64) -> Vec<[u8; SEAL_SPILL_RECORD_SIZE]> {
        SealSpillWriter::with_spill_dir_for_test(writer_dir.to_path_buf())
            .read_all(now)
            .expect("read spill")
            .iter()
            .map(SerializedSeal::to_bytes)
            .collect()
    }

    fn us1c_per_seal(
        p: &SealAbsorptionPipeline,
        seals: &[BufferedSeal],
        now: i64,
    ) -> RescueBatchOutcome {
        let mut outcome = RescueBatchOutcome::default();
        for seal in seals {
            SealAbsorptionPipeline::tally(&mut outcome, &p.rescue_in_flight(*seal, now));
        }
        outcome
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]
        /// On a healthy disk the batch gives the same per-seal results as one
        /// rescue per seal and writes exactly the same records in the same
        /// order, repeated bars and superseded copies included (a group that
        /// repeats a bar takes the per-seal path).
        #[test]
        fn test_us1c_batch_rescue_writes_the_same_bytes_and_outcomes_as_per_seal(
            raw in proptest::collection::vec((1u64..4, 0u32..3, 1u32..9, 90.0f64..110.0), 1..40)
        ) {
            let (spill_a, dlq_a) = temp_pair("us1c-eq-a");
            let (spill_b, dlq_b) = temp_pair("us1c-eq-b");
            let now = jan1_noon_utc();
            let seals: Vec<BufferedSeal> = raw
                .iter()
                .map(|&(sid, b, ticks, close)| us1c_seal(sid, 1_716_023_700 + b * 60, ticks, close))
                .collect();
            let mut a = SealAbsorptionPipeline::with_dirs_for_test(spill_a.clone(), dlq_a.clone());
            a.set_free_probe_for_test(|_| Some(HIGH_FREE));
            let mut b = SealAbsorptionPipeline::with_dirs_for_test(spill_b.clone(), dlq_b.clone());
            b.set_free_probe_for_test(|_| Some(HIGH_FREE));

            let expected = us1c_per_seal(&a, &seals, now);
            let mut batch = seals.clone();
            let got = b.rescue_in_flight_batch(&mut batch, now);

            proptest::prop_assert_eq!(got, expected);
            proptest::prop_assert!(batch.is_empty(), "the batch is drained");
            proptest::prop_assert_eq!(us1c_bytes(&spill_b, now), us1c_bytes(&spill_a, now));
            proptest::prop_assert!(
                b.spill_handle().disk_writes_for_test() <= a.spill_handle().disk_writes_for_test(),
                "never more writes than the per-seal path"
            );
            cleanup(&spill_a, &dlq_a);
            cleanup(&spill_b, &dlq_b);
        }
    }

    /// A partial write keeps the whole records that landed (counted
    /// `spilled`, readable in the spill) and sends only the rest to the DLQ.
    #[test]
    fn test_us1c_batch_rescue_partial_write_keeps_landed_records_and_dead_letters_the_rest() {
        let (spill, dlq) = temp_pair("us1c-partial");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        // 3 whole records and part of a fourth land, then the disk is full.
        p.spill_handle()
            .fail_batch_writes_after_for_test(3 * SEAL_SPILL_RECORD_SIZE as u64 + 40);
        let mut seals: Vec<BufferedSeal> = (0..10)
            .map(|i| us1c_seal(100 + i, 1_716_023_700, 5, 100.0))
            .collect();
        let got = p.rescue_in_flight_batch(&mut seals, now);
        assert_eq!(
            got,
            RescueBatchOutcome {
                spilled: 3,
                dlq_written: 7,
                dropped: 0,
                dropped_below_floor: 0
            }
        );
        let on_disk = us1c_bytes(&spill, now);
        assert_eq!(on_disk.len(), 3, "the torn fourth record was cut back");
        let dlq_writer = SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
        let dead: Vec<u64> = dlq_writer
            .read_all(now)
            .expect("read dlq")
            .iter()
            .map(|r| r.security_id)
            .collect();
        assert_eq!(
            dead,
            (103..110).collect::<Vec<u64>>(),
            "only the seals after the kept ones"
        );
        assert!(
            p.spill_failure.failing.load(Ordering::Relaxed),
            "the spill episode opened"
        );
        assert_eq!(
            p.spill_failure.failed_in_episode.load(Ordering::Relaxed),
            1,
            "one failed write, counted once"
        );
        cleanup(&spill, &dlq);
    }

    /// When the run does not fit above the disk floor but single seals do,
    /// the batch falls back to the per-seal path: the old behaviour exactly.
    #[test]
    fn test_us1c_batch_rescue_below_floor_falls_back_to_per_seal() {
        fn three_records_above_the_floor(_: &Path) -> Option<u64> {
            Some(SEAL_ESCALATION_MIN_FREE_BYTES + 3 * SEAL_SPILL_RECORD_SIZE as u64)
        }
        let (spill, dlq) = temp_pair("us1c-floor");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(three_records_above_the_floor);
        let mut seals: Vec<BufferedSeal> = (0..10)
            .map(|i| us1c_seal(200 + i, 1_716_023_700, 5, 100.0))
            .collect();
        let got = p.rescue_in_flight_batch(&mut seals, now);
        assert_eq!(
            got.spilled, 10,
            "each single seal still fits above the floor"
        );
        assert_eq!(
            p.spill_handle().disk_writes_for_test(),
            10,
            "the per-seal path ran: one write per seal"
        );
        // Below the floor for single seals too: every seal refused, as before.
        p.set_free_probe_for_test(|_| Some(LOW_FREE));
        let later = now + SEAL_DISK_PROBE_INTERVAL_SECS;
        let mut more: Vec<BufferedSeal> = (0..4)
            .map(|i| us1c_seal(300 + i, 1_716_023_760, 5, 100.0))
            .collect();
        let got = p.rescue_in_flight_batch(&mut more, later);
        assert_eq!(
            got,
            RescueBatchOutcome {
                spilled: 0,
                dlq_written: 0,
                dropped: 4,
                dropped_below_floor: 4
            }
        );
        cleanup(&spill, &dlq);
    }

    /// An empty run writes nothing and touches no episode.
    #[test]
    fn test_rescue_in_flight_batch_of_nothing_is_a_no_op() {
        let (spill, dlq) = temp_pair("us1c-empty");
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        let mut none: Vec<BufferedSeal> = Vec::new();
        assert_eq!(
            p.rescue_in_flight_batch(&mut none, jan1_noon_utc()),
            RescueBatchOutcome::default()
        );
        assert_eq!(p.spill_handle().disk_writes_for_test(), 0);
        cleanup(&spill, &dlq);
    }

    /// A group holding two copies of one bar takes the per-seal path: the
    /// fuller copy is written, the emptier one after it is not (review
    /// finding: one batch write would have written both, and the mid-session
    /// replay can end on the last copy it reads).
    #[test]
    fn test_us1c_a_group_repeating_a_bar_writes_only_the_fuller_copy() {
        let (spill, dlq) = temp_pair("us1c-repeat");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        let fuller = us1c_seal(7, 1_716_023_700, 6, 101.0);
        let other = us1c_seal(8, 1_716_023_700, 3, 99.0);
        let emptier = us1c_seal(7, 1_716_023_700, 1, 100.0);
        let mut group = vec![fuller, other, emptier];
        let got = p.rescue_in_flight_batch(&mut group, now);
        assert_eq!(
            got.spilled, 3,
            "the emptier copy is kept by the fuller one, as before"
        );
        let on_disk: Vec<(u64, u32)> = SealSpillWriter::with_spill_dir_for_test(spill.clone())
            .read_all(now)
            .expect("read spill")
            .iter()
            .map(|s| (s.security_id, s.tick_count))
            .collect();
        assert_eq!(
            on_disk,
            vec![(7, 6), (8, 3)],
            "the emptier copy is not written"
        );
        assert_eq!(
            p.spill_handle().disk_writes_for_test(),
            2,
            "the per-seal path ran"
        );
        cleanup(&spill, &dlq);
    }

    /// After a failed group write, a seal whose fuller copy is already on
    /// disk counts `spilled` with no write (the per-seal path reports it so),
    /// never DLQ or dropped; the seal that did need writing goes to the DLQ.
    #[test]
    fn test_us1c_a_superseded_seal_after_a_failed_write_counts_spilled() {
        let (spill, dlq) = temp_pair("us1c-superseded-after-fail");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        assert_eq!(
            p.rescue_in_flight(us1c_seal(7, 1_716_023_700, 6, 101.0), now),
            SubmitOutcome::Spilled
        );
        p.spill_handle().fail_batch_writes_after_for_test(0);
        let mut group = vec![
            us1c_seal(9, 1_716_023_700, 2, 98.0),
            us1c_seal(7, 1_716_023_700, 1, 100.0),
        ];
        let got = p.rescue_in_flight_batch(&mut group, now);
        assert_eq!(
            got,
            RescueBatchOutcome {
                spilled: 1,
                dlq_written: 1,
                dropped: 0,
                dropped_below_floor: 0
            }
        );
        let dead: Vec<u64> = SealDlqWriter::with_dlq_dir_for_test(dlq.clone())
            .read_all(now)
            .expect("read dlq")
            .iter()
            .map(|r| r.security_id)
            .collect();
        assert_eq!(dead, vec![9], "only the seal that needed a write");
        cleanup(&spill, &dlq);
    }

    /// The spill write fails and the DLQ refuses too: every seal of the group
    /// is `dropped` (the caller pages AGGREGATOR-DROP-01), each DLQ failure is
    /// counted on the DLQ episode, and the spill episode counts one write.
    #[test]
    fn test_us1c_dlq_failing_after_a_failed_spill_write_counts_every_seal_dropped() {
        let (spill, dlq) = temp_pair("us1c-dlq-fails");
        // The DLQ folder is a plain file, so every DLQ append fails.
        std::fs::remove_dir_all(&dlq).expect("remove dlq dir");
        std::fs::write(&dlq, b"not a folder").expect("block dlq");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        p.spill_handle().fail_batch_writes_after_for_test(0);
        let mut group: Vec<BufferedSeal> = (0..3)
            .map(|i| us1c_seal(400 + i, 1_716_023_700, 4, 100.0))
            .collect();
        let got = p.rescue_in_flight_batch(&mut group, now);
        assert_eq!(
            got,
            RescueBatchOutcome {
                spilled: 0,
                dlq_written: 0,
                dropped: 3,
                dropped_below_floor: 0
            }
        );
        assert_eq!(p.spill_failure.failed_in_episode.load(Ordering::Relaxed), 1);
        assert_eq!(p.dlq_failure.failed_in_episode.load(Ordering::Relaxed), 3);
        let _ = std::fs::remove_file(&dlq);
        cleanup(&spill, &dlq);
    }

    /// A run longer than one group is written one group at a time, and a
    /// failed group does not stop the next group from trying the spill.
    #[test]
    fn test_us1c_a_long_run_is_written_in_groups() {
        let (spill, dlq) = temp_pair("us1c-groups");
        let now = jan1_noon_utc();
        let mut p = SealAbsorptionPipeline::with_dirs_for_test(spill.clone(), dlq.clone());
        p.set_free_probe_for_test(|_| Some(HIGH_FREE));
        let total = 2 * RESCUE_BATCH_MAX_SEALS + 7;
        let mut run: Vec<BufferedSeal> = (0..total)
            .map(|i| us1c_seal(1 + i as u64, 1_716_023_700, 4, 100.0))
            .collect();
        let got = p.rescue_in_flight_batch(&mut run, now);
        assert_eq!(got.spilled, total);
        assert_eq!(p.spill_handle().disk_writes_for_test(), 3);
        assert!(
            run.is_empty() && run.capacity() >= total,
            "drained, capacity kept"
        );
        cleanup(&spill, &dlq);
    }

    /// As in production: the ledger table mapped at boot (`SealSpillWriter::new`)
    /// and the day file already open from an earlier spill of the outage.
    /// The batch rescue's reused buffers are sized by one earlier group, as
    /// in a running process (production keeps one pipeline for its life).
    fn us1c_warm(p: &mut SealAbsorptionPipeline, now: i64) {
        p.spill_handle().prefault_ledger();
        let mut warm: Vec<BufferedSeal> = (0..RESCUE_BATCH_MAX_SEALS)
            .map(|i| us1c_seal(9_000_000 + i as u64, 1_000_000_000, 1, 1.0))
            .collect();
        let _ = p.rescue_in_flight_batch(&mut warm, now);
    }

    /// Wall-clock harness, `#[ignore]`d so a timing never becomes a flaky CI
    /// gate (plan item US1-C). Prints the rescue cost per seal, one write per
    /// seal against one batch write, at four run sizes. Run with
    /// `cargo test -p tickvault-storage --release --lib us1c_rescue_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement harness, not a gate — wall-clock timing, run in release on demand"]
    fn us1c_rescue_cost_per_seal_old_and_new() {
        const ROUNDS: usize = 15;
        for run in [1usize, 64, 1_024, RESCUE_BATCH_MAX_SEALS] {
            let mut old_ns = Vec::with_capacity(ROUNDS);
            let mut new_ns = Vec::with_capacity(ROUNDS);
            for round in 0..ROUNDS {
                let now = jan1_noon_utc();
                let seals: Vec<BufferedSeal> = (0..run)
                    .map(|i| {
                        let i = u32::try_from(i).expect("fits");
                        us1c_seal(
                            1 + u64::from(i),
                            1_716_023_700 + u32::try_from(round).expect("fits") * 60,
                            5,
                            100.0,
                        )
                    })
                    .collect();
                let (spill_a, dlq_a) = temp_pair("us1c-cost-old");
                let mut a =
                    SealAbsorptionPipeline::with_dirs_for_test(spill_a.clone(), dlq_a.clone());
                a.set_free_probe_for_test(|_| Some(HIGH_FREE));
                us1c_warm(&mut a, now);
                let started = std::time::Instant::now();
                let _ = us1c_per_seal(&a, &seals, now);
                old_ns.push(started.elapsed().as_nanos() as f64 / run as f64);
                cleanup(&spill_a, &dlq_a);

                let (spill_b, dlq_b) = temp_pair("us1c-cost-new");
                let mut b =
                    SealAbsorptionPipeline::with_dirs_for_test(spill_b.clone(), dlq_b.clone());
                b.set_free_probe_for_test(|_| Some(HIGH_FREE));
                us1c_warm(&mut b, now);
                let mut batch = seals.clone();
                let started = std::time::Instant::now();
                let _ = b.rescue_in_flight_batch(&mut batch, now);
                new_ns.push(started.elapsed().as_nanos() as f64 / run as f64);
                cleanup(&spill_b, &dlq_b);
            }
            old_ns.sort_by(f64::total_cmp);
            new_ns.sort_by(f64::total_cmp);
            let pick = |v: &[f64], q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
            tracing::info!(run, "us1c");
            #[allow(clippy::print_stderr)] // APPROVED: ignored timing harness output
            {
                eprintln!(
                    "US1C run={run:>6}  per-seal path: median {:>9.0} ns/seal max {:>9.0}  |  batch: median {:>7.0} ns/seal max {:>7.0}",
                    pick(&old_ns, 0.5),
                    pick(&old_ns, 1.0),
                    pick(&new_ns, 0.5),
                    pick(&new_ns, 1.0)
                );
            }
        }
    }

    /// Wall-clock split of the batch rescue cost (plan item US1-C), ignored.
    #[test]
    #[ignore = "measurement harness, not a gate — wall-clock timing, run in release on demand"]
    fn us1c_rescue_cost_split() {
        let run = 1_024usize;
        let now = jan1_noon_utc();
        let seals: Vec<BufferedSeal> = (0..run)
            .map(|i| us1c_seal(1 + i as u64, 1_716_023_700, 5, 100.0))
            .collect();
        let t = std::time::Instant::now();
        let ser: Vec<SerializedSeal> = seals.iter().map(SerializedSeal::from).collect();
        let from_ns = t.elapsed().as_nanos() as f64 / run as f64;
        let t = std::time::Instant::now();
        let mut sum = 0u64;
        for s in &ser {
            sum = sum.wrapping_add(u64::from(s.to_bytes()[0]));
        }
        let bytes_ns = t.elapsed().as_nanos() as f64 / run as f64;
        let (spill, dlq) = temp_pair("us1c-split");
        let w = SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let mut scratch = Vec::new();
        // Warm: open the day file once with an unrelated bar.
        let warm = SerializedSeal::from(&us1c_seal(999_999, 1_716_000_000, 5, 1.0));
        w.append_seals(std::iter::once(&warm), &mut scratch, now)
            .expect("warm");
        let t = std::time::Instant::now();
        w.append_seals(ser.iter(), &mut scratch, now)
            .expect("batch");
        let append_ns = t.elapsed().as_nanos() as f64 / run as f64;
        let t = std::time::Instant::now();
        w.append_seals(ser.iter(), &mut scratch, now)
            .expect("batch again (ledger warm, all superseded? no: equal copies)");
        let append2_ns = t.elapsed().as_nanos() as f64 / run as f64;
        #[allow(clippy::print_stderr)] // APPROVED: ignored timing harness output
        {
            eprintln!(
                "US1C-SPLIT from {from_ns:.0} ns/seal, to_bytes {bytes_ns:.0} ns/seal, append_seals (file open) {append_ns:.0} ns/seal, again {append2_ns:.0} ns/seal ({sum})"
            );
        }
        cleanup(&spill, &dlq);
    }
}
