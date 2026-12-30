//! Frame timing and task-liveness measurements on the live path (2026-10-02).
//!
//! Three instruments, all Prometheus-only, plus one phone page (below):
//!
//! 1. **Per-stage latency** — a fixed histogram per hot-path
//!    stage, recorded with four relaxed atomic operations and ZERO heap
//!    allocation, published as `tv_hot_path_stage_ns_bucket{stage,le}` /
//!    `_count` / `_sum` so `histogram_quantile()` works on it unchanged.
//! 2. **Stall counters** — every sample above its stage's budget also bumps
//!    `tv_hot_path_stage_over_budget_total{stage}`, and the worst sample of
//!    each publish window is `tv_hot_path_stage_max_ns{stage}`.
//! 2b. **Per-second percentiles** (2026-10-26, plan item K5) — once a
//!    second the publisher takes each stage's buckets minus the previous
//!    read (this second's samples only) and publishes p50 / p99 / p99.9 as
//!    `tv_hot_path_stage_{p50,p99,p999}_ns{stage}`, local `/metrics` only
//!    (no EMF name, no filter, no alarm). Each figure is the UPPER bound of
//!    the bucket the quantile falls in, so it reads up to 2× high, never
//!    low ([`stage_quantiles`]). A p99 over the stage's stall budget, in a
//!    window of at least [`P99_WARN_MIN_SAMPLES`], writes one coded
//!    `warn!` per episode (log only, never paged).
//! 3. **Task heartbeats** — `tv_task_heartbeat_age_seconds{task}` (time since
//!    the task last made progress) and `tv_task_busy_seconds{task}` (how long
//!    a writer thread has been inside ONE batch; 0 while idle). A task that
//!    stops making progress shows up within one publish interval.
//!
//! # The stall page (`HOT-PATH-STALL-01`, owner-approved 2026-10-02)
//!
//! The publisher thread also runs [`StallAlarm`]: in session, a watched
//! heartbeat older than [`STALL_PAGE_SECS`] or a stage sample longer than it
//! starts an EPISODE, and the first episode signal writes ONE coded `error!`
//! line, which CloudWatch turns into a Telegram page. The signal re-arms when
//! it clears; at most one line per [`STALL_LINE_MIN_INTERVAL`], and episodes
//! that start and end inside that wait are counted into the next line. The
//! 100 µs / 100 ms / 10 ms / 1 ms stall budgets above stay dashboard-only: they
//! count small stalls, which would page all day.
//!
//! # Why a hand-rolled histogram and not `metrics::histogram!`
//!
//! The Prometheus exporter's histogram appends every sample to a lock-free
//! block list that allocates a new block as each one fills — an allocation
//! every few dozen samples, on the per-frame path. These buckets are a fixed
//! array of `AtomicU64`: the record path can not allocate, and the DHAT test
//! `dhat_hot_path_telemetry` proves it.
//!
//! # Why the publisher is an OS thread
//!
//! A liveness signal must not depend on the health of the thing it reports
//! on (the same reasoning as the systemd watchdog pinger in `main`, moved off
//! tokio on 2026-09-01 after a starved runtime let it miss twelve beats). If
//! every tokio worker is wedged, this thread still publishes, and the ages it
//! publishes are what show the wedge.
//!
//! # Runtime-lag probes
//!
//! [`run_runtime_probe`] sleeps a fixed interval on a tokio runtime and
//! records how LATE it woke. A late wake is time the runtime could not poll
//! anything — including the socket readers — so it is the direct measure of
//! scheduler starvation. One probe runs on the main runtime and one on the
//! dedicated reader runtime.
//!
//! # Complexity
//! | Path | Cost |
//! |---|---|
//! | [`record_stage_nanos`] | O(1): fixed threshold classification, one bin increment, sum/max and optional stall atomics |
//! | [`beat_at`] / [`busy_begin_at`] / [`busy_end_at`] | O(1): one `Instant` subtraction, one or two relaxed stores |
//! | [`record_receipt_to_fold_nanos`] | O(1): the stage record plus one more relaxed add into the fine histogram |
//! | [`publish_once`] | O(stages × buckets + tasks): 14 × 29 raw bins (9 until the drain arm stages, 2026-11-16) projected to 28 historical bins, plus 8 tasks and 58 fine bins; fixed arrays on the publisher thread, no allocation |
//! | [`stage_quantiles`] / [`fine_quantiles`] | O(buckets) = O(28) / O(58), on the publisher thread only, never on the frame path |
//! | [`RollingMax::push`] | O(window) = O(75) per stage, once a second, on the publisher thread only; a fixed array, no allocation |
//!
//! # The rolling 75-second maximum (2026-10-29, live audit HP-2)
//!
//! `tv_hot_path_stage_max_ns{stage}` is reset on every one-second publish,
//! while the CloudWatch agent and Prometheus read `/metrics` once a minute. A
//! scrape therefore sees only the last second of each minute: live, minutes
//! whose buckets held 4.2 to 8.4 ms samples read at most 590 µs on the gauge.
//! `tv_hot_path_stage_max_ns_75s{stage}` is the maximum of the last
//! [`ROLLING_MAX_WINDOW_PUBLISHES`] (75) one-second maxima ([`RollingMax`]):
//! one 60 s scrape interval plus a 15 s margin, so a spike anywhere between
//! two scrapes is still visible at the second one even when that scrape runs
//! up to 15 s late. A window of exactly 60 would lose a spike from the first
//! second after a scrape whenever the next scrape came 61 s later. The cost of
//! the margin: a spike can be read by two consecutive scrapes. The per-second gauge is
//! unchanged. Local `/metrics` only: no EMF name, no metric filter, no alarm,
//! no Telegram path (noise lock). Registered at 0 when the handles resolve.
//!
//! # Plan item DT0 (2026-10-29)
//!
//! Two stages are measurement only and never page (they sit past
//! `PAGED_STAGE_COUNT`): `receipt_to_fold` (a main-feed frame's receipt at
//! the socket read → the drain finished folding it, with a finer
//! quarter-octave histogram, `tv_hot_path_receipt_to_fold_fine_ns_bucket`
//! and `tv_hot_path_receipt_to_fold_fine_{p50,p99,p999}_ns`) and
//! `metrics_upkeep` (one run of the Prometheus exporter's upkeep on the main
//! runtime). The publisher thread also publishes the hot threads'
//! scheduling wait (`crate::hot_thread_sched`). `receipt_to_fold` covers
//! frames that took the live path only; ring-refused frames are on the ring
//! counters (see [`Stage::ReceiptToFold`]).
//!
//! These series are never paged and have no EMF name or metric filter, but
//! they are not confined to the box: the CloudWatch agent scrapes all of
//! `/metrics` once a minute, with no relabel filter, into the metrics log
//! group. DT0 added about 143 series (two stages of ~35 each, the 61 fine
//! ones, 12 scheduling ones); at ~150 bytes a line and ~8 hours a day that
//! is ~0.25 GB a month, about $0.15 to $0.30 (Assumed, not billed yet).
//!
//! # Strict 1,000 ns evidence (2026-10-31)
//!
//! The first raw bin is now split into [0,999] and [1000,1024]. Each event
//! still increments exactly one histogram bin. Both exact strict counts
//! come from one raw snapshot difference; the historical exporter sums the
//! split bins back together. No metric name/label or stall budget changes.
//! Nullable versioned minute-table counts describe that recorded population,
//! not complete elapsed intervals, source freshness or uninstrumented steps.
//!
//! # Inline depth, sampled (2026-11-17, plan ITEM DT "PR 0, measure first")
//!
//! `drain_inline_depth` times the inline depth append of about 1 in 64 Full
//! packets (see [`Stage::DrainInlineDepth`]). It splits the depth share out
//! of `drain_main_tick` (2,104 ns mean live) for measurement only; it speeds
//! nothing up. Never paged; about 35 more `/metrics` series reach the
//! CloudWatch agent's scrape (Assumed under $0.05 a month), no EMF name,
//! filter or alarm; one more `hot_path_latency_minute` row a minute.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod strict_threshold;
pub use strict_threshold::{
    RAW_STAGE_BUCKETS, STRICT_MEASUREMENT_VERSION, STRICT_THRESHOLD_NANOS, StrictSampleCounts,
};
use strict_threshold::{legacy_buckets, raw_bucket_index, strict_window};

/// Number of historical exported latency buckets per stage. Bucket `k` holds samples in
/// `(2^(k+9), 2^(k+10)]` nanoseconds; bucket 0 holds everything up to
/// 1,024 ns and the last bucket holds everything above ~68.7 s (it is
/// published as `le="+Inf"`).
pub const STAGE_BUCKETS: usize = 28;

/// The log2 of bucket 0's upper bound (1,024 ns).
const BUCKET_BASE_SHIFT: u32 = 10;

/// How often the publisher thread refreshes every series.
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
pub const PUBLISH_INTERVAL: Duration = Duration::from_secs(1);

/// How long each runtime probe sleeps between wakes.
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
pub const RUNTIME_PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// One hot-path stage. The discriminant is the array index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Socket read task: frame in hand → WAL hand-off and ring hand-off done
    /// (`WalRingSink::accept`).
    SocketToWal = 0,
    /// Elapsed from the sink's pre-WAL receipt stamp to the drain's sample
    /// after dequeue and reservation release. Overlaps the reader hand-off.
    RingDwell = 1,
    /// How late a 100 ms sleep on the MAIN tokio runtime woke.
    MainRuntimeLag = 2,
    /// How late a 100 ms sleep on the socket READER runtime woke.
    ReaderRuntimeLag = 3,
    /// The drain's work on ONE main-feed frame: decode every packet, fold
    /// it into the candles and append its row (plan item K6, 2026-10-26).
    /// Recorded once per main-feed frame; depth frames are not timed here.
    DrainMainFrame = 4,
    /// One main-feed frame, end to end inside this process: the read task's
    /// receipt instant → the drain finished folding it (plan item DT0,
    /// 2026-10-29). This single elapsed-time measurement includes ring dwell
    /// and main-frame processing and overlaps the reader hand-off. Recorded
    /// once per main-feed frame by [`record_receipt_to_fold_nanos`], which
    /// also fills the finer quarter-octave histogram below. Never paged.
    ///
    /// Ring refusals yield no sample here. A frame admitted only to the WAL
    /// can be offered again during recovery. A frame refused by both paths
    /// has no archived copy from this attempt. Ring refusals are counted on
    /// `tv_dhan_ws_ring_full_total` and `tv_dhan_ws_ring_closed_total`
    /// (`endpoint="main_feed"`); read them beside this stage. In a window
    /// where either rose, this stage's p99.9 covers only frames that took
    /// the live path. Recovery latency requires a separate measurement.
    ReceiptToFold = 5,
    /// One run of the Prometheus exporter's upkeep (it drains every
    /// histogram), which runs every 5 s on the MAIN tokio runtime, the one
    /// the frame drain shares (plan item DT0). Never paged.
    MetricsUpkeep = 6,
    /// One main-feed TICK's share of the drain's work (PR DP-6, 2026-11-06):
    /// the [`Stage::DrainMainFrame`] time of a frame divided by the frame's
    /// tick packets, recorded with that many as its weight
    /// ([`record_stage_nanos_weighted`]). A frame stacks many packets, so the
    /// per-frame stage cannot say what one tick costs; this is the per-tick
    /// AVERAGE within each frame (a multi-packet frame contributes its mean
    /// once per tick, not each tick's own time). The frame's time is its
    /// decode + fold + row append for EVERY packet in it, non-tick packets
    /// (open interest, market status, previous close) included, divided by
    /// its tick packets only. A frame with no tick packet records nothing.
    /// Never paged.
    ///
    /// Reading it (PR DP review): the histogram's buckets are powers of two,
    /// so a green "under 1 µs" tile means the p99 sits in the bucket ending
    /// at 1,024 ns, not at or under 1,000 ns.
    DrainMainTick = 7,
    /// The frame arm's synchronous work AFTER a frame's own decode and
    /// fold (B3, 2026-11-13, audit finding: `drain_main_frame`,
    /// `drain_main_tick` and `receipt_to_fold` all stop their clock when the
    /// fold returns, so the work the same arm then does before it can take
    /// the next frame was in none of them). It covers, for every frame the
    /// drain takes from the ring (main feed, depth and order update):
    /// the socket delivery stamp and silence bookkeeping after the fold, the
    /// tick size-trigger hand-off (`flush_ticks_and_record`, including the
    /// reserve and page touch of a fresh staged batch when no spare came
    /// back), the depth size-trigger or unbacked hand-off (`flush_depth`),
    /// and the fold-depth gauges published every 1,024 frames. For a
    /// main-feed frame it starts at the instant `drain_main_frame` ended, so
    /// `drain_main_frame + drain_frame_post` is the frame's time on the
    /// drain from the frame timer's start (the ring-dwell bookkeeping just
    /// before that start is untimed: a few atomics and one clock read,
    /// Assumed well under a microsecond). A depth or
    /// order-update frame has no stage of its own, so its sample starts at
    /// the frame timer's start and also holds that frame's own handling
    /// (depth decode and staging, O(levels); B3 review round 3). Depth and
    /// main-feed samples share this one histogram and cannot be told apart
    /// here. The time a slow post step holds the drain is ALSO inside the
    /// `ring_dwell` (and, for main-feed frames, `receipt_to_fold`) of every
    /// frame queued behind it, so do not add those stages to this one.
    /// Most frames trip no trigger and record only the stamping; the tail is
    /// the hand-offs. Recorded once per frame, one clock read
    /// and four relaxed atomics, no allocation. Never paged. The timer
    /// arm's hand-offs (every 500 ms) are NOT in it; a stall there shows
    /// as the next frames' `ring_dwell`.
    DrainFramePost = 8,
    /// The frame drain's 500 ms FLUSH arm, start to end (2026-11-16, the
    /// 16 Nov finding: ring dwell and receipt-to-fold read over 2 ms in 292
    /// of 376 minutes while every timed frame stage stayed under 0.4 ms, so
    /// frames waited behind something the drain did that no stage timed).
    /// It covers the tick hand-off (`flush_ticks_and_record`, including a
    /// fresh staged batch's reserve and page touch when no spare came back),
    /// the depth hand-off or park retry, and the fold-depth gauges. Every
    /// frame that arrives while it runs waits in the ring for its full
    /// length, so this time is also inside those frames' `ring_dwell`; do
    /// not add the two. Recorded once per firing ([`StageTimer`]); never
    /// paged.
    DrainArmFlush = 9,
    /// The drain's catch-up seal TIMER arm (every 5 s): one wall-clock read
    /// and the O(1) start of a sliced sweep. The sweep's steps are in
    /// [`Stage::DrainArmIdle`]. Never paged.
    DrainArmCatchup = 10,
    /// The drain's late-attach SEED arm: one receive, one O(1) queue move
    /// and, when a batch finishes there, its log line. The seeding itself
    /// runs in [`Stage::DrainArmIdle`]. Never paged.
    DrainArmSeed = 11,
    /// The drain's 30 s SILENCE arm: the refusal deltas, the liveness and
    /// ring gauges, the cross-feed check and the O(1) start of a sliced
    /// silence sweep. Since 2026-11-24 (plan item US1-D) the O(n) scan over
    /// tracked instruments runs in [`Stage::DrainArmIdle`] steps; only when a
    /// sweep is still pending as the timer fires (counted as an overrun) is
    /// that stale sweep dropped and a fresh one scanned here, all at once,
    /// with its page logging. Never paged.
    DrainArmSilence = 12,
    /// One step of the drain's IDLE arm (the sliced seed, catch-up seal and,
    /// since US1-D, silence-sweep steps of 1,024 slots, plus the log lines a
    /// finished step writes, the silence page included). It runs only when
    /// no frame is ready, so a frame waits for at most one step. Never
    /// paged.
    DrainArmIdle = 13,
    /// The inline depth append for ONE Full main-feed packet (2026-11-17,
    /// plan ITEM DT "PR 0, measure first"): the time inside
    /// `append_inline_depth` (five bid and five ask levels staged as level or
    /// book rows), recorded for a SAMPLE of about 1 in 64 calls (jittered
    /// gaps of 32..=95 from a fixed sequence, so not phase-locked to the
    /// frame shape; `INLINE_DEPTH_SAMPLE_EVERY` in the drain's
    /// `inline_depth_sample` module). The calls are the Full packets that
    /// reach that call, refused ones included (an unmappable segment, an id
    /// overflow, a `capture_seq` refusal or rows outside the depth arrival
    /// window return 0 rows in a few nanoseconds); a packet whose depth is
    /// shed never reaches the call and is not counted. The clock is read only
    /// on a sampled call; every other call pays one counter add, one compare
    /// and one branch. So `samples` in the minute table is about 1/64 of the
    /// Full packets that reach the inline depth call, not every packet. A
    /// sample can also hold a rare hand-off or rescue: the ninth
    /// contract-name table in one batch makes the append hand the batch off
    /// (`DepthWriter::stage_pin_after_cut`: a fresh batch reserve and page
    /// touch when no spare waits, or an inline rescue spill when the queue is
    /// full), and the unsplit synchronous writer flushes over HTTP. Read the
    /// median as the staging cost; the max, p99.9 and over-budget count can
    /// hold one of those. The time is already
    /// inside the same frame's `drain_main_frame` and `drain_main_tick`
    /// (and `receipt_to_fold`), so do not add it to them; it is the depth
    /// share of that work, a measurement only, never a speed-up. Never
    /// paged.
    DrainInlineDepth = 14,
}

