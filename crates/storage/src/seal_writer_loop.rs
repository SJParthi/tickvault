//! Wave 6 Sub-PR #1 item 1.2f.5 — sealed-candle writer-task tokio loop.
//!
//! Long-running async wrapper that calls
//! [`SealWriterRunner::run_one_cycle`] on a fixed interval, with
//! cooperative cancellation via a [`tokio::sync::watch`] channel.
//! The future boot wiring (item 1.4) spawns this task at app
//! startup; the shutdown path flips the cancellation flag, the loop
//! drains the ring to EMPTY (bounded by `FINAL_DRAIN_BUDGET_SECS`), then
//! exits gracefully. Until 2026-08-25 it ran exactly ONE bounded cycle, so
//! anything past `max_drain_per_cycle` died in RAM while the log said the
//! drain had completed -- see `final_drain`.
//!
//! ## What this slice ships
//!
//! - [`SEAL_DRAIN_INTERVAL_MS`] — locked drain interval constant
//!   (100 ms — bounds the worst-case in-flight latency from
//!   `aggregator.consume_tick → ILP commit` to ~100 ms +
//!   one `flush()` round-trip).
//! - [`run_seal_writer_loop`] — the async fn; runs forever until
//!   cancelled, then drains the ring to empty so no buffered seal is lost.
//! - 5 `#[tokio::test]` cases covering: idle ticks; submit-then-tick
//!   processes seals; cancellation exits the loop; cancellation does
//!   ONE final drain (`final_drain_outcome` non-idle); `MissedTickBehavior::Skip`
//!   ratcheted (no thundering-herd if the runtime stalls).
//!
//! ## 2026-07-06 exam-fix — the loop is no longer silent
//!
//! Before 2026-07-06 the loop DROPPED every `CycleOutcome` (the item-1.4
//! counter fan-out was never wired) and logged non-idle cycles at `debug!`
//! only. On the 2026-07-06 groww-only live exam that meant ~71K sealed
//! candles produced ZERO candle-table rows AND ZERO log lines — total
//! silence. The loop now:
//!
//! - fans every cycle into the `tv_seal_writer_drain_total{kind=...}`
//!   Prometheus counters (the counter name promised by
//!   `seal_writer_task.rs` since Wave 6 Sub-PR #1),
//! - fires `error!(code = AGGREGATOR-DROP-01)` whenever a cycle reports
//!   truly-dropped seals (the `CycleOutcome` doc contract the old loop
//!   violated by discarding the outcome),
//! - emits an UNCONDITIONAL once-per-60s `info!` progress report
//!   ([`SEAL_WRITER_PROGRESS_REPORT_SECS`]) carrying rows-written /
//!   rescued / dropped counts since the last report — so silence can
//!   never again mean "unknown".
//!
//! ## What this slice does NOT ship
//!
//! - Boot wiring + `tokio::spawn` of this loop into `main.rs` (item 1.4).
//!
//! ## Why `tokio::sync::watch` and not `tokio_util::CancellationToken`
//!
//! `tokio-util` is NOT a workspace dependency today. Adding it
//! requires Parthiban approval per CLAUDE.md "New dep additions need
//! Parthiban approval". `tokio::sync::watch` ships with the existing
//! `tokio` dep and provides identical semantics
//! (`watch::Sender::send(true)` flips a flag; the receiver's
//! `.changed().await` wakes pending tasks). The other long-running
//! tasks in the codebase (`ip_monitor.rs`, `depth_rebalancer.rs`)
//! already use this pattern.

use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::watch;
use tracing::{debug, error, info};

use tickvault_common::error_code::ErrorCode;

use crate::seal_writer_runner::{CycleOutcome, SealWriterRunner};
use crate::seal_writer_task::{BootDrainOutcome, ReplayOutcome};

mod saved_minute;
pub use saved_minute::SEALS_SAVED_LAST_MINUTE_GAUGE;

/// Drain interval — the loop wakes every 100 ms during normal
/// operation and drains the mpsc + ring through the ILP buffer.
/// Sized to bound the producer→ILP latency at ~100 ms + one flush
/// round-trip. A future SLO ratchet may tighten this; for now it
/// matches the existing tick-persistence drain cadence.
pub const SEAL_DRAIN_INTERVAL_MS: u64 = 100;

/// Cadence of the UNCONDITIONAL positive progress report (2026-07-06
/// exam-fix). Every 60 s the loop `info!`s the rows written / rescued /
/// dropped since the last report — even when everything is zero — so a
/// silent seal-writer leg can never again be mistaken for a healthy one.
pub const SEAL_WRITER_PROGRESS_REPORT_SECS: u64 = 60;

/// Convenience accessor for the drain interval as a `Duration`.
#[must_use]
pub const fn seal_drain_interval() -> Duration {
    Duration::from_millis(SEAL_DRAIN_INTERVAL_MS)
}

/// Rolling accumulation of [`CycleOutcome`]s between two progress reports.
/// Pure (no I/O) so every transition is unit-testable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SealWriterProgress {
    /// Cycles absorbed since the last report (idle cycles included).
    pub cycles: u64,
    /// Seals drained from the producer mpsc into the pipeline.
    pub submitted: u64,
    /// Seals committed to QuestDB by a successful flush (lower bound —
    /// a flush that also commits rows retained from an earlier failed
    /// batch counts only the current cycle's popped seals).
    pub flushed_rows: u64,
    /// Cycles whose flush failed (each already fired AGGREGATOR-SEAL-01
    /// inside `drain_once`).
    pub flush_failures: u64,
    /// Seals rescued to the disk-spill tier (submit-side overflow +
    /// drain-side flush-failure rescue combined).
    pub rescued_to_spill: u64,
    /// Seals rescued to the NDJSON DLQ tier.
    pub rescued_to_dlq: u64,
    /// Seals truly dropped (ring + spill + DLQ all failed) — each cycle
    /// with a non-zero count fires `error!(code = AGGREGATOR-DROP-01)`.
    pub dropped: u64,
}

impl SealWriterProgress {
    /// Folds one cycle outcome into the rolling counts. Returns the
    /// number of seals truly dropped THIS cycle so the caller can fire
    /// the AGGREGATOR-DROP-01 error on a per-cycle basis.
    pub fn absorb(&mut self, outcome: &CycleOutcome) -> u64 {
        self.cycles = self.cycles.saturating_add(1);
        self.submitted = self
            .submitted
            .saturating_add(outcome.submitted_from_mpsc as u64);
        if outcome.drain.flushed_ok {
            self.flushed_rows = self
                .flushed_rows
                .saturating_add(outcome.drain.ring_seals_popped as u64);
        } else if outcome.drain.ring_seals_popped > 0 {
            self.flush_failures = self.flush_failures.saturating_add(1);
        }
        self.rescued_to_spill = self
            .rescued_to_spill
            .saturating_add((outcome.mpsc_submit_spilled + outcome.drain.rescued_to_spill) as u64);
        self.rescued_to_dlq = self
            .rescued_to_dlq
            .saturating_add((outcome.mpsc_submit_dlq + outcome.drain.rescued_to_dlq) as u64);
        let dropped_this_cycle = outcome.seals_dropped() as u64;
        self.dropped = self.dropped.saturating_add(dropped_this_cycle);
        dropped_this_cycle
    }

    /// Returns the accumulated snapshot and resets the counts for the
    /// next reporting window.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

/// Counter for the mid-session spill replay (audit PR15). One series per
/// `kind`: `files_staged`, `reingested`, `skipped`, `files_archived`,
/// `flush_failed`, and since audit PR41b `files_parked` (a file that stopped
/// making progress, set aside so the next could go ahead) and `files_rewound`
/// (a file read again because QuestDB turned suspect before confirming it).
pub const SEAL_REPLAY_COUNTER: &str = "tv_seal_replay_total";

/// The seven `kind` labels of [`SEAL_REPLAY_COUNTER`].
const SEAL_REPLAY_KINDS: [&str; 7] = [
    "files_staged",
    "reingested",
    "skipped",
    "files_archived",
    "flush_failed",
    "files_parked",
    "files_rewound",
];

/// Put every replay series on the wire at zero when the loop starts, so "the
/// replay never ran" and "the replay found nothing" read differently from "the
/// replay is not installed" (the first-sample baseline the EMF agent drops).
fn register_replay_baseline() {
    for kind in SEAL_REPLAY_KINDS {
        metrics::counter!(SEAL_REPLAY_COUNTER, "kind" => kind).increment(0);
    }
    crate::candle_save_delay::register_candle_save_delay();
}

/// Pre-resolved counter handles for the 10 Hz seal writer loop. Resolved once
/// per loop start (and once per shutdown drain) so active 100 ms cycles
/// perform zero metric registry lookups while preserving local-recorder test
/// isolation.
struct SealLoopCounters {
    submitted: metrics::Counter,
    flushed_rows: metrics::Counter,
    flush_failed: metrics::Counter,
    rescued_spill: metrics::Counter,
    rescued_dlq: metrics::Counter,
    dropped: metrics::Counter,
    dropped_unlabelled: metrics::Counter,
    dropped_below_floor: metrics::Counter,
    replay: [metrics::Counter; SEAL_REPLAY_KINDS.len()],
}

impl SealLoopCounters {
    fn new() -> Self {
        Self {
            submitted: metrics::counter!("tv_seal_writer_drain_total", "kind" => "submitted"),
            flushed_rows: metrics::counter!("tv_seal_writer_drain_total", "kind" => "flushed_rows"),
            flush_failed: metrics::counter!("tv_seal_writer_drain_total", "kind" => "flush_failed"),
            rescued_spill: metrics::counter!("tv_seal_writer_drain_total", "kind" => "rescued_spill"),
            rescued_dlq: metrics::counter!("tv_seal_writer_drain_total", "kind" => "rescued_dlq"),
            dropped: metrics::counter!("tv_seal_writer_drain_total", "kind" => "dropped"),
            // A SECOND, UNLABELLED counter for the same event -- added 2026-08-28,
            // and it is not duplication.
            //
            // `tv-<env>-seal-writer-dropped` is meant to be the redundant
            // metric-side pager for this exact loss, so a sealed candle still pages
            // when the log-filter leg is degraded (the 2026-07-06 class). Its
            // `metric_name` was `tv_seal_writer_drain_dropped_total` -- a name with
            // ZERO producers anywhere in the workspace -- while its own description
            // said it read `tv_seal_writer_drain_total kind=dropped`. The field and
            // the description disagreed, and the field is the half AWS reads, so the
            // redundancy it promised never existed and the alarm has been
            // permanently green since it shipped.
            //
            // Pointing the alarm at the labelled counter instead would be WORSE than
            // leaving it dead: the EMF processor folds label values into one summed
            // series per host, so `tv_seal_writer_drain_total` in CloudWatch is
            // submitted + flushed_rows + rescued_spill + rescued_dlq + dropped --
            // dominated by successes, and a `>= 1` threshold on it would fire on
            // every healthy cycle. A drop needs its own name to be visible at all.
            dropped_unlabelled: metrics::counter!("tv_seal_writer_drain_dropped_total"),
            dropped_below_floor: metrics::counter!(
                "tv_seal_writer_drain_total",
                "kind" => "dropped_below_floor"
            ),
            replay: SEAL_REPLAY_KINDS
                .map(|kind| metrics::counter!(SEAL_REPLAY_COUNTER, "kind" => kind)),
        }
    }

    /// Per-cycle observability fan-out (2026-07-06 exam-fix): Prometheus
    /// counters for every non-zero outcome dimension + the AGGREGATOR-DROP-01
    /// `error!` the `CycleOutcome` contract requires for truly-dropped seals.
    /// O(1) — pre-resolved counter handles, zero registry lookups, no allocation.
    fn record_cycle_observability(&self, outcome: &CycleOutcome, dropped_this_cycle: u64) {
        if outcome.submitted_from_mpsc > 0 {
            self.submitted.increment(outcome.submitted_from_mpsc as u64);
        }
        if outcome.drain.flushed_ok && outcome.drain.ring_seals_popped > 0 {
            self.flushed_rows
                .increment(outcome.drain.ring_seals_popped as u64);
        }
        if !outcome.drain.flushed_ok && outcome.drain.ring_seals_popped > 0 {
            self.flush_failed.increment(1);
        }
        let spilled = (outcome.mpsc_submit_spilled + outcome.drain.rescued_to_spill) as u64;
        if spilled > 0 {
            self.rescued_spill.increment(spilled);
        }
        let dlq = (outcome.mpsc_submit_dlq + outcome.drain.rescued_to_dlq) as u64;
        if dlq > 0 {
            self.rescued_dlq.increment(dlq);
        }
        if dropped_this_cycle > 0 {
            self.dropped.increment(dropped_this_cycle);
            self.dropped_unlabelled.increment(dropped_this_cycle);
            // Deep audit DA-14: a drop has two causes and the page must say
            // which. `dropped_below_floor` is a subset of the drop count: seals
            // the chain refused because free space was below the seal floor, with
            // no write attempted. The rest are seals the spill AND the DLQ both
            // failed to write. Before, every drop was reported as "ring+spill+DLQ
            // all failed", which sent the operator looking for a broken disk when
            // the disk was merely full.
            let dropped_below_floor = outcome.seals_dropped_below_floor() as u64;
            let dropped_tiers_failed = dropped_this_cycle.saturating_sub(dropped_below_floor);
            if dropped_below_floor > 0 {
                self.dropped_below_floor.increment(dropped_below_floor);
            }
            // Silent data loss for a sealed candle is the ONLY thing this code
            // path can mean, so it MUST fire AGGREGATOR-DROP-01.
            error!(
                code = ErrorCode::AggregatorDrop01.code_str(),
                dropped = dropped_this_cycle,
                dropped_below_floor,
                dropped_tiers_failed,
                "sealed candles DROPPED: dropped_below_floor were refused because free disk \
                 space is below the seal floor (nothing was written; free space on the data \
                 volume), dropped_tiers_failed were lost after the spill and the DLQ both \
                 failed to write — see AGGREGATOR-DROP-01 runbook"
            );
        }
    }
}

/// Emit one replay step's counters. Silent when the step did nothing.
fn record_replay_observability(counters: &SealLoopCounters, replay: &ReplayOutcome) {
    if replay.is_idle() {
        return;
    }
    let values = [
        replay.files_staged,
        replay.seals_reingested,
        replay.records_skipped,
        replay.files_archived,
        usize::from(replay.flush_failed),
        replay.files_parked,
        replay.files_rewound,
    ];
    for (counter, value) in counters.replay.iter().zip(values) {
        if value > 0 {
            counter.increment(value as u64);
        }
    }
    let _ = report_unrecovered_seals(UnrecoveredStage::Replay, replay.records_skipped);
}

/// Emits the unconditional once-per-window positive progress report.
/// `info!` even when every count is zero — an idle seal writer must say
/// so out loud (2026-07-06 exam-fix: silence can never mean unknown).
///
/// ## 2026-08-11 honesty fix — "rescued" is not "absorbed"
///
/// Before this change a window that rescued seals to spill/DLQ reported them
/// at `info!` under the word "rescued", and the only `error!` in the loop
/// fired for `dropped`. That read as SUCCESS — three tiers of absorption
/// working as designed — when in fact those candles were sitting in a file
/// that nothing ever read back (see
/// [`crate::seal_writer_task::drain_recovered_seals`]). Now that a boot-time
/// recovery drain exists, spill/DLQ is genuinely recoverable — but it is
/// still NOT persisted yet, and a window that produced any is escalated to
/// `error!` so the operator sees a real signal at the time it happens rather
/// than discovering it at the next restart.
fn emit_progress_report(snapshot: &SealWriterProgress, ring_len: usize) {
    let on_disk = snapshot
        .rescued_to_spill
        .saturating_add(snapshot.rescued_to_dlq);
    if on_disk > 0 {
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            cycles = snapshot.cycles,
            submitted = snapshot.submitted,
            rows_written = snapshot.flushed_rows,
            flush_failures = snapshot.flush_failures,
            rescued_to_spill = snapshot.rescued_to_spill,
            rescued_to_dlq = snapshot.rescued_to_dlq,
            dropped = snapshot.dropped,
            ring_len,
            "seal writer: {on_disk} sealed candles went to DISK, NOT QuestDB this window \
             and are NOT persisted yet. The {} in the spill are put back the same day, \
             once QuestDB is healthy (or at the next start); the {} in the last-chance \
             file (DLQ) wait for the next start",
            snapshot.rescued_to_spill,
            snapshot.rescued_to_dlq
        );
        return;
    }
    info!(
        cycles = snapshot.cycles,
        submitted = snapshot.submitted,
        rows_written = snapshot.flushed_rows,
        flush_failures = snapshot.flush_failures,
        rescued_to_spill = snapshot.rescued_to_spill,
        rescued_to_dlq = snapshot.rescued_to_dlq,
        dropped = snapshot.dropped,
        ring_len,
        "seal writer progress (last 60s window)"
    );
}

/// Fans the boot-recovery outcome into the existing
/// `tv_seal_writer_drain_total` counter (NEW LABEL VALUES on the EXISTING
/// metric name — deliberately not a new metric, so the metrics-catalog and
/// dashboard guards keep matching on a name that already ships).
fn record_boot_drain_observability(outcome: &BootDrainOutcome) {
    if outcome.seals_recovered > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_recovered")
            .increment(outcome.seals_recovered as u64);
    }
    if outcome.seals_reingested > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_reingested")
            .increment(outcome.seals_reingested as u64);
    }
    if outcome.records_undecodable > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_undecodable")
            .increment(outcome.records_undecodable as u64);
    }
    if outcome.seals_left_pending > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_pending")
            .increment(outcome.seals_left_pending as u64);
    }
    if outcome.seals_append_failed > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_append_failed")
            .increment(outcome.seals_append_failed as u64);
    }
    if outcome.seals_superseded > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_superseded")
            .increment(outcome.seals_superseded as u64);
    }
    if outcome.seals_untracked > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_untracked")
            .increment(outcome.seals_untracked as u64);
    }
    // S1: the summary that carries the older-copy guard across a stopped drain.
    if outcome.summary_seeded > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_summary_seeded")
            .increment(outcome.summary_seeded as u64);
    }
    if outcome.summary_refused > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_summary_refused")
            .increment(outcome.summary_refused as u64);
    }
    if outcome.summary_not_persisted > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_summary_not_persisted")
            .increment(outcome.summary_not_persisted as u64);
    }
    // DA-13a: FILES the drain left staged because the database was suspect.
    // The seals of a file read before the hold are in `boot_pending`; a file
    // held unread adds no seals anywhere (its count is unknown unread).
    if outcome.files_held_sink_suspect > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_held_sink_suspect")
            .increment(outcome.files_held_sink_suspect as u64);
    }
    // DA-13a review: SEALS acked by the database and waiting, in files still
    // staged, for the WAL-suspension watcher to confirm them. Not landed yet,
    // so never in `boot_reingested`; local `/metrics` only, no alarm.
    if outcome.seals_awaiting_confirm > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_awaiting_confirm")
            .increment(outcome.seals_awaiting_confirm as u64);
    }
    // Row 296: page the seals given up on for good, once, when their file
    // leaves `replaying/`. A file staged for another try is pending
    // (`boot_pending` above), not unrecovered, so a file refused on several
    // boots no longer pages on each of them.
    if outcome.seals_unrecovered > 0 {
        metrics::counter!("tv_seal_writer_drain_total", "kind" => "boot_unrecovered")
            .increment(outcome.seals_unrecovered as u64);
    }
    let _ = report_unrecovered_seals(UnrecoveredStage::BootDrain, outcome.seals_unrecovered);
}

// ---------------------------------------------------------------------------
// Unwritten-seal count and crash marker (audit PR40a)
// ---------------------------------------------------------------------------
//
// A crash (abort, out of memory, a hard kill) loses every sealed candle the
// process still holds in memory: the writer channel, the ring, and the
// escalation queue in front of the spill. Up to 750,000 of them can be queued
// at once (three queues of `SEAL_BUFFER_CAPACITY` = 250,000 each), and until
// this change nothing counted them, because a dead process cannot log its own
// loss.
//
// Two things now bound and report it:
//
// * `tv_seal_unwritten` is set on every writer cycle (every 100 ms) to
//   `SealWriterRunner::unwritten_seals`. It is scraped with every other series
//   into the metrics log group, so the last value before a crash is readable
//   afterwards.
// * The same number is written to a small marker file next to the spill, at
//   most once per wall-clock second and only when it changed. A clean shutdown
//   rewrites it with `clean=1` after the final drain (whose own residue is
//   already reported with AGGREGATOR-DROP-01). The next boot reads it before
//   anything else: a marker that is not clean and holds seals means the
//   previous process ended abruptly while holding them, and the boot reports
//   the number with AGGREGATOR-DROP-01 and adds it to
//   `tv_seal_crash_unwritten_total`.
//
// Chosen over a durable per-window seal watermark (the alternative in the
// plan) because the re-fold that would consume a watermark is PR31b's warm-up,
// which does not exist yet; counting is what can ship now, and the watermark
// rides PR31b.
//
// Shutdown order (audit PR31b-1, 2026-10-01). The writer's final drain is not
// the last holder of seals: the escalation thread drains its queue (up to
// 250,000 seals) after it, and main waits for that. So the writer no longer
// marks the shutdown clean on its own:
//
// * On cancel, before its final drain, the writer writes the current count at
//   once (no one-second throttle), because the close burst reached the queues
//   after its last sample.
// * After its final drain it marks clean only when it holds nothing at all,
//   the escalation queue included. Otherwise it writes the remaining count,
//   not clean, so a kill during the escalation wait is reported at the next
//   boot.
// * Main calls `finish_unwritten_mark_at_shutdown` once the escalation step is
//   over, whatever its outcome: drained, panicked, or abandoned (every
//   abandoned seal is already paged there). The same call covers a writer that
//   overran its budget: main has paged that, so the next boot must not page it
//   again. After the finish, no other write to that marker lands, so a
//   still-running writer cannot turn it back to not clean.
//
// Honest limits:
// * The marker is up to one second plus one cycle stale while the loop runs,
//   so the reported number is the count at the last sample, not at the instant
//   of death; the seals popped into the ILP buffer by the cycle in progress (at
//   most `max_drain_per_cycle`) are in neither sample.
// * A count written after the final drain includes seals the drain itself
//   could not place, which it has already paged. If the process is killed
//   before main's finish, the next boot reports them again: counted twice,
//   never missed.
// * When the writer overran its budget, main's page does not say how many
//   seals it still held, and the finish records none. The same holds when
//   the lane's own join timed out and it can still queue seals after the
//   finish: the lane's timeout line is the only report of those.
// * The marker is not updated while the escalation queue drains, so a kill
//   then reports the count at the writer's exit, which over-counts the seals
//   already written by then.
// * If the writer loop ever exits mid-session (every cancel sender dropped,
//   unreachable today), nothing finishes the marker and it keeps its last
//   count.
// * The marker is renamed into place but not fsynced: it survives a process
//   crash (the page cache outlives the process), not a host crash or power
//   loss, like every other unflushed file on the box.
// * These seals are REPORTED, not recovered. Their ticks survive in the
//   capture log, but the boot's re-fold only rebuilds windows after the
//   applied watermark, so treat the reported seals as lost until PR31b.

/// Seals held in memory and not yet written anywhere durable, sampled on
/// every writer cycle (audit PR40a).
pub const SEAL_UNWRITTEN_GAUGE: &str = "tv_seal_unwritten";

/// Seals a previous process held unwritten when it ended without a clean
/// shutdown, read from its marker at boot (audit PR40a).
pub const SEAL_CRASH_UNWRITTEN_COUNTER: &str = "tv_seal_crash_unwritten_total";

/// Marker writes that failed. The gauge still works; only the next boot's
/// report is at risk.
pub const SEAL_UNWRITTEN_MARK_ERRORS_COUNTER: &str = "tv_seal_unwritten_mark_errors_total";

/// Marker file name, in the spill directory. Its `seal-` prefix and `.mark`
/// extension keep it out of every spill and DLQ file filter, which match
/// `seals_v4-*` / `seals-*` names ending `.bin` or `.ndjson`.
pub const SEAL_UNWRITTEN_MARK_FILE: &str = "seal-unwritten.mark";

/// Fewest wall-clock seconds between two marker writes.
pub const SEAL_UNWRITTEN_MARK_EVERY_SECS: i64 = 1;

/// First token of every marker line: names the format so a future change can
/// be refused rather than misread. `v2` (audit PR31b-2) adds `drained_at`.
const SEAL_UNWRITTEN_MARK_HEADER: &str = "tv-seal-unwritten-v2";

/// The `v1` header, still read so the first boot after the upgrade can use
/// the marker the previous build left.
const SEAL_UNWRITTEN_MARK_HEADER_V1: &str = "tv-seal-unwritten-v1";

/// What `drained_at=` holds when no sample of this process ever saw the
/// writer's queues empty.
const SEAL_UNWRITTEN_MARK_DRAINED_UNKNOWN: &str = "unknown";

/// What a marker file says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnwrittenSealRecord {
    /// Seals held unwritten at the sample.
    pub unwritten: usize,
    /// `true` when written by a clean shutdown after its final drain.
    pub clean: bool,
    /// Wall clock (unix seconds) of the sample.
    pub sampled_at_unix_secs: i64,
    /// Wall clock (unix seconds) of the latest written sample that found the
    /// writer holding no seal (audit PR31b-2). Every seal handed to the writer
    /// before it was written, spilled or counted lost. `None` when no sample
    /// of that process saw the queues empty, or the marker is `v1` and held
    /// seals. The boot warm-up re-sends the candles sealed after it.
    ///
    /// **⚠ CORRECTED 2026-10-11 (CONC-2 review) — nothing re-sends.** No
    /// production code reads this field: [`previous_unwritten`] has no caller
    /// outside the tests, and [`report_previous_unwritten`] returns 0 for a
    /// clean marker without reading it. It is recorded for a reader, not
    /// acted on.
    pub drained_at_unix_secs: Option<i64>,
}

impl UnwrittenSealRecord {
    /// The one-line text form written to the marker.
    #[must_use]
    pub fn to_line(&self) -> String {
        let drained = self.drained_at_unix_secs.map_or_else(
            || SEAL_UNWRITTEN_MARK_DRAINED_UNKNOWN.to_string(),
            |secs| secs.to_string(),
        );
        format!(
            "{SEAL_UNWRITTEN_MARK_HEADER} unwritten={} clean={} sampled_at={} drained_at={drained}\n",
            self.unwritten,
            u8::from(self.clean),
            self.sampled_at_unix_secs
        )
    }

    /// Parse a marker line. `None` for anything that is not exactly the
    /// current format or `v1`, so a torn or foreign file is reported as
    /// unreadable rather than read as a number. A `v1` line has no
    /// `drained_at`: it reads as its own sample time when it held no seal
    /// (the queues were empty then) and as unknown otherwise.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut tokens = text.split_whitespace();
        let v1 = match tokens.next()? {
            SEAL_UNWRITTEN_MARK_HEADER => false,
            SEAL_UNWRITTEN_MARK_HEADER_V1 => true,
            _ => return None,
        };
        let unwritten = tokens.next()?.strip_prefix("unwritten=")?.parse().ok()?;
        let clean = match tokens.next()?.strip_prefix("clean=")? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let sampled_at_unix_secs = tokens.next()?.strip_prefix("sampled_at=")?.parse().ok()?;
        let drained_at_unix_secs = if v1 {
            (unwritten == 0).then_some(sampled_at_unix_secs)
        } else {
            match tokens.next()?.strip_prefix("drained_at=")? {
                SEAL_UNWRITTEN_MARK_DRAINED_UNKNOWN => None,
                secs => Some(secs.parse().ok()?),
            }
        };
        if tokens.next().is_some() {
            return None;
        }
        Some(Self {
            unwritten,
            clean,
            sampled_at_unix_secs,
            drained_at_unix_secs,
        })
    }
}

/// The latest wall-clock second at which any marker of this process recorded
/// the writer holding no seal, or `i64::MIN` (audit PR31b-2). Read by
/// [`finish_unwritten_mark_at_shutdown`], which has no marker of its own.
static LAST_DRAINED_UNIX_SECS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(i64::MIN);

/// The latest wall-clock second (UTC unix) at which the seal writer, after a
/// cycle, held no seal in its channel, ring or escalation queue, or `None`
/// before the first such sample in this process (plan item 51d).
///
/// Sampled after every 100 ms writer cycle. A seal handed to the writer
/// before an empty sample was then ACKed by QuestDB or written to the spill
/// (a failed flush keeps its seals in the ring, so it cannot read empty);
/// the spill half is checked separately by
/// [`crate::seal_spill::staged_production_spill_records_for_day`]. An ACK is
/// not an apply: a reader still waits for the WAL. O(1), one Acquire load.
#[must_use]
pub fn last_seal_drained_unix_secs() -> Option<i64> {
    let last = LAST_DRAINED_UNIX_SECS.load(std::sync::atomic::Ordering::Acquire);
    (last != i64::MIN).then_some(last)
}

/// Seals the writer itself held (channel plus ring, not the escalation queue,
/// which main counts on its own) after its latest cycle, normal or shutdown
/// drain (audit PR L, L2). Read by
/// [`finish_unwritten_mark_after_writer_timeout`] when main gave up waiting
/// for the writer, which then cannot report its own residue.
static WRITER_HELD_SEALS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Record what the writer held after a cycle. O(1), one Release store.
fn note_writer_held_seals(held: usize) {
    WRITER_HELD_SEALS.store(held, std::sync::atomic::Ordering::Release);
}

/// The seals the writer held (channel plus ring) after its latest cycle
/// (audit PR L, L2). O(1), one Acquire load.
#[must_use]
pub fn last_writer_held_seals() -> usize {
    WRITER_HELD_SEALS.load(std::sync::atomic::Ordering::Acquire)
}

/// What the previous process's marker said, read by `main` before the seal
/// writer starts and kept for the candle warm-up (audit PR31b-2). The writer
/// loop overwrites the file with its own samples, so this is the only copy.
static PREVIOUS_UNWRITTEN: std::sync::OnceLock<PreviousUnwritten> = std::sync::OnceLock::new();

/// Keep the previous process's marker for this process (audit PR31b-2). The
/// first call wins. O(1).
pub fn publish_previous_unwritten(previous: PreviousUnwritten) -> bool {
    PREVIOUS_UNWRITTEN.set(previous).is_ok()
}

/// The previous process's marker as `main` read it, or `None` before `main`
/// published it (audit PR31b-2). O(1).
#[must_use]
pub fn previous_unwritten() -> Option<PreviousUnwritten> {
    PREVIOUS_UNWRITTEN.get().copied()
}

/// What the previous process's marker said, as read at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviousUnwritten {
    /// No marker: first boot on this volume, or the directory was cleared.
    Absent,
    /// A marker exists but is not the current format.
    Unreadable,
    /// The marker as written.
    Read(UnwrittenSealRecord),
}

/// Writes the marker, at most once per [`SEAL_UNWRITTEN_MARK_EVERY_SECS`] and
/// only when the count changed.
#[derive(Debug)]
pub struct UnwrittenSealMark {
    path: std::path::PathBuf,
    last_written: Option<usize>,
    last_write_unix_secs: i64,
    /// The latest sample that found the writer holding no seal (audit
    /// PR31b-2); written as `drained_at`.
    drained_at_unix_secs: Option<i64>,
    /// Latched on the first failed write and cleared by the next good one, so
    /// a full disk logs once per episode, not once per second.
    failing: bool,
}

impl UnwrittenSealMark {
    /// A marker at `dir/`[`SEAL_UNWRITTEN_MARK_FILE`].
    #[must_use]
    pub fn in_dir(dir: &std::path::Path) -> Self {
        Self {
            path: dir.join(SEAL_UNWRITTEN_MARK_FILE),
            last_written: None,
            last_write_unix_secs: i64::MIN,
            drained_at_unix_secs: None,
            failing: false,
        }
    }