/// Every stage, in index order.
pub const ALL_STAGES: [Stage; 15] = [
    Stage::SocketToWal,
    Stage::RingDwell,
    Stage::MainRuntimeLag,
    Stage::ReaderRuntimeLag,
    Stage::DrainMainFrame,
    Stage::ReceiptToFold,
    Stage::MetricsUpkeep,
    Stage::DrainMainTick,
    Stage::DrainFramePost,
    Stage::DrainArmFlush,
    Stage::DrainArmCatchup,
    Stage::DrainArmSeed,
    Stage::DrainArmSilence,
    Stage::DrainArmIdle,
    Stage::DrainInlineDepth,
];

/// The stages that time one non-frame arm of the frame drain (2026-11-16),
/// one per arm kind. Every one sits past `PAGED_STAGE_COUNT`.
pub const DRAIN_ARM_STAGES: [Stage; 5] = [
    Stage::DrainArmFlush,
    Stage::DrainArmCatchup,
    Stage::DrainArmSeed,
    Stage::DrainArmSilence,
    Stage::DrainArmIdle,
];

const STAGE_COUNT: usize = ALL_STAGES.len();

/// The stall page (`HOT-PATH-STALL-01`) reads only the first this-many
/// stages. `receipt_to_fold` and `metrics_upkeep` (DT0, 2026-10-29) are
/// measurement only. The receipt-to-fold timer spans overlapping stage
/// intervals. Its elapsed time can exceed 2 s while each paged stage stays
/// below 2 s. The noise lock authorizes only the existing page signals.
const PAGED_STAGE_COUNT: usize = 5;

const _: () = assert!(PAGED_STAGE_COUNT <= STAGE_COUNT);
const _: () = assert!(Stage::ReceiptToFold as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::MetricsUpkeep as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainMainTick as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainFramePost as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainArmFlush as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainArmCatchup as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainArmSeed as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainArmSilence as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainArmIdle as usize >= PAGED_STAGE_COUNT);
const _: () = assert!(Stage::DrainInlineDepth as usize >= PAGED_STAGE_COUNT);

impl Stage {
    /// The `stage` label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SocketToWal => "socket_to_wal",
            Self::RingDwell => "ring_dwell",
            Self::MainRuntimeLag => "main_runtime_lag",
            Self::ReaderRuntimeLag => "reader_runtime_lag",
            Self::DrainMainFrame => "drain_main_frame",
            Self::ReceiptToFold => "receipt_to_fold",
            Self::MetricsUpkeep => "metrics_upkeep",
            Self::DrainMainTick => "drain_main_tick",
            Self::DrainFramePost => "drain_frame_post",
            Self::DrainArmFlush => "drain_arm_flush",
            Self::DrainArmCatchup => "drain_arm_catchup",
            Self::DrainArmSeed => "drain_arm_seed",
            Self::DrainArmSilence => "drain_arm_silence",
            Self::DrainArmIdle => "drain_arm_idle",
            Self::DrainInlineDepth => "drain_inline_depth",
        }
    }

    /// A sample above this many nanoseconds counts as a stall.
    ///
    /// * socket → WAL 100 µs: the step is two `try_send`s; anything near this
    ///   is the reader being descheduled.
    /// * ring dwell 100 ms: a frame waited a tenth of a second for the drain.
    /// * runtime lag 10 ms: a runtime that could not run a ready task for
    ///   10 ms could not poll a socket for 10 ms either.
    /// * main-feed frame 1 ms: about 1,100 packets of work at the measured
    ///   0.9 µs per packet; a frame that holds the drain this long delays
    ///   every frame queued behind it. A frame stacks at most
    ///   `MAX_PACKETS_PER_FRAME` packets, so a very large frame can pass this
    ///   honestly; the stall page (2 s) is far above either.
    /// * receipt → folded 1 ms: the owner's target for every tick
    ///   (2026-10-28, "less than 1 ms always").
    /// * metrics upkeep 1 ms: an upkeep this long held a main-runtime worker
    ///   the drain may have needed for that long.
    #[must_use]
    pub const fn stall_budget_nanos(self) -> u64 {
        match self {
            Self::SocketToWal => 100_000,
            Self::RingDwell => 100_000_000,
            Self::MainRuntimeLag | Self::ReaderRuntimeLag => 10_000_000,
            Self::DrainMainFrame | Self::ReceiptToFold | Self::MetricsUpkeep => 1_000_000,
            // PR DP-6: one tick's share; never paged, the over-budget count
            // and the per-episode p99 warn use 1 ms like the frame stage.
            Self::DrainMainTick => 1_000_000,
            // B3: the post-frame work holds the next frame like the frame's
            // own work does, so the same 1 ms budget; never paged.
            Self::DrainFramePost => 1_000_000,
            // 2026-11-16: an arm holds every queued frame for its whole
            // length, so the same 1 ms as the frame stages; never paged.
            Self::DrainArmFlush
            | Self::DrainArmCatchup
            | Self::DrainArmSeed
            | Self::DrainArmSilence
            | Self::DrainArmIdle => 1_000_000,
            // 2026-11-17: one packet's inline depth, a part of the frame
            // stage; the same 1 ms as the frame stages; never paged.
            Self::DrainInlineDepth => 1_000_000,
        }
    }

    /// True for a stage that the stall page (`HOT-PATH-STALL-01`) reads.
    #[must_use]
    pub const fn is_paged(self) -> bool {
        (self as usize) < PAGED_STAGE_COUNT
    }
}

/// Times one block and records it as `stage` when dropped (2026-11-16, the
/// frame drain's non-frame arms). Two clock reads (one at [`Self::start`],
/// one at drop) and the stage's four relaxed atomics; no allocation, no
/// lock. Dropped on every path out of the block, a `break` included.
#[must_use = "the timer records when it is dropped; bind it to a named variable such as `_arm` (a bare `_` drops it at once)"]
pub struct StageTimer {
    stage: Stage,
    start: Instant,
}

impl StageTimer {
    /// Starts timing `stage` now.
    #[inline]
    pub fn start(stage: Stage) -> Self {
        Self {
            stage,
            start: Instant::now(),
        }
    }

    /// The instant the timer started, for a caller that wants the same
    /// reading for a heartbeat (saves a clock read).
    #[must_use]
    pub const fn started_at(&self) -> Instant {
        self.start
    }
}

impl Drop for StageTimer {
    #[inline]
    fn drop(&mut self) {
        record_stage(self.stage, self.start.elapsed());
    }
}

/// One long-lived task whose progress is published as a heartbeat age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotTask {
    /// The main tokio runtime's probe task.
    MainRuntime = 0,
    /// The socket reader runtime's probe task.
    ReaderRuntime = 1,
    /// Any socket read task accepting a frame (age = time since the last
    /// frame from ANY socket; it grows outside market hours by design).
    WsReader = 2,
    /// The frame drain (beats on every frame and every timer arm).
    FrameDrain = 3,
    /// The `tv-tick-writer` ILP offload thread.
    TickWriter = 4,
    /// The `tv-depth-writer` ILP offload thread.
    DepthWriter = 5,
    /// The WAL writer thread (beats before every wait for a record; see
    /// `wal_worker_watch`). Gauges and a log line, never the stall page.
    WalWriter = 6,
    /// The `wal-syncer` thread (busy while a sync pass runs). Same.
    WalSyncer = 7,
}

/// Every task, in index order.
pub const ALL_TASKS: [HotTask; 8] = [
    HotTask::MainRuntime,
    HotTask::ReaderRuntime,
    HotTask::WsReader,
    HotTask::FrameDrain,
    HotTask::TickWriter,
    HotTask::DepthWriter,
    HotTask::WalWriter,
    HotTask::WalSyncer,
];

const TASK_COUNT: usize = ALL_TASKS.len();

impl HotTask {
    /// The `task` label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MainRuntime => "main_runtime",
            Self::ReaderRuntime => "reader_runtime",
            Self::WsReader => "ws_reader",
            Self::FrameDrain => "frame_drain",
            Self::TickWriter => "tick_writer",
            Self::DepthWriter => "depth_writer",
            Self::WalWriter => "wal_writer",
            Self::WalSyncer => "wal_syncer",
        }
    }
}

/// Rarely-mutated per-stage extremes (`max_nanos`, `over_budget`), isolated on
/// their own 64-byte cache line so per-frame `sum_nanos.fetch_add` writes never
/// invalidate `max_nanos` in MESI Shared state across multi-core
/// `Stage::SocketToWal` readers.
#[doc(hidden)]
#[repr(align(64))]
pub struct StageExtremes {
    max_nanos: AtomicU64,
    over_budget: AtomicU64,
}

impl StageExtremes {
    const fn new() -> Self {
        Self {
            max_nanos: AtomicU64::new(0),
            over_budget: AtomicU64::new(0),
        }
    }
}

/// One cache line per stage, and per task below (plan item J1, 2026-10-26).
/// The socket readers and the frame drain write their own entries on every
/// frame; packed side by side, two entries shared one 64-byte line, so each
/// write invalidated the other core's copy (false sharing). `align(64)`
/// gives every entry its own line (64 bytes is the line size on the
/// Graviton host and on x86). SPACE: `TaskBeat` grows 16 -> 64 bytes,
/// `StageStats` rounds up to a multiple of 64; both are fixed `static`
/// arrays, a few KiB in all.
#[repr(align(64))]
struct StageStats {
    buckets: [AtomicU64; RAW_STAGE_BUCKETS],
    sum_nanos: AtomicU64,
    extremes: StageExtremes,
}

impl StageStats {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; RAW_STAGE_BUCKETS],
            sum_nanos: AtomicU64::new(0),
            extremes: StageExtremes::new(),
        }
    }

    #[inline]
    fn record(&self, stage: Stage, nanos: u64) {
        self.buckets[raw_bucket_index(nanos)].fetch_add(1, Ordering::Relaxed);
        self.sum_nanos.fetch_add(nanos, Ordering::Relaxed);
        if nanos > self.extremes.max_nanos.load(Ordering::Relaxed) {
            self.extremes.max_nanos.fetch_max(nanos, Ordering::Relaxed);
        }
        if nanos > stage.stall_budget_nanos() {
            self.extremes.over_budget.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `weight` samples of `nanos` each, in one go (PR DP-6). Load-before-
    /// `fetch_max` avoids an atomic RMW on non-record samples; `weight == 0`
    /// records nothing.
    #[inline]
    fn record_weighted(&self, stage: Stage, nanos: u64, weight: u64) {
        if weight == 0 {
            return;
        }
        self.buckets[raw_bucket_index(nanos)].fetch_add(weight, Ordering::Relaxed);
        self.sum_nanos
            .fetch_add(nanos.saturating_mul(weight), Ordering::Relaxed);
        if nanos > self.extremes.max_nanos.load(Ordering::Relaxed) {
            self.extremes.max_nanos.fetch_max(nanos, Ordering::Relaxed);
        }
        if nanos > stage.stall_budget_nanos() {
            self.extremes
                .over_budget
                .fetch_add(weight, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> StageSnapshot {
        // Load each disjoint bin once. The legacy projection and strict
        // window use this same array, never an independently read total.
        let raw_buckets = std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed));
        let buckets = legacy_buckets(&raw_buckets);
        StageSnapshot {
            raw_buckets,
            buckets,
            count: buckets.iter().fold(0u64, |sum, n| sum.saturating_add(*n)),
            sum_nanos: self.sum_nanos.load(Ordering::Relaxed),
            over_budget: self.extremes.over_budget.load(Ordering::Relaxed),
        }
    }
}

#[repr(align(64))]
struct TaskBeat {
    /// Nanoseconds since [`anchor`] of the last progress, plus one; 0 means
    /// the task has never beaten.
    last: AtomicU64,
    /// Nanoseconds since [`anchor`] at which the current batch began, plus
    /// one; 0 means idle.
    busy_since: AtomicU64,
}

impl TaskBeat {
    const fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            busy_since: AtomicU64::new(0),
        }
    }
}

/// Gauge name published off-drain by `tv-telemetry` while a live frame drain is
/// armed so a stalled drain cannot freeze the CloudWatch no-ticks alarm at its
/// last healthy value (PR34). Matches `dhan_feed_stack::LAST_TICK_AGE_GAUGE`.
pub const OFF_DRAIN_LAST_TICK_AGE_GAUGE: &str = "tv_dhan_feed_last_tick_age_secs";

/// Cache-line-isolated PR34 drain watchdog atomic.
/// Lives on its own 64-byte cache line so `tv-watchdog-ping` and `tv-telemetry`
/// never false-share with `STAGES` or `TASKS`.
#[repr(align(64))]
struct DrainWatchdogState {
    /// Count of active live frame drains (> 0 means armed; ref-counted so an
    /// old drain teardown cannot disarm a newly started drain or parallel test).
    active_drains: std::sync::atomic::AtomicUsize,
}

static DRAIN_WATCHDOG: DrainWatchdogState = DrainWatchdogState {
    active_drains: std::sync::atomic::AtomicUsize::new(0),
};

/// Active lane's `FeedHealthRegistry` paired with its monotonic
/// `stamp(drain_started)` (ns since [`anchor`] + 1).
type OffDrainFeedHealthSlot = Option<(
    std::sync::Arc<tickvault_common::feed_health::FeedHealthRegistry>,
    u64,
)>;

/// Cold handle to the active lane's `(FeedHealthRegistry, drain_started_stamp)`.
/// Serializes `arm_drain_liveness` / `disarm_drain_liveness` transitions with
/// `active_drains` so an overlapping teardown can never clear a newly armed
/// drain's registry or start stamp; read once/sec on `tv-telemetry` (never per
/// tick).
static OFF_DRAIN_FEED_HEALTH: std::sync::Mutex<OffDrainFeedHealthSlot> =
    std::sync::Mutex::new(None);

static STAGES: [StageStats; STAGE_COUNT] = [const { StageStats::new() }; STAGE_COUNT];
static TASKS: [TaskBeat; TASK_COUNT] = [const { TaskBeat::new() }; TASK_COUNT];
static ANCHOR: OnceLock<Instant> = OnceLock::new();

/// Set once the process starts its shutdown. A planned stop inside the
/// session window winds the hot tasks down on purpose, so their heartbeats
/// age; the stall alarm and drain watchdog treat the rest of the process as
/// shutting down rather than paging or tripping on that wind-down.
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Marks the process as shutting down: the stall alarm stays silent and the
/// PR34 drain watchdog disarms from here on. Idempotent; call it as soon as a
/// stop signal is classified.
pub fn begin_shutdown() {
    SHUTTING_DOWN.store(true, Ordering::Release);
    DRAIN_WATCHDOG.active_drains.store(0, Ordering::Release);
}

/// True once [`begin_shutdown`] has been called.
#[must_use]
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Acquire)
}

/// Arms the PR34 drain watchdog and registers `feed_health` for off-drain
/// tick-age publishing on `tv-telemetry`. Called once when `run_frame_drain`
/// starts; records an initial `HotTask::FrameDrain` heartbeat before arming.
pub fn arm_drain_liveness(
    feed_health: std::sync::Arc<tickvault_common::feed_health::FeedHealthRegistry>,
    started_at: Instant,
) {
    beat_at(HotTask::FrameDrain, started_at);
    let started_stamp = stamp(started_at);
    let mut slot = OFF_DRAIN_FEED_HEALTH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some((feed_health, started_stamp));
    DRAIN_WATCHDOG.active_drains.fetch_add(1, Ordering::Release);
}

/// Disarms one PR34 drain liveness guard; detaches the off-drain health handle
/// once the last active drain exits so graceful teardown never false-trips.
pub fn disarm_drain_liveness() {
    let mut slot = OFF_DRAIN_FEED_HEALTH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cur = DRAIN_WATCHDOG.active_drains.load(Ordering::Acquire);
    let remaining = loop {
        if cur == 0 {
            break 0;
        }
        match DRAIN_WATCHDOG.active_drains.compare_exchange_weak(
            cur,
            cur - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(prev) => break prev - 1,
            Err(observed) => cur = observed,
        }
    };
    if remaining == 0 {
        *slot = None;
    }
}

/// True while a live frame drain is armed and the process is not shutting down.
#[must_use]
pub fn is_drain_watchdog_armed() -> bool {
    DRAIN_WATCHDOG.active_drains.load(Ordering::Acquire) > 0 && !is_shutting_down()
}

/// Publishes `tv_dhan_feed_last_tick_age_secs` off-drain from the dedicated
/// `tv-telemetry` OS thread while a drain is armed, so a stalled drain cannot
/// freeze the gauge at its last healthy value (PR34). O(1), zero allocation.
pub fn publish_off_drain_tick_age(
    gauge: &metrics::Gauge,
    now: Instant,
    now_ist_nanos: i64,
) -> Option<f64> {
    if DRAIN_WATCHDOG.active_drains.load(Ordering::Acquire) == 0 {
        return None;
    }
    let (age_secs, started) = {
        let slot = OFF_DRAIN_FEED_HEALTH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (reg, started) = slot.as_ref()?;
        (
            reg.last_tick_age_secs(tickvault_common::feed::Feed::Dhan, now_ist_nanos),
            *started,
        )
    };
    let secs = match age_secs {
        Some(s) => s,
        None => stamp(now).saturating_sub(started) / 1_000_000_000,
    };
    // APPROVED: DATA-INTEGRITY-EXEMPT: whole-second elapsed uptime/tick-age duration (u32), not an f32 price
    let value = f64::from(u32::try_from(secs).unwrap_or(u32::MAX));
    gauge.set(value);
    Some(value)
}

fn anchor() -> Instant {
    *ANCHOR.get_or_init(Instant::now)
}

/// `at` as nanoseconds since the process anchor, plus one so 0 stays the
/// "never" sentinel. Saturates instead of wrapping.
fn stamp(at: Instant) -> u64 {
    let nanos = at.saturating_duration_since(anchor()).as_nanos();
    u64::try_from(nanos)
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1)
}

/// The bucket a sample of `nanos` lands in.
#[must_use]
pub const fn bucket_index(nanos: u64) -> usize {
    if nanos <= (1 << BUCKET_BASE_SHIFT) {
        return 0;
    }
    // ceil(log2(nanos)) - BUCKET_BASE_SHIFT, for nanos > 1024.
    let ceil_log2 = 64 - (nanos - 1).leading_zeros();
    let idx = ceil_log2 - BUCKET_BASE_SHIFT;
    if idx as usize >= STAGE_BUCKETS {
        STAGE_BUCKETS - 1
    } else {
        idx as usize
    }
}

/// The inclusive upper bound, in nanoseconds, of bucket `k`; `None` for the
/// last (unbounded) bucket.
#[must_use]
pub const fn bucket_upper_bound_nanos(k: usize) -> Option<u64> {
    if k + 1 >= STAGE_BUCKETS {
        None
    } else {
        Some(1u64 << (k as u32 + BUCKET_BASE_SHIFT))
    }
}

/// Records one sample. O(1), zero allocation, lock-free.
#[inline]
pub fn record_stage_nanos(stage: Stage, nanos: u64) {
    STAGES[stage as usize].record(stage, nanos);
}

/// Records `weight` samples of `nanos` each (PR DP-6): the per-tick average
/// of a frame, once per tick in it. O(1), four relaxed atomics, zero
/// allocation, lock-free; `weight == 0` records nothing.
#[inline]
pub fn record_stage_nanos_weighted(stage: Stage, nanos: u64, weight: u64) {
    STAGES[stage as usize].record_weighted(stage, nanos, weight);
}

/// Records one sample given as a `Duration`.
#[inline]
pub fn record_stage(stage: Stage, elapsed: Duration) {
    record_stage_nanos(stage, u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
}

/// Buckets in the finer `receipt_to_fold` histogram (plan item DT0,
/// 2026-10-29): bucket 0 holds samples up to 1,024 ns, then each power of
/// two from 2^10 to 2^24 ns (16.8 ms) is split into four equal parts, and the
/// last bucket holds everything above 2^24 ns. A quantile read from it is at
/// most 25% above the true value, where the stage histogram reads up to 2×:
/// between 10 µs and 1 ms, the range the owner's 1 ms target sits in, the
/// stage histogram has only seven buckets.
pub const FINE_BUCKETS: usize = 58;

/// Sub-buckets per power of two in the fine histogram, as a shift (4).
const FINE_SUB_SHIFT: u32 = 2;

/// The fine histogram's top bound is 2^this nanoseconds.
const FINE_TOP_EXP: u32 = 24;

const _: () = assert!(
    FINE_BUCKETS == 2 + ((FINE_TOP_EXP - BUCKET_BASE_SHIFT) as usize) * (1usize << FINE_SUB_SHIFT)
);

/// The fine bucket a `receipt_to_fold` sample of `nanos` lands in. O(1):
/// one `leading_zeros`, two shifts.
#[must_use]
pub const fn fine_bucket_index(nanos: u64) -> usize {
    if nanos <= (1 << BUCKET_BASE_SHIFT) {
        return 0;
    }
    // v in [2^e, 2^(e+1)); a sample is in a bucket when it is at most the
    // bucket's inclusive upper bound, i.e. when v is below it.
    let v = nanos - 1;
    let e = 63 - v.leading_zeros();
    if e >= FINE_TOP_EXP {
        return FINE_BUCKETS - 1;
    }
    let sub = ((v >> (e - FINE_SUB_SHIFT)) & ((1 << FINE_SUB_SHIFT) - 1)) as usize;
    1 + ((e - BUCKET_BASE_SHIFT) as usize) * (1 << FINE_SUB_SHIFT) + sub
}

/// The inclusive upper bound, in nanoseconds, of fine bucket `k`; `None`
/// for the last (unbounded) bucket.
#[must_use]
pub const fn fine_bucket_upper_bound_nanos(k: usize) -> Option<u64> {
    if k == 0 {
        return Some(1 << BUCKET_BASE_SHIFT);
    }
    if k + 1 >= FINE_BUCKETS {
        return None;
    }
    let j = k - 1;
    let e = BUCKET_BASE_SHIFT + (j >> FINE_SUB_SHIFT) as u32;
    let sub = (j & ((1 << FINE_SUB_SHIFT) - 1)) as u64;
    Some((1u64 << e) + (sub + 1) * (1u64 << (e - FINE_SUB_SHIFT)))
}

#[repr(align(64))]
struct FineStats {
    buckets: [AtomicU64; FINE_BUCKETS],
}

static RECEIPT_TO_FOLD_FINE: FineStats = FineStats {
    buckets: [const { AtomicU64::new(0) }; FINE_BUCKETS],
};

/// Records one main-feed frame's receipt → folded time: the
/// [`Stage::ReceiptToFold`] stage plus its fine histogram. O(1), five
/// relaxed atomics, zero allocation, lock-free. The drain calls it once per
/// main-feed frame, after the fold.
#[inline]
pub fn record_receipt_to_fold_nanos(nanos: u64) {
    record_stage_nanos(Stage::ReceiptToFold, nanos);
    RECEIPT_TO_FOLD_FINE.buckets[fine_bucket_index(nanos)].fetch_add(1, Ordering::Relaxed);
}

/// Per-bucket (NOT cumulative) counts of the fine `receipt_to_fold`
/// histogram, read without resetting anything.
#[must_use]
pub fn receipt_to_fold_fine_snapshot() -> [u64; FINE_BUCKETS] {
    let mut out = [0u64; FINE_BUCKETS];
    for (o, b) in out.iter_mut().zip(RECEIPT_TO_FOLD_FINE.buckets.iter()) {
        *o = b.load(Ordering::Relaxed);
    }
    out
}

/// The task made progress at `at`. O(1), zero allocation.
#[inline]
pub fn beat_at(task: HotTask, at: Instant) {
    TASKS[task as usize]
        .last
        .store(stamp(at), Ordering::Relaxed);
}

/// The task made progress now.
#[inline]
pub fn beat(task: HotTask) {
    beat_at(task, Instant::now());
}

/// A writer thread starts one batch at `at`.
#[inline]
pub fn busy_begin_at(task: HotTask, at: Instant) {
    TASKS[task as usize]
        .busy_since
        .store(stamp(at), Ordering::Relaxed);
}

/// A writer thread finished its batch at `at`: idle again, and that is
/// progress.
#[inline]
pub fn busy_end_at(task: HotTask, at: Instant) {
    let t = &TASKS[task as usize];
    t.busy_since.store(0, Ordering::Relaxed);
    t.last.store(stamp(at), Ordering::Relaxed);
}

/// One bounded read of a stage, for tests and the publisher. Atomic bins
/// are read individually; concurrent recording can cross its read envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageSnapshot {
    /// Historical per-bucket (NOT cumulative) counts, first bin ≤1,024 ns.
    pub buckets: [u64; STAGE_BUCKETS],
    /// Disjoint raw counts: first two bins are [0,999] and [1000,1024].
    /// Read once, then projected into `buckets`; a cross-bin read is not an
    /// instantaneous global snapshot while recording continues.
    pub raw_buckets: [u64; RAW_STAGE_BUCKETS],
    /// Total samples.
    pub count: u64,
    /// Sum of every sample, nanoseconds.
    pub sum_nanos: u64,
    /// Samples over [`Stage::stall_budget_nanos`].
    pub over_budget: u64,
}

/// Reads one stage without resetting anything.
#[must_use]
pub fn stage_snapshot(stage: Stage) -> StageSnapshot {
    STAGES[stage as usize].snapshot()
}

/// The quantiles published per stage, as `(numerator, denominator)` of the
/// share of samples at or below each: p50, p99, p99.9.
const QUANTILE_FRACTIONS: [(u64, u64); 3] = [(1, 2), (99, 100), (999, 1_000)];

/// With fewer samples than this in one window the p99 warn stays quiet: the
/// p99 of under 100 samples is the window's largest sample, which
/// `tv_hot_path_stage_max_ns` and the stall page already report. The two
/// runtime-lag stages take 10 samples a second, so their p99 never warns.
pub const P99_WARN_MIN_SAMPLES: u64 = 100;

/// Where a quantile lies, at bucket resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantileBound {
    /// At most this many nanoseconds: the UPPER bound of the bucket holding
    /// the quantile, so the true value is in `(bound / 2, bound]` (or
    /// `[0, 1,024]` for bucket 0). Conservative: never below the truth, up
    /// to twice above it.
    AtMost(u64),
    /// In the top bucket: above ~68.7 s, with no upper bound.
    Overflow,
}

impl QuantileBound {
    fn of_bucket(k: usize) -> Self {
        match bucket_upper_bound_nanos(k) {
            Some(n) => Self::AtMost(n),
            None => Self::Overflow,
        }
    }

    /// The gauge value: the bound in nanoseconds, `+Inf` for the top bucket.
    fn as_gauge_value(self) -> f64 {
        match self {
            Self::Overflow => f64::INFINITY,
            // Every bound is a power of two (`bucket_upper_bound_nanos`), so
            // its exponent rebuilds it exactly, with no lossy integer cast.
            Self::AtMost(n) => 2f64.powi(i32::try_from(n.trailing_zeros()).unwrap_or(i32::MAX)),
        }
    }

    /// The log field value: the bound in nanoseconds, `u64::MAX` for the top
    /// bucket.
    fn as_log_nanos(self) -> u64 {
        match self {
            Self::AtMost(n) => n,
            Self::Overflow => u64::MAX,
        }
    }
}

/// p50, p99 and p99.9 of one window of samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageQuantiles {
    /// Samples in the window: the sum of the buckets passed in.
    pub samples: u64,
    /// Median.
    pub p50: QuantileBound,
    /// 99th percentile.
    pub p99: QuantileBound,
    /// 99.9th percentile.
    pub p999: QuantileBound,
}

/// `ceil(total × num / den)`, the 1-based rank of the sample at that
/// quantile; 0 only for an empty window. `num <= den`, so it never passes
/// `total`. u128 so the product cannot overflow.
fn quantile_rank(total: u64, num: u64, den: u64) -> u64 {
    let rank = (u128::from(total) * u128::from(num)).div_ceil(u128::from(den.max(1)));
    u64::try_from(rank).unwrap_or(total).max(1).min(total)
}

/// p50, p99 and p99.9 of one window, from per-bucket (NOT cumulative)
/// counts; `None` when the window holds no sample.
///
/// Each quantile is the UPPER bound of the bucket its rank falls in
/// ([`QuantileBound`]): a log2 histogram cannot say where inside a bucket a
/// sample was, so the figure is conservative and can read up to twice the
/// true value; it never reads low.
///
/// The total is the sum of `window` itself, never a count read separately:
/// the publisher reads the buckets one by one while the hot path keeps
/// recording, so a separately read count can disagree with them by the
/// samples that raced the read. Summing the buckets keeps every rank inside
/// the samples actually walked. O(buckets), no allocation.
#[must_use]
pub fn stage_quantiles(window: &[u64; STAGE_BUCKETS]) -> Option<StageQuantiles> {
    let (samples, found) = quantile_buckets(window)?;
    Some(StageQuantiles {
        samples,
        p50: QuantileBound::of_bucket(found[0]),
        p99: QuantileBound::of_bucket(found[1]),
        p999: QuantileBound::of_bucket(found[2]),
    })
}

/// The bucket each of p50 / p99 / p99.9 falls in, and the sample count, from
/// per-bucket counts; `None` for an empty window. O(buckets), no
/// allocation. Every rank is at most `samples`, which the walk reaches at
/// its last non-empty bucket, so every slot is set; the top bucket is the
/// safe (conservative) reading if that ever failed.
fn quantile_buckets(window: &[u64]) -> Option<(u64, [usize; 3])> {
    let samples = window.iter().fold(0u64, |acc, n| acc.saturating_add(*n));
    if samples == 0 {
        return None;
    }
    let ranks = QUANTILE_FRACTIONS.map(|(num, den)| quantile_rank(samples, num, den));
    let mut found: [Option<usize>; 3] = [None; 3];
    let mut cumulative = 0u64;
    for (k, count) in window.iter().enumerate() {
        cumulative = cumulative.saturating_add(*count);
        for (slot, rank) in found.iter_mut().zip(ranks.iter()) {
            if slot.is_none() && cumulative >= *rank {
                *slot = Some(k);
            }
        }
    }
    let top = window.len().saturating_sub(1);
    Some((samples, found.map(|slot| slot.unwrap_or(top))))
}

/// p50, p99 and p99.9 of one window of the fine `receipt_to_fold`
/// histogram, each the upper bound of its fine bucket in nanoseconds
/// (`None` = above the top bound, 2^24 ns). The true value is at most 25%
/// below it. O(buckets), no allocation.
#[must_use]
pub fn fine_quantiles(window: &[u64; FINE_BUCKETS]) -> Option<FineQuantiles> {
    let (samples, found) = quantile_buckets(window)?;
    Some(FineQuantiles {
        samples,
        p50: fine_bucket_upper_bound_nanos(found[0]),
        p99: fine_bucket_upper_bound_nanos(found[1]),
        p999: fine_bucket_upper_bound_nanos(found[2]),
    })
}

/// p50, p99 and p99.9 of one fine-histogram window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FineQuantiles {
    /// Samples in the window.
    pub samples: u64,
    /// Median bound, nanoseconds; `None` above 2^24 ns.
    pub p50: Option<u64>,
    /// 99th-percentile bound.
    pub p99: Option<u64>,
    /// 99.9th-percentile bound.
    pub p999: Option<u64>,
}

/// True when the window's p99 sample is above the stage budget. Exact, not
/// at bucket resolution: `over_budget` counts every sample above the budget,
/// so the p99 sample is over it when fewer than its rank are within it.
fn p99_over_budget(samples: u64, over_budget: u64) -> bool {
    samples.saturating_sub(over_budget) < quantile_rank(samples, 99, 100)
}

/// Edge latch for the p99 warn: true on the first over-budget window of an
/// episode. A window under budget ends the episode; a window with too few
/// samples to judge (`None`) neither starts nor ends one.
fn step_p99_latch(latched: &mut bool, over: Option<bool>) -> bool {
    match over {
        Some(true) if !*latched => {
            *latched = true;
            true
        }
        Some(false) => {
            *latched = false;
            false
        }
        _ => false,
    }
}

/// What one stage's window produced.
struct WindowOutcome {
    window: [u64; STAGE_BUCKETS],
    /// This window's sample sum, nanoseconds (current cumulative minus the
    /// last read). 2026-11-16: feeds the minute table's `mean_ns`.
    sum_nanos: u64,
    strict: Option<StrictSampleCounts>,
    quantiles: Option<StageQuantiles>,
    over_budget: u64,
    starts_p99_episode: bool,
}

/// Per stage, what the quantile publish keeps between windows: the
/// cumulative buckets and over-budget count it last read, and whether the
/// p99 is inside an over-budget episode. Fixed arrays, built once; lives on
/// the publisher thread only.
struct QuantileWindows {
    prev_buckets: [[u64; STAGE_BUCKETS]; STAGE_COUNT],
    prev_raw_buckets: [[u64; RAW_STAGE_BUCKETS]; STAGE_COUNT],
    prev_over_budget: [u64; STAGE_COUNT],
    /// The cumulative sample sum last read, per stage (2026-11-16, `mean_ns`).
    prev_sum_nanos: [u64; STAGE_COUNT],
    p99_over: [bool; STAGE_COUNT],
}

impl QuantileWindows {
    const fn new() -> Self {
        Self {
            prev_buckets: [[0; STAGE_BUCKETS]; STAGE_COUNT],
            prev_raw_buckets: [[0; RAW_STAGE_BUCKETS]; STAGE_COUNT],
            prev_over_budget: [0; STAGE_COUNT],
            prev_sum_nanos: [0; STAGE_COUNT],
            p99_over: [false; STAGE_COUNT],
        }
    }

    /// Turns the cumulative `snap` into this window's per-bucket counts
    /// (current minus last read), then computes its quantiles and steps the
    /// p99 latch. A sample recorded while the buckets were being read lands
    /// in this window or the next, never in both and never in neither.
    /// O(buckets), no allocation.
    fn advance(&mut self, stage: Stage, snap: &StageSnapshot) -> WindowOutcome {
        let i = stage as usize;
        let mut window = [0u64; STAGE_BUCKETS];
        for ((out, now), before) in window
            .iter_mut()
            .zip(snap.buckets.iter())
            .zip(self.prev_buckets[i].iter())
        {
            *out = now.saturating_sub(*before);
        }
        self.prev_buckets[i] = snap.buckets;
        let strict = strict_window(&snap.raw_buckets, &self.prev_raw_buckets[i]);
        self.prev_raw_buckets[i] = snap.raw_buckets;
        let over_budget = snap.over_budget.saturating_sub(self.prev_over_budget[i]);
        self.prev_over_budget[i] = snap.over_budget;
        // 2026-11-16 (`mean_ns`): the window's sum, by the same difference as
        // the buckets. `sum_nanos` is read after the buckets, so a sample
        // recorded between the two reads can sit in this window's sum and the
        // next window's count; over a minute the windows telescope, so the
        // error is at most the samples racing the two reads at its edges.
        let sum_nanos = snap.sum_nanos.saturating_sub(self.prev_sum_nanos[i]);
        self.prev_sum_nanos[i] = snap.sum_nanos;
        let quantiles = stage_quantiles(&window);
        let verdict = quantiles
            .filter(|q| q.samples >= P99_WARN_MIN_SAMPLES)
            .map(|q| p99_over_budget(q.samples, over_budget));
        let starts_p99_episode = step_p99_latch(&mut self.p99_over[i], verdict);
        WindowOutcome {
            window,
            sum_nanos,
            strict,
            quantiles,
            over_budget,
            starts_p99_episode,
        }
    }
}