    /// Where the marker lives.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Read the marker the previous process left. Call once, before the first
    /// [`Self::sample`] overwrites it.
    #[must_use]
    pub fn read_previous(&self) -> PreviousUnwritten {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => UnwrittenSealRecord::parse(&text)
                .map_or(PreviousUnwritten::Unreadable, PreviousUnwritten::Read),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => PreviousUnwritten::Absent,
            Err(_) => PreviousUnwritten::Unreadable,
        }
    }

    /// Whether [`Self::sample`] would write the marker file for `unwritten` at
    /// `now_unix_secs` (pure, O(1), no I/O). Matches the exact throttle gates
    /// in [`Self::sample`].
    fn would_write(&self, unwritten: usize, now_unix_secs: i64) -> bool {
        if self.last_written == Some(unwritten) {
            return false;
        }
        now_unix_secs < self.last_write_unix_secs
            || now_unix_secs.saturating_sub(self.last_write_unix_secs)
                >= SEAL_UNWRITTEN_MARK_EVERY_SECS
    }

    /// Record this cycle's count. Writes only when the count changed and a
    /// full second has passed since the last write (a clock that stepped
    /// backwards counts as due). Returns `true` when it wrote.
    ///
    /// # Complexity
    /// O(1). At most one small write and one rename per second.
    pub fn sample(&mut self, unwritten: usize, now_unix_secs: i64) -> bool {
        // An empty writer is remembered even when nothing is written, so the
        // next non-zero record names the latest instant it was seen empty.
        self.note_drained(unwritten, now_unix_secs);
        if !self.would_write(unwritten, now_unix_secs) {
            return false;
        }
        self.write_record(unwritten, false, now_unix_secs)
    }

    /// Record a clean shutdown after the final drain. Always writes.
    pub fn mark_clean(&mut self, unwritten: usize, now_unix_secs: i64) -> bool {
        self.write_record(unwritten, true, now_unix_secs)
    }

    /// Record `unwritten` as not clean now, without the one-second throttle
    /// [`Self::sample`] applies (audit PR31b-1). Used on cancel, where the
    /// close burst may have reached the queues after the last sample, and
    /// after a final drain that left seals queued.
    pub fn record_now(&mut self, unwritten: usize, now_unix_secs: i64) -> bool {
        self.write_record(unwritten, false, now_unix_secs)
    }

    /// An empty writer moves `drained_at` to `now_unix_secs`, here and for
    /// the shutdown finish (audit PR31b-2). O(1).
    fn note_drained(&mut self, unwritten: usize, now_unix_secs: i64) {
        if unwritten == 0 {
            self.drained_at_unix_secs = Some(now_unix_secs);
            // Release (plan item 51d): a reader that sees this second also
            // sees everything the writer did before it found itself empty.
            LAST_DRAINED_UNIX_SECS.store(now_unix_secs, std::sync::atomic::Ordering::Release);
        }
    }

    /// Build and write the record for one sample (audit PR31b-2). O(1).
    fn write_record(&mut self, unwritten: usize, clean: bool, now_unix_secs: i64) -> bool {
        self.note_drained(unwritten, now_unix_secs);
        let record = UnwrittenSealRecord {
            unwritten,
            clean,
            sampled_at_unix_secs: now_unix_secs,
            drained_at_unix_secs: self.drained_at_unix_secs,
        };
        self.write(record)
    }

    /// Write-then-rename, so a reader sees the old marker or the new one,
    /// never half of either. Refused once the shutdown has finished this
    /// marker ([`finish_unwritten_mark_at_shutdown`]).
    fn write(&mut self, record: UnwrittenSealRecord) -> bool {
        let finished = lock_finished_marks();
        if finished.iter().any(|path| path == &self.path) {
            return false;
        }
        match write_mark_file(&self.path, &record) {
            Ok(()) => {
                self.last_written = Some(record.unwritten);
                self.last_write_unix_secs = record.sampled_at_unix_secs;
                self.failing = false;
                true
            }
            Err(err) => {
                // Counted on every failure, logged on the first of a run.
                record_mark_write_failure(&self.path, &err, !self.failing);
                self.failing = true;
                false
            }
        }
    }
}

/// Markers the shutdown has finished in this process (audit PR31b-1). One
/// entry in production; a test may finish several directories.
static FINISHED_UNWRITTEN_MARKS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// The finished-marker list. A panic while it was held cannot leave it
/// half-written (every holder pushes or reads one entry), so a poisoned lock is
/// used as is.
fn lock_finished_marks() -> std::sync::MutexGuard<'static, Vec<std::path::PathBuf>> {
    FINISHED_UNWRITTEN_MARKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write `record` to `path` through a temporary file and a rename.
///
/// The temporary file is created with `create_new` after any leftover is
/// removed, so a symlink planted at the temporary name is never followed: the
/// remove drops the link itself, and if one reappears before the open, the
/// open fails instead of writing through it (2026-10-11; `fs::write` followed
/// it). The rename replaces a link at `path` rather than its target.
fn write_mark_file(path: &std::path::Path, record: &UnwrittenSealRecord) -> std::io::Result<()> {
    let tmp = path.with_extension("mark.tmp");
    crate::wal_applied_watermark::write_fresh(&tmp, record.to_line().as_bytes())?;
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        crate::seal_spill::sync_directory(parent)?;
    }
    Ok(())
}

/// A failed marker write: counted every time, and when `log` is set reported
/// as a coded error (audit PR31b-1; it was an uncoded warning). Log only:
/// AGGREGATOR-SEAL-01 does not page.
fn record_mark_write_failure(path: &std::path::Path, err: &std::io::Error, log: bool) {
    metrics::counter!(SEAL_UNWRITTEN_MARK_ERRORS_COUNTER).increment(1);
    if !log {
        return;
    }
    error!(
        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
        source = "unwritten_mark",
        path = %path.display(),
        error = %err,
        "seal writer: could not write the unwritten-seal marker. The live count is still \
         on tv_seal_unwritten, but if the process dies now the next boot cannot report how \
         many sealed candles it held"
    );
}

/// Mark the shutdown clean once nothing in this process can still write a seal
/// (audit PR31b-1). Main calls it after the escalation step, whatever its
/// outcome; `seals_reported_lost` is what main has already paged (the
/// abandoned escalation queue), recorded for the reader.
///
/// After this call no [`UnwrittenSealMark`] write to the same marker lands, so
/// a writer that overran its budget cannot turn it back to not clean. Returns
/// `true` when the clean record was written; a failure is counted and logged,
/// and the marker then keeps the last count, which the next boot reports.
///
/// `tail_complete` (audit CONC-2, 2026-10-11) says main saw the whole tail
/// written: the lane stopped inside its budget and the seal writer returned
/// with no residue and no dropped seal. Only then is `now` named as the
/// drained instant. Until this date `now` was named whenever nothing was
/// reported lost, including after a seal writer that overran its budget or a
/// lane still sealing, which stopped the next boot re-sending candles sealed
/// after the last real drain.
///
/// **⚠ CORRECTED 2026-10-11 (CONC-2 review) — the last sentence above
/// describes a reader that does not exist.** The record this writes is clean,
/// and the next boot's [`report_previous_unwritten`] returns 0 for a clean
/// record without reading `unwritten` or `drained_at`; nothing re-sends any
/// candle. So `tail_complete` and `seals_reported_lost` change only what the
/// file says, for a person reading it; the losses themselves are paged by
/// main at shutdown. Also a limit of the record: when the seal writer overran
/// its budget, what that detached writer still held is not in
/// `seals_reported_lost`, so `unwritten` reads lower than the loss.
///
/// # Complexity
/// O(finished markers), one in production, plus one small write and a rename.
pub fn finish_unwritten_mark_at_shutdown(
    dir: &std::path::Path,
    seals_reported_lost: usize,
    tail_complete: bool,
    now_unix_secs: i64,
) -> bool {
    let path = dir.join(SEAL_UNWRITTEN_MARK_FILE);
    let mut finished = lock_finished_marks();
    if !finished.iter().any(|done| done == &path) {
        finished.push(path.clone());
    }
    // Nothing reported lost and the tail seen through: every seal is written
    // now. Otherwise the latest instant this process saw the writer empty, so
    // the next boot re-sends the candles sealed after it (audit PR31b-2,
    // CONC-2).
    let drained_at_unix_secs = if seals_reported_lost == 0 && tail_complete {
        Some(now_unix_secs)
    } else {
        let last = LAST_DRAINED_UNIX_SECS.load(std::sync::atomic::Ordering::Acquire);
        (last != i64::MIN).then_some(last)
    };
    let record = UnwrittenSealRecord {
        unwritten: seals_reported_lost,
        clean: true,
        sampled_at_unix_secs: now_unix_secs,
        drained_at_unix_secs,
    };
    match write_mark_file(&path, &record) {
        Ok(()) => true,
        Err(err) => {
            record_mark_write_failure(&path, &err, true);
            false
        }
    }
}

/// Finish the marker when main gave up waiting for the seal writer's final
/// drain (audit PR L, L2). Until 2026-10-26 main called
/// [`finish_unwritten_mark_at_shutdown`] on that path too, with a residue of
/// 0 because the writer never returned one, so the marker read clean and the
/// seals the writer still held were counted nowhere: the not-clean count the
/// cancel had written was overwritten.
///
/// Writes the marker NOT clean, holding `seals_reported_lost` (what main
/// counted itself, the abandoned escalation queue) plus `writer_held_seals`, the
/// channel and ring the writer held after its latest cycle (main passes
/// [`last_writer_held_seals`]). The
/// next boot reports that as lost. Like the clean finish, it blocks every
/// later write from the still-running writer, so its own count stands.
///
/// **Honest limit:** the writer's count is the one after its latest
/// finished cycle; a cycle stuck in a flush when main gave up still has its
/// popped seals in flight and may yet spill them, so the count can read high
/// by up to one cycle's batch. It never reads low for what the channel and
/// ring held then.
///
/// # Complexity
/// O(finished markers), one in production, plus one small write and a rename.
pub fn finish_unwritten_mark_after_writer_timeout(
    dir: &std::path::Path,
    seals_reported_lost: usize,
    writer_held_seals: usize,
    now_unix_secs: i64,
) -> bool {
    let path = dir.join(SEAL_UNWRITTEN_MARK_FILE);
    let mut finished = lock_finished_marks();
    if !finished.iter().any(|done| done == &path) {
        finished.push(path.clone());
    }
    let last = LAST_DRAINED_UNIX_SECS.load(std::sync::atomic::Ordering::Acquire);
    let record = UnwrittenSealRecord {
        unwritten: seals_reported_lost.saturating_add(writer_held_seals),
        clean: false,
        sampled_at_unix_secs: now_unix_secs,
        drained_at_unix_secs: (last != i64::MIN).then_some(last),
    };
    match write_mark_file(&path, &record) {
        Ok(()) => true,
        Err(err) => {
            record_mark_write_failure(&path, &err, true);
            false
        }
    }
}

/// Report what the previous process's marker says. Called once at boot.
///
/// Returns the seals reported as held unwritten by a process that did not
/// shut down cleanly (0 otherwise).
pub fn report_previous_unwritten(previous: PreviousUnwritten, now_unix_secs: i64) -> usize {
    metrics::counter!(SEAL_CRASH_UNWRITTEN_COUNTER).increment(0);
    match previous {
        PreviousUnwritten::Absent => 0,
        PreviousUnwritten::Unreadable => {
            tracing::warn!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "unwritten_mark",
                "seal writer: the unwritten-seal marker from the previous process could not \
                 be read — whether it held unwritten seals when it ended is unknown"
            );
            0
        }
        PreviousUnwritten::Read(record) if record.clean => 0,
        PreviousUnwritten::Read(record) if record.unwritten == 0 => {
            info!(
                sampled_at_unix_secs = record.sampled_at_unix_secs,
                "seal writer: the previous process ended without a clean shutdown, holding \
                 no unwritten seals at its last sample"
            );
            0
        }
        PreviousUnwritten::Read(record) => {
            metrics::counter!(SEAL_CRASH_UNWRITTEN_COUNTER).increment(record.unwritten as u64);
            error!(
                code = ErrorCode::AggregatorDrop01.code_str(),
                source = "crash_unwritten",
                seals_unwritten = record.unwritten,
                sampled_at_unix_secs = record.sampled_at_unix_secs,
                sample_age_secs = now_unix_secs.saturating_sub(record.sampled_at_unix_secs),
                "seal writer: the previous process ended WITHOUT a clean shutdown while \
                 holding {} sealed candles in memory at its last sample (up to one second \
                 before it died). They were never written and this boot does not rebuild \
                 them: treat those candles as lost. Their ticks are still in the capture log.",
                record.unwritten
            );
            record.unwritten
        }
    }
}

// ---------------------------------------------------------------------------
// Unrecovered seals page (audit PR40b)
// ---------------------------------------------------------------------------
//
// Two recovery paths give up on a seal for good and, until PR40b, said so only
// at `warn!` or under AGGREGATOR-SEAL-01, which no alarm filters on:
//
// * the boot drain, for a record it cannot decode (most often a file written
//   by an older build) and for a seal the writer refuses; once the file leaves
//   `replaying/` (into `refused/`, kept for good) nothing retries it;
// * the mid-session replay, for the same two cases plus a seal the database
//   refused in every attempt; the cursor moves past it and nothing retries it.
//
// Each is a sealed candle that will not reach QuestDB without an operator. The
// counters already existed (`tv_seal_writer_drain_total{kind="boot_undecodable"
// | "boot_append_failed"}`, `tv_seal_replay_total{kind="skipped"}`); what was
// missing was the page. It rides the EXISTING AGGREGATOR-DROP-01 errcode alarm
// with `source = "seal_unrecovered"`, the same way PR40a's `crash_unwritten`
// does: one ERROR line per boot drain or replay step that skipped something,
// never per seal, and no new alarm, filter or metric.

/// `source` field value on the AGGREGATOR-DROP-01 line for seals a recovery
/// path skipped for good.
pub const SEAL_UNRECOVERED_SOURCE: &str = "seal_unrecovered";

/// Which recovery path gave up on the seals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnrecoveredStage {
    /// The boot drain of `replaying/`.
    BootDrain,
    /// The mid-session spill replay.
    Replay,
}

impl UnrecoveredStage {
    /// The `stage` field value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BootDrain => "boot_drain",
            Self::Replay => "replay",
        }
    }
}

/// Page the seals a recovery path skipped for good. Silent at zero.
///
/// Returns the number reported. O(1), cold path.
pub fn report_unrecovered_seals(stage: UnrecoveredStage, unrecovered: usize) -> usize {
    if unrecovered == 0 {
        return 0;
    }
    error!(
        code = ErrorCode::AggregatorDrop01.code_str(),
        source = SEAL_UNRECOVERED_SOURCE,
        stage = stage.as_str(),
        seals_unrecovered = unrecovered,
        "seal recovery gave up on {} sealed candle(s) for good: they could not be decoded, \
         the writer refused them, or the database refused them in every attempt. They are \
         NOT in QuestDB and nothing retries them. Their file is kept for good in the \
         spill refused/ folder (the retention sweep never deletes it, the cold uploader \
         copies it); their ticks are still in the capture log.",
        unrecovered
    );
    unrecovered
}

/// Returns the current UTC unix timestamp in seconds. Used to
/// derive the IST-date filename for spill / DLQ via the
/// downstream `now_unix_secs` parameter — per locked decision
/// **L-H7** the SHARED storage layer takes the wall-clock from the
/// caller, never `Utc::now()` inside the hot path. The writer task
/// is COLD path so this `Utc::now()` call IS allowed here.
fn utc_now_secs() -> i64 {
    Utc::now().timestamp()
}