/// Seconds since `task` last made progress at `now`; `None` if it never has.
#[must_use]
pub fn heartbeat_age_at(task: HotTask, now: Instant) -> Option<f64> {
    let last = TASKS[task as usize].last.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    Some(nanos_to_secs(stamp(now).saturating_sub(last)))
}

/// Seconds `task` has been inside its current batch at `now`; 0 while idle.
#[must_use]
pub fn busy_seconds_at(task: HotTask, now: Instant) -> f64 {
    let since = TASKS[task as usize].busy_since.load(Ordering::Relaxed);
    if since == 0 {
        return 0.0;
    }
    nanos_to_secs(stamp(now).saturating_sub(since))
}

fn nanos_to_secs(nanos: u64) -> f64 {
    // Whole microseconds through u32 is lossless up to ~71 minutes, which is
    // far past any age worth reading; beyond that it saturates.
    let micros = u32::try_from(nanos / 1_000).unwrap_or(u32::MAX);
    // APPROVED: a duration in whole microseconds (u32), not an f32 price
    f64::from(micros) / 1_000_000.0
}

fn nanos_to_f64(nanos: u64) -> f64 {
    // Same lossless-u32 shape; a max above ~4.3 s saturates, which is
    // already a stall the over-budget counter has counted.
    // APPROVED: a duration in whole nanoseconds (u32), not an f32 price
    f64::from(u32::try_from(nanos).unwrap_or(u32::MAX))
}

struct StageHandles {
    buckets: Vec<metrics::Counter>,
    count: metrics::Counter,
    sum: metrics::Counter,
    over_budget: metrics::Counter,
    max: metrics::Gauge,
    max_rolling: metrics::Gauge,
    p50: metrics::Gauge,
    p99: metrics::Gauge,
    p999: metrics::Gauge,
}

struct TaskHandles {
    age: metrics::Gauge,
    busy: metrics::Gauge,
}

/// Every Prometheus handle, resolved once. Built AFTER the recorder is
/// installed (a handle resolved before it is a no-op forever).
pub struct TelemetryHandles {
    stages: Vec<StageHandles>,
    tasks: Vec<TaskHandles>,
    windows: QuantileWindows,
    rolling: [RollingMax; STAGE_COUNT],
    fine: FineHandles,
    last_second: SecondWindow,
}

/// What the last [`publish_once`] read, per stage: the window's per-bucket
/// (NOT cumulative) counts and its maximum, plus the fine `receipt_to_fold`
/// window. The per-minute proof table ([`crate::hot_path_latency_minute`])
/// sums these. Fixed arrays, copied, never allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecondWindow {
    /// Per stage (index = [`Stage`] discriminant), per-bucket counts.
    pub stage_buckets: [[u64; STAGE_BUCKETS]; STAGE_COUNT],
    /// Exact strict counts derived from the same disjoint raw-bin window.
    /// None means unknown (including reset/wrap), not a measured zero.
    pub stage_strict: [Option<StrictSampleCounts>; STAGE_COUNT],
    /// Per stage, the largest sample of the window, nanoseconds.
    pub stage_max_nanos: [u64; STAGE_COUNT],
    /// Per stage, the sum of the window's samples, nanoseconds (2026-11-16,
    /// the minute table's `mean_ns`). Same unit as `stage_buckets`: a
    /// weighted record of `weight` samples of `nanos` adds `weight` to the
    /// buckets and `nanos × weight` here, so sum / bucket total is the mean
    /// of the samples the buckets count.
    pub stage_sum_nanos: [u64; STAGE_COUNT],
    /// The fine `receipt_to_fold` window, per-bucket counts.
    pub receipt_to_fold_fine: [u64; FINE_BUCKETS],
}

impl SecondWindow {
    /// An empty window.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            stage_buckets: [[0; STAGE_BUCKETS]; STAGE_COUNT],
            // An empty synthetic/legacy window has no exact classification.
            // The publisher replaces every slot, including measured zeros.
            stage_strict: [None; STAGE_COUNT],
            stage_max_nanos: [0; STAGE_COUNT],
            stage_sum_nanos: [0; STAGE_COUNT],
            receipt_to_fold_fine: [0; FINE_BUCKETS],
        }
    }
}

/// How many one-second maxima [`RollingMax`] keeps: one scrape interval of
/// the CloudWatch agent and Prometheus (60 s) plus a 15-publish margin, so a
/// spike is still in the gauge at the next scrape when that scrape is up to
/// 15 s late (or the publisher ran early). Publishes are at least one second
/// apart, so the window always spans at least 75 s. Named in the gauge
/// (`tv_hot_path_stage_max_ns_75s`).
pub const ROLLING_MAX_WINDOW_PUBLISHES: usize = 75;

/// The maximum of the last [`ROLLING_MAX_WINDOW_PUBLISHES`] samples pushed, one
/// push per publish. A fixed ring of `u64`, built once; lives on the
/// publisher thread only, never on the frame path.
#[derive(Debug, Clone, Copy)]
pub struct RollingMax {
    ring: [u64; ROLLING_MAX_WINDOW_PUBLISHES],
    next: usize,
}

impl Default for RollingMax {
    fn default() -> Self {
        Self::new()
    }
}

impl RollingMax {
    /// An empty window (every slot 0).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ring: [0; ROLLING_MAX_WINDOW_PUBLISHES],
            next: 0,
        }
    }

    /// Records one window's maximum, overwriting the oldest, and returns the
    /// maximum over the last [`ROLLING_MAX_WINDOW_PUBLISHES`] pushes (this one
    /// included). O(window), no allocation.
    pub fn push(&mut self, sample: u64) -> u64 {
        self.ring[self.next] = sample;
        self.next = (self.next + 1) % ROLLING_MAX_WINDOW_PUBLISHES;
        self.ring.iter().copied().max().unwrap_or(0)
    }
}

/// The fine `receipt_to_fold` histogram's series, and the counts it last
/// read (for the per-second quantiles). Publisher thread only.
struct FineHandles {
    buckets: Vec<metrics::Counter>,
    p50: metrics::Gauge,
    p99: metrics::Gauge,
    p999: metrics::Gauge,
    prev: [u64; FINE_BUCKETS],
}

impl FineHandles {
    fn resolve() -> Self {
        Self {
            buckets: (0..FINE_BUCKETS)
                .map(|k| {
                    // APPROVED: one label String per bucket, once at boot (cold)
                    let le = fine_bucket_upper_bound_nanos(k)
                        .map_or_else(|| String::from("+Inf"), |n| n.to_string());
                    metrics::counter!("tv_hot_path_receipt_to_fold_fine_ns_bucket", "le" => le)
                })
                .collect(),
            p50: metrics::gauge!("tv_hot_path_receipt_to_fold_fine_p50_ns"),
            p99: metrics::gauge!("tv_hot_path_receipt_to_fold_fine_p99_ns"),
            p999: metrics::gauge!("tv_hot_path_receipt_to_fold_fine_p999_ns"),
            prev: [0; FINE_BUCKETS],
        }
    }

    /// Publishes the cumulative fine buckets and this window's quantiles
    /// (NaN for an empty window, `+Inf` above the top bound). O(58), no
    /// allocation.
    fn publish(&mut self) -> [u64; FINE_BUCKETS] {
        let now = receipt_to_fold_fine_snapshot();
        let mut window = [0u64; FINE_BUCKETS];
        let mut cumulative = 0u64;
        for (((count, counter), before), out) in now
            .iter()
            .zip(self.buckets.iter())
            .zip(self.prev.iter())
            .zip(window.iter_mut())
        {
            cumulative = cumulative.saturating_add(*count);
            counter.absolute(cumulative);
            *out = count.saturating_sub(*before);
        }
        self.prev = now;
        let gauge = |bound: Option<u64>| bound.map_or(f64::INFINITY, nanos_to_f64);
        match fine_quantiles(&window) {
            Some(q) => {
                self.p50.set(gauge(q.p50));
                self.p99.set(gauge(q.p99));
                self.p999.set(gauge(q.p999));
            }
            None => {
                self.p50.set(f64::NAN);
                self.p99.set(f64::NAN);
                self.p999.set(f64::NAN);
            }
        }
        window
    }
}

const BUCKET_LABELS: [&str; STAGE_BUCKETS] = [
    "1024",
    "2048",
    "4096",
    "8192",
    "16384",
    "32768",
    "65536",
    "131072",
    "262144",
    "524288",
    "1048576",
    "2097152",
    "4194304",
    "8388608",
    "16777216",
    "33554432",
    "67108864",
    "134217728",
    "268435456",
    "536870912",
    "1073741824",
    "2147483648",
    "4294967296",
    "8589934592",
    "17179869184",
    "34359738368",
    "68719476736",
    "+Inf",
];

impl TelemetryHandles {
    /// Resolves every handle. Cold: once, at boot.
    #[must_use]
    pub fn resolve() -> Self {
        let stages = ALL_STAGES
            .iter()
            .map(|stage| {
                let name = stage.as_str();
                StageHandles {
                    buckets: BUCKET_LABELS
                        .iter()
                        .map(|le| {
                            metrics::counter!(
                                "tv_hot_path_stage_ns_bucket",
                                "stage" => name,
                                "le" => *le
                            )
                        })
                        .collect(),
                    count: metrics::counter!("tv_hot_path_stage_ns_count", "stage" => name),
                    sum: metrics::counter!("tv_hot_path_stage_ns_sum", "stage" => name),
                    over_budget: metrics::counter!(
                        "tv_hot_path_stage_over_budget_total",
                        "stage" => name
                    ),
                    max: metrics::gauge!("tv_hot_path_stage_max_ns", "stage" => name),
                    max_rolling: {
                        // Registered at 0 so the series exists before the
                        // first publish, as "no stall seen yet".
                        let g = metrics::gauge!("tv_hot_path_stage_max_ns_75s", "stage" => name);
                        g.set(0.0);
                        g
                    },
                    p50: metrics::gauge!("tv_hot_path_stage_p50_ns", "stage" => name),
                    p99: metrics::gauge!("tv_hot_path_stage_p99_ns", "stage" => name),
                    p999: metrics::gauge!("tv_hot_path_stage_p999_ns", "stage" => name),
                }
            })
            .collect();
        let tasks = ALL_TASKS
            .iter()
            .map(|task| {
                let name = task.as_str();
                TaskHandles {
                    age: metrics::gauge!("tv_task_heartbeat_age_seconds", "task" => name),
                    busy: metrics::gauge!("tv_task_busy_seconds", "task" => name),
                }
            })
            .collect();
        Self {
            stages,
            tasks,
            windows: QuantileWindows::new(),
            rolling: [RollingMax::new(); STAGE_COUNT],
            fine: FineHandles::resolve(),
            last_second: SecondWindow::empty(),
        }
    }

    /// What the last [`publish_once`] read (empty before the first).
    #[must_use]
    pub const fn last_second(&self) -> &SecondWindow {
        &self.last_second
    }
}

/// Publishes every series once. Resets each stage's window maximum and
/// returns what the stall alarm reads: each stage's window maximum and each
/// watched task's heartbeat age.
///
/// It also publishes each stage's p50 / p99 / p99.9 over the samples since
/// the previous call (one second in production; the first call covers
/// everything since boot) as `tv_hot_path_stage_{p50,p99,p999}_ns{stage}`,
/// local `/metrics` only. An empty window publishes NaN ("no samples this
/// second"), never 0, which would read as fast. A p99 above the stage's
/// [`Stage::stall_budget_nanos`] writes one log-only `warn!` per episode.
pub fn publish_once(handles: &mut TelemetryHandles, now: Instant) -> StallReadings {
    let mut readings = StallReadings {
        task_age_secs: [None; WATCHED_TASKS.len()],
        stage_max_nanos: [0; STAGE_COUNT],
    };
    for (slot, task) in readings.task_age_secs.iter_mut().zip(WATCHED_TASKS.iter()) {
        *slot = heartbeat_age_at(*task, now);
    }
    for (stage, h) in ALL_STAGES.iter().zip(handles.stages.iter()) {
        let snap = stage_snapshot(*stage);
        let mut cumulative = 0u64;
        for (count, counter) in snap.buckets.iter().zip(h.buckets.iter()) {
            cumulative = cumulative.saturating_add(*count);
            counter.absolute(cumulative);
        }
        h.count.absolute(snap.count);
        h.sum.absolute(snap.sum_nanos);
        h.over_budget.absolute(snap.over_budget);
        let max = STAGES[*stage as usize]
            .extremes
            .max_nanos
            .swap(0, Ordering::Relaxed);
        h.max.set(nanos_to_f64(max));
        let max_rolling = handles.rolling[*stage as usize].push(max);
        h.max_rolling.set(nanos_to_f64(max_rolling));
        readings.stage_max_nanos[*stage as usize] = max;
        handles.last_second.stage_max_nanos[*stage as usize] = max;
        let outcome = handles.windows.advance(*stage, &snap);
        handles.last_second.stage_buckets[*stage as usize] = outcome.window;
        handles.last_second.stage_sum_nanos[*stage as usize] = outcome.sum_nanos;
        handles.last_second.stage_strict[*stage as usize] = outcome.strict;
        if *stage == Stage::ReceiptToFold {
            // Read the fine histogram right after this stage's max swap and
            // bucket read, so the two disagree only for samples recorded in
            // this short gap (hot-path review, 2026-10-30).
            handles.last_second.receipt_to_fold_fine = handles.fine.publish();
        }
        match outcome.quantiles {
            Some(q) => {
                h.p50.set(q.p50.as_gauge_value());
                h.p99.set(q.p99.as_gauge_value());
                h.p999.set(q.p999.as_gauge_value());
                if outcome.starts_p99_episode {
                    report_p99_over_budget(*stage, &q, outcome.over_budget);
                }
            }
            None => {
                h.p50.set(f64::NAN);
                h.p99.set(f64::NAN);
                h.p999.set(f64::NAN);
            }
        }
    }
    for (task, h) in ALL_TASKS.iter().zip(handles.tasks.iter()) {
        // A task that has never beaten publishes nothing: an absent series
        // reads "not running here" (a depth writer with depth off), while a
        // stale one reads "stopped". Publishing 0 would be a false OK.
        if let Some(age) = heartbeat_age_at(*task, now) {
            h.age.set(age);
        }
        h.busy.set(busy_seconds_at(*task, now));
    }
    readings
}

/// Starts the publisher thread (`tv-telemetry`). Call once, after the
/// metrics recorder is installed.
///
/// # Errors
/// The OS refused to create the thread.
pub fn spawn_publisher(
    calendar: std::sync::Arc<tickvault_common::trading_calendar::TradingCalendar>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    // Fix the anchor before any stamp is taken by a racing task.
    let _ = anchor();
    let mut handles = TelemetryHandles::resolve();
    std::thread::Builder::new()
        .name("tv-telemetry".to_owned())
        .spawn(move || {
            let mut alarm = StallAlarm::new();
            let mut wal_watch = crate::wal_worker_watch::WalWorkerWatch::new();
            let mut sched = crate::hot_thread_sched::SchedPublisher::new();
            let mut minute = crate::hot_path_latency_minute::MinuteAccumulator::new();
            let mut host = crate::host_capacity_minute::HostSampler::new();
            // PR34: resolved lazily once a live frame drain arms so Dhan-OFF /
            // REST-only runs never emit a synthetic 0.0 gauge; thereafter O(1)
            // zero-alloc once per second even if the drain stalls completely.
            let mut off_drain_tick_age: Option<metrics::Gauge> = None;
            // APPROVED: Arc::clone once at thread spawn, cold path
            let session_calendar = std::sync::Arc::clone(&calendar);
            let mut day =
                crate::host_capacity_minute::DayVerdict::with_calendar_mcx_choice_b(calendar);
            loop {
                let now = Instant::now();
                let readings = publish_once(&mut handles, now);
                wal_watch.publish(now, is_shutting_down());
                // 2026-10-30: the second just read joins its minute; a closed
                // minute's latency rows, its host row (read from /proc once a
                // minute) and, after 15:40 IST, the day's verdict go to the
                // writer thread without waiting.
                let wall = crate::hot_path_latency_minute::wall_ist_nanos_now();
                if is_drain_watchdog_armed() {
                    let gauge = off_drain_tick_age
                        .get_or_insert_with(|| metrics::gauge!(OFF_DRAIN_LAST_TICK_AGE_GAUGE));
                    let _published_age = publish_off_drain_tick_age(gauge, now, wall);
                }
                if let Some(rows) = minute.absorb(wall, handles.last_second()) {
                    let host_row = host.close_minute(rows[0].minute_ist_nanos, wall);
                    if let Some(verdict) = day.observe(&rows, &host_row) {
                        let _outcome = crate::hot_path_latency_minute::offer(
                            &crate::hot_path_latency_minute::ProofMessage::Verdict(verdict),
                        );
                    }
                    let _outcome = crate::hot_path_latency_minute::offer(
                        &crate::hot_path_latency_minute::ProofMessage::Minute(rows, host_row),
                    );
                }
                // DT0 (2026-10-29): the hot threads' scheduling wait, from
                // /proc, on this thread only (cold, once a second).
                let _published = sched.publish();
                host.absorb_second(&sched);
                let in_session = is_in_session_at_with_calendar(
                    &session_calendar,
                    chrono::Utc::now().timestamp(),
                ) && !is_shutting_down();
                if let Some(line) = alarm.observe(now, in_session, &readings) {
                    report_stall(&line);
                }
                if let Some(missed) = alarm.take_missed(now, in_session) {
                    report_missed_stalls(&missed);
                }
                // APPROVED-BLOCKING: this is the publisher's own dedicated OS thread; sleeping here blocks nothing else, and it is why the publisher survives a wedged tokio runtime.
                std::thread::sleep(PUBLISH_INTERVAL);
            }
        })
}