/// Run one drain cycle, keeping its SYNCHRONOUS ILP-over-HTTP flush off the
/// async worker (2026-07-06 hostile-review fix, HIGH).
///
/// `SealWriterRunner::run_one_cycle` ultimately calls the writer's blocking
/// HTTP `flush()` — bounded per attempt by the conf-pinned
/// `request_timeout=5000` plus the questdb-rs min-throughput extension, with
/// the library's internal retry DISABLED (`retry_timeout=0`). **⚠ CORRECTED
/// 2026-10-26 (audit PR L, L2):** this said a failed cycle blocks at most
/// ~30s, which held at 1,024 seals per cycle. At the 16,384 cap and the
/// library's 100 KiB/s default extension it was about 4.6 minutes. The conf
/// now pins `request_min_throughput` at 4 MiB/s, so a failed cycle at the cap
/// blocks about 27 s (4 × ~6.6 s plus backoff; see
/// `shadow_candle_writer::build_ilp_conf_string`), and the shutdown drain
/// stops flushing after its first failed cycle.
/// Even that bounded block must not pin one of the two tokio workers on the
/// r8g.large prod box, so on a multi-thread runtime the cycle runs under
/// `tokio::task::block_in_place` — the worker's other tasks migrate while the
/// flush blocks. Current-thread runtimes (the `#[tokio::test]` harness) call
/// directly, because `block_in_place` panics there.
/// Wall-clock ceiling on the shutdown drain.
///
/// The app's shutdown path budgets ~75 s for the whole sequence, so this must
/// leave room for everything after it. A drain that has not finished by then
/// is reported as loss rather than waited on indefinitely — a shutdown that
/// hangs is worse than one that says exactly what it could not persist.
pub const FINAL_DRAIN_BUDGET_SECS: u64 = 45;

/// Drains the ring to empty on cancellation, bounded by
/// [`FINAL_DRAIN_BUDGET_SECS`], and reports any residue LOUDLY.
///
/// # Why this is a loop
///
/// Until 2026-08-25 the cancel arm ran exactly ONE cycle and returned.
/// `run_one_cycle` is bounded by the runner's `max_drain_per_cycle`, so
/// everything beyond that bound stayed in the ring and died with the process
/// — and the shutdown log said `"final drain complete"` with
/// `rescued_dropped = 0`, because that counter measures triple-tier failure,
/// never ring residue. A silent loss reported as a success.
///
/// It fires on the most ordinary event there is: the 17:30 stop, every
/// weekday, immediately after the close force-seal has just produced one seal
/// per instrument per timeframe — the largest burst of the day. At today's
/// universe the burst fits under the per-cycle bound with room to spare, so
/// nothing is being lost right now; at the authorised universe it would not,
/// and the first symptom would have been a success message.
///
/// # Termination
///
/// Three independent exits, so this can never spin: the ring AND the writer
/// channel empty, the budget expires, or a cycle makes no progress at all
/// (which is what a permanently-stuck tier looks like — continuing would burn
/// the budget to achieve nothing).
///
/// # Residue (audit CONC-2, 2026-10-11)
///
/// Until this date the loop stopped on an empty ring and counted only the
/// ring as residue. A seal that reached the channel while the last cycle
/// flushed was left there, dropped with the runner, and reported as 0. The
/// residue is now ring plus channel, returned in
/// [`CycleOutcome::final_residue`] so main counts it as lost in the crash
/// marker. **Honest limit:** a seal sent between the residue read and the
/// runner drop (one marker write, microseconds) is still not counted; once
/// the runner is dropped a later send sees the channel disconnected and goes
/// to the durable spill through the overflow sink.
///
/// **⚠ CORRECTED 2026-10-11 (CONC-2 review) — "goes to the durable spill" is
/// not always true.** The overflow sink hands the seal to the escalation
/// queue and counts it as rescued once that hand-off succeeds. A lane that
/// overran its shutdown budget is not stopped; if main has already given up
/// on the escalation thread (step 5b-2b), a seal that lane queues after that
/// dies at exit while counted as rescued. The shutdown records that tail as
/// incomplete, but the rescue counter overstates what was kept.
///
/// The drain also stops on an idle cycle only when the channel is empty
/// (CONC-2 review, 2026-10-11). Before, an idle cycle stopped it even with a
/// seal that had just arrived in the channel, which was then counted as
/// residue although one more cycle would have taken it.
///
/// # Complexity
/// O(seals held), bounded by the budget. No allocation.
fn final_drain(runner: &mut SealWriterRunner, progress: &mut SealWriterProgress) -> CycleOutcome {
    final_drain_with(runner, progress, |_, _| {})
}

/// [`final_drain`] with a hook run after each cycle, before the stop checks.
/// Production passes a no-op; a test uses it to send a seal between two
/// cycles, the timing a lane still sealing produces (audit CONC-2 review,
/// 2026-10-11).
fn final_drain_with(
    runner: &mut SealWriterRunner,
    progress: &mut SealWriterProgress,
    mut after_cycle: impl FnMut(&SealWriterRunner, u64),
) -> CycleOutcome {
    let deadline = Instant::now() + Duration::from_secs(FINAL_DRAIN_BUDGET_SECS);
    let mut total = CycleOutcome::default();
    let mut cycles: u64 = 0;
    // Audit PR L, L2 (2026-10-26): once one flush has failed, every later
    // cycle sends what is held straight to the spill. Flushing again against
    // a hung database cost up to one failed cycle per `max_drain` seals, and
    // the deadline below is only checked between cycles, so the drain ran
    // past main's join budget and its residue was never counted.
    let mut spill_only = false;
    let counters = SealLoopCounters::new();

    loop {
        let outcome = if spill_only {
            rescue_held_to_spill(runner, utc_now_secs())
        } else {
            run_cycle(runner, utc_now_secs())
        };
        if outcome.drain.ring_seals_popped > 0 && !outcome.drain.flushed_ok {
            spill_only = true;
        }
        note_writer_held_seals(final_drain_residue(runner));
        let dropped = progress.absorb(&outcome);
        counters.record_cycle_observability(&outcome, dropped);
        total.accumulate(&outcome);
        cycles = cycles.saturating_add(1);
        after_cycle(runner, cycles);

        // Audit CONC-2 (2026-10-11): the channel too, not only the ring. A
        // seal sent while this cycle flushed landed in the channel after its
        // `try_recv` saw it empty; stopping on an empty ring left it there to
        // die with the runner, uncounted.
        if final_drain_residue(runner) == 0 {
            break;
        }
        // An idle cycle stops the drain only when the channel is empty too
        // (CONC-2 review, 2026-10-11). Then the ring is non-empty and nothing
        // moved: every tier is refusing, and more cycles cannot change that.
        // A seal in the channel is different: the next cycle's step 1 always
        // takes it (`try_recv` until empty), so that cycle cannot be idle and
        // the loop cannot spin; the deadline still bounds it.
        if outcome.is_idle() && runner.queued_seals() == 0 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    emit_progress_report(&progress.take(), runner.ring_len());

    // The ring and the channel (audit CONC-2): both die with the runner.
    let residue = final_drain_residue(runner);
    total.final_residue = residue;
    if residue > 0 {
        // NOT an `info!` "complete" line. These seals are in RAM, the process
        // is exiting, and no tier accepted them — they are gone.
        error!(
            code = ErrorCode::AggregatorDrop01.code_str(),
            residue,
            ring_len = runner.ring_len(),
            queued_seals = runner.queued_seals(),
            cycles,
            submitted_from_mpsc = total.submitted_from_mpsc,
            "seal writer final drain ENDED WITH SEALS STILL IN MEMORY — \
             {residue} sealed candles are lost at shutdown"
        );
        metrics::counter!("tv_seal_final_drain_residue_total").increment(residue as u64);
    } else {
        info!(
            cycles,
            submitted_from_mpsc = total.submitted_from_mpsc,
            rescued_to_spill = total.drain.rescued_to_spill,
            rescued_to_dlq = total.drain.rescued_to_dlq,
            rescued_dropped = total.drain.rescued_dropped,
            "seal writer loop final drain complete — ring empty"
        );
    }

    total
}

/// Seals the shutdown drain still holds in memory: the ring plus the writer
/// channel (audit CONC-2, 2026-10-11). The drain stops only when this reads
/// 0, and reports it as residue when it stops for any other reason.
///
/// # Complexity
/// O(1): two length reads. No allocation.
fn final_drain_residue(runner: &SealWriterRunner) -> usize {
    runner.ring_len().saturating_add(runner.queued_seals())
}

/// [`run_cycle`] plus the mid-session replay, for the loop's tick. The
/// shutdown drain keeps calling [`run_cycle`] alone.
///
/// Also samples [`SealWriterRunner::unwritten_seals`] after the cycle and
/// hands it to the crash marker, inside the same blocking section, because the
/// marker write is a file write too (audit PR40a). Returns the sample.
///
/// Idle and paced-hold ticks with zero blocking work (no flush due, no pending
/// spill/DLQ sync, replay step guaranteed non-blocking, and marker won't write)
/// run directly without `tokio::task::block_in_place` so 10 Hz idle/paced ticks
/// cause zero Tokio worker-core handoffs on 2-vCPU hosts.
fn run_cycle_with_replay(
    runner: &mut SealWriterRunner,
    mark: &mut UnwrittenSealMark,
    now_unix_secs: i64,
) -> (CycleOutcome, ReplayOutcome, usize) {
    let mut blocking_calls = 0usize;
    run_cycle_with_replay_counted(runner, mark, now_unix_secs, &mut blocking_calls)
}

/// Inner implementation of [`run_cycle_with_replay`] that counts how many
/// times the blocking (`block_in_place`) section was entered (observability for
/// unit tests without introducing a test attribute above the ratchet boundary).
fn run_cycle_with_replay_counted(
    runner: &mut SealWriterRunner,
    mark: &mut UnwrittenSealMark,
    now_unix_secs: i64,
    blocking_calls: &mut usize,
) -> (CycleOutcome, ReplayOutcome, usize) {
    let is_multi_thread = tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread;

    let current_unwritten = runner.unwritten_seals();
    if !mark.would_write(current_unwritten, now_unix_secs) {
        match runner.try_run_non_blocking_cycle_with_replay(now_unix_secs) {
            crate::seal_writer_runner::FastCycleOutcome::Done(outcome, replay) => {
                let unwritten = runner.unwritten_seals();
                if mark.would_write(unwritten, now_unix_secs) {
                    *blocking_calls = blocking_calls.saturating_add(1);
                    if is_multi_thread {
                        tokio::task::block_in_place(|| {
                            mark.sample(unwritten, now_unix_secs);
                        });
                    } else {
                        mark.sample(unwritten, now_unix_secs);
                    }
                } else {
                    mark.sample(unwritten, now_unix_secs);
                }
                note_writer_held_seals(final_drain_residue(runner));
                return (outcome, replay, unwritten);
            }
            crate::seal_writer_runner::FastCycleOutcome::NeedsBlocking(partial) => {
                *blocking_calls = blocking_calls.saturating_add(1);
                let mut finish = || {
                    let (mut outcome, replay) = runner.run_one_cycle_with_replay(now_unix_secs);
                    outcome.submitted_from_mpsc = outcome
                        .submitted_from_mpsc
                        .saturating_add(partial.submitted_from_mpsc);
                    outcome.mpsc_submit_buffered = outcome
                        .mpsc_submit_buffered
                        .saturating_add(partial.mpsc_submit_buffered);
                    let unwritten = runner.unwritten_seals();
                    mark.sample(unwritten, now_unix_secs);
                    note_writer_held_seals(final_drain_residue(runner));
                    (outcome, replay, unwritten)
                };
                return if is_multi_thread {
                    tokio::task::block_in_place(finish)
                } else {
                    finish()
                };
            }
        }
    }

    *blocking_calls = blocking_calls.saturating_add(1);
    let mut work = || {
        let (outcome, replay) = runner.run_one_cycle_with_replay(now_unix_secs);
        let unwritten = runner.unwritten_seals();
        mark.sample(unwritten, now_unix_secs);
        note_writer_held_seals(final_drain_residue(runner));
        (outcome, replay, unwritten)
    };
    if is_multi_thread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Write the current count to the crash marker at once, on cancel, before the
/// final drain (audit PR31b-1). The close burst can reach the queues after the
/// last throttled sample, so a kill during the final drain would otherwise be
/// reported short.
fn record_unwritten_on_cancel(runner: &SealWriterRunner, mark: &mut UnwrittenSealMark) {
    let unwritten = runner.unwritten_seals();
    let now = utc_now_secs();
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(|| mark.record_now(unwritten, now));
    } else {
        mark.record_now(unwritten, now);
    }
}

/// Update the crash marker once the final drain is done (audit PR31b-1).
///
/// Clean only when nothing is held at all. The escalation queue is drained by
/// main AFTER this returns, so while it holds seals the marker keeps the count,
/// not clean: a kill during that wait is then reported at the next boot. Main
/// marks the shutdown clean with [`finish_unwritten_mark_at_shutdown`] once the
/// escalation step is over.
fn mark_after_final_drain(runner: &SealWriterRunner, mark: &mut UnwrittenSealMark) {
    let unwritten = runner.unwritten_seals();
    let now = utc_now_secs();
    let mut write = || {
        if unwritten == 0 {
            mark.mark_clean(0, now)
        } else {
            mark.record_now(unwritten, now)
        }
    };
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(write);
    } else {
        write();
    }
}

/// [`SealWriterRunner::rescue_held_to_spill`] off the async worker, as
/// [`run_cycle`] does for a cycle: the spill writes and their sync are file
/// I/O (audit PR L, L2).
fn rescue_held_to_spill(runner: &mut SealWriterRunner, now_unix_secs: i64) -> CycleOutcome {
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(|| runner.rescue_held_to_spill(now_unix_secs))
    } else {
        runner.rescue_held_to_spill(now_unix_secs)
    }
}

fn run_cycle(runner: &mut SealWriterRunner, now_unix_secs: i64) -> CycleOutcome {
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(|| runner.run_one_cycle(now_unix_secs))
    } else {
        runner.run_one_cycle(now_unix_secs)
    }
}

/// Long-running tokio task. Calls `runner.run_one_cycle` on a fixed
/// 100 ms interval until cancelled. On cancellation, performs ONE
/// final drain cycle so no buffered seal is silently lost.
///
/// `cancel_rx` is the receive end of a `tokio::sync::watch::channel`.
/// The producer side (typically `main.rs` shutdown handler) flips the
/// flag via `cancel_tx.send(true)`. The loop wakes immediately and
/// exits after one final drain.
///
/// Returns the outcome of the final post-cancel drain so the caller
/// can log / surface it for graceful-shutdown observability.
pub async fn run_seal_writer_loop(
    mut runner: SealWriterRunner,
    interval: Duration,
    mut cancel_rx: watch::Receiver<bool>,
) -> CycleOutcome {
    info!(
        interval_ms = interval.as_millis(),
        max_drain = runner.max_drain_per_cycle(),
        "seal writer loop starting"
    );

    // 2026-08-11 — BOOT RECOVERY DRAIN, before the first tick.
    //
    // Seals rescued to spill/DLQ during a QuestDB outage used to sit in files
    // that NO production code ever read back (verified: every `read_all` call
    // site lived inside a test-only module). This is that missing caller. It
    // runs here rather than in `main.rs` because the loop already owns the
    // runner and is itself the boot-time entry point for the writer task.
    //
    // NOTE for future editors: do NOT write the cfg-test attribute literally
    // in this region. The `test_ratchet_loop_wires_observability_not_silence`
    // ratchet splits this file at the FIRST occurrence of that token to scan
    // production code only; an earlier literal silently shrinks the scanned
    // region and would let the observability wiring be deleted unnoticed.
    // Audit PR40a: read what the previous process left BEFORE anything here
    // can overwrite it, report it, then claim the marker for this process at
    // once, so a crash during the boot drain is not reported twice.
    let mut mark = UnwrittenSealMark::in_dir(runner.spill_dir());
    let boot_now = utc_now_secs();
    let prev_unwritten = crate::off_worker::off_worker(|| mark.read_previous());
    let _ = report_previous_unwritten(prev_unwritten, boot_now);
    let unwritten_now = runner.unwritten_seals();
    let _ = crate::off_worker::off_worker(|| mark.sample(unwritten_now, boot_now));
    let unwritten_gauge = metrics::gauge!(SEAL_UNWRITTEN_GAUGE);
    let saved_gauge = metrics::gauge!(SEALS_SAVED_LAST_MINUTE_GAUGE);
    let mut saved_minute = saved_minute::SavedMinute::default();

    let boot = crate::off_worker::off_worker(|| runner.boot_drain());
    record_boot_drain_observability(&boot);
    if !boot.is_clean() {
        info!(
            files_staged = boot.files_staged,
            seals_recovered = boot.seals_recovered,
            seals_reingested = boot.seals_reingested,
            files_archived = boot.files_archived,
            files_left_pending = boot.files_left_pending,
            seals_left_pending = boot.seals_left_pending,
            records_undecodable = boot.records_undecodable,
            seals_append_failed = boot.seals_append_failed,
            seals_superseded = boot.seals_superseded,
            seals_untracked = boot.seals_untracked,
            summary_seeded = boot.summary_seeded,
            summary_refused = boot.summary_refused,
            summary_not_persisted = boot.summary_not_persisted,
            files_held_sink_suspect = boot.files_held_sink_suspect,
            files_awaiting_confirm = boot.files_awaiting_confirm,
            seals_awaiting_confirm = boot.seals_awaiting_confirm,
            "seal writer boot recovery drain finished"
        );
    }

    register_replay_baseline();
    let counters = SealLoopCounters::new();

    let mut ticker = tokio::time::interval(interval);
    // If the runtime stalls and we miss multiple ticks (e.g. tokio
    // reactor was pinned by another task), DO NOT fire all the
    // missed ticks back-to-back (which would burn CPU on a
    // back-to-back drain barrage). Skip them; the next cycle is
    // sufficient to catch up.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 2026-07-06 exam-fix: rolling progress + per-cycle observability so
    // the seal-writer leg can never again go dark (see module docs).
    let mut progress = SealWriterProgress::default();
    let mut last_report = tokio::time::Instant::now();
    let report_every = Duration::from_secs(SEAL_WRITER_PROGRESS_REPORT_SECS);
    // Plan item 4: the seal writer is watched by heartbeat (never respawned:
    // this runner owns the sealed-candle ring). Armed here, after the boot
    // drain, and beaten after every cycle.
    crate::task_heartbeat::beat(crate::task_heartbeat::WatchedTask::SealWriter);

    loop {
        tokio::select! {
            biased; // Prefer the cancel branch so a pending shutdown
                    // is not held up by an extra tick.
            changed = cancel_rx.changed() => {
                match changed {
                    Ok(()) => {
                        if *cancel_rx.borrow() {
                            info!("seal writer loop cancelled — performing final drain");
                            record_unwritten_on_cancel(&runner, &mut mark);
                            let final_outcome = final_drain(&mut runner, &mut progress);
                            mark_after_final_drain(&runner, &mut mark);
                            return final_outcome;
                        }
                        // A `false → false` change never happens; keep draining.
                    }
                    Err(_) => {
                        // CORRECTED 2026-08-28 — the comment this replaces named
                        // the exact hazard and got its consequence backwards. It
                        // read "and on sender drop; ignore", but ignoring a
                        // dropped sender is not a no-op: `changed()` on a closed
                        // watch channel resolves `Err` IMMEDIATELY and does so
                        // forever, and this `select!` is `biased`, so the cancel
                        // branch is polled first and is permanently ready.
                        //
                        // The loop therefore spins at 100% of a core, and the
                        // ticker arm — which is the ONLY thing that drains the
                        // mpsc, flushes to QuestDB, and emits the 60s progress
                        // report — never runs again. That last part is the worst
                        // of it: this module's own header says the report exists
                        // so "silence can never again mean unknown", and this
                        // path silences it. On a 4-vCPU box the pinned core is
                        // also stolen from the frame drain, and a stalled drain
                        // is how Dhan's skip-forward loses ticks upstream.
                        //
                        // A closed channel means no shutdown signal can ever
                        // arrive, so there is nothing left to wait for. Drain
                        // what we hold and exit loudly: strictly better on data
                        // (the final drain persists the buffer instead of
                        // stranding it), on CPU, and on visibility.
                        //
                        // Not reachable today — `SEAL_WRITER_CANCEL` holds the
                        // sender for the process lifetime — but "guarded by a
                        // comment in another crate" is not a guarantee, and the
                        // main.rs gate landing with this closes the one entry
                        // that could open it.
                        error!(
                            code = ErrorCode::HotPath02WriterQueueDrop.code_str(),
                            "seal writer loop: every cancel sender dropped — no shutdown \
                             signal can arrive and re-polling would spin forever. Draining \
                             what is buffered and exiting. Sealed candles are NOT lost: \
                             further seals fall through to the overflow tier (spill/DLQ) \
                             and are put back at the next start (this writer, which also \
                             does the same-day replay, is exiting), but candles_* will stop gaining \
                             rows this session. Restart the process."
                        );
                        record_unwritten_on_cancel(&runner, &mut mark);
                        let final_outcome = final_drain(&mut runner, &mut progress);
                        mark_after_final_drain(&runner, &mut mark);
                        return final_outcome;
                    }
                }
            }
            _ = ticker.tick() => {
                let now = utc_now_secs();
                let (outcome, replay, unwritten) =
                    run_cycle_with_replay(&mut runner, &mut mark, now);
                crate::task_heartbeat::beat(crate::task_heartbeat::WatchedTask::SealWriter);
                unwritten_gauge.set(unwritten as f64);
                let saved = saved_minute.note(now, saved_minute::saved_in_cycle(&outcome));
                saved_gauge.set(saved as f64);
                let dropped = progress.absorb(&outcome);
                counters.record_cycle_observability(&outcome, dropped);
                record_replay_observability(&counters, &replay);
                if !outcome.is_idle() {
                    debug!(
                        submitted_from_mpsc = outcome.submitted_from_mpsc,
                        ring_seals_popped = outcome.drain.ring_seals_popped,
                        flushed_ok = outcome.drain.flushed_ok,
                        "seal writer cycle"
                    );
                }
                if last_report.elapsed() >= report_every {
                    emit_progress_report(&progress.take(), runner.ring_len());
                    last_report = tokio::time::Instant::now();
                }
            }
        }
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
    use tickvault_trading::candles::{BufferedSeal, LiveCandleState, TfIndex};

    fn temp_pair(name: &str) -> (PathBuf, PathBuf) {
        let mut spill = std::env::temp_dir();
        let mut dlq = std::env::temp_dir();
        spill.push(format!(
            "tickvault-seal-loop-spill-{}-{}",
            name,
            std::process::id()
        ));
        dlq.push(format!(
            "tickvault-seal-loop-dlq-{}-{}",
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
    fn test_seal_drain_interval_constant_pinned() {
        // Pin the locked interval so a regression PR can't silently
        // raise it (which would balloon producer→ILP latency).
        assert_eq!(SEAL_DRAIN_INTERVAL_MS, 100);
        assert_eq!(seal_drain_interval(), Duration::from_millis(100));
    }

    #[test]
    fn test_progress_report_interval_constant_pinned() {
        // 2026-07-06 exam-fix ratchet: the unconditional positive progress
        // report fires once per 60s. Raising it widens the window in which
        // a dead seal-writer leg is invisible; removing it restores the
        // silent-candle-persist bug.
        assert_eq!(SEAL_WRITER_PROGRESS_REPORT_SECS, 60);
    }

    #[test]
    fn test_progress_absorb_accumulates_every_dimension() {
        use crate::seal_writer_task::DrainOutcome;
        let mut p = SealWriterProgress::default();

        // Cycle 1: healthy flush of 3 seals.
        let healthy = CycleOutcome {
            submitted_from_mpsc: 3,
            mpsc_submit_buffered: 3,
            drain: DrainOutcome {
                ring_seals_popped: 3,
                flushed_ok: true,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        assert_eq!(p.absorb(&healthy), 0, "healthy cycle drops nothing");

        // Cycle 2: flush failure — 2 popped, 1 rescued to spill, 1 to DLQ.
        let failed = CycleOutcome {
            submitted_from_mpsc: 2,
            mpsc_submit_buffered: 2,
            drain: DrainOutcome {
                ring_seals_popped: 2,
                flushed_ok: false,
                rescued_to_spill: 1,
                rescued_to_dlq: 1,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        assert_eq!(p.absorb(&failed), 0);

        // Cycle 3: submit-side overflow spill + a truly-dropped seal on
        // BOTH the submit and drain sides.
        let dropping = CycleOutcome {
            submitted_from_mpsc: 3,
            mpsc_submit_spilled: 1,
            mpsc_submit_dropped: 1,
            drain: DrainOutcome {
                ring_seals_popped: 1,
                flushed_ok: false,
                rescued_dropped: 1,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        assert_eq!(
            p.absorb(&dropping),
            2,
            "absorb must return this cycle's truly-dropped count (submit + drain)"
        );

        assert_eq!(p.cycles, 3);
        assert_eq!(p.submitted, 8);
        assert_eq!(p.flushed_rows, 3, "only the flushed_ok cycle counts rows");
        assert_eq!(p.flush_failures, 2);
        assert_eq!(p.rescued_to_spill, 2, "submit-spill + drain-rescue-spill");
        assert_eq!(p.rescued_to_dlq, 1);
        assert_eq!(p.dropped, 2);
    }

    #[test]
    fn test_progress_take_returns_snapshot_and_resets() {
        use crate::seal_writer_task::DrainOutcome;
        let mut p = SealWriterProgress::default();
        let outcome = CycleOutcome {
            submitted_from_mpsc: 1,
            mpsc_submit_buffered: 1,
            drain: DrainOutcome {
                ring_seals_popped: 1,
                flushed_ok: true,
                ..DrainOutcome::default()
            },
            ..CycleOutcome::default()
        };
        let _ = p.absorb(&outcome);
        let snapshot = p.take();
        assert_eq!(snapshot.cycles, 1);
        assert_eq!(snapshot.flushed_rows, 1);
        assert_eq!(
            p,
            SealWriterProgress::default(),
            "take() must reset the rolling window"
        );
    }

    #[test]
    fn test_progress_idle_cycle_still_counts_the_cycle() {
        // The 60s report is UNCONDITIONAL — an all-idle window must still
        // report (cycles > 0, everything else 0) so silence is provably
        // "idle", never "unknown".
        let mut p = SealWriterProgress::default();
        let idle = CycleOutcome::default();
        assert_eq!(p.absorb(&idle), 0);
        assert_eq!(p.cycles, 1);
        assert_eq!(p.submitted, 0);
        assert_eq!(p.flushed_rows, 0);
        assert_eq!(p.flush_failures, 0, "idle cycle is not a flush failure");
    }

    #[test]
    fn test_progress_absorbs_real_failed_cycle_from_runner() {
        // End-to-end: a REAL runner cycle with a dead (disconnected) writer
        // must surface in the progress window as a flush failure + spill
        // rescues — the exact signature the 2026-07-06 exam session should
        // have reported instead of silence.
        let (spill, dlq) = temp_pair("progress-real");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("ok");
        tx.try_send(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0))
            .expect("ok");
        let outcome = runner.run_one_cycle(chrono::Utc::now().timestamp());
        let mut p = SealWriterProgress::default();
        let dropped = p.absorb(&outcome);
        assert_eq!(dropped, 0, "spill dir is healthy — nothing truly dropped");
        assert_eq!(p.submitted, 2);
        assert_eq!(p.flush_failures, 1, "dead writer = one failed flush cycle");
        assert_eq!(p.rescued_to_spill, 2, "both seals rescued to spill");
        assert_eq!(p.flushed_rows, 0, "no rows may be claimed written");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_ratchet_loop_wires_observability_not_silence() {
        // Source-scan ratchet (2026-07-06 exam-fix): the loop body MUST keep
        // (a) the per-cycle counter fan-out, (b) the AGGREGATOR-DROP-01
        // error emit for truly-dropped seals, and (c) the unconditional
        // progress report. Deleting any of these restores the silent
        // candle-persist bug class.
        //
        // 2026-07-06 hostile-review fix (HIGH — vacuous ratchet): the scan is
        // restricted to the PRODUCTION region of this file (everything before
        // the `#[cfg(test)]` module marker). The previous version scanned the
        // whole file — including this test's own assertion string literals —
        // so deleting every piece of production observability left the test
        // green (the false-OK class audit Rule 11 bans). Splitting at the
        // FIRST `#[cfg(test)]` occurrence (the real module attribute, which
        // precedes any test-body literal) makes each needle provable against
        // production code only.
        let full = include_str!("seal_writer_loop.rs");
        let (prod, _tests) = full
            .split_once("#[cfg(test)]")
            .unwrap_or_else(|| panic!("seal_writer_loop.rs must contain a test module marker"));
        assert!(
            prod.contains("record_cycle_observability(&outcome, dropped)"),
            "ticker arm must fan the CycleOutcome into counters — not drop it"
        );
        assert!(
            prod.contains("ErrorCode::AggregatorDrop01.code_str()"),
            "truly-dropped seals must fire error!(code = AGGREGATOR-DROP-01)"
        );
        assert!(
            prod.contains("tv_seal_writer_drain_total"),
            "the promised tv_seal_writer_drain_total counter family must be emitted"
        );
        assert!(
            prod.contains("emit_progress_report(&progress.take(), runner.ring_len())"),
            "the unconditional 60s progress report must remain wired"
        );
        assert!(
            prod.contains("block_in_place"),
            "the drain cycle must stay off-worker on the multi-thread runtime \
             (sync HTTP flush must never pin a tokio worker's other tasks)"
        );
    }

    #[tokio::test]
    async fn test_run_seal_writer_loop_exits_on_cancellation() {
        let (spill, dlq) = temp_pair("cancel-exits");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_millis(10),
            cancel_rx,
        ));
        // Let it tick once
        tokio::time::sleep(Duration::from_millis(15)).await;
        // Signal cancellation
        cancel_tx.send(true).expect("send");
        // Loop must exit promptly
        let result = tokio::time::timeout(Duration::from_millis(500), task).await;
        let join_result = result.expect("loop must exit within 500ms after cancel");
        let _final_outcome = join_result.expect("task must not panic");
        cleanup(&spill, &dlq);
    }

    #[tokio::test]
    async fn test_run_seal_writer_loop_processes_seals_on_tick() {
        let (spill, dlq) = temp_pair("processes-seals");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let (cancel_tx, cancel_rx) = watch::channel(false);

        // Push 3 seals BEFORE starting the loop so the very first
        // tick has work to do.
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("ok");
        tx.try_send(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0))
            .expect("ok");
        tx.try_send(mk_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0))
            .expect("ok");

        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_millis(10),
            cancel_rx,
        ));
        // Let two ticks fire
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_tx.send(true).expect("send");
        let outcome = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        // Loop drained the seals over the ticks. By the time we
        // cancel, the ring is empty AND the rescue counters are
        // populated (writer is disconnected → all 3 went to spill).
        // Final cycle is a noop (everything already drained).
        let _ = outcome;

        // Verify spill file has 3 records (proves the loop drained
        // through the writer + cascade-rescued correctly).
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let now = chrono::Utc::now().timestamp();
        let drained = spill_writer.read_all(now).expect("read");
        assert_eq!(drained.len(), 3, "all 3 seals must reach spill");
        cleanup(&spill, &dlq);
    }

    #[tokio::test]
    async fn test_cancel_triggers_final_drain() {
        // Push seals AFTER cancel signal but BEFORE the loop sees it.
        // The final-drain on cancel MUST process them.
        let (spill, dlq) = temp_pair("final-drain");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            // Long interval so the loop is parked between ticks.
            Duration::from_secs(10),
            cancel_rx,
        ));
        // Give the spawned task a moment to enter `select!`
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Push seals THEN cancel
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("ok");
        tx.try_send(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0))
            .expect("ok");
        cancel_tx.send(true).expect("send");
        let outcome = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        // Final drain should have processed both seals
        assert_eq!(
            outcome.submitted_from_mpsc, 2,
            "final-drain MUST submit both pending seals to pipeline"
        );
        assert_eq!(
            outcome.drain.ring_seals_popped, 2,
            "final-drain MUST pop both from the ring"
        );
        assert_eq!(
            outcome.drain.rescued_to_spill, 2,
            "final-drain MUST rescue both via spill (writer disconnected)"
        );
        cleanup(&spill, &dlq);
    }

    /// A dropped cancel sender must END the loop, not spin it forever.
    ///
    /// `watch::Receiver::changed()` on a closed channel resolves `Err`
    /// immediately and keeps doing so, and this loop's `select!` is `biased`
    /// — so the pre-fix `_ = cancel_rx.changed() => { ... ignore }` made the
    /// cancel arm permanently ready and starved the ticker arm outright: no
    /// drain, no flush, and no 60s progress report, on a pinned core, with no
    /// log line to say any of it was happening.
    ///
    /// `multi_thread` is deliberate. Under the pre-fix code this test must
    /// FAIL on the timeout rather than hang the suite, and a busy loop with no
    /// yield point would starve a current-thread runtime's timer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_cancel_sender_ends_the_loop_instead_of_spinning() {
        let (spill, dlq) = temp_pair("cancel-sender-dropped");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let (cancel_tx, cancel_rx) = watch::channel(false);

        // A seal is buffered BEFORE the sender dies, so the assertion covers
        // both halves of the contract: the loop must exit, and it must take
        // the buffer with it rather than stranding it.
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("submit before the sender dies");
        drop(cancel_tx);

        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            // Long interval: if the loop only exits because a tick fired, the
            // test would be proving the wrong thing.
            Duration::from_secs(30),
            cancel_rx,
        ));

        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop must RETURN on a closed cancel channel — a timeout here is the spin")
            .expect("no panic");

        assert_eq!(
            outcome.submitted_from_mpsc, 1,
            "the exit must carry a final drain, or the buffered seal is stranded"
        );
        assert_eq!(
            outcome.drain.ring_seals_popped, 1,
            "final drain must pop the buffered seal from the ring"
        );
        cleanup(&spill, &dlq);
    }

    #[tokio::test]
    async fn test_loop_handles_no_seals_gracefully_across_many_ticks() {
        let (spill, dlq) = temp_pair("idle-ticks");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_millis(5),
            cancel_rx,
        ));
        // Let many ticks fire with no work — loop must not error
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_tx.send(true).expect("send");
        let final_outcome = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        // Every cycle was idle; the final cycle is also idle.
        assert!(final_outcome.is_idle());
        cleanup(&spill, &dlq);
    }

    #[tokio::test]
    async fn test_loop_does_not_panic_on_sender_drop() {
        // If all producer-side senders drop, `try_recv` returns
        // Disconnected. The loop must continue ticking without
        // panicking; it's the caller's job to cancel.
        let (spill, dlq) = temp_pair("sender-drop");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_millis(5),
            cancel_rx,
        ));
        // Drop the producer-side sender and let several ticks fire
        drop(tx);
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Loop must still be alive
        assert!(!task.is_finished(), "loop must survive sender drop");
        cancel_tx.send(true).expect("send");
        let _ = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        cleanup(&spill, &dlq);
    }

    /// `record_boot_drain_observability` had no direct test — it reached
    /// coverage only incidentally, through whichever boot-drain path happened
    /// to run, and none of its four branches was exercised deliberately.
    ///
    /// Each branch is guarded by `> 0`, and the guards are the point: a boot
    /// that recovered nothing must emit NOTHING rather than four zero-valued
    /// counter increments. A zero increment is not harmless here — the
    /// `boot_pending` label is the honest "seals still on disk and not in
    /// QuestDB" signal, and a series that appears on every clean boot at zero
    /// trains the reader to ignore it, which is precisely when it next carries
    /// a real number.
    ///
    /// The assertion is on reachability, not on emitted values: no metrics
    /// recorder is installed in a unit test, so `metrics::counter!` is a no-op
    /// by construction and reading it back would assert on the test harness
    /// rather than on this function. What is genuinely verified is that every
    /// branch is entered and none panics — including the all-zero case, which
    /// must enter none of them.
    #[test]
    fn boot_drain_observability_covers_every_branch_and_emits_nothing_when_idle() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct LabelCounterRecorder {
            counts: Arc<Mutex<HashMap<(String, Option<String>), u64>>>,
        }
        struct Handle {
            counts: Arc<Mutex<HashMap<(String, Option<String>), u64>>>,
            key: (String, Option<String>),
        }
        impl metrics::CounterFn for Handle {
            fn increment(&self, value: u64) {
                let mut map = self
                    .counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *map.entry(self.key.clone()).or_insert(0) += value;
            }
            fn absolute(&self, value: u64) {
                let mut map = self
                    .counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.insert(self.key.clone(), value);
            }
        }
        impl metrics::Recorder for LabelCounterRecorder {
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
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let kind = key
                    .labels()
                    .find(|l| l.key() == "kind")
                    .map(|l| l.value().to_owned());
                metrics::Counter::from_arc(Arc::new(Handle {
                    counts: Arc::clone(&self.counts),
                    key: (key.name().to_owned(), kind),
                }))
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }
        impl LabelCounterRecorder {
            fn snapshot(&self) -> HashMap<(String, Option<String>), u64> {
                self.counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            }
        }

        // All-zero: the clean-boot shape. Every guard must refuse so ZERO series are emitted.
        let idle_rec = LabelCounterRecorder::default();
        metrics::with_local_recorder(&idle_rec, || {
            record_boot_drain_observability(&BootDrainOutcome::default());
        });
        assert!(
            idle_rec.snapshot().is_empty(),
            "idle boot drain must emit zero counters, got {:?}",
            idle_rec.snapshot()
        );

        // Each field alone, so a branch cannot pass by riding another's guard.
        for (outcome, expected_kind, expected_val) in [
            (
                BootDrainOutcome {
                    seals_recovered: 3,
                    ..Default::default()
                },
                "boot_recovered",
                3u64,
            ),
            (
                BootDrainOutcome {
                    seals_reingested: 2,
                    ..Default::default()
                },
                "boot_reingested",
                2u64,
            ),
            (
                BootDrainOutcome {
                    records_undecodable: 1,
                    ..Default::default()
                },
                "boot_undecodable",
                1u64,
            ),
            (
                BootDrainOutcome {
                    seals_left_pending: 7,
                    ..Default::default()
                },
                "boot_pending",
                7u64,
            ),
            (
                BootDrainOutcome {
                    seals_superseded: 5,
                    ..Default::default()
                },
                "boot_superseded",
                5u64,
            ),
        ] {
            let rec = LabelCounterRecorder::default();
            metrics::with_local_recorder(&rec, || record_boot_drain_observability(&outcome));
            let snap = rec.snapshot();
            assert_eq!(
                snap.len(),
                1,
                "only one branch should fire for {expected_kind}: {snap:?}"
            );
            assert_eq!(
                snap.get(&(
                    "tv_seal_writer_drain_total".to_owned(),
                    Some(expected_kind.to_owned())
                )),
                Some(&expected_val),
                "unexpected count for {expected_kind}: {snap:?}"
            );
        }

        // All fields at once — verify every drain counter kind matches its field value.
        let all_rec = LabelCounterRecorder::default();
        metrics::with_local_recorder(&all_rec, || {
            record_boot_drain_observability(&BootDrainOutcome {
                files_staged: 4,
                seals_recovered: 900,
                seals_reingested: 850,
                files_archived: 3,
                files_left_pending: 1,
                seals_left_pending: 50,
                records_undecodable: 2,
                seals_append_failed: 3,
                seals_superseded: 4,
                seals_untracked: 1,
                summary_seeded: 6,
                summary_refused: 1,
                summary_not_persisted: 2,
                files_held_sink_suspect: 1,
                files_awaiting_confirm: 1,
                seals_awaiting_confirm: 8,
                seals_unrecovered: 5,
                files_refused: 1,
            });
        });
        let snap = all_rec.snapshot();
        for (kind, expected) in [
            ("boot_recovered", 900u64),
            ("boot_reingested", 850),
            ("boot_undecodable", 2),
            ("boot_pending", 50),
            ("boot_append_failed", 3),
            ("boot_superseded", 4),
            ("boot_untracked", 1),
            ("boot_summary_seeded", 6),
            ("boot_summary_refused", 1),
            ("boot_summary_not_persisted", 2),
            ("boot_held_sink_suspect", 1),
            ("boot_awaiting_confirm", 8),
            ("boot_unrecovered", 5),
        ] {
            assert_eq!(
                snap.get(&(
                    "tv_seal_writer_drain_total".to_owned(),
                    Some(kind.to_owned())
                )),
                Some(&expected),
                "missing or wrong count for kind={kind}: {snap:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_final_drain_empties_a_ring_deeper_than_one_cycles_bound() {
        // THE REGRESSION. Until 2026-08-25 the cancel arm ran exactly ONE
        // cycle, and `run_one_cycle` is bounded by `max_drain_per_cycle` — so
        // everything past that bound stayed in the ring and died with the
        // process, while the shutdown log said "final drain complete" with
        // `rescued_dropped = 0` (a counter that measures a different kind of
        // loss entirely).
        //
        // Fixture: a ring holding 12 seals against a per-cycle bound of 3, so
        // one cycle provably cannot finish and four are required.
        let (spill, dlq) = temp_pair("final-drain-deep");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 64, 64, 3);
        assert_eq!(runner.max_drain_per_cycle(), 3, "fixture bound");
        let tx = runner.sender();
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_secs(10),
            cancel_rx,
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;

        for i in 0..12u32 {
            tx.try_send(mk_seal(
                13,
                0,
                TfIndex::M1,
                1_716_023_700 + i * 60,
                100.0 + f64::from(i),
            ))
            .expect("queue seal");
        }
        cancel_tx.send(true).expect("send");

        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("final drain must not hang")
            .expect("task panicked");

        assert_eq!(
            outcome.submitted_from_mpsc, 12,
            "every queued seal must reach the pipeline, not just one cycle's worth"
        );
        // Audit PR L, L2 (2026-10-26): the writer is disconnected, so the
        // first cycle's flush fails and the drain spills the other nine
        // without flushing again. The ring is still emptied.
        assert_eq!(
            outcome.drain.ring_seals_popped, 3,
            "one flush is tried; after it fails the rest go straight to the spill"
        );
        assert_eq!(
            outcome.final_residue, 0,
            "the ring must be drained to EMPTY"
        );
        assert_eq!(
            outcome.drain.rescued_to_spill, 12,
            "with the writer disconnected all twelve land on disk — recoverable, not lost"
        );
        cleanup(&spill, &dlq);
    }

    #[tokio::test]
    async fn test_final_drain_budget_is_under_the_shutdown_allowance() {
        // The app budgets ~75 s for the whole shutdown sequence. A drain
        // allowed to consume all of it would turn a bounded loss into a hung
        // stop, which is worse.
        assert!(
            FINAL_DRAIN_BUDGET_SECS < 75,
            "the drain budget must leave room for the rest of shutdown"
        );
        assert!(
            FINAL_DRAIN_BUDGET_SECS >= 10,
            "and must be long enough to drain a real close-seal burst"
        );
    }

    // --- Audit PR40a: unwritten-seal count and crash marker ---------------

    fn temp_dir_for(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "tickvault-seal-mark-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mark dir");
        dir
    }

    #[test]
    fn test_unwritten_seal_record_to_line_round_trips_and_parse_refuses_anything_else() {
        let record = UnwrittenSealRecord {
            unwritten: 250_000,
            clean: false,
            sampled_at_unix_secs: 1_790_000_000,
            drained_at_unix_secs: Some(1_789_999_000),
        };
        assert_eq!(UnwrittenSealRecord::parse(&record.to_line()), Some(record));
        let clean = UnwrittenSealRecord {
            clean: true,
            ..record
        };
        assert_eq!(UnwrittenSealRecord::parse(&clean.to_line()), Some(clean));
        let unknown = UnwrittenSealRecord {
            drained_at_unix_secs: None,
            ..record
        };
        assert_eq!(
            UnwrittenSealRecord::parse(&unknown.to_line()),
            Some(unknown)
        );
        for bad in [
            "",
            "tv-seal-unwritten-v2 unwritten=1 clean=0 sampled_at=1",
            "tv-seal-unwritten-v2 unwritten=1 clean=0 sampled_at=1 drained_at=x",
            "tv-seal-unwritten-v2 unwritten=1 clean=0 sampled_at=1 drained_at=1 extra=1",
            "tv-seal-unwritten-v3 unwritten=1 clean=0 sampled_at=1 drained_at=1",
            "tv-seal-unwritten-v1 unwritten=-1 clean=0 sampled_at=1",
            "tv-seal-unwritten-v1 unwritten=1 clean=2 sampled_at=1",
            "tv-seal-unwritten-v1 unwritten=1 clean=0",
            "tv-seal-unwritten-v1 unwritten=1 clean=0 sampled_at=1 extra=1",
            "tv-seal-unwritten-v1 clean=0 unwritten=1 sampled_at=1",
            "tv-seal-unwritten-v1 unwritten=1 cle",
        ] {
            assert_eq!(UnwrittenSealRecord::parse(bad), None, "must refuse {bad:?}");
        }
    }

    // Regression: 2026-10-11 — the marker's temporary file was written with
    // `fs::write`, which follows a symlink planted at that name.
    #[cfg(unix)]
    #[test]
    fn test_regression_write_mark_file_never_writes_through_a_planted_symlink() {
        let dir = temp_dir_for("symlink");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep me").expect("victim");
        let path = dir.join(SEAL_UNWRITTEN_MARK_FILE);
        std::os::unix::fs::symlink(&victim, path.with_extension("mark.tmp")).expect("plant");
        let record = UnwrittenSealRecord {
            unwritten: 3,
            clean: false,
            sampled_at_unix_secs: 1_790_000_000,
            drained_at_unix_secs: None,
        };
        write_mark_file(&path, &record).expect("write");
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep me");
        let PreviousUnwritten::Read(stored) = UnwrittenSealMark::in_dir(&dir).read_previous()
        else {
            panic!("marker must be readable");
        };
        assert_eq!(stored, record);
        assert!(!path.with_extension("mark.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritten_mark_file_is_outside_every_spill_and_dlq_filter() {
        // The spill and DLQ filters match `seals_v4-*` / `seals-*` names
        // ending `.bin` or `.ndjson`; the retention sweep deletes only `.bin`.
        assert!(!SEAL_UNWRITTEN_MARK_FILE.starts_with("seals"));
        assert!(!SEAL_UNWRITTEN_MARK_FILE.ends_with(".bin"));
        assert!(!SEAL_UNWRITTEN_MARK_FILE.ends_with(".ndjson"));
    }

    #[test]
    fn test_mark_clean_and_sample_write_only_on_change_and_at_most_once_a_second() {
        let dir = temp_dir_for("rate");
        let mut mark = UnwrittenSealMark::in_dir(&dir);
        assert_eq!(mark.read_previous(), PreviousUnwritten::Absent);
        assert!(mark.sample(10, 1_000), "first sample always writes");
        assert!(!mark.sample(10, 1_005), "unchanged count never rewrites");
        assert!(!mark.sample(20, 1_000), "a change in the same second waits");
        assert!(mark.sample(20, 1_001), "a change a second later writes");
        assert!(
            mark.sample(30, 900),
            "a clock that stepped back is due at once"
        );
        assert_eq!(
            mark.read_previous(),
            PreviousUnwritten::Read(UnwrittenSealRecord {
                unwritten: 30,
                clean: false,
                sampled_at_unix_secs: 900,
                drained_at_unix_secs: None,
            })
        );
        assert!(mark.mark_clean(30, 900), "a clean mark always writes");
        match mark.read_previous() {
            PreviousUnwritten::Read(r) => assert!(r.clean),
            other => panic!("expected a clean marker, got {other:?}"),
        }
        assert!(
            !dir.join("seal-unwritten.mark.tmp").exists(),
            "the temporary file is renamed into place, never left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unwritten_mark_in_dir_read_previous_reports_an_unreadable_file_as_unreadable() {
        let dir = temp_dir_for("unreadable");
        std::fs::write(dir.join(SEAL_UNWRITTEN_MARK_FILE), b"half a li").expect("write");
        let mark = UnwrittenSealMark::in_dir(&dir);
        assert_eq!(mark.read_previous(), PreviousUnwritten::Unreadable);
        assert_eq!(
            report_previous_unwritten(PreviousUnwritten::Unreadable, 0),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritten_mark_write_failure_is_counted_not_fatal() {
        // A directory that does not exist: the write fails, nothing panics,
        // and the next good write is still attempted.
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "tickvault-seal-mark-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut mark = UnwrittenSealMark::in_dir(&dir);
        assert!(!mark.sample(5, 1_000));
        assert!(
            !mark.sample(5, 1_001),
            "a failed write is retried, not remembered"
        );
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(mark.sample(5, 1_002));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_report_unrecovered_seals_is_silent_at_zero_and_reports_the_count() {
        assert_eq!(report_unrecovered_seals(UnrecoveredStage::BootDrain, 0), 0);
        assert_eq!(report_unrecovered_seals(UnrecoveredStage::Replay, 0), 0);
        assert_eq!(report_unrecovered_seals(UnrecoveredStage::BootDrain, 4), 4);
        assert_eq!(report_unrecovered_seals(UnrecoveredStage::Replay, 1), 1);
        assert_eq!(UnrecoveredStage::BootDrain.as_str(), "boot_drain");
        assert_eq!(UnrecoveredStage::Replay.as_str(), "replay");
        assert_eq!(SEAL_UNRECOVERED_SOURCE, "seal_unrecovered");
    }

    #[test]
    fn test_report_unrecovered_seals_is_wired_into_both_recovery_paths() {
        // Audit PR40b: the page is only as good as its call sites. Both the
        // boot drain and the mid-session replay must feed it every seal they
        // give up on, and the line must carry the paging code at ERROR level.
        // A function body ends at a closing brace alone on its line. Spelled as
        // an escape so the banned-pattern scanner's brace counter, which reads
        // string contents, stays balanced.
        const FN_END: &str = "\n\u{7d}\n";
        let src = include_str!("seal_writer_loop.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production half");
        let boot = prod
            .split("fn record_boot_drain_observability")
            .nth(1)
            .and_then(|s| s.split(FN_END).next())
            .expect("boot fan-out");
        assert!(
            boot.contains("UnrecoveredStage::BootDrain")
                && boot.contains("outcome.seals_unrecovered"),
            "the boot drain must page the seals it gave up on (undecodable and refused)"
        );
        let replay = prod
            .split("fn record_replay_observability")
            .nth(1)
            .and_then(|s| s.split(FN_END).next())
            .expect("replay fan-out");
        assert!(
            replay.contains("UnrecoveredStage::Replay") && replay.contains("records_skipped"),
            "the replay must page every skipped seal"
        );
        let report = prod
            .split("pub fn report_unrecovered_seals")
            .nth(1)
            .and_then(|s| s.split(FN_END).next())
            .expect("report fn");
        assert!(
            report.contains(concat!("error", "!("))
                && report.contains("ErrorCode::AggregatorDrop01")
                && report.contains("SEAL_UNRECOVERED_SOURCE"),
            "the page must be an ERROR line with the paging code and the source tag"
        );
        // `record_replay_observability` returns early on an idle step, so a
        // step that skipped a seal must never read as idle.
        assert!(
            include_str!("seal_writer_task.rs").contains("&& self.records_skipped == 0"),
            "ReplayOutcome::is_idle must treat a skipped seal as activity"
        );
    }

    /// Audit PR31b-2: a `v1` marker left by the previous build still reads.
    /// Holding no seal, its sample time is when the writer was empty; holding
    /// seals, the empty instant is unknown.
    #[test]
    fn a_v1_marker_reads_with_drained_at_only_when_it_held_no_seal() {
        assert_eq!(
            UnwrittenSealRecord::parse("tv-seal-unwritten-v1 unwritten=0 clean=0 sampled_at=50"),
            Some(UnwrittenSealRecord {
                unwritten: 0,
                clean: false,
                sampled_at_unix_secs: 50,
                drained_at_unix_secs: Some(50),
            })
        );
        assert_eq!(
            UnwrittenSealRecord::parse("tv-seal-unwritten-v1 unwritten=4 clean=1 sampled_at=50"),
            Some(UnwrittenSealRecord {
                unwritten: 4,
                clean: true,
                sampled_at_unix_secs: 50,
                drained_at_unix_secs: None,
            })
        );
    }

    /// Audit PR31b-2: `drained_at` is the latest sample that saw the writer
    /// empty, written or not, and a non-empty record carries it.
    #[test]
    fn a_marker_records_the_latest_instant_the_writer_was_empty() {
        let dir = temp_dir_for("drained");
        let mut mark = UnwrittenSealMark::in_dir(&dir);
        assert!(mark.sample(0, 1_000), "first sample always writes");
        assert!(
            !mark.sample(0, 1_040),
            "an unchanged count is not rewritten"
        );
        assert!(mark.sample(9, 1_041));
        match mark.read_previous() {
            PreviousUnwritten::Read(r) => {
                assert_eq!(r.unwritten, 9);
                assert_eq!(
                    r.drained_at_unix_secs,
                    Some(1_040),
                    "the unwritten empty sample at 1_040 is the latest drained instant"
                );
            }
            other => panic!("expected a marker, got {other:?}"),
        }
        assert!(mark.record_now(3, 1_050));
        match mark.read_previous() {
            PreviousUnwritten::Read(r) => assert_eq!(r.drained_at_unix_secs, Some(1_040)),
            other => panic!("expected a marker, got {other:?}"),
        }
        let mut fresh = UnwrittenSealMark::in_dir(&dir);
        assert!(fresh.record_now(5, 1_060));
        match fresh.read_previous() {
            PreviousUnwritten::Read(r) => assert_eq!(
                r.drained_at_unix_secs, None,
                "a process that never saw the writer empty cannot name an instant"
            ),
            other => panic!("expected a marker, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit PR31b-2: the shutdown finish names `now` when nothing was lost.
    #[test]
    fn the_shutdown_finish_is_drained_now_when_nothing_was_lost() {
        let dir = temp_dir_for("finish_drained");
        assert!(finish_unwritten_mark_at_shutdown(&dir, 0, true, 2_000));
        match UnwrittenSealMark::in_dir(&dir).read_previous() {
            PreviousUnwritten::Read(r) => {
                assert!(r.clean);
                assert_eq!(r.drained_at_unix_secs, Some(2_000));
            }
            other => panic!("expected a marker, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit PR31b-2: the previous marker is published once, first call wins.
    #[test]
    fn test_publish_previous_unwritten_stores_the_marker_once() {
        let first = PreviousUnwritten::Absent;
        let _ = publish_previous_unwritten(first);
        let stored = previous_unwritten().expect("published");
        assert!(!publish_previous_unwritten(PreviousUnwritten::Unreadable));
        assert_eq!(
            previous_unwritten(),
            Some(stored),
            "a second publish changes nothing"
        );
    }

    #[test]
    fn test_report_previous_unwritten_only_for_an_unclean_marker_holding_seals() {
        let unclean = |n| {
            PreviousUnwritten::Read(UnwrittenSealRecord {
                unwritten: n,
                clean: false,
                sampled_at_unix_secs: 100,
                drained_at_unix_secs: None,
            })
        };
        assert_eq!(report_previous_unwritten(PreviousUnwritten::Absent, 200), 0);
        assert_eq!(report_previous_unwritten(unclean(0), 200), 0);
        assert_eq!(report_previous_unwritten(unclean(7), 200), 7);
        assert_eq!(
            report_previous_unwritten(
                PreviousUnwritten::Read(UnwrittenSealRecord {
                    unwritten: 7,
                    clean: true,
                    sampled_at_unix_secs: 100,
                    drained_at_unix_secs: None,
                }),
                200
            ),
            0,
            "a clean shutdown's residue is reported by that shutdown, not again at boot"
        );
    }

    #[test]
    fn unwritten_seals_counts_channel_ring_and_escalation_queue() {
        let (spill, dlq) = temp_pair("unwritten-count");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 4);
        assert_eq!(runner.unwritten_seals(), 0);
        let tx = runner.sender();
        for i in 0..3u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_000_000 + i * 60, 100.0))
                .expect("queued");
        }
        assert_eq!(runner.unwritten_seals(), 3, "three in the channel");
        // One cycle moves the channel into the ring and drains up to 4 of it;
        // the test writer is disconnected, so the drained ones spill to disk.
        let _ = runner.run_one_cycle(1_716_000_000);
        assert_eq!(
            runner.unwritten_seals(),
            runner.ring_len(),
            "after a cycle only the ring can hold seals"
        );
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        sink.pending_count()
            .fetch_add(5, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            runner.unwritten_seals(),
            runner.ring_len() + 5,
            "the escalation queue's count is shared with the runner"
        );
        cleanup(&spill, &dlq);
    }

    /// Regression: 2026-10-11 (audit CONC-2) — the shutdown drain stopped on
    /// an empty ring while seals sat in the writer channel, and counted only
    /// the ring as residue, so those seals died with the runner reported as 0.
    #[test]
    fn test_regression_final_drain_residue_counts_the_channel_not_only_the_ring() {
        let (spill, dlq) = temp_pair("residue-channel");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 4);
        let tx = runner.sender();
        for i in 0..3u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_000_000 + i * 60, 100.0))
                .expect("queued");
        }
        // The shape a seal sent during the last cycle's flush leaves behind:
        // the ring is empty and the channel is not.
        assert_eq!(runner.ring_len(), 0);
        assert_eq!(
            final_drain_residue(&runner),
            3,
            "an empty ring is not a finished drain while the channel holds seals"
        );
        cleanup(&spill, &dlq);
    }

    /// Audit CONC-2: the shutdown drain takes what the channel holds and
    /// reports no residue once both are empty.
    #[tokio::test]
    async fn test_final_drain_does_not_stop_while_the_channel_holds_seals() {
        let (spill, dlq) = temp_pair("final-drain-channel");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 1);
        let tx = runner.sender();
        for i in 0..5u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_000_000 + i * 60, 100.0))
                .expect("queued");
        }
        let mut progress = SealWriterProgress::default();
        let outcome = final_drain(&mut runner, &mut progress);
        assert_eq!(
            outcome.submitted_from_mpsc, 5,
            "every queued seal was taken"
        );
        assert_eq!(
            outcome.final_residue,
            final_drain_residue(&runner),
            "the reported residue is the ring plus the channel at exit"
        );
        assert_eq!(runner.queued_seals(), 0, "nothing is left in the channel");
        cleanup(&spill, &dlq);
    }

    /// CONC-2 review (2026-10-11): a seal that reaches the channel after an
    /// idle cycle (a lane still sealing) is taken by the next cycle, not left
    /// as residue. Bite: with the old `if outcome.is_idle() { break; }` the
    /// first, idle cycle stops the drain and `final_residue` reads 1.
    #[tokio::test]
    async fn test_final_drain_takes_a_seal_sent_after_an_idle_cycle() {
        let (spill, dlq) = temp_pair("final-drain-late-seal");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 4);
        let tx = runner.sender();
        let mut progress = SealWriterProgress::default();
        let mut sent = false;
        let outcome = final_drain_with(&mut runner, &mut progress, |runner, cycle| {
            if cycle == 1 && !sent {
                assert_eq!(final_drain_residue(runner), 0, "the first cycle was idle");
                tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_000_000, 100.0))
                    .expect("queued");
                sent = true;
            }
        });
        assert!(sent, "the hook ran after the first cycle");
        assert_eq!(
            outcome.submitted_from_mpsc, 1,
            "the late seal was taken by a later cycle"
        );
        assert_eq!(outcome.final_residue, 0, "nothing is left in memory");
        assert_eq!(final_drain_residue(&runner), 0);
        cleanup(&spill, &dlq);
    }

    /// Audit CONC-2: a shutdown that did not see the whole tail written keeps
    /// the last instant the writer was really empty, so the next boot re-sends
    /// the candles sealed after it.
    #[test]
    fn test_finish_with_an_incomplete_tail_keeps_the_last_drained_instant() {
        let dir = temp_dir_for("finish_incomplete_tail");
        // A unique instant no other test stores: LAST_DRAINED is process-wide.
        const NOW: i64 = 7_777_777_001;
        LAST_DRAINED_UNIX_SECS.store(1_000, std::sync::atomic::Ordering::Release);
        assert!(finish_unwritten_mark_at_shutdown(&dir, 0, false, NOW));
        match UnwrittenSealMark::in_dir(&dir).read_previous() {
            PreviousUnwritten::Read(r) => {
                assert!(r.clean);
                assert_ne!(
                    r.drained_at_unix_secs,
                    Some(NOW),
                    "an incomplete tail must not name the shutdown instant as drained"
                );
                assert!(r.drained_at_unix_secs.is_some());
            }
            other => panic!("expected a marker, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit CONC-2: the final drain's residue reaches the marker as lost.
    #[test]
    fn test_finish_with_residue_counts_it_as_lost() {
        let dir = temp_dir_for("finish_residue");
        const NOW: i64 = 7_777_777_002;
        LAST_DRAINED_UNIX_SECS.store(1_000, std::sync::atomic::Ordering::Release);
        assert!(finish_unwritten_mark_at_shutdown(&dir, 4, true, NOW));
        match UnwrittenSealMark::in_dir(&dir).read_previous() {
            PreviousUnwritten::Read(r) => {
                assert_eq!(r.unwritten, 4);
                assert_ne!(r.drained_at_unix_secs, Some(NOW));
            }
            other => panic!("expected a marker, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: 2026-10-26 (audit PR L, L2) — the shutdown drain kept
    /// flushing after a failed flush, one failed cycle per `max_drain` seals,
    /// and checked its deadline only between cycles; against a hung database
    /// it outlived main's join. It now spills everything held after the
    /// first failed flush. Bites: without the switch this drain takes five
    /// flush cycles (10 seals, 2 per cycle), not two.
    #[tokio::test]
    async fn test_regression_final_drain_spills_the_rest_after_one_failed_flush() {
        let (spill, dlq) = temp_pair("final-drain-spill-after-fail");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 64, 64, 2);
        let tx = runner.sender();
        for i in 0..10u32 {
            tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700 + i * 60, 100.0))
                .expect("queued");
        }
        let mut progress = SealWriterProgress::default();
        let mut cycles = 0_u64;
        let outcome = final_drain_with(&mut runner, &mut progress, |_, n| cycles = n);
        assert_eq!(
            cycles, 2,
            "one failed flush cycle, then one cycle that spills the rest"
        );
        assert_eq!(outcome.final_residue, 0, "nothing is left in memory");
        assert_eq!(
            outcome.drain.rescued_to_spill + outcome.drain.rescued_to_dlq,
            10,
            "every seal reached the disk"
        );
        assert_eq!(
            outcome.drain.ring_seals_popped, 2,
            "only one flush was tried"
        );
        cleanup(&spill, &dlq);
    }

    /// Audit PR L, L2: what the writer notes is what main reads. The atomic is
    /// process-wide and every drain test in this crate stores to it, so the
    /// test stores a value no drain can hold and retries until it reads it
    /// back between two of their stores.
    #[test]
    fn test_last_writer_held_seals_reads_what_note_writer_held_seals_stored() {
        const SENTINEL: usize = usize::MAX - 7;
        let seen = (0..10_000).any(|_| {
            note_writer_held_seals(SENTINEL);
            last_writer_held_seals() == SENTINEL
        });
        assert!(seen, "the stored count must be the one read");
    }

    /// Regression: 2026-10-26 (audit PR L, L2) — when main's join timed out it
    /// finished the marker clean with a residue of 0, so the seals the writer
    /// still held were counted nowhere. Bites: the clean finish writes
    /// `clean=true, unwritten=3`, and the next boot reports 0.
    #[test]
    fn test_regression_finish_unwritten_mark_after_writer_timeout_keeps_it_not_clean() {
        let dir = temp_dir_for("finish_after_writer_timeout");
        const NOW: i64 = 7_777_777_003;
        assert!(finish_unwritten_mark_after_writer_timeout(&dir, 3, 12, NOW));
        let previous = UnwrittenSealMark::in_dir(&dir).read_previous();
        match previous {
            PreviousUnwritten::Read(r) => {
                assert!(!r.clean, "a writer main gave up on is not a clean shutdown");
                assert_eq!(
                    r.unwritten, 15,
                    "escalation queue plus what the writer held"
                );
            }
            other => panic!("expected a marker, got {other:?}"),
        }
        assert_eq!(
            report_previous_unwritten(previous, NOW + 60),
            15,
            "the next boot reports them as lost"
        );
        // The still-running writer cannot turn it back to clean.
        let mut mark = UnwrittenSealMark::in_dir(&dir);
        assert!(!mark.mark_clean(0, NOW + 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_clean_shutdown_rewrites_the_marker_and_the_next_boot_reports_nothing() {
        let (spill, dlq) = temp_pair("mark-clean");
        // Leave an unclean marker as a crashed process would.
        let mut crashed = UnwrittenSealMark::in_dir(&spill);
        assert!(crashed.sample(42, 1_000));
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_secs(10),
            cancel_rx,
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        // The loop claimed the marker at boot: it is this process's now.
        match UnwrittenSealMark::in_dir(&spill).read_previous() {
            PreviousUnwritten::Read(r) => {
                assert!(!r.clean);
                assert_eq!(r.unwritten, 0, "boot overwrote the crashed process's count");
            }
            other => panic!("expected the loop's own marker, got {other:?}"),
        }
        cancel_tx.send(true).expect("send");
        let _ = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        match UnwrittenSealMark::in_dir(&spill).read_previous() {
            PreviousUnwritten::Read(r) => assert!(r.clean, "a clean shutdown marks clean"),
            other => panic!("expected a clean marker, got {other:?}"),
        }
        cleanup(&spill, &dlq);
    }

    #[test]
    fn the_loop_reads_the_previous_marker_before_it_writes_its_own() {
        // Source-order ratchet over production code only: reversing these
        // lines would overwrite the crashed process's count before reading it.
        let src = include_str!("seal_writer_loop.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let body = prod
            .split("pub async fn run_seal_writer_loop(")
            .nth(1)
            .expect("loop fn");
        let read = body.find("mark.read_previous()").expect("reads the marker");
        let sample = body.find("mark.sample(").expect("claims the marker");
        let drain = body.find("runner.boot_drain()").expect("boot drain");
        assert!(read < sample && sample < drain);
        // Audit PR31b-1: each final-drain exit writes the count on cancel, then
        // drains, then updates the marker, in that order, and neither marks
        // the shutdown clean on its own.
        assert_eq!(
            body.matches("mark_after_final_drain(&runner, &mut mark)")
                .count(),
            2,
            "both final-drain exits update the marker"
        );
        assert!(!body.contains("mark.mark_clean("));
        for exit in body
            .split("record_unwritten_on_cancel(&runner, &mut mark);")
            .skip(1)
        {
            let drain = exit.find("final_drain(&mut runner").expect("drains");
            let update = exit
                .find("mark_after_final_drain(&runner, &mut mark)")
                .expect("updates");
            assert!(drain < update, "the marker is updated after the drain");
        }
        assert_eq!(
            body.matches("record_unwritten_on_cancel(&runner, &mut mark);")
                .count(),
            2,
            "both final-drain exits record the count before draining"
        );
    }

    #[test]
    fn test_seal_loop_counters_pre_resolves_once_and_emits_all_cycle_and_replay_series() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Rec {
            registrations: AtomicU64,
            counts: Arc<Mutex<HashMap<(String, Option<String>), u64>>>,
        }
        struct Handle {
            counts: Arc<Mutex<HashMap<(String, Option<String>), u64>>>,
            key: (String, Option<String>),
        }
        impl metrics::CounterFn for Handle {
            fn increment(&self, value: u64) {
                let mut m = self
                    .counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *m.entry(self.key.clone()).or_insert(0) += value;
            }
            fn absolute(&self, value: u64) {
                let mut m = self
                    .counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                m.insert(self.key.clone(), value);
            }
        }
        impl metrics::Recorder for Rec {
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
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                self.registrations.fetch_add(1, Ordering::Relaxed);
                let kind = key
                    .labels()
                    .find(|l| l.key() == "kind")
                    .map(|l| l.value().to_owned());
                metrics::Counter::from_arc(Arc::new(Handle {
                    counts: Arc::clone(&self.counts),
                    key: (key.name().to_owned(), kind),
                }))
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let rec = Rec::default();
        let counters = metrics::with_local_recorder(&rec, SealLoopCounters::new);
        let init_regs = rec.registrations.load(Ordering::Relaxed);
        assert_eq!(
            init_regs,
            8 + SEAL_REPLAY_KINDS.len() as u64,
            "all 8 cycle handles + 7 replay handles must resolve once upfront"
        );

        let good = CycleOutcome {
            submitted_from_mpsc: 5,
            mpsc_submit_buffered: 5,
            drain: crate::seal_writer_task::DrainOutcome {
                ring_seals_popped: 5,
                flushed_ok: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let bad = CycleOutcome {
            submitted_from_mpsc: 4,
            mpsc_submit_spilled: 1,
            mpsc_submit_dlq: 2,
            mpsc_submit_dropped: 1,
            mpsc_submit_dropped_below_floor: 1,
            drain: crate::seal_writer_task::DrainOutcome {
                ring_seals_popped: 3,
                flushed_ok: false,
                rescued_to_spill: 2,
                rescued_to_dlq: 1,
                rescued_dropped: 2,
                rescued_dropped_below_floor: 1,
            },
            ..Default::default()
        };
        let replay = ReplayOutcome {
            files_staged: 1,
            seals_reingested: 10,
            records_skipped: 2,
            files_archived: 3,
            flush_failed: true,
            files_parked: 4,
            files_rewound: 5,
        };

        metrics::with_local_recorder(&rec, || {
            counters.record_cycle_observability(&good, 0);
            counters.record_cycle_observability(&bad, bad.seals_dropped() as u64);
            record_replay_observability(&counters, &replay);
            record_replay_observability(&counters, &ReplayOutcome::default());
        });

        assert_eq!(
            rec.registrations.load(Ordering::Relaxed),
            init_regs,
            "active 100 ms cycles must perform zero metric registry lookups"
        );

        let snap = rec
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for (metric, kind, expected) in [
            ("tv_seal_writer_drain_total", Some("submitted"), 9u64),
            ("tv_seal_writer_drain_total", Some("flushed_rows"), 5),
            ("tv_seal_writer_drain_total", Some("flush_failed"), 1),
            ("tv_seal_writer_drain_total", Some("rescued_spill"), 3),
            ("tv_seal_writer_drain_total", Some("rescued_dlq"), 3),
            ("tv_seal_writer_drain_total", Some("dropped"), 3),
            ("tv_seal_writer_drain_dropped_total", None, 3),
            ("tv_seal_writer_drain_total", Some("dropped_below_floor"), 2),
            (SEAL_REPLAY_COUNTER, Some("files_staged"), 1),
            (SEAL_REPLAY_COUNTER, Some("reingested"), 10),
            (SEAL_REPLAY_COUNTER, Some("skipped"), 2),
            (SEAL_REPLAY_COUNTER, Some("files_archived"), 3),
            (SEAL_REPLAY_COUNTER, Some("flush_failed"), 1),
            (SEAL_REPLAY_COUNTER, Some("files_parked"), 4),
            (SEAL_REPLAY_COUNTER, Some("files_rewound"), 5),
        ] {
            assert_eq!(
                snap.get(&(metric.to_owned(), kind.map(str::to_owned)))
                    .copied(),
                Some(expected),
                "series {metric} kind={kind:?} mismatch: {snap:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_cycle_with_replay_skips_block_in_place_when_idle_or_paced() {
        let (spill, dlq) = temp_pair("skip-block-in-place");
        let mut runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let tx = runner.sender();
        let mut mark = UnwrittenSealMark::in_dir(&spill);
        let now = 1_790_000_000i64;

        // First tick writes initial marker (last_written was None) -> blocking.
        let mut blocking_calls = 0usize;
        let (cycle, replay, unwritten) =
            run_cycle_with_replay_counted(&mut runner, &mut mark, now, &mut blocking_calls);
        assert!(cycle.is_idle() && replay.is_idle() && unwritten == 0);
        assert_eq!(
            blocking_calls, 1,
            "first marker write must use block_in_place"
        );

        // Subsequent idle ticks with unchanged marker (0) -> ZERO block_in_place calls.
        blocking_calls = 0;
        for step in 0..5 {
            let (c, r, u) = run_cycle_with_replay_counted(
                &mut runner,
                &mut mark,
                now + step,
                &mut blocking_calls,
            );
            assert!(c.is_idle() && r.is_idle() && u == 0);
        }
        assert_eq!(
            blocking_calls, 0,
            "idle ticks with unchanged marker must never call block_in_place"
        );

        // Send a seal at `now + 10`: flush IS due (new second) -> must call block_in_place.
        let t1 = now + 10;
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0))
            .expect("send");
        blocking_calls = 0;
        let (c, _, _) =
            run_cycle_with_replay_counted(&mut runner, &mut mark, t1, &mut blocking_calls);
        assert_eq!(c.submitted_from_mpsc, 1);
        assert_eq!(c.drain.ring_seals_popped, 1);
        assert_eq!(
            blocking_calls, 1,
            "flush-due cycle with queued seal must call block_in_place"
        );

        // Same second `t1`, send 2 seals (< ring_capacity - 1): marker was
        // just written at `now` so wait — unwritten changes 0 -> 2 at `t1` (> 1s
        // since `now`), so the FIRST paced tick writes the marker once!
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_760, 101.0))
            .expect("send");
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_820, 102.0))
            .expect("send");
        blocking_calls = 0;
        let (c, _, u) =
            run_cycle_with_replay_counted(&mut runner, &mut mark, t1, &mut blocking_calls);
        assert_eq!(c.submitted_from_mpsc, 2);
        assert_eq!(c.drain.ring_seals_popped, 0, "paced hold");
        assert_eq!(u, 2);
        assert_eq!(
            blocking_calls, 1,
            "marker change past 1s throttle writes inside block_in_place"
        );

        // Next paced ticks in the SAME second `t1`: marker is throttled within
        // 1 s AND flush is paced -> ZERO block_in_place calls!
        tx.try_send(mk_seal(13, 0, TfIndex::M1, 1_716_023_880, 103.0))
            .expect("send");
        blocking_calls = 0;
        let (c, r, u) =
            run_cycle_with_replay_counted(&mut runner, &mut mark, t1, &mut blocking_calls);
        assert_eq!(c.submitted_from_mpsc, 1);
        assert_eq!(c.drain.ring_seals_popped, 0, "still held in same second");
        assert!(r.is_idle());
        assert_eq!(u, 3);
        assert_eq!(
            blocking_calls, 0,
            "same-second paced hold with throttled marker must skip block_in_place"
        );

        // Next second `t1 + 1` with 3 seals in ring -> flush IS due -> block_in_place!
        blocking_calls = 0;
        let (c, _, _) =
            run_cycle_with_replay_counted(&mut runner, &mut mark, t1 + 1, &mut blocking_calls);
        assert_eq!(c.drain.ring_seals_popped, 3);
        assert_eq!(
            blocking_calls, 1,
            "next-second flush must enter block_in_place"
        );

        cleanup(&spill, &dlq);
    }
}

/// Audit PR31b-1: the crash marker covers the escalation queue, which drains
/// after the writer, and a shutdown that already paged its loss is not paged
/// again at the next boot.
#[cfg(test)]
mod pr31b1_tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_pair(name: &str) -> (PathBuf, PathBuf) {
        let mut base = std::env::temp_dir();
        base.push(format!("tickvault-pr31b1-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let spill = base.join("spill");
        let dlq = base.join("dlq");
        std::fs::create_dir_all(&spill).expect("spill dir");
        std::fs::create_dir_all(&dlq).expect("dlq dir");
        (spill, dlq)
    }

    fn cleanup(spill: &std::path::Path) {
        if let Some(base) = spill.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }

    fn read(dir: &std::path::Path) -> UnwrittenSealRecord {
        match UnwrittenSealMark::in_dir(dir).read_previous() {
            PreviousUnwritten::Read(record) => record,
            other => panic!("expected a marker, got {other:?}"),
        }
    }

    #[test]
    fn test_record_now_writes_not_clean_without_the_throttle() {
        let (spill, _dlq) = temp_pair("record-now");
        let mut mark = UnwrittenSealMark::in_dir(&spill);
        assert!(mark.sample(3, 1_000));
        assert!(!mark.sample(9, 1_000), "a sample in the same second waits");
        assert!(mark.record_now(9, 1_000), "record_now does not wait");
        let record = read(&spill);
        assert_eq!(record.unwritten, 9);
        assert!(!record.clean);
        cleanup(&spill);
    }

    #[test]
    fn test_finish_unwritten_mark_at_shutdown_marks_clean_and_blocks_later_writes() {
        let (spill, _dlq) = temp_pair("finish");
        let mut writer_mark = UnwrittenSealMark::in_dir(&spill);
        assert!(writer_mark.record_now(250_000, 1_000));
        assert!(finish_unwritten_mark_at_shutdown(&spill, 7, true, 1_010));
        let record = read(&spill);
        assert!(record.clean);
        assert_eq!(record.unwritten, 7, "the count main already paged");
        // A writer that overran its budget finishes later: it must not turn
        // the marker back to not clean, or the next boot pages it again.
        assert!(!writer_mark.record_now(12, 1_020));
        assert!(!writer_mark.sample(13, 1_030));
        assert!(read(&spill).clean);
        assert_eq!(
            report_previous_unwritten(PreviousUnwritten::Read(read(&spill)), 1_040),
            0,
            "the next boot reports nothing"
        );
        // A second finish is harmless.
        assert!(finish_unwritten_mark_at_shutdown(&spill, 7, true, 1_050));
        cleanup(&spill);
    }

    #[test]
    fn finishing_one_marker_leaves_another_directory_writable() {
        let (finished, _dlq) = temp_pair("finish-one");
        let (other, _dlq2) = temp_pair("finish-other");
        assert!(finish_unwritten_mark_at_shutdown(&finished, 0, true, 1_000));
        let mut mark = UnwrittenSealMark::in_dir(&other);
        assert!(mark.record_now(4, 1_000));
        assert_eq!(read(&other).unwritten, 4);
        cleanup(&finished);
        cleanup(&other);
    }

    #[test]
    fn a_failed_finish_returns_false() {
        let mut dir = std::env::temp_dir();
        dir.push(format!("tickvault-pr31b1-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!finish_unwritten_mark_at_shutdown(&dir, 0, true, 1_000));
    }

    #[tokio::test]
    async fn a_final_drain_that_leaves_the_escalation_queue_holding_seals_is_not_clean() {
        let (spill, dlq) = temp_pair("escalation-held");
        let runner = SealWriterRunner::for_test(spill.clone(), dlq.clone(), 16, 16, 16);
        let mut overflow = runner.overflow();
        let sink = overflow.split_escalation_offload();
        sink.pending_count()
            .fetch_add(250, std::sync::atomic::Ordering::Relaxed);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(run_seal_writer_loop(
            runner,
            Duration::from_secs(10),
            cancel_rx,
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_tx.send(true).expect("send");
        let _ = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("timeout")
            .expect("panic");
        let record = read(&spill);
        assert!(
            !record.clean,
            "a kill while the escalation queue drains must be reported at the next boot"
        );
        assert_eq!(record.unwritten, 250);
        // Main then finishes the shutdown once the escalation step is over.
        assert!(finish_unwritten_mark_at_shutdown(
            &spill,
            0,
            true,
            utc_now_secs()
        ));
        assert!(read(&spill).clean);
        drop(sink);
        cleanup(&spill);
    }

    /// Plan item 51d: the drained second is published with Release and read
    /// with Acquire, and reads `None` until the writer first drained.
    #[test]
    fn test_last_seal_drained_unix_secs_is_released_and_none_until_drained() {
        let src = include_str!("seal_writer_loop.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(prod.contains(
            "LAST_DRAINED_UNIX_SECS.store(now_unix_secs, std::sync::atomic::Ordering::Release)"
        ));
        assert!(!prod.contains(
            "LAST_DRAINED_UNIX_SECS.store(now_unix_secs, std::sync::atomic::Ordering::Relaxed)"
        ));
        let getter = prod
            .split("pub fn last_seal_drained_unix_secs(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap_or("");
        assert!(getter.contains("Ordering::Acquire"));
        assert!(getter.contains("(last != i64::MIN).then_some(last)"));
        assert!(
            prod.contains("AtomicI64 =\n    std::sync::atomic::AtomicI64::new(i64::MIN);")
                || prod.contains("AtomicI64::new(i64::MIN)")
        );
    }
}