/// A watched heartbeat this many seconds old, or one stage sample this long,
/// in session, pages. Two seconds is twenty of the runtime probe's 100 ms
/// beats and four of the drain's 500 ms flush beats, so a healthy task never
/// reaches it, while it is still far inside the 40 s Dhan waits before it
/// closes a socket that stopped answering pings: the page arrives while the
/// stall can still be acted on, not after the socket is gone.
pub const STALL_PAGE_SECS: u32 = 2;

/// [`STALL_PAGE_SECS`] in the unit the readings carry (seconds as `f64`).
/// Spelled out rather than converted at the compare site; the test
/// `test_stall_page_secs_f64_matches_the_integer_threshold` pins the two together.
const STALL_PAGE_SECS_F64: f64 = 2.0;

/// At most one `HOT-PATH-STALL-01` line per this interval.
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
pub const STALL_LINE_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Heartbeats the stall alarm watches. Excluded on purpose: the socket reader
/// heartbeat (it ages whenever no frame arrives, as before the open) and the
/// two ILP writer threads (they run off the socket path, behind a queue, and
/// a slow database already has its own pages).
pub const WATCHED_TASKS: [HotTask; 3] = [
    HotTask::MainRuntime,
    HotTask::ReaderRuntime,
    HotTask::FrameDrain,
];

const SIGNAL_COUNT: usize = WATCHED_TASKS.len() + PAGED_STAGE_COUNT;

/// What the stall alarm reads once per publish.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StallReadings {
    /// Heartbeat age of each [`WATCHED_TASKS`] entry; `None` if it never beat.
    pub task_age_secs: [Option<f64>; WATCHED_TASKS.len()],
    /// Each stage's largest sample in the window, nanoseconds.
    pub stage_max_nanos: [u64; STAGE_COUNT],
}

/// One `HOT-PATH-STALL-01` line's content.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StallLine {
    /// The worst newly stalled signal: a task or stage label.
    pub signal: &'static str,
    /// `"heartbeat"` or `"stage"`.
    pub kind: &'static str,
    /// How long that signal had stalled, seconds.
    pub stalled_secs: f64,
    /// Newly stalled signals this line reports (the worst is named).
    pub signals: usize,
    /// Episodes that started and ended while the line was rate-limited.
    pub missed_episodes: u64,
    /// The longest of those, seconds; `0.0` with none.
    pub missed_longest_secs: f64,
}

/// Stalls no `HOT-PATH-STALL-01` line reported ([`StallAlarm::take_missed`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MissedStalls {
    /// How many episodes.
    pub episodes: u64,
    /// The longest, seconds.
    pub longest_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalState {
    /// Not stalled; the next stall starts a new episode.
    Clear,
    /// Stalled, not yet reported (waiting on the rate limit).
    Pending,
    /// Stalled and reported; silent until it clears.
    Reported,
}

/// Edge-triggered stall detector. Lives on the publisher thread only.
#[derive(Debug)]
pub struct StallAlarm {
    state: [SignalState; SIGNAL_COUNT],
    last_line: Option<Instant>,
    /// The longest reading of each `Pending` signal's episode so far.
    pending_peak: [f64; SIGNAL_COUNT],
    missed: u64,
    missed_longest_secs: f64,
}

impl Default for StallAlarm {
    fn default() -> Self {
        Self::new()
    }
}

impl StallAlarm {
    /// Every signal clear, nothing reported yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: [SignalState::Clear; SIGNAL_COUNT],
            last_line: None,
            pending_peak: [0.0; SIGNAL_COUNT],
            missed: 0,
            missed_longest_secs: 0.0,
        }
    }

    /// Feeds one publish's readings. Returns the line to write, if any.
    /// Outside the session every signal re-arms and nothing is reported, so
    /// a stall at boot or after the close never pages. O(signals) = O(8):
    /// three heartbeats and the [`PAGED_STAGE_COUNT`] paged stages.
    pub fn observe(
        &mut self,
        now: Instant,
        in_session: bool,
        readings: &StallReadings,
    ) -> Option<StallLine> {
        if !in_session {
            // A stall still waiting on the rate limit is never reported by a
            // line now; `take_missed` names it.
            for (state, peak) in self.state.iter_mut().zip(self.pending_peak) {
                if *state == SignalState::Pending {
                    self.missed = self.missed.saturating_add(1);
                    self.missed_longest_secs = self.missed_longest_secs.max(peak);
                }
                *state = SignalState::Clear;
            }
            return None;
        }
        let mut worst: Option<(usize, f64)> = None;
        let mut pending = 0usize;
        for (i, state) in self.state.iter_mut().enumerate() {
            let secs = signal_secs(readings, i);
            let stalled = secs.is_some_and(|s| s >= STALL_PAGE_SECS_F64);
            match (*state, stalled) {
                (SignalState::Clear, true) => {
                    *state = SignalState::Pending;
                    self.pending_peak[i] = 0.0;
                }
                (SignalState::Pending, false) => {
                    self.missed = self.missed.saturating_add(1);
                    self.missed_longest_secs = self.missed_longest_secs.max(self.pending_peak[i]);
                    *state = SignalState::Clear;
                }
                (SignalState::Reported, false) => *state = SignalState::Clear,
                _ => {}
            }
            if *state == SignalState::Pending {
                pending += 1;
                let s = secs.unwrap_or(0.0);
                self.pending_peak[i] = self.pending_peak[i].max(s);
                if worst.is_none_or(|(_, w)| s > w) {
                    worst = Some((i, s));
                }
            }
        }
        let (index, stalled_secs) = worst?;
        let allowed = self
            .last_line
            .is_none_or(|at| now.saturating_duration_since(at) >= STALL_LINE_MIN_INTERVAL);
        if !allowed {
            return None;
        }
        for state in &mut self.state {
            if *state == SignalState::Pending {
                *state = SignalState::Reported;
            }
        }
        self.last_line = Some(now);
        let missed_episodes = std::mem::take(&mut self.missed);
        let missed_longest_secs = std::mem::take(&mut self.missed_longest_secs);
        let (signal, kind) = signal_label(index);
        Some(StallLine {
            signal,
            kind,
            stalled_secs,
            signals: pending,
            missed_episodes,
            missed_longest_secs,
        })
    }

    /// The stalls that started and ended while the line was rate-limited, once
    /// the limit has passed or the session is over; `None` with none. Call
    /// after [`Self::observe`], whose own line carries them when it writes
    /// one. Before 2026-12-24 (audit, id 205) they waited for the next stall,
    /// so a long one could go unnamed all day. O(1).
    pub fn take_missed(&mut self, now: Instant, in_session: bool) -> Option<MissedStalls> {
        let due = !in_session
            || self
                .last_line
                .is_none_or(|at| now.saturating_duration_since(at) >= STALL_LINE_MIN_INTERVAL);
        if self.missed == 0 || !due {
            return None;
        }
        Some(MissedStalls {
            episodes: std::mem::take(&mut self.missed),
            longest_secs: std::mem::take(&mut self.missed_longest_secs),
        })
    }
}

/// Signal `i` in seconds: watched tasks first, then the paged stages.
/// A stage at or past [`PAGED_STAGE_COUNT`] is never a signal.
fn signal_secs(readings: &StallReadings, i: usize) -> Option<f64> {
    match readings.task_age_secs.get(i) {
        Some(age) => *age,
        None => {
            let stage = i - WATCHED_TASKS.len();
            // `Stage::is_paged` is the one definition of the paged set.
            if !ALL_STAGES.get(stage).is_some_and(|s| s.is_paged()) {
                return None;
            }
            readings
                .stage_max_nanos
                .get(stage)
                .map(|n| nanos_to_secs(*n))
        }
    }
}

fn signal_label(i: usize) -> (&'static str, &'static str) {
    match WATCHED_TASKS.get(i) {
        Some(task) => (task.as_str(), "heartbeat"),
        None => (
            ALL_STAGES
                .get(i - WATCHED_TASKS.len())
                .map_or("unknown", |s| s.as_str()),
            "stage",
        ),
    }
}

/// True inside the NSE persist window `[09:00, 15:45)` IST for `secs_of_day`.
#[must_use]
pub fn is_in_session_secs_of_day(secs_of_day: u32) -> bool {
    (tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST
        ..tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day)
}

/// True inside the Choice B live capture window
/// `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST (`23:34` US-DST summer /
/// `23:59` winter) on `date`. Pure, O(1).
#[must_use]
pub fn is_in_session_secs_of_day_on(date: chrono::NaiveDate, secs_of_day: u32) -> bool {
    let end = tickvault_common::market_hours::effective_session_persist_end_secs_ist(date);
    (tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST..end).contains(&secs_of_day)
}

/// Calendar-aware session check at Unix `utc_secs` (Wave-33 Attacker 3 H5,
/// Choice B MCX parity): returns `true` during
/// `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST on regular trading days
/// (excluding weekends, NSE holidays, and `own_session_secs` special days), OR
/// during a configured Muhurat / special trading session (published
/// `special_window_in_force` / `muhurat_session_secs`, or fallback
/// `[MUHURAT_PERSIST_START, MUHURAT_PERSIST_END)` when a Muhurat date has no
/// published times). Pure, O(1).
#[must_use]
pub fn is_in_session_at_with_calendar(
    calendar: &tickvault_common::trading_calendar::TradingCalendar,
    utc_secs: i64,
) -> bool {
    let Some(ist) = utc_secs
        .checked_add(i64::from(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
        ))
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
    else {
        return false;
    };
    let date = ist.date_naive();
    let sod = u32::try_from(
        ist.timestamp()
            .rem_euclid(i64::from(tickvault_common::constants::SECONDS_PER_DAY)),
    )
    .unwrap_or(0);
    if calendar.own_session_secs(date).is_some() {
        return calendar
            .special_window_in_force(date, sod)
            .is_some_and(|(start, end)| (start..end).contains(&sod));
    }
    if calendar.is_trading_day(date) && is_in_session_secs_of_day_on(date, sod) {
        return true;
    }
    if let Some((start, end)) = calendar.muhurat_session_secs(date) {
        return (start..end).contains(&sod);
    }
    calendar.is_muhurat_trading_day(date)
        && (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
            ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
            .contains(&sod)
}

/// Process-wide installed-calendar Choice B session check at `utc_secs`:
/// returns `true` during `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST
/// on regular trading days (covering NSE daytime, MCX evening, and the 4-minute
/// MCX arrival grace tail) plus configured or fallback Muhurat sessions. O(1).
#[must_use]
pub fn is_in_session_at_installed(utc_secs: i64) -> bool {
    if tickvault_common::market_hours::is_trading_session_at(utc_secs)
        || tickvault_common::market_hours::is_mcx_session_at(utc_secs)
    {
        return true;
    }
    let Some(ist) = utc_secs
        .checked_add(i64::from(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
        ))
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
    else {
        return false;
    };
    let date = ist.date_naive();
    let day_secs = i64::from(tickvault_common::constants::SECONDS_PER_DAY);
    let sod = u32::try_from(ist.timestamp().rem_euclid(day_secs)).unwrap_or(0);
    let ist_day = u32::try_from(ist.timestamp().div_euclid(day_secs)).ok();
    if ist_day
        .and_then(tickvault_common::market_hours::own_session_on_ist_day)
        .is_some()
    {
        return false;
    }
    if is_in_session_secs_of_day_on(date, sod) {
        let trading_day = tickvault_common::market_hours::covered_calendar_session_day(date)
            .map_or_else(
                || {
                    !matches!(
                        chrono::Datelike::weekday(&date),
                        chrono::Weekday::Sat | chrono::Weekday::Sun
                    )
                },
                |day| day.trading,
            );
        if trading_day {
            return true;
        }
    }
    tickvault_common::market_hours::installed_muhurat_session_secs(date).is_none()
        && tickvault_common::market_hours::installed_calendar_says_muhurat(date) == Some(true)
        && (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
            ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
            .contains(&sod)
}

/// Process-wide calendar-aware Choice B session check at the current wall clock
/// (Wave-33 Attacker 3 H5, Wave-48 MCX parity): stays `true` throughout NSE
/// daytime AND MCX evening `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST
/// on regular trading days (and Muhurat windows) so `HOT-PATH-STALL-01` remains
/// armed and `memory_watchdog` suppresses non-urgent `malloc_trim(0)`. O(1).
#[must_use]
pub fn is_in_session_now_calendar_aware() -> bool {
    is_in_session_at_installed(chrono::Utc::now().timestamp())
}

/// Writes the `HOT-PATH-STALL-01` line (paged via CloudWatch → Telegram).
fn report_stall(line: &StallLine) {
    tracing::error!(
        code = tickvault_common::error_code::ErrorCode::HotPathStall01.code_str(),
        signal = line.signal,
        kind = line.kind,
        stalled_secs = line.stalled_secs,
        threshold_secs = STALL_PAGE_SECS,
        signals = line.signals,
        missed_episodes = line.missed_episodes,
        missed_longest_secs = line.missed_longest_secs,
        "Dhan live feed: a hot step stalled for at least {STALL_PAGE_SECS} s — the socket \
         reads may have waited and Dhan may have skipped ticks meanwhile"
    );
}

/// Writes one log-only line for stalls the one-line-a-minute limit held back.
/// `warn!`, so it never pages (see [`report_p99_over_budget`]).
fn report_missed_stalls(missed: &MissedStalls) {
    tracing::warn!(
        code = tickvault_common::error_code::ErrorCode::HotPathStall01.code_str(),
        source = "stall_line_rate_limited",
        episodes = missed.episodes,
        longest_secs = missed.longest_secs,
        threshold_secs = STALL_PAGE_SECS,
        "Dhan live feed: hot steps stalled and recovered within a minute of the last stall \
         line; these stalls had no line of their own"
    );
}

/// Writes one log-only line when a stage's p99 passes its budget for the
/// first window of an episode. `warn!`, not `error!`: the
/// `HOT-PATH-STALL-01` metric filter matches `level = ERROR` only, so this
/// line never pages (`source` tells it apart in triage).
fn report_p99_over_budget(stage: Stage, quantiles: &StageQuantiles, over_budget: u64) {
    tracing::warn!(
        code = tickvault_common::error_code::ErrorCode::HotPathStall01.code_str(),
        source = "stage_p99_over_budget",
        stage = stage.as_str(),
        p99_at_most_ns = quantiles.p99.as_log_nanos(),
        budget_ns = stage.stall_budget_nanos(),
        samples = quantiles.samples,
        over_budget,
        "Dhan live feed: more than 1 in 100 samples of one hot step took longer than its \
         budget in the last second (log only, no page)"
    );
}

/// Sleeps [`RUNTIME_PROBE_INTERVAL`] on the current tokio runtime
/// `iterations` times, recording each wake's lateness under `stage` and
/// beating `task`. Production passes `u64::MAX`.
pub async fn run_runtime_probe(task: HotTask, stage: Stage, iterations: u64) {
    for _ in 0..iterations {
        let started = Instant::now();
        tokio::time::sleep(RUNTIME_PROBE_INTERVAL).await;
        let woke = Instant::now();
        record_stage(
            stage,
            woke.saturating_duration_since(started)
                .saturating_sub(RUNTIME_PROBE_INTERVAL),
        );
        beat_at(task, woke);
    }
}

#[cfg(test)]
mod strict_tests;

/// Test-only helpers other modules' tests use (2026-11-16).
#[cfg(test)]
pub(crate) mod test_support {
    use super::{QuantileWindows, SecondWindow, Stage, StageStats};

    /// One `SecondWindow` holding `stage`'s window after `frames` weighted
    /// records (`(per-tick nanos, ticks)` each), built through a LOCAL stage
    /// record and the real window difference, so it never touches the
    /// process-wide statics other tests record into.
    pub(crate) fn weighted_window(stage: Stage, frames: &[(u64, u64)]) -> SecondWindow {
        let stats = StageStats::new();
        for (nanos, weight) in frames {
            stats.record_weighted(stage, *nanos, *weight);
        }
        let outcome = QuantileWindows::new().advance(stage, &stats.snapshot());
        let mut second = SecondWindow::empty();
        let i = stage as usize;
        second.stage_buckets[i] = outcome.window;
        second.stage_sum_nanos[i] = outcome.sum_nanos;
        second.stage_strict[i] = outcome.strict;
        second
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// J1 (2026-10-26): every stage and task entry owns its own cache line,
    /// so per-frame writes from different cores never share one.
    #[test]
    fn test_telemetry_entries_are_cache_line_aligned() {
        assert_eq!(std::mem::align_of::<TaskBeat>(), 64);
        assert_eq!(std::mem::align_of::<StageStats>(), 64);
        assert_eq!(std::mem::size_of::<TaskBeat>() % 64, 0);
        assert_eq!(std::mem::size_of::<StageStats>() % 64, 0);
        // Neighbouring statics start on different lines.
        let a = std::ptr::addr_of!(TASKS[0]) as usize;
        let b = std::ptr::addr_of!(TASKS[1]) as usize;
        assert!(b - a >= 64);
        assert_eq!(a % 64, 0);
    }

    #[test]
    fn bucket_index_puts_each_sample_under_its_upper_bound() {
        assert_eq!(bucket_index(0), 0);
        assert_eq!(bucket_index(1024), 0);
        assert_eq!(bucket_index(1025), 1);
        assert_eq!(bucket_index(2048), 1);
        assert_eq!(bucket_index(2049), 2);
        assert_eq!(bucket_index(u64::MAX), STAGE_BUCKETS - 1);
        for nanos in [1u64, 999, 5_000, 123_456, 9_999_999, 1 << 35, (1 << 36) + 1] {
            let k = bucket_index(nanos);
            if let Some(upper) = bucket_upper_bound_nanos(k) {
                assert!(nanos <= upper, "{nanos} above bucket {k} bound {upper}");
            }
            if k > 0 {
                let lower = bucket_upper_bound_nanos(k - 1).expect("bounded");
                assert!(nanos > lower, "{nanos} belongs below bucket {k}");
            }
        }
    }

    #[test]
    fn bucket_upper_bound_nanos_matches_the_published_le_labels() {
        for (k, label) in BUCKET_LABELS.iter().enumerate() {
            match bucket_upper_bound_nanos(k) {
                Some(bound) => assert_eq!(label.parse::<u64>().expect("numeric"), bound),
                None => assert_eq!(*label, "+Inf"),
            }
        }
    }

    #[test]
    fn test_record_stage_nanos_and_stage_snapshot_count_samples_sum_and_stalls() {
        // Stage `SocketToWal` is recorded only by the core crate, so only by this test inside this module's
        // test binary, so the deltas below are exact.
        let before = stage_snapshot(Stage::SocketToWal);
        record_stage_nanos(Stage::SocketToWal, 1_000);
        record_stage(Stage::SocketToWal, Duration::from_micros(150));
        let after = stage_snapshot(Stage::SocketToWal);
        assert_eq!(after.count - before.count, 2);
        assert_eq!(after.sum_nanos - before.sum_nanos, 151_000);
        assert_eq!(
            after.over_budget - before.over_budget,
            1,
            "150 µs is over the 100 µs reader budget, 1 µs is not"
        );
        assert_eq!(after.buckets[0] - before.buckets[0], 1);
    }

    #[test]
    fn test_drain_main_frame_stage_label_budget_and_index() {
        // K6 (2026-10-26). `DrainMainFrame` is recorded only by the app
        // crate's drain, never inside this test binary, so the deltas are
        // exact.
        assert_eq!(Stage::DrainMainFrame.as_str(), "drain_main_frame");
        assert_eq!(Stage::DrainMainFrame.stall_budget_nanos(), 1_000_000);
        for (i, stage) in ALL_STAGES.iter().enumerate() {
            assert_eq!(*stage as usize, i, "ALL_STAGES must be in index order");
        }
        assert!(ALL_STAGES.contains(&Stage::DrainMainFrame));
        let before = stage_snapshot(Stage::DrainMainFrame);
        record_stage_nanos(Stage::DrainMainFrame, 1_000_000);
        record_stage_nanos(Stage::DrainMainFrame, 1_000_001);
        let after = stage_snapshot(Stage::DrainMainFrame);
        assert_eq!(after.count - before.count, 2);
        assert_eq!(
            after.over_budget - before.over_budget,
            1,
            "exactly the budget is not a stall, one nanosecond over is"
        );
    }

    // Regression: 2026-11-06 (PR DP-6) — `drain_main_frame` timed whole
    // frames, so a frame of 70 ticks read as one sample of 70 ticks' cost.
    // `drain_main_tick` records the per-tick average with the frame's tick
    // count as its weight. Only this test records it in this binary.
    #[test]
    fn test_regression_dp6_record_stage_nanos_weighted_records_a_per_tick_sample() {
        assert_eq!(Stage::DrainMainTick.as_str(), "drain_main_tick");
        assert!(ALL_STAGES.contains(&Stage::DrainMainTick));
        assert!(
            Stage::DrainMainTick as usize >= PAGED_STAGE_COUNT,
            "never paged"
        );
        let before = stage_snapshot(Stage::DrainMainTick);
        // A 70-tick frame at 700 ns a tick, then a one-tick frame at 2,000 ns.
        record_stage_nanos_weighted(Stage::DrainMainTick, 700, 70);
        record_stage_nanos_weighted(Stage::DrainMainTick, 2_000, 1);
        // A zero weight records nothing.
        record_stage_nanos_weighted(Stage::DrainMainTick, 9_999, 0);
        let after = stage_snapshot(Stage::DrainMainTick);
        assert_eq!(after.count - before.count, 71, "weighted by ticks");
        assert_eq!(after.sum_nanos - before.sum_nanos, 70 * 700 + 2_000);
        assert_eq!(
            after.buckets[0] - before.buckets[0],
            70,
            "the 700 ns ticks sit in the <= 1,024 ns bucket"
        );
        assert_eq!(after.buckets[1] - before.buckets[1], 1);
    }

    // Regression: 2026-11-13 (B3): the frame arm's hand-offs after the fold
    // were in no stage. `drain_frame_post` is the last stage, never paged,
    // labelled for the minute table, and a 1 ms sample is not a stall while
    // one nanosecond more is. Only this test records it in this binary.
    #[test]
    fn test_regression_b3_drain_frame_post_is_a_recorded_never_paged_stage() {
        assert_eq!(Stage::DrainFramePost.as_str(), "drain_frame_post");
        // 2026-11-16: no longer the last stage; the drain arm stages follow it.
        assert_eq!(ALL_STAGES[8], Stage::DrainFramePost);
        // 2026-11-17: 15 with `drain_inline_depth`.
        assert_eq!(ALL_STAGES.len(), 15);
        assert!(
            Stage::DrainFramePost as usize >= PAGED_STAGE_COUNT,
            "never paged"
        );
        assert_eq!(Stage::DrainFramePost.stall_budget_nanos(), 1_000_000);
        let before = stage_snapshot(Stage::DrainFramePost);
        record_stage(Stage::DrainFramePost, Duration::from_nanos(300));
        record_stage_nanos(Stage::DrainFramePost, 1_000_000);
        record_stage_nanos(Stage::DrainFramePost, 1_000_001);
        let after = stage_snapshot(Stage::DrainFramePost);
        assert_eq!(after.count - before.count, 3);
        assert_eq!(after.over_budget - before.over_budget, 1);
        assert_eq!(after.buckets[0] - before.buckets[0], 1);
    }

    // Regression: 2026-11-16: frames waited in the ring over 2 ms in most
    // minutes while every timed frame stage stayed under 0.4 ms; the drain's
    // non-frame arms were timed nowhere. One stage per arm kind, each with
    // its own label, a 1 ms budget, and none of them paged.
    #[test]
    fn test_regression_drain_arm_stages_are_named_and_never_paged() {
        let expected = [
            (Stage::DrainArmFlush, "drain_arm_flush"),
            (Stage::DrainArmCatchup, "drain_arm_catchup"),
            (Stage::DrainArmSeed, "drain_arm_seed"),
            (Stage::DrainArmSilence, "drain_arm_silence"),
            (Stage::DrainArmIdle, "drain_arm_idle"),
        ];
        assert_eq!(DRAIN_ARM_STAGES.len(), expected.len());
        for ((stage, name), arm) in expected.iter().zip(DRAIN_ARM_STAGES) {
            assert_eq!(*stage, arm);
            assert_eq!(stage.as_str(), *name);
            assert!(ALL_STAGES.contains(stage), "{name} is in ALL_STAGES");
            assert!(!stage.is_paged(), "{name} must never page");
            assert!(*stage as usize >= PAGED_STAGE_COUNT);
            assert_eq!(stage.stall_budget_nanos(), 1_000_000);
        }
        // The paged set is unchanged: exactly the first five stages.
        let paged: Vec<Stage> = ALL_STAGES.into_iter().filter(|s| s.is_paged()).collect();
        assert_eq!(
            paged,
            [
                Stage::SocketToWal,
                Stage::RingDwell,
                Stage::MainRuntimeLag,
                Stage::ReaderRuntimeLag,
                Stage::DrainMainFrame,
            ]
        );
    }

    // 2026-11-17 (plan ITEM DT "PR 0, measure first"): the sampled inline
    // depth stage is named, last, never paged and never a stall signal, with
    // the frame stages' 1 ms budget. Only this test records it in this binary.
    #[test]
    fn test_drain_inline_depth_is_a_recorded_never_paged_stage() {
        assert_eq!(Stage::DrainInlineDepth.as_str(), "drain_inline_depth");
        assert_eq!(ALL_STAGES[14], Stage::DrainInlineDepth);
        assert_eq!(*ALL_STAGES.last().expect("stages"), Stage::DrainInlineDepth);
        assert!(!Stage::DrainInlineDepth.is_paged());
        assert!(Stage::DrainInlineDepth as usize >= PAGED_STAGE_COUNT);
        assert_eq!(Stage::DrainInlineDepth.stall_budget_nanos(), 1_000_000);
        assert!(!DRAIN_ARM_STAGES.contains(&Stage::DrainInlineDepth));
        for i in 0..SIGNAL_COUNT {
            assert_ne!(signal_label(i).0, "drain_inline_depth");
        }
        let before = stage_snapshot(Stage::DrainInlineDepth);
        record_stage(Stage::DrainInlineDepth, Duration::from_nanos(450));
        record_stage_nanos(Stage::DrainInlineDepth, 1_000_001);
        let after = stage_snapshot(Stage::DrainInlineDepth);
        assert_eq!(after.count - before.count, 2);
        assert_eq!(after.over_budget - before.over_budget, 1);
        assert_eq!(after.buckets[0] - before.buckets[0], 1);
        // A 5 s sample never starts a stall page.
        let mut readings = quiet();
        readings.stage_max_nanos[Stage::DrainInlineDepth as usize] = 5_000_000_000;
        assert_eq!(
            StallAlarm::new().observe(Instant::now(), true, &readings),
            None
        );
    }

    // `StageTimer` records exactly one sample into its own stage when it is
    // dropped, on a `break` too. `DrainArmCatchup` is recorded only here in
    // this binary.
    #[test]
    fn test_stage_timer_records_one_sample_on_drop() {
        let before = stage_snapshot(Stage::DrainArmCatchup);
        let other_before = stage_snapshot(Stage::DrainArmSilence);
        {
            let timer = StageTimer::start(Stage::DrainArmCatchup);
            assert!(timer.started_at() <= Instant::now());
            assert_eq!(stage_snapshot(Stage::DrainArmCatchup), before, "not yet");
        }
        #[allow(clippy::never_loop)]
        loop {
            let _arm = StageTimer::start(Stage::DrainArmCatchup);
            break;
        }
        let after = stage_snapshot(Stage::DrainArmCatchup);
        assert_eq!(after.count - before.count, 2);
        assert_eq!(stage_snapshot(Stage::DrainArmSilence), other_before);
    }

    #[test]
    fn test_beat_at_and_heartbeat_age_at_measure_time_since_progress() {
        // `WsReader` is beaten only by the core crate, never inside this
        // test binary, so no sibling test can move it under our feet.
        let t0 = Instant::now();
        beat_at(HotTask::WsReader, t0);
        let age =
            heartbeat_age_at(HotTask::WsReader, t0 + Duration::from_millis(1_500)).expect("beaten");
        assert!((age - 1.5).abs() < 0.001, "age {age}");
        beat(HotTask::WsReader);
        assert!(heartbeat_age_at(HotTask::WsReader, Instant::now()).expect("beaten") < 1.0);
    }

    #[test]
    fn test_busy_begin_at_busy_end_at_and_busy_seconds_at_report_a_stuck_batch_and_then_idle() {
        let t0 = Instant::now();
        busy_begin_at(HotTask::DepthWriter, t0);
        let busy = busy_seconds_at(HotTask::DepthWriter, t0 + Duration::from_secs(3));
        assert!((busy - 3.0).abs() < 0.001, "busy {busy}");
        busy_end_at(HotTask::DepthWriter, t0 + Duration::from_secs(3));
        assert_eq!(busy_seconds_at(HotTask::DepthWriter, Instant::now()), 0.0);
        assert!(heartbeat_age_at(HotTask::DepthWriter, t0 + Duration::from_secs(3)).is_some());
    }

    #[test]
    fn a_task_that_never_beat_has_no_age() {
        // `ReaderRuntime` is never beaten by this module's tests.
        assert_eq!(
            heartbeat_age_at(HotTask::ReaderRuntime, Instant::now()),
            None
        );
    }

    #[test]
    fn publish_once_runs_without_a_recorder_and_resets_the_window_max() {
        record_stage_nanos(Stage::RingDwell, 7_777);
        let mut handles = TelemetryHandles::resolve();
        publish_once(&mut handles, Instant::now());
        assert_eq!(
            STAGES[Stage::RingDwell as usize]
                .extremes
                .max_nanos
                .load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn test_rolling_max_keeps_a_spike_for_the_window_and_then_drops_it() {
        let mut rolling = RollingMax::new();
        assert_eq!(rolling.push(0), 0, "an empty window reads 0");
        assert_eq!(rolling.push(8_400_000), 8_400_000);
        // 30 one-second publishes later the spike still shows.
        for _ in 0..30 {
            assert_eq!(rolling.push(500), 8_400_000);
        }
        // A scrape that runs late (61 s after the one just before the spike)
        // still sees it: the 60th and 61st publishes after it keep it.
        for _ in 30..61 {
            assert_eq!(rolling.push(500), 8_400_000);
        }
        // Through the (window - 1)th publish after it, the spike is the oldest
        // slot.
        for _ in 61..(ROLLING_MAX_WINDOW_PUBLISHES - 1) {
            assert_eq!(rolling.push(500), 8_400_000);
        }
        // The window-th overwrites it: the window is the last 75 publishes.
        assert_eq!(rolling.push(500), 500);
        // And one more after, still gone.
        assert_eq!(rolling.push(500), 500);
    }

    #[test]
    fn test_rolling_max_reads_the_largest_of_several_spikes_as_each_ages_out() {
        let mut rolling = RollingMax::default();
        rolling.push(9_000);
        for _ in 0..10 {
            rolling.push(0);
        }
        rolling.push(4_000);
        // 9,000 was pushed 11 publishes before 4,000, so it leaves first.
        for _ in 0..(ROLLING_MAX_WINDOW_PUBLISHES - 12) {
            assert_eq!(rolling.push(0), 9_000);
        }
        assert_eq!(rolling.push(0), 4_000, "9,000 aged out, 4,000 remains");
        for _ in 0..10 {
            assert_eq!(rolling.push(0), 4_000);
        }
        assert_eq!(rolling.push(0), 0, "both aged out");
    }

    /// Captures one gauge series (name + `stage` label) of a local recorder,
    /// so the test reads what `/metrics` would carry without a global install.
    #[derive(Clone)]
    struct OneGaugeRecorder {
        name: &'static str,
        stage: &'static str,
        bits: std::sync::Arc<AtomicU64>,
    }

    struct OneGauge {
        bits: std::sync::Arc<AtomicU64>,
    }

    impl metrics::GaugeFn for OneGauge {
        fn increment(&self, _: f64) {}
        fn decrement(&self, _: f64) {}
        fn set(&self, value: f64) {
            self.bits.store(value.to_bits(), Ordering::Relaxed);
        }
    }

    impl metrics::Recorder for OneGaugeRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            metrics::Counter::noop()
        }
        fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            let stage_matches = key
                .labels()
                .any(|l| l.key() == "stage" && l.value() == self.stage);
            if key.name() == self.name && stage_matches {
                metrics::Gauge::from_arc(std::sync::Arc::new(OneGauge {
                    bits: std::sync::Arc::clone(&self.bits),
                }))
            } else {
                metrics::Gauge::noop()
            }
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    #[test]
    fn test_publish_once_holds_a_spike_in_the_rolling_gauge_for_the_window() {
        // ReaderRuntimeLag: no other test in this module records it, so the
        // spike below is the largest sample that stage sees.
        const SPIKE: u64 = 3_000_000_000;
        let bits = std::sync::Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let recorder = OneGaugeRecorder {
            name: "tv_hot_path_stage_max_ns_75s",
            stage: Stage::ReaderRuntimeLag.as_str(),
            bits: std::sync::Arc::clone(&bits),
        };
        let read = || f64::from_bits(bits.load(Ordering::Relaxed));
        let mut handles = metrics::with_local_recorder(&recorder, TelemetryHandles::resolve);
        assert!(
            read().abs() < f64::EPSILON,
            "registered at 0 before the first publish, read {}",
            read()
        );
        // `spawn_publisher_starts_a_named_thread` leaves a real publisher
        // running in this process, which can take the window max between our
        // record and our publish; retry until our publish is the one that
        // read it (bounded).
        let mut seen = false;
        for _ in 0..1_000 {
            record_stage_nanos(Stage::ReaderRuntimeLag, SPIKE);
            publish_once(&mut handles, Instant::now());
            if read() >= nanos_to_f64(SPIKE) {
                seen = true;
                break;
            }
        }
        assert!(seen, "the spike never reached this publish");
        // 30 published seconds later the rolling gauge still shows it, while
        // the per-second gauge has long been reset.
        for _ in 0..30 {
            publish_once(&mut handles, Instant::now());
        }
        assert!(read() >= nanos_to_f64(SPIKE), "30 s ago: still visible");
        // A late scrape 61 s on still sees it.
        for _ in 30..61 {
            publish_once(&mut handles, Instant::now());
        }
        assert!(read() >= nanos_to_f64(SPIKE), "61 s ago: still visible");
        for _ in 61..(ROLLING_MAX_WINDOW_PUBLISHES - 1) {
            publish_once(&mut handles, Instant::now());
        }
        assert!(read() >= nanos_to_f64(SPIKE), "window - 1 ago: oldest slot");
        // The window-th and the next publish later it has left the window.
        publish_once(&mut handles, Instant::now());
        publish_once(&mut handles, Instant::now());
        assert!(
            read() < nanos_to_f64(SPIKE),
            "window + 1 ago: gone, read {}",
            read()
        );
    }

    /// B3 review round 4 (2026-11-13). The HOT-PATH-STALL-01 runbook says
    /// that while a step is blocked the per-second
    /// `tv_hot_path_stage_max_ns` reads 0 (the maximum is reset every
    /// publish), and the 75 s gauge keeps the largest finished step. It
    /// first said the gauge "still shows the last step that finished", which
    /// is false. This pins the code side of the corrected sentence: a publish
    /// after a second with no sample sets the per-second gauge to 0 while the
    /// rolling gauge still holds the earlier step.
    #[test]
    fn test_publish_once_reads_0_for_a_second_with_no_sample() {
        // MetricsUpkeep: recorded by no test in this crate, so no other test
        // can add a sample between the two publishes below.
        const STEP: u64 = 2_500_000;
        let per_second = std::sync::Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let rolling = std::sync::Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let stage = Stage::MetricsUpkeep.as_str();
        let per_second_rec = OneGaugeRecorder {
            name: "tv_hot_path_stage_max_ns",
            stage,
            bits: std::sync::Arc::clone(&per_second),
        };
        let rolling_rec = OneGaugeRecorder {
            name: "tv_hot_path_stage_max_ns_75s",
            stage,
            bits: std::sync::Arc::clone(&rolling),
        };
        let read = |bits: &AtomicU64| f64::from_bits(bits.load(Ordering::Relaxed));
        // Two handle sets, one per gauge, publishing the same stage's
        // windows; each resolves only its own gauge to a live value.
        let mut a = metrics::with_local_recorder(&per_second_rec, TelemetryHandles::resolve);
        let mut b = metrics::with_local_recorder(&rolling_rec, TelemetryHandles::resolve);
        // The process-wide publisher started by
        // `spawn_publisher_starts_a_named_thread` can take the window max
        // first; retry until our publish read it (bounded).
        let mut seen = false;
        for _ in 0..1_000 {
            record_stage_nanos(Stage::MetricsUpkeep, STEP);
            publish_once(&mut a, Instant::now());
            if read(&per_second) >= nanos_to_f64(STEP) {
                seen = true;
                break;
            }
        }
        assert!(seen, "the finished step never reached this publish");
        // The rolling handles need the same step in their own window.
        let mut seen_rolling = false;
        for _ in 0..1_000 {
            record_stage_nanos(Stage::MetricsUpkeep, STEP);
            publish_once(&mut b, Instant::now());
            if read(&rolling) >= nanos_to_f64(STEP) {
                seen_rolling = true;
                break;
            }
        }
        assert!(
            seen_rolling,
            "the finished step never reached the rolling window"
        );
        // A second with no sample (the step is "blocked"): the per-second
        // gauge reads 0, never the last finished step.
        publish_once(&mut a, Instant::now());
        assert!(
            read(&per_second).abs() < f64::EPSILON,
            "a second with no sample must read 0, read {}",
            read(&per_second)
        );
        publish_once(&mut b, Instant::now());
        assert!(
            read(&rolling) >= nanos_to_f64(STEP),
            "the 75 s gauge keeps the finished step, read {}",
            read(&rolling)
        );
    }

    fn window_of(samples: &[(usize, u64)]) -> [u64; STAGE_BUCKETS] {
        let mut w = [0u64; STAGE_BUCKETS];
        for (k, n) in samples {
            w[*k] += *n;
        }
        w
    }

    #[test]
    fn test_stage_quantiles_empty_window_is_none() {
        assert_eq!(stage_quantiles(&[0; STAGE_BUCKETS]), None);
    }

    #[test]
    fn test_stage_quantiles_all_in_one_bucket_reads_that_bucket_upper_bound() {
        // 500 samples of 3,000 ns: bucket 2, bound 4,096.
        let mut w = [0u64; STAGE_BUCKETS];
        w[bucket_index(3_000)] = 500;
        let q = stage_quantiles(&w).expect("samples");
        assert_eq!(q.samples, 500);
        for b in [q.p50, q.p99, q.p999] {
            assert_eq!(b, QuantileBound::AtMost(4_096));
        }
        // A single sample is its own p50, p99 and p99.9.
        let one = stage_quantiles(&window_of(&[(0, 1)])).expect("one");
        assert_eq!(one.p50, QuantileBound::AtMost(1_024));
        assert_eq!(one.p999, QuantileBound::AtMost(1_024));
    }

    #[test]
    fn test_stage_quantiles_all_in_top_bucket_reads_overflow() {
        let w = window_of(&[(STAGE_BUCKETS - 1, 7)]);
        let q = stage_quantiles(&w).expect("samples");
        assert_eq!(q.p50, QuantileBound::Overflow);
        assert_eq!(q.p99, QuantileBound::Overflow);
        assert!(q.p99.as_gauge_value().is_infinite());
        assert_eq!(q.p999.as_log_nanos(), u64::MAX);
    }

    #[test]
    fn test_stage_quantiles_known_distribution_picks_the_ranked_bucket() {
        // 10,000 samples: 9,000 in bucket 0, 900 in bucket 5, 90 in bucket
        // 10, 10 in bucket 20. Ranks: p50 = 5,000 (bucket 0), p99 = 9,900
        // (cumulative 9,900 reached exactly at bucket 5), p99.9 = 9,990
        // (cumulative 9,990 at bucket 10).
        let w = window_of(&[(0, 9_000), (5, 900), (10, 90), (20, 10)]);
        let q = stage_quantiles(&w).expect("samples");
        assert_eq!(q.samples, 10_000);
        assert_eq!(q.p50, QuantileBound::AtMost(1 << 10));
        assert_eq!(q.p99, QuantileBound::AtMost(1 << 15));
        assert_eq!(q.p999, QuantileBound::AtMost(1 << 20));
        // One more slow sample pushes the 9,900th rank past bucket 5.
        let w2 = window_of(&[(0, 8_999), (5, 900), (10, 91), (20, 10)]);
        assert_eq!(
            stage_quantiles(&w2).expect("samples").p99,
            QuantileBound::AtMost(1 << 20)
        );
    }

    #[test]
    fn test_stage_quantiles_bound_is_never_below_the_true_sample() {
        // Every recorded value is at or below the bound of its quantile.
        for nanos in [0u64, 1, 1_024, 1_025, 99_999, 100_001, 1 << 30, u64::MAX] {
            let mut w = [0u64; STAGE_BUCKETS];
            w[bucket_index(nanos)] = 3;
            let q = stage_quantiles(&w).expect("samples");
            match q.p99 {
                QuantileBound::AtMost(bound) => {
                    assert!(nanos <= bound, "{nanos} above its bound {bound}");
                    assert!(
                        bound <= nanos.max(512).saturating_mul(2),
                        "bound {bound} more than 2x {nanos}"
                    );
                    assert_eq!(q.p99.as_gauge_value().to_bits(), {
                        let mut exact = 1f64;
                        for _ in 0..bound.trailing_zeros() {
                            exact *= 2.0;
                        }
                        exact.to_bits()
                    });
                }
                QuantileBound::Overflow => {
                    assert!(bucket_upper_bound_nanos(bucket_index(nanos)).is_none())
                }
            }
        }
    }

    #[test]
    fn test_stage_quantiles_uses_the_bucket_sum_not_a_racing_count() {
        // The snapshot's separately summed count can trail or lead the
        // buckets the walk reads (samples recorded mid-read). The function
        // takes only the buckets, so every rank stays inside the samples it
        // walks: a total of 2 can never ask for a third sample.
        let w = window_of(&[(3, 1), (9, 1)]);
        let q = stage_quantiles(&w).expect("samples");
        assert_eq!(q.samples, 2);
        assert_eq!(q.p50, QuantileBound::AtMost(1 << 13));
        assert_eq!(q.p99, QuantileBound::AtMost(1 << 19));
        // Saturating sums: buckets near u64::MAX do not wrap to a tiny total.
        let huge = window_of(&[(0, u64::MAX), (1, u64::MAX)]);
        assert_eq!(stage_quantiles(&huge).expect("samples").samples, u64::MAX);
    }

    #[test]
    fn test_quantile_rank_bounds() {
        assert_eq!(quantile_rank(0, 99, 100), 0);
        assert_eq!(quantile_rank(1, 1, 2), 1);
        assert_eq!(quantile_rank(100, 99, 100), 99);
        assert_eq!(quantile_rank(101, 99, 100), 100);
        assert_eq!(
            quantile_rank(u64::MAX, 999, 1_000),
            u64::MAX - u64::MAX / 1_000
        );
    }

    #[test]
    fn test_p99_over_budget_is_exact_on_the_counter() {
        // 100 samples: rank 99. Over iff fewer than 99 are within budget.
        assert!(!p99_over_budget(100, 1));
        assert!(p99_over_budget(100, 2));
        assert!(!p99_over_budget(0, 0));
        // A racing over-budget count larger than the window saturates.
        assert!(p99_over_budget(100, 500));
    }

    #[test]
    fn test_step_p99_latch_fires_once_per_episode_and_re_arms() {
        let mut latched = false;
        assert!(step_p99_latch(&mut latched, Some(true)));
        assert!(!step_p99_latch(&mut latched, Some(true)));
        // Too few samples: neither ends nor restarts the episode.
        assert!(!step_p99_latch(&mut latched, None));
        assert!(!step_p99_latch(&mut latched, Some(true)));
        assert!(!step_p99_latch(&mut latched, Some(false)));
        assert!(step_p99_latch(&mut latched, Some(true)));
    }

    #[test]
    fn test_quantile_windows_advance_reads_only_this_window_and_latches_once() {
        let mut windows = QuantileWindows::new();
        let stage = Stage::SocketToWal;
        let mut snap = StageSnapshot {
            buckets: [0; STAGE_BUCKETS],
            raw_buckets: [0; RAW_STAGE_BUCKETS],
            count: 0,
            sum_nanos: 0,
            over_budget: 0,
        };
        // Window 1: 1,000 fast samples (2 µs). Under budget.
        snap.buckets[bucket_index(2_000)] += 1_000;
        let first = windows.advance(stage, &snap);
        assert_eq!(first.quantiles.expect("w1").samples, 1_000);
        assert!(!first.starts_p99_episode);
        // Window 2: 200 slow samples (500 µs, over the 100 µs budget). Only
        // these 200 are in the window, so p99 is the slow bucket.
        snap.buckets[bucket_index(500_000)] += 200;
        snap.over_budget += 200;
        let second = windows.advance(stage, &snap);
        let q = second.quantiles.expect("w2");
        assert_eq!(q.samples, 200);
        assert_eq!(q.p50, QuantileBound::AtMost(1 << 19));
        assert_eq!(second.over_budget, 200);
        assert!(second.starts_p99_episode);
        // Window 3: same again, still one episode.
        snap.buckets[bucket_index(500_000)] += 200;
        snap.over_budget += 200;
        assert!(!windows.advance(stage, &snap).starts_p99_episode);
        // Window 4: empty. No quantiles, latch unchanged.
        let empty = windows.advance(stage, &snap);
        assert!(empty.quantiles.is_none());
        assert!(!empty.starts_p99_episode);
        // Window 5: healthy again re-arms; window 6 slow fires again.
        snap.buckets[bucket_index(2_000)] += 500;
        assert!(!windows.advance(stage, &snap).starts_p99_episode);
        snap.buckets[bucket_index(500_000)] += 150;
        snap.over_budget += 150;
        assert!(windows.advance(stage, &snap).starts_p99_episode);
        // Fewer than P99_WARN_MIN_SAMPLES never fires, even all slow.
        let mut quiet = QuantileWindows::new();
        let mut few = snap;
        few.buckets = [0; STAGE_BUCKETS];
        few.buckets[bucket_index(500_000)] = P99_WARN_MIN_SAMPLES - 1;
        few.over_budget = P99_WARN_MIN_SAMPLES - 1;
        assert!(!quiet.advance(stage, &few).starts_p99_episode);
    }

    #[test]
    fn spawn_publisher_starts_a_named_thread() {
        let config: toml::Value =
            toml::from_str(include_str!("../../../config/base.toml")).expect("config");
        let trading: tickvault_common::config::TradingConfig =
            config["trading"].clone().try_into().expect("trading");
        let calendar = tickvault_common::trading_calendar::TradingCalendar::from_config(&trading)
            .expect("calendar");
        let handle = spawn_publisher(std::sync::Arc::new(calendar)).expect("thread");
        assert_eq!(handle.thread().name(), Some("tv-telemetry"));
    }

    #[tokio::test]
    async fn run_runtime_probe_records_lag_and_beats() {
        let before = stage_snapshot(Stage::MainRuntimeLag).count;
        run_runtime_probe(HotTask::MainRuntime, Stage::MainRuntimeLag, 2).await;
        assert_eq!(stage_snapshot(Stage::MainRuntimeLag).count - before, 2);
        assert!(heartbeat_age_at(HotTask::MainRuntime, Instant::now()).is_some());
    }

    fn quiet() -> StallReadings {
        StallReadings {
            task_age_secs: [Some(0.1); WATCHED_TASKS.len()],
            stage_max_nanos: [1_000; STAGE_COUNT],
        }
    }

    fn drain_age(secs: f64) -> StallReadings {
        let mut r = quiet();
        r.task_age_secs[2] = Some(secs);
        r
    }

    #[test]
    fn test_stall_alarm_new_and_observe_fire_once_per_episode_and_re_arm() {
        let mut alarm = StallAlarm::new();
        let t0 = Instant::now();
        assert_eq!(alarm.observe(t0, true, &quiet()), None);
        let line = alarm
            .observe(t0 + Duration::from_secs(1), true, &drain_age(2.5))
            .expect("rising edge fires");
        assert_eq!(line.signal, "frame_drain");
        assert_eq!(line.kind, "heartbeat");
        assert_eq!(line.signals, 1);
        assert_eq!(line.missed_episodes, 0);
        // Still stalled, even long after the rate limit: one line per episode.
        for s in 2..200 {
            assert_eq!(
                alarm.observe(t0 + Duration::from_secs(s), true, &drain_age(3.0)),
                None
            );
        }
        // Recovery re-arms; the next stall fires again.
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(200), true, &quiet()),
            None
        );
        assert!(
            alarm
                .observe(t0 + Duration::from_secs(201), true, &drain_age(2.0))
                .is_some(),
            "a stall exactly at the threshold, after recovery, is a new episode"
        );
    }

    #[test]
    fn test_stall_alarm_observe_rate_limits_and_counts_missed_episodes() {
        let mut alarm = StallAlarm::new();
        let t0 = Instant::now();
        assert!(alarm.observe(t0, true, &drain_age(5.0)).is_some());
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(1), true, &quiet()),
            None
        );
        // A new episode 10 s after the line: held back, then it ends unseen.
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(10), true, &drain_age(4.0)),
            None
        );
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(11), true, &quiet()),
            None
        );
        // A stage stall 20 s later is held back while it lasts...
        let mut ring = quiet();
        ring.stage_max_nanos[Stage::RingDwell as usize] = 3_000_000_000;
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(30), true, &ring),
            None
        );
        // ...and reported once the minute has passed, carrying the missed one.
        let line = alarm
            .observe(t0 + Duration::from_secs(60), true, &ring)
            .expect("the held-back stall is reported when the limit allows");
        assert_eq!(line.signal, "ring_dwell");
        assert_eq!(line.kind, "stage");
        assert!((line.stalled_secs - 3.0).abs() < 0.001);
        assert_eq!(line.missed_episodes, 1);
        assert!((line.missed_longest_secs - 4.0).abs() < 0.001);
        assert_eq!(
            alarm.take_missed(t0 + Duration::from_secs(61), true),
            None,
            "the line carried it"
        );
    }

    /// Regression (2026-12-24 audit, id 205): a stall that starts and ends
    /// inside the minute after a line is named once that minute is over, or
    /// at the end of the session, without another stall.
    #[test]
    fn test_take_missed_names_a_rate_limited_stall_and_its_length() {
        let mut alarm = StallAlarm::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(alarm.observe(at(0), true, &drain_age(2.5)).is_some());
        assert_eq!(alarm.observe(at(5), true, &quiet()), None);
        // 25 s long, over 45 s after the line.
        for s in 20..=43 {
            let age = (s - 18) as f64;
            assert_eq!(alarm.observe(at(s), true, &drain_age(age)), None);
            assert_eq!(alarm.take_missed(at(s), true), None);
        }
        assert_eq!(alarm.observe(at(45), true, &quiet()), None);
        assert_eq!(alarm.take_missed(at(45), true), None, "still rate-limited");
        assert_eq!(alarm.observe(at(60), true, &quiet()), None);
        let missed = alarm.take_missed(at(60), true).expect("due");
        assert_eq!(missed.episodes, 1);
        assert!((missed.longest_secs - 25.0).abs() < 0.001);
        assert_eq!(alarm.take_missed(at(61), true), None, "once");

        // Still held back when the session ends: named at once, and not
        // carried into the next session.
        assert!(alarm.observe(at(100), true, &drain_age(3.0)).is_some());
        assert_eq!(alarm.observe(at(101), true, &quiet()), None);
        assert_eq!(alarm.observe(at(102), true, &drain_age(6.0)), None);
        assert_eq!(alarm.observe(at(103), false, &drain_age(7.0)), None);
        let missed = alarm.take_missed(at(103), false).expect("session over");
        assert_eq!(missed.episodes, 1);
        assert!((missed.longest_secs - 6.0).abs() < 0.001);
        // Outside the session nothing new counts.
        assert_eq!(alarm.observe(at(104), false, &drain_age(8.0)), None);
        assert_eq!(alarm.take_missed(at(104), false), None);
    }

    #[test]
    fn test_stall_alarm_observe_names_the_worst_signal_and_ignores_never_beaten_tasks() {
        let mut alarm = StallAlarm::new();
        let mut r = quiet();
        r.task_age_secs = [None, Some(2.5), Some(9.0)];
        r.stage_max_nanos[Stage::MainRuntimeLag as usize] = 4_000_000_000;
        let line = alarm.observe(Instant::now(), true, &r).expect("fires");
        assert_eq!(line.signal, "frame_drain");
        assert_eq!(line.signals, 3);
        let mut never = StallAlarm::new();
        let mut none = quiet();
        none.task_age_secs = [None; WATCHED_TASKS.len()];
        assert_eq!(never.observe(Instant::now(), true, &none), None);
    }

    #[test]
    fn test_stall_alarm_observe_is_silent_and_re_armed_out_of_session() {
        let mut alarm = StallAlarm::new();
        let t0 = Instant::now();
        assert_eq!(alarm.observe(t0, false, &drain_age(30.0)), None);
        assert!(alarm.observe(t0, true, &drain_age(30.0)).is_some());
        // Out of session clears the latch, so the next session's stall pages.
        assert_eq!(
            alarm.observe(t0 + Duration::from_secs(120), false, &drain_age(30.0)),
            None
        );
        assert!(
            alarm
                .observe(t0 + Duration::from_secs(180), true, &drain_age(30.0))
                .is_some()
        );
    }

    #[test]
    fn test_stall_page_secs_f64_matches_the_integer_threshold() {
        assert_eq!(STALL_PAGE_SECS_F64.fract(), 0.0);
        assert_eq!(STALL_PAGE_SECS_F64 as u32, STALL_PAGE_SECS);
    }

    #[test]
    fn test_regression_begin_shutdown_and_is_shutting_down_latch_the_alarm_quiet() {
        // A planned stop in session must not page: once the flag is set the
        // publisher passes `in_session = false`, which the alarm treats as
        // silent and re-armed (see the out-of-session test).
        begin_shutdown();
        assert!(is_shutting_down());
        begin_shutdown();
        assert!(is_shutting_down(), "the flag never clears");
        let mut alarm = StallAlarm::new();
        let in_session = !is_shutting_down();
        assert!(
            alarm
                .observe(Instant::now(), in_session, &drain_age(30.0))
                .is_none()
        );
    }

    #[test]
    fn test_is_in_session_secs_of_day_bounds() {
        assert!(!is_in_session_secs_of_day(32_399));
        assert!(is_in_session_secs_of_day(32_400));
        assert!(is_in_session_secs_of_day(56_699));
        assert!(!is_in_session_secs_of_day(56_700));
        assert!(!is_in_session_secs_of_day(0));
    }

    #[test]
    fn every_stage_and_task_label_is_distinct() {
        let mut s: Vec<&str> = ALL_STAGES.iter().map(|x| x.as_str()).collect();
        s.sort_unstable();
        s.dedup();
        assert_eq!(s.len(), ALL_STAGES.len());
        let mut t: Vec<&str> = ALL_TASKS.iter().map(|x| x.as_str()).collect();
        t.sort_unstable();
        t.dedup();
        assert_eq!(t.len(), ALL_TASKS.len());
        for (i, st) in ALL_STAGES.iter().enumerate() {
            assert_eq!(*st as usize, i);
        }
        for (i, tk) in ALL_TASKS.iter().enumerate() {
            assert_eq!(*tk as usize, i);
        }
    }

    /// DT0 (2026-10-29): every sample lands in the fine bucket whose bound
    /// is the smallest one at or above it, and the bounds rise strictly.
    #[test]
    fn test_fine_bucket_index_puts_each_sample_under_its_upper_bound() {
        let mut prev = 0u64;
        for k in 0..FINE_BUCKETS - 1 {
            let bound = fine_bucket_upper_bound_nanos(k).expect("bounded");
            assert!(bound > prev, "bounds rise: {prev} then {bound}");
            assert_eq!(
                fine_bucket_index(bound),
                k,
                "the bound itself is in bucket {k}"
            );
            assert_eq!(
                fine_bucket_index(bound + 1),
                k + 1,
                "one past it is in the next"
            );
            prev = bound;
        }
        assert_eq!(fine_bucket_upper_bound_nanos(FINE_BUCKETS - 1), None);
        assert_eq!(prev, 1 << FINE_TOP_EXP, "the top bound is 2^24 ns");
        assert_eq!(fine_bucket_index(0), 0);
        assert_eq!(fine_bucket_index(u64::MAX), FINE_BUCKETS - 1);
        // Four buckets per octave: 1,280 / 1,536 / 1,792 / 2,048 ns.
        assert_eq!(fine_bucket_upper_bound_nanos(1), Some(1_280));
        assert_eq!(fine_bucket_upper_bound_nanos(4), Some(2_048));
        // A bound is at most 25% above any sample in its bucket.
        for nanos in [1_025u64, 9_999, 100_001, 999_999, 1_000_001, 16_000_000] {
            let bound = fine_bucket_upper_bound_nanos(fine_bucket_index(nanos)).expect("bounded");
            assert!(
                bound >= nanos && bound * 4 <= nanos * 5 + 4,
                "{nanos} -> {bound}"
            );
        }
    }

    #[test]
    fn test_fine_quantiles_reads_the_ranked_fine_bucket() {
        assert_eq!(fine_quantiles(&[0; FINE_BUCKETS]), None);
        let mut w = [0u64; FINE_BUCKETS];
        w[fine_bucket_index(20_000)] = 990; // p50 and p99 near 20 µs
        w[fine_bucket_index(500_000)] = 9; // p99.9 near 0.5 ms
        w[FINE_BUCKETS - 1] = 1; // one sample above 16.8 ms
        let q = fine_quantiles(&w).expect("samples");
        assert_eq!(q.samples, 1_000);
        assert_eq!(
            q.p50,
            fine_bucket_upper_bound_nanos(fine_bucket_index(20_000))
        );
        assert_eq!(q.p99, q.p50);
        assert_eq!(
            q.p999,
            fine_bucket_upper_bound_nanos(fine_bucket_index(500_000))
        );
        let mut top = [0u64; FINE_BUCKETS];
        top[FINE_BUCKETS - 1] = 5;
        assert_eq!(fine_quantiles(&top).expect("samples").p50, None, "overflow");
    }

    /// One call records one `receipt_to_fold` stage sample and one fine
    /// sample in the matching bucket.
    #[test]
    fn test_record_receipt_to_fold_nanos_fills_the_stage_and_the_fine_histogram() {
        assert_eq!(Stage::ReceiptToFold.as_str(), "receipt_to_fold");
        assert_eq!(Stage::MetricsUpkeep.as_str(), "metrics_upkeep");
        assert_eq!(Stage::ReceiptToFold.stall_budget_nanos(), 1_000_000);
        assert_eq!(Stage::MetricsUpkeep.stall_budget_nanos(), 1_000_000);
        let nanos = 1_234_567u64;
        let k = fine_bucket_index(nanos);
        let before = stage_snapshot(Stage::ReceiptToFold);
        let fine_before = receipt_to_fold_fine_snapshot();
        record_receipt_to_fold_nanos(nanos);
        let after = stage_snapshot(Stage::ReceiptToFold);
        let fine_after = receipt_to_fold_fine_snapshot();
        assert!(after.count > before.count);
        assert!(
            after.over_budget > before.over_budget,
            "1.23 ms is over the 1 ms budget"
        );
        assert!(fine_after[k] > fine_before[k]);
    }

    #[test]
    fn test_receipt_to_fold_fine_snapshot_counts_only_rise() {
        let before = receipt_to_fold_fine_snapshot();
        record_receipt_to_fold_nanos(50_000);
        let after = receipt_to_fold_fine_snapshot();
        assert!(before.iter().zip(after.iter()).all(|(b, a)| a >= b));
        assert!(after[fine_bucket_index(50_000)] > before[fine_bucket_index(50_000)]);
    }

    /// The two DT0 stages are measurement only: a 5 s sample in either never
    /// starts a stall page, and no signal is ever labelled with them.
    #[test]
    fn test_receipt_to_fold_and_metrics_upkeep_never_page() {
        let mut readings = quiet();
        readings.stage_max_nanos[Stage::ReceiptToFold as usize] = 5_000_000_000;
        readings.stage_max_nanos[Stage::MetricsUpkeep as usize] = 5_000_000_000;
        // 2026-11-16: the drain arm stages never page either.
        for stage in DRAIN_ARM_STAGES {
            readings.stage_max_nanos[stage as usize] = 5_000_000_000;
        }
        let mut alarm = StallAlarm::new();
        assert_eq!(alarm.observe(Instant::now(), true, &readings), None);
        for i in 0..SIGNAL_COUNT {
            let (label, _) = signal_label(i);
            assert_ne!(label, "receipt_to_fold");
            assert_ne!(label, "metrics_upkeep");
            assert!(
                !label.starts_with("drain_arm_"),
                "{label} must never be a signal"
            );
        }
        // The five paged stages still page.
        readings.stage_max_nanos[Stage::DrainMainFrame as usize] = 5_000_000_000;
        let line = alarm
            .observe(Instant::now(), true, &readings)
            .expect("a paged stage still pages");
        assert_eq!(line.signal, "drain_main_frame");
    }

    /// 2026-11-16 (`mean_ns`): a weighted stage's window sum and bucket count
    /// divide to the mean of the samples recorded. `drain_main_tick` records
    /// a frame's per-tick average `weight` times
    /// ([`record_stage_nanos_weighted`]), so the sum must grow by
    /// `nanos × weight` exactly as the buckets grow by `weight`; a sum that
    /// grew by `nanos` once would read the mean `weight` times too low.
    #[test]
    fn test_weighted_stage_window_sum_and_count_give_the_true_mean() {
        let stats = StageStats::new();
        let mut windows = QuantileWindows::new();
        // Frame 1: 4 ticks at 900 ns each. Frame 2: 1 tick at 2,500 ns.
        stats.record_weighted(Stage::DrainMainTick, 900, 4);
        stats.record_weighted(Stage::DrainMainTick, 2_500, 1);
        let first = windows.advance(Stage::DrainMainTick, &stats.snapshot());
        let count: u64 = first.window.iter().sum();
        assert_eq!(count, 5);
        assert_eq!(first.sum_nanos, 900 * 4 + 2_500);
        assert_eq!(first.sum_nanos / count, 1_220);
        // The next window holds only what was recorded after the first read.
        stats.record_weighted(Stage::DrainMainTick, 1_000, 3);
        stats.record_weighted(Stage::DrainMainTick, 7, 0);
        let second = windows.advance(Stage::DrainMainTick, &stats.snapshot());
        assert_eq!(second.window.iter().sum::<u64>(), 3);
        assert_eq!(second.sum_nanos, 3_000);
        // An empty window sums to zero, never the cumulative total.
        let third = windows.advance(Stage::DrainMainTick, &stats.snapshot());
        assert_eq!(third.window.iter().sum::<u64>(), 0);
        assert_eq!(third.sum_nanos, 0);
    }

    #[test]
    fn test_stage_stats_load_before_fetch_max_tracks_true_maximum() {
        let stats = StageStats::new();
        stats.record(Stage::SocketToWal, 0);
        assert_eq!(stats.extremes.max_nanos.load(Ordering::Relaxed), 0);
        stats.record(Stage::SocketToWal, 500);
        stats.record(Stage::SocketToWal, 250);
        stats.record(Stage::SocketToWal, 500);
        assert_eq!(stats.extremes.max_nanos.load(Ordering::Relaxed), 500);
        stats.record_weighted(Stage::DrainMainTick, 120, 4);
        assert_eq!(stats.extremes.max_nanos.load(Ordering::Relaxed), 500);
        stats.record_weighted(Stage::DrainMainTick, 900, 2);
        assert_eq!(stats.extremes.max_nanos.load(Ordering::Relaxed), 900);
        // Zero weight must not move max_nanos even when nanos > current max.
        stats.record_weighted(Stage::DrainMainTick, 50_000, 0);
        assert_eq!(stats.extremes.max_nanos.load(Ordering::Relaxed), 900);
    }

    #[test]
    fn test_wave45_stage_extremes_is_isolated_on_own_64_byte_cache_line() {
        assert_eq!(std::mem::align_of::<StageExtremes>(), 64);
        assert_eq!(std::mem::size_of::<StageExtremes>(), 64);
        assert_eq!(std::mem::align_of::<StageStats>(), 64);
        assert!(std::mem::size_of::<StageStats>().is_multiple_of(64));
        let sum_line = std::mem::offset_of!(StageStats, sum_nanos) / 64;
        let extremes_line = std::mem::offset_of!(StageStats, extremes) / 64;
        assert_ne!(
            sum_line, extremes_line,
            "sum_nanos (line {sum_line}) and extremes (line {extremes_line}) must sit on disjoint 64-byte cache lines"
        );
    }

    #[test]
    fn test_pr34_arm_drain_liveness_disarm_drain_liveness_is_drain_watchdog_armed_publish_off_drain_tick_age()
     {
        assert!(
            std::mem::align_of::<DrainWatchdogState>() >= 64,
            "DrainWatchdogState must sit on its own 64-byte cache line"
        );
        // Serialized inside one test to avoid racy static toggles with other tests.
        disarm_drain_liveness();
        let bits = std::sync::Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let gauge = metrics::Gauge::from_arc(std::sync::Arc::new(OneGauge {
            bits: std::sync::Arc::clone(&bits),
        }));
        let started = Instant::now();
        let now_ist = 1_798_087_500_000_000_000_i64;
        assert_eq!(publish_off_drain_tick_age(&gauge, started, now_ist), None);

        let reg = std::sync::Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());
        arm_drain_liveness(std::sync::Arc::clone(&reg), started);
        // Note: `test_regression_begin_shutdown...` may have set `SHUTTING_DOWN`
        // in this test binary; assert the exact relation with `is_shutting_down()`.
        assert_eq!(is_drain_watchdog_armed(), !is_shutting_down());

        // Never ticked yet: reports drain uptime (42 s).
        let now = Instant::now() + Duration::from_secs(42);
        let uptime_val = publish_off_drain_tick_age(&gauge, now, now_ist)
            .expect("armed drain publishes uptime before first tick");
        assert!(
            (42.0..=43.0).contains(&uptime_val),
            "expected uptime near 42s, got {uptime_val}"
        );
        let written_uptime = f64::from_bits(bits.load(Ordering::Relaxed));
        assert!(
            (written_uptime - uptime_val).abs() < f64::EPSILON,
            "gauge must receive uptime {uptime_val}, got {written_uptime}"
        );

        // Once ticks land in FeedHealthRegistry, off-drain publisher reports
        // exact last-tick age even without run_frame_drain ticking.
        reg.record_ticks(
            tickvault_common::feed::Feed::Dhan,
            10,
            now_ist - 3_000_000_000,
        );
        let age_val = publish_off_drain_tick_age(&gauge, now, now_ist)
            .expect("armed drain publishes tick age");
        assert!((age_val - 3.0).abs() < f64::EPSILON, "got {age_val}");
        let written_age = f64::from_bits(bits.load(Ordering::Relaxed));
        assert!(
            (written_age - 3.0).abs() < f64::EPSILON,
            "gauge must render updated value 3.0, got {written_age}"
        );

        disarm_drain_liveness();
        assert!(!is_drain_watchdog_armed());
        assert_eq!(publish_off_drain_tick_age(&gauge, now, now_ist), None);
        assert!(
            OFF_DRAIN_FEED_HEALTH
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "slot must be cleared when active_drains reaches 0"
        );

        // Overlapping drain restart: drain 1 arms, drain 2 arms with its own
        // registry + start instant, then drain 1 disarms. Drain 1's teardown
        // must NOT clear drain 2's `(FeedHealthRegistry, started_stamp)`.
        let reg1 = std::sync::Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());
        let reg2 = std::sync::Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());
        let started1 = Instant::now();
        let started2 = started1 + Duration::from_secs(10);
        arm_drain_liveness(std::sync::Arc::clone(&reg1), started1);
        arm_drain_liveness(std::sync::Arc::clone(&reg2), started2);
        // Drain 1 exits while drain 2 stays active (2 -> 1).
        disarm_drain_liveness();
        assert_eq!(DRAIN_WATCHDOG.active_drains.load(Ordering::Acquire), 1);
        assert_eq!(is_drain_watchdog_armed(), !is_shutting_down());
        let later = started2 + Duration::from_secs(17);
        let reg2_uptime = publish_off_drain_tick_age(&gauge, later, now_ist)
            .expect("drain 2 must remain published after drain 1 disarms");
        assert!(
            (17.0..=18.0).contains(&reg2_uptime),
            "expected drain 2's own start stamp (~17s), got {reg2_uptime}"
        );
        reg2.record_ticks(
            tickvault_common::feed::Feed::Dhan,
            1,
            now_ist - 7_000_000_000,
        );
        let reg2_age = publish_off_drain_tick_age(&gauge, later, now_ist)
            .expect("drain 2 registry must remain intact");
        assert!((reg2_age - 7.0).abs() < f64::EPSILON, "got {reg2_age}");

        // Final disarm (1 -> 0) clears both counter and slot; extra disarm is a no-op.
        disarm_drain_liveness();
        disarm_drain_liveness();
        assert_eq!(DRAIN_WATCHDOG.active_drains.load(Ordering::Acquire), 0);
        assert!(!is_drain_watchdog_armed());
        assert_eq!(publish_off_drain_tick_age(&gauge, later, now_ist), None);
        assert!(
            OFF_DRAIN_FEED_HEALTH
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }
}
