//! Wave 6 Sub-PR #1 item 1.2f.3 — sealed-candle writer-task drain logic.
//!
//! The COLD-PATH consumer that drains the [`SealAbsorptionPipeline`]
//! ring, batches into the [`ShadowCandleWriter`] ILP buffer, attempts
//! a flush, and on flush failure rescues the in-flight seals via
//! [`SealAbsorptionPipeline::rescue_in_flight`] (escalating to disk
//! spill → NDJSON DLQ → `Dropped`).
//!
//! ## Why a sync `drain_once` and not a tokio task here
//!
//! Per Wave-6 plan Item 1.2f.3 — the SLICE that lands the actual
//! `tokio::spawn` loop + interval timer + cancellation token is item
//! 1.2f.4. THIS slice ships the pure synchronous drain function so
//! the rescue cascade is testable end-to-end without spinning up a
//! tokio runtime + async test harness.
//!
//! The eventual tokio loop in 1.2f.4 will be a thin shell that:
//! ```ignore
//! loop {
//!     tokio::time::sleep(SEAL_DRAIN_INTERVAL).await;
//!     let outcome = drain_once(&mut pipeline, &mut writer, MAX_DRAIN, now_unix_secs());
//!     // … emit Prom counters per outcome.field …
//! }
//! ```
//!
//! ## What this slice ships
//!
//! - [`DrainOutcome`] — counts every outcome category for one drain
//!   cycle (idle, flushed, rescued-to-spill, rescued-to-dlq,
//!   rescued-dropped). Maps 1:1 to the future
//!   `tv_seal_writer_drain_total{kind=...}` Prometheus counter.
//! - [`drain_once`] — the function itself (sync, single drain cycle).
//! - 11 unit tests covering: idle path; bounded drain
//!   (`max_drain` cap); flush-fail-rescue-to-spill (full cascade
//!   verified by inspecting the spill file); flush-fail-rescue-to-dlq
//!   (spill blocked → DLQ catches); flush-fail-rescue-dropped (both
//!   blocked → caller-must-fire AGGREGATOR-DROP-01); ring drained to
//!   zero on rescue (no FIFO inversion); pending_count semantics on
//!   rescue.
//!
//! ## Hot-path safety
//!
//! `drain_once` is COLD path (writer task only). It is allowed to
//! allocate (`Vec::with_capacity(max_drain)` rescue buffer) — the
//! hot-path zero-alloc rule applies to `MultiTfAggregator::consume_tick`
//! and below, NOT to the storage drain task.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use tracing::{error, info, warn};

use tickvault_common::error_code::ErrorCode;
use tickvault_trading::candles::BufferedSeal;

use crate::archive_quiesce::{
    ArchiveQuiesce, COPY_CLAIM_POLL, QuiesceWriter, note_quiesce_held, replay_quiesce_wait,
};
use crate::candle_sink_view::CandleSinkReading;
use crate::seal_absorption::{
    RESCUE_BATCH_MAX_SEALS, RescueBatchOutcome, SealAbsorptionPipeline, SubmitOutcome,
};
use crate::seal_dlq::SealDlqRecord;
use crate::seal_spill::{
    SEAL_BOOT_WRITTEN_CAPACITY, SEAL_SPILL_FORMAT_VERSION, SEAL_SPILL_RECORD_SIZE, SerializedSeal,
    SpillRecordRead, decode_spill_record, seal_spill_version_is_readable,
};
use crate::seal_spill_ledger::BootWritten;
use crate::shadow_candle_writer::ShadowCandleWriter;

/// Outcome counters for one [`drain_once`] cycle. Maps 1:1 to the
/// future `tv_seal_writer_drain_total{kind="ring_pop"|"flushed"|...}`
/// Prometheus counter labels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DrainOutcome {
    /// Number of seals popped from the ring this cycle.
    /// `0` means the ring was empty (idle path).
    pub ring_seals_popped: usize,
    /// `true` if the ILP `flush()` returned `Ok(())` and the popped
    /// seals are now committed to QuestDB.
    pub flushed_ok: bool,
    /// On flush failure: how many of the in-flight seals landed in
    /// the disk spill tier (binary fixed-record file).
    pub rescued_to_spill: usize,
    /// On flush failure: how many landed in the NDJSON DLQ tier
    /// (because spill was full / failed).
    pub rescued_to_dlq: usize,
    /// On flush failure: how many were truly dropped (all 3 tiers
    /// failed). Caller MUST fire
    /// `error!(code = ErrorCode::AggregatorDrop01.code_str(), …)`
    /// per the AGGREGATOR-DROP-01 runbook for each.
    pub rescued_dropped: usize,
    /// Of `rescued_dropped`, how many were refused at the seal disk floor
    /// (`SubmitOutcome::DroppedBelowFloor`) rather than lost to two failed
    /// writes (deep audit DA-14). A SUBSET, so the dropped total and its page
    /// are unchanged; this says why.
    pub rescued_dropped_below_floor: usize,
}

impl DrainOutcome {
    /// `true` if no seals were popped (the ring was empty).
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.ring_seals_popped == 0
    }

    /// Folds another cycle's outcome into this one, for callers that run
    /// several cycles and must report the TOTAL rather than the last.
    ///
    /// `flushed_ok` is `AND`ed, not `OR`ed: across a multi-cycle drain the
    /// honest reading of "did the data reach QuestDB" is *every* flush
    /// succeeded. `OR` would let one good cycle mask a failing one, which is
    /// the false-OK this codebase keeps having to remove.
    ///
    /// # Complexity
    /// O(1) — six saturating adds and a boolean.
    pub const fn accumulate(&mut self, other: &Self) {
        self.ring_seals_popped = self
            .ring_seals_popped
            .saturating_add(other.ring_seals_popped);
        self.flushed_ok = self.flushed_ok && other.flushed_ok;
        self.rescued_to_spill = self.rescued_to_spill.saturating_add(other.rescued_to_spill);
        self.rescued_to_dlq = self.rescued_to_dlq.saturating_add(other.rescued_to_dlq);
        self.rescued_dropped = self.rescued_dropped.saturating_add(other.rescued_dropped);
        self.rescued_dropped_below_floor = self
            .rescued_dropped_below_floor
            .saturating_add(other.rescued_dropped_below_floor);
    }

    /// `true` if any seals were rescued to spill / DLQ / dropped
    /// because flush failed.
    #[must_use]
    pub const fn has_rescues(&self) -> bool {
        self.rescued_to_spill > 0 || self.rescued_to_dlq > 0 || self.rescued_dropped > 0
    }
}

/// Drain up to `max_drain` seals from the [`SealAbsorptionPipeline`]
/// ring, batch them into the [`ShadowCandleWriter`] ILP buffer,
/// attempt a flush, and on flush failure rescue the in-flight seals
/// down the spill → DLQ → drop cascade.
///
/// Single drain cycle — caller is responsible for calling this in a
/// loop on whatever cadence is appropriate (the future tokio task in
/// item 1.2f.4 sleeps `SEAL_DRAIN_INTERVAL` between cycles).
///
/// Allocates one rescue buffer of up to `max_drain` seals per call. The
/// live runner calls [`drain_once_reusing`] with a buffer it keeps. Once
/// that buffer covers the batch, scratch reuse allocates nothing; larger
/// batches can grow it. This form is for tests and one-off callers.
///
/// **No FIFO inversion on rescue.** Popped seals are NOT pushed back
/// into the ring (which would put them at the BACK and invert
/// drain order). Instead they go straight to disk spill via
/// [`SealAbsorptionPipeline::rescue_in_flight`].
///
/// `now_unix_secs` is the UTC unix timestamp passed by the caller
/// per locked decision **L-H7** — never `Utc::now()` here.
pub fn drain_once(
    pipeline: &mut SealAbsorptionPipeline,
    writer: &mut ShadowCandleWriter,
    max_drain: usize,
    now_unix_secs: i64,
) -> DrainOutcome {
    let mut popped = Vec::new();
    drain_once_reusing(pipeline, writer, max_drain, now_unix_secs, &mut popped)
}

/// [`drain_once`] with a caller-owned rescue buffer, cleared on entry and
/// on return, whose capacity is kept across calls.
///
/// # Why (owner directive 2026-10-30: per-seal work under 1 µs, no
/// allocation per seal)
/// `drain_once` reserved a fresh buffer every flush: up to
/// `max_drain` (16,384) seals of ~176 bytes, about 2.9 MB. Anything past
/// the allocator's mmap threshold (128 KiB, ~740 seals) was a fresh
/// mapping per flush, so every page of it faulted in on first write and
/// was unmapped again at return. The runner keeps one buffer; after the
/// largest batch it has seen, the live cycle allocates nothing here.
///
/// # Complexity
/// O(seals popped). SPACE: the buffer keeps the capacity of the largest
/// batch drained, at most `max_drain` seals (~2.9 MB at 16,384; growth uses
/// `reserve_exact`, never doubling), for the life of the runner.
pub fn drain_once_reusing(
    pipeline: &mut SealAbsorptionPipeline,
    writer: &mut ShadowCandleWriter,
    max_drain: usize,
    now_unix_secs: i64,
    popped: &mut Vec<BufferedSeal>,
) -> DrainOutcome {
    let wm = crate::wal_applied_watermark::applied_watermark();
    drain_once_reading(pipeline, writer, max_drain, now_unix_secs, popped, || {
        wm.candle_sink()
    })
}

/// [`drain_once_reusing`] with the watcher's verdict on the candle tables read
/// through `candle_sink`, so a test can drive it.
fn drain_once_reading(
    pipeline: &mut SealAbsorptionPipeline,
    writer: &mut ShadowCandleWriter,
    max_drain: usize,
    now_unix_secs: i64,
    popped: &mut Vec<BufferedSeal>,
    candle_sink: impl Fn() -> CandleSinkReading,
) -> DrainOutcome {
    let mut outcome = DrainOutcome::default();
    popped.clear();

    // Idle short-circuit.
    if pipeline.ring_len() == 0 || max_drain == 0 {
        return outcome;
    }

    // Pop up to max_drain seals into the rescue buffer. We pop FIRST
    // (so the ring is drained), THEN attempt flush. If flush fails,
    // every popped seal cascades to spill/DLQ/drop — they do NOT
    // re-enter the ring (would invert FIFO).
    // Sized to what is ACTUALLY waiting, not to the cap. With the cap at
    // 1,024 this distinction did not matter; at 16,384 a mostly-empty ring
    // would otherwise reserve ~2.4 MB ten times a second for a handful of
    // seals. `ring_len` is the real bound on how many `pop_oldest` can yield
    // this cycle, and the `.min` keeps the reservation exact in both
    // directions — no over-reserve when idle, no re-alloc when saturated.
    // `reserve_exact` on a cleared buffer that already holds this capacity
    // is a compare, no allocation; when it must grow it grows to exactly
    // the request (never the doubling `reserve` would take), so the kept
    // buffer never exceeds `max_drain` seals.
    popped.reserve_exact(max_drain.min(pipeline.ring_len()));
    while popped.len() < max_drain {
        match pipeline.pop_oldest() {
            Some(seal) => {
                if let Err(append_err) = writer.append_seal(&seal) {
                    // ILP buffer-fill error (extremely rare — column
                    // type / table-name issue). Rescue this one
                    // immediately and stop draining further.
                    // Finding S3: seal-time ILP append failure is a
                    // persist failure — logged at `error!` with the
                    // AGGREGATOR-SEAL-01 code per
                    // `error_level_meta_guard.rs` Rule 5.
                    error!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        ?append_err,
                        security_id = seal.security_id,
                        "candle append_seal failed — rescuing in-flight"
                    );
                    rescue_one(pipeline, &mut outcome, seal, now_unix_secs);
                    break;
                }
                popped.push(seal);
            }
            None => break, // ring exhausted
        }
    }

    outcome.ring_seals_popped = popped.len();

    // CAP SATURATION — the signal whose absence let a live ceiling hide.
    //
    // Added 2026-08-20. On the prod box the drain sat at EXACTLY
    // `cycles × max_drain` for hours while 61% of sealed candles went to
    // disk, and every counter that existed looked reasonable: seals were
    // submitted, rows were written, `flush_failures` was 0, `dropped` was 0.
    // The only way to see it was to notice that `rows_written` was an exact
    // multiple of 1024 — arithmetic nobody runs on a dashboard.
    //
    // A cap that binds is a different condition from a cap that fits, and
    // until now they produced identical telemetry. This one says which:
    // non-zero means the ring had MORE waiting than we were allowed to take,
    // so the overflow went to spill because of a CONSTANT, not because the
    // database refused it. `flush_failures` stays the signal for the database
    // genuinely being unable to keep up; these two must never be confused,
    // because they have opposite fixes.
    if outcome.ring_seals_popped == max_drain && pipeline.ring_len() > 0 {
        pipeline
            .drain_cap_saturated
            .get_or_insert_with(|| metrics::counter!("tv_seal_drain_cap_saturated_total"))
            .increment(1);
    }

    // Idle if nothing landed in the writer (ring was racing-empty by
    // the time we started, or every append failed).
    if outcome.ring_seals_popped == 0 {
        return outcome;
    }

    // Attempt the flush. On success: drop the rescue buffer (all
    // committed). On failure: cascade EVERY popped seal through the
    // rescue path.
    // Refused rows return Ok from append without entering the ILP buffer;
    // their empty flush also returns Ok without making an HTTP request.
    // Only a nonempty successful send can rearm the failure episodes.
    let had_pending_rows = writer.pending_count() > 0;
    //
    // 2026-12-24: a suspect candle table no longer stops the send. Until then
    // any lagging table, or one failed health check, sent every candle to the
    // disk only. Now the rows go to QuestDB AND to the spill (the table key
    // makes the later replay harmless), and only the candle tables' own state
    // counts. One exception: once a send has failed in an episode that is more
    // than lag, the seals go straight to the disk for five minutes, so a frozen
    // database does not cost a full time-out every cycle; then one more send is
    // tried. The next clean probe ends it at once.
    let before = candle_sink();
    if before.suspect
        && !before.lag_only
        && pipeline
            .candle_episode
            .flush_failed(before.episodes, now_unix_secs)
    {
        writer.discard_pending();
        let batch = pipeline.rescue_in_flight_batch(popped, now_unix_secs);
        add_batch(&mut outcome, &batch);
        return outcome;
    }
    match writer.flush() {
        Ok(()) => {
            let after = candle_sink();
            if before.suspect
                || after.suspect
                || after.episodes != before.episodes
                || after.unsafe_episodes != before.unsafe_episodes
            {
                // Wave-27 (DA-13b): QuestDB suspect around the flush — HTTP 204
                // is not proof of WAL application. Keep the popped seals on
                // disk too (DEDUP UPSERT makes replay idempotent) and
                // skip note_clean_flush / note_live_commits.
                let lag_only = after.lag_only
                    && (before.lag_only || !before.suspect)
                    && after.unsafe_episodes == before.unsafe_episodes;
                if pipeline.candle_episode.first_log(after.episodes) {
                    warn!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        source = "candle_tables_suspect",
                        lag_only,
                        "a candle table is behind, stopped or unreadable: candles still go to \
                         QuestDB, and a second copy stays on disk until the check is clean \
                         (the WAL-SUSPEND-01 line names the table)"
                    );
                }
                let copy_bytes = u64::try_from(popped.len().saturating_mul(SEAL_SPILL_RECORD_SIZE))
                    .unwrap_or(u64::MAX);
                if lag_only && !pipeline.has_room_to_escalate(copy_bytes, now_unix_secs) {
                    // Lag alone means QuestDB holds these rows in its own log.
                    // With no room for the second copy they are late, not lost.
                    // A bar the spill already holds an older copy of still gets
                    // its fuller one there (128 bytes each), or a later replay
                    // would put the older one back over it.
                    pipeline.note_live_commits(popped.as_slice(), now_unix_secs);
                    popped.clear();
                    return outcome;
                }
                let mut batch = pipeline.rescue_in_flight_batch(popped, now_unix_secs);
                if lag_only {
                    batch.dropped = 0;
                    batch.dropped_below_floor = 0;
                }
                add_batch(&mut outcome, &batch);
                return outcome;
            }
            outcome.flushed_ok = true;
            // This is HTTP acceptance, not proof of WAL application or of
            // recovery of the failed spill/DLQ disk tier.
            if had_pending_rows {
                pipeline.note_clean_flush();
                crate::candle_save_delay::record_candle_save_delay(
                    popped.as_slice(),
                    now_unix_secs,
                );
            }
            // Audit PR41a: an amended bar committed live while its original
            // waits in the spill. Append the fuller copy behind it, so no
            // replay ends on the original.
            pipeline.note_live_commits(popped.as_slice(), now_unix_secs);
            popped.clear();
        }
        Err(flush_err) => {
            pipeline
                .candle_episode
                .note_flush_failed(candle_sink().episodes, now_unix_secs);
            // Finding S3: seal-time ILP flush failure is a persist
            // failure — logged at `error!` with the AGGREGATOR-SEAL-01
            // code per `error_level_meta_guard.rs` Rule 5.
            //
            // Audit PR31a: a refusal because the candle tables are not yet
            // keyed was already logged once, coded, by the writer; repeating
            // it here would be a coded `error!` every 100 ms until the ensure
            // succeeds. The seals take the same rescue path below.
            if flush_err.is::<crate::shadow_candle_writer::CandleTablesNotKeyed>() {
                tracing::debug!(
                    count = popped.len(),
                    "candle flush refused (tables not yet keyed) — rescuing to spill"
                );
            } else {
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?flush_err,
                    count = popped.len(),
                    "candle flush failed — rescuing in-flight seals to spill/DLQ"
                );
            }
            // Plan item US1-C: one spill write for the whole run, not one per
            // seal (same records, same tiers, same counts).
            let batch = pipeline.rescue_in_flight_batch(popped, now_unix_secs);
            add_batch(&mut outcome, &batch);
            // Poison-buffer recovery (2026-07-06 hostile-review fix): the
            // popped seals are now durably parked in spill/DLQ (or counted as
            // Dropped — AGGREGATOR-DROP-01 fires at the loop), so the writer's
            // retained ILP buffer is redundant AND toxic:
            // - a server-REJECTED (non-connection) row would otherwise replay
            //   on EVERY later flush, permanently killing candle persistence
            //   for the session, and
            // - during a sustained connection outage the buffer would grow
            //   without bound (each cycle appends more already-rescued rows)
            //   until the questdb-rs 100 MiB max_buf_size wedges every flush
            //   with a pre-transport error — forever, even after recovery.
            // Discard so the next cycle starts clean; DEDUP keys absorb any
            // partially-committed rows if the failure raced a server commit.
            writer.discard_pending();
        }
    }

    outcome
}

/// Walks one in-flight seal through the rescue cascade and updates
/// the `DrainOutcome` counters.
fn rescue_one(
    pipeline: &SealAbsorptionPipeline,
    outcome: &mut DrainOutcome,
    seal: BufferedSeal,
    now_unix_secs: i64,
) {
    match pipeline.rescue_in_flight(seal, now_unix_secs) {
        SubmitOutcome::Spilled => outcome.rescued_to_spill += 1,
        SubmitOutcome::DlqWritten => outcome.rescued_to_dlq += 1,
        SubmitOutcome::Dropped(_) => outcome.rescued_dropped += 1,
        SubmitOutcome::DroppedBelowFloor(_) => {
            outcome.rescued_dropped += 1;
            outcome.rescued_dropped_below_floor += 1;
        }
        // SubmitOutcome::Buffered cannot occur via rescue_in_flight
        // (it skips the ring). If it ever does, treat as a logic
        // bug and surface for triage; for now we count nothing.
        SubmitOutcome::Buffered => {}
    }
}

/// Send every seal the ring holds down the rescue cascade (spill, then DLQ,
/// then a counted drop), oldest first, with no flush (audit PR L, L2). The
/// shutdown drain uses it once a flush has failed, so a dead database costs
/// one failed cycle, not one per `max_drain` seals.
///
/// `ring_seals_popped` stays 0 and `flushed_ok` false: nothing was handed to
/// the writer. Cold path. O(ring), no allocation beyond the spill's own.
pub fn rescue_ring(pipeline: &mut SealAbsorptionPipeline, now_unix_secs: i64) -> DrainOutcome {
    let mut outcome = DrainOutcome::default();
    // Plan item US1-C: chunks of at most RESCUE_BATCH_MAX_SEALS, one spill
    // write each, through a buffer the pipeline keeps (allocated on the first
    // rescue, then reused).
    let mut chunk = pipeline.take_rescue_chunk();
    loop {
        while chunk.len() < RESCUE_BATCH_MAX_SEALS {
            match pipeline.pop_oldest() {
                Some(seal) => chunk.push(seal),
                None => break,
            }
        }
        if chunk.is_empty() {
            break;
        }
        let batch = pipeline.rescue_in_flight_batch(&mut chunk, now_unix_secs);
        add_batch(&mut outcome, &batch);
    }
    pipeline.return_rescue_chunk(chunk);
    outcome
}

/// Adds a batch rescue result to the cycle counters, exactly as [`rescue_one`]
/// counts each seal.
fn add_batch(outcome: &mut DrainOutcome, batch: &RescueBatchOutcome) {
    outcome.rescued_to_spill += batch.spilled;
    outcome.rescued_to_dlq += batch.dlq_written;
    outcome.rescued_dropped += batch.dropped;
    outcome.rescued_dropped_below_floor += batch.dropped_below_floor;
}

// ---------------------------------------------------------------------------
// Boot-time recovery drain (2026-08-11 — closes the silent-loss gap)
// ---------------------------------------------------------------------------
//
// ## The gap this closes
//
// `drain_once` above rescues sealed candles to `SealSpillWriter` /
// `SealDlqWriter` whenever the ILP flush fails. Both writers have always
// carried a `read_all` + `clear_*_for_date` pair, and both doc-comments say
// "the caller (writer task) deletes the spill file after `read_all` is fully
// replayed". **That caller never existed.** Verified 2026-08-11: every
// `read_all` call site in `crates/*/src` sits inside its own file's
// `#[cfg(test)] mod tests` block, and no crate outside `storage` references
// the spill/DLQ types at all. So every candle rescued during a QuestDB outage
// landed in a file that nothing ever read back — permanent, silent loss, while
// `tv_seal_writer_drain_total{kind="rescued_spill"}` reported it ABSORBED.
//
// ## The recovery contract (two-phase, mirrors `ws_frame_spill`)
//
// Lifted verbatim in shape from the WAL replay staging pattern
// (`ws_frame_spill.rs` — the `replaying/` → confirm → `archive/` chain):
//
// 1. **Stage.** Every `seals_v4-*` (and legacy `seals-*`) file in the
//    spill / DLQ dir is MOVED into
//    `<dir>/replaying/`. Leftovers already sitting in `replaying/` from a
//    prior crashed boot are re-globbed too, so a crash mid-recovery loses
//    nothing.
// 2. **Re-ingest.** Records are decoded and appended straight into the ILP
//    writer, flushed in bounded batches.
// 3. **Confirm.** ONLY after a successful flush does the file move
//    `replaying/` → `archive/`. `archive/` is never re-globbed, so confirmed
//    history never re-injects.
// 4. **Fail-closed.** A failed flush leaves the file in `replaying/` and
//    STOPS the drain (QuestDB is down; the next file would just burn another
//    bounded flush timeout). Next boot re-globs it.
//
// ## Why this is idempotent
//
// Two independent layers, because either one alone is insufficient:
//
// - **File side:** a file is in exactly ONE of `replaying/` (not yet
//   confirmed) or `archive/` (confirmed). The rename is the commit point, so
//   a crash anywhere re-reads at most the one in-flight file — never a file
//   already archived. Recovered seals are deliberately NOT re-submitted into
//   the absorption pipeline: doing so would let a still-dead QuestDB rescue
//   them into a FRESH spill file while the staged copy also survives,
//   multiplying the on-disk set on every failed boot.
// - **DB side:** the candle tables' DEDUP UPSERT KEYS
//   `(ts, security_id, segment, feed)` collapse a re-ingest of the same seal,
//   which covers the residual window where a flush commits server-side but
//   the process dies before the archive rename.
//
// ## Honesty (Rule 11 — no false-OK)
//
// `seals_left_pending` is reported to the caller and surfaced as a counter +
// an `error!`. Seals sitting in `replaying/` are on DISK and NOT in QuestDB;
// this module never reports them as absorbed.

/// Staging directory for files that have been read back but whose re-ingest
/// is not yet confirmed. Re-globbed on every boot until confirmed.
pub const SEAL_REPLAYING_SUBDIR: &str = "replaying";

/// Confirmed-history directory. NEVER re-globbed, so an archived file can
/// never re-inject.
pub const SEAL_ARCHIVE_SUBDIR: &str = "archive";

/// Kept-for-good directory (PR40b-f, 2026-10-04): a file a recovery path
/// finished with while some of its seals could not be decoded or were refused
/// by the writer or the database. Those seals are in no other place, so the
/// retention sweep never deletes this folder; the cold uploader copies it.
/// Never re-globbed, like `archive/`.
pub const SEAL_REFUSED_SUBDIR: &str = "refused";

/// Filename prefix of the files the CURRENT writers produce, for both the
/// spill (`.bin`) and the DLQ (`.ndjson`): `seals_v4-YYYY-MM-DD.*`.
///
/// ⚠ Renamed 2026-09-22 from `seals-` (hostile finding B2). Version 4
/// renumbered the timeframe ordinals, and every earlier binary selects files
/// by `name.starts_with("seals-")` and refuses only version-0 records. So after a
/// rollback, an older binary would read a v4 file and file each bar under the
/// OLD ordinal: an S3 bar into `candles_1s`, and an M30 bar into `candles_3s`.
/// `seals_v4-` does not start with `seals-`, so an older binary never opens
/// these files. A rollback strands them on disk, still recoverable, instead of
/// corrupting two tables without logging anything.
pub const SEAL_FILE_PREFIX: &str = "seals_v4-";

/// The pre-v4 prefix. Still globbed, so files written by an older binary are
/// staged, REFUSED by the version gate (every record in them has a stale
/// `format_version`), and archived. They are never stranded and never re-read.
pub const LEGACY_SEAL_FILE_PREFIX: &str = "seals-";

// The whole rollback guarantee rests on this: the current prefix must not
// match an older binary's `starts_with("seals-")` test.
const _: () = assert!(!starts_with_const(
    SEAL_FILE_PREFIX,
    LEGACY_SEAL_FILE_PREFIX
));

const fn starts_with_const(s: &str, prefix: &str) -> bool {
    let (s, p) = (s.as_bytes(), prefix.as_bytes());
    if p.len() > s.len() {
        return false;
    }
    let mut i = 0;
    while i < p.len() {
        if s[i] != p[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Outcome of one [`drain_recovered_seals`] pass. Every field maps to a
/// `tv_seal_writer_drain_total{kind=...}` label emitted by the writer loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootDrainOutcome {
    /// Files moved into (or already sitting in) `replaying/` this pass.
    pub files_staged: usize,
    /// Records successfully decoded off disk.
    pub seals_recovered: usize,
    /// Recovered seals that a successful flush committed to QuestDB.
    pub seals_reingested: usize,
    /// Files confirmed and moved to `archive/`.
    pub files_archived: usize,
    /// Files still in `replaying/` because they were not flushed, not
    /// landed, or not read at all (flush failed, never attempted, held
    /// unread on a suspect sink, unreadable, or archive rename failed).
    /// Files flushed and waiting for the QuestDB watcher's confirmation are
    /// NOT here: see `files_awaiting_confirm`.
    pub files_left_pending: usize,
    /// Seals still on disk and NOT in QuestDB, for the files this drain READ.
    /// A file held unread (the sink was suspect before it was opened) adds
    /// nothing here: its seal count is unknown without reading it, so it is
    /// counted only in `files_left_pending` and `files_held_sink_suspect`.
    pub seals_left_pending: usize,
    /// Records that could not be decoded (corrupt tail / legacy format /
    /// unknown timeframe ordinal). Their bytes survive in `archive/`.
    pub records_undecodable: usize,
    /// Seals given up on for good in this drain: undecodable records and
    /// refused seals of the files it moved out of `replaying/` (into
    /// `refused/`). Seals of a file left staged for a retry are NOT here (they
    /// are in `seals_left_pending`), so a file refused on several boots pages
    /// once, when it is moved (row 296).
    pub seals_unrecovered: usize,
    /// Files moved to `refused/` rather than `archive/` because they hold
    /// seals given up on (PR40b-f).
    pub files_refused: usize,
    /// Decoded seals the writer refused to append. Their file is NOT archived
    /// (audit PR31): it stays in `replaying/` so the next boot retries it, and
    /// these seals are also counted in `seals_left_pending`.
    pub seals_append_failed: usize,
    /// Audit PR41a: decoded seals not written because this drain had already
    /// written a fuller copy of the same bucket. The fuller copy is the one
    /// the database keeps.
    pub seals_superseded: usize,
    /// Z6: recovered seals written without being recorded, because the
    /// drain's record of written bars was full. An older copy of such a bar
    /// read later in the drain is written too.
    pub seals_untracked: usize,
    /// S1: bars seeded from the summary an earlier, stopped drain left
    /// behind, so a file it left staged cannot replace them with an older copy.
    pub summary_seeded: usize,
    /// S1: summary files refused (damaged or unreadable) or bars in one the
    /// record had no room for. A refused summary means this drain runs without
    /// the earlier boot's guard, as every drain did before.
    pub summary_refused: usize,
    /// S1: committed bars this drain could NOT write to its summary (bound
    /// reached, or the write failed) although files stay staged. A later boot
    /// may write an older copy of such a bar.
    pub summary_not_persisted: usize,
    /// DA-13a: files left staged because the WAL-suspension watcher reported
    /// the database suspect (a table suspended, lagging, or the probe blind).
    /// A suspended table answers an ILP write with 2xx and applies nothing, so
    /// those flushes prove nothing. Also counted in `files_left_pending`. A
    /// file READ before the hold has its seals in `seals_left_pending`; a file
    /// held UNREAD adds no seals anywhere (its count is unknown). Never in
    /// `seals_reingested`.
    pub files_held_sink_suspect: usize,
    /// DA-13a review: files every flush of which was acked while a QuestDB
    /// watcher is expected or running. They stay in `replaying/` and are
    /// handed to the mid-session replay, which archives each only after
    /// [`SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES`] clean probes have reported behind
    /// its last flush with no suspicion since. NOT in `files_archived` or
    /// `files_left_pending`.
    pub files_awaiting_confirm: usize,
    /// Seals of `files_awaiting_confirm` the database acked. Acked, NOT yet
    /// confirmed applied, so NOT in `seals_reingested`. If the database turns
    /// suspect before the confirmation, the spill files among them are read
    /// again by the mid-session replay and the dead-letter ones by the next
    /// boot (DEDUP keys collapse the repeats).
    pub seals_awaiting_confirm: usize,
}

impl BootDrainOutcome {
    /// `true` if nothing was found on disk (the healthy fresh-boot path).
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.files_staged == 0
    }
}

/// Which on-disk format a staged file carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StagedKind {
    /// Fixed 128-byte binary records (`SealSpillWriter`).
    Spill,
    /// NDJSON lines (`SealDlqWriter`).
    Dlq,
}

/// Moves every `seals_v4-*` (and legacy `seals-*`) file in `dir` into
/// `dir/replaying/` and returns the
/// full staged set (including leftovers from a prior crashed boot).
///
/// A file that cannot be moved is skipped with a `warn!` and left in place —
/// it is retried on the next boot. Never deletes, never loses.
fn stage_pending_files(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    let replaying = dir.join(SEAL_REPLAYING_SUBDIR);
    if let Err(err) = std::fs::create_dir_all(&replaying) {
        warn!(?replaying, ?err, "cannot create seal replay staging dir");
        return Vec::new();
    }

    // Move live files into staging. `rename` within one directory tree is
    // atomic, so a crash leaves the file in exactly one of the two places.
    let mut any_moved = false;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_seal_file(&path) {
                continue;
            }
            let Some(name) = path.file_name() else {
                continue;
            };
            match rename_to_free_path(&path, &replaying, name) {
                Ok(_) => any_moved = true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    warn!(
                        ?path,
                        "no free staging name for seal file — retried next boot"
                    );
                }
                Err(err) => {
                    warn!(?path, ?err, "cannot stage seal file — retried next boot");
                }
            }
        }
    }
    if any_moved {
        if let Err(err) = crate::seal_spill::sync_directory(&replaying) {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?replaying,
                ?err,
                "seal replay: failed syncing replaying directory after boot staging rename"
            );
        }
        if let Err(err) = crate::seal_spill::sync_directory(dir) {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?dir,
                ?err,
                "seal replay: failed syncing source directory after boot staging rename"
            );
        }
    }

    // Re-glob the staging dir: this pass's moves PLUS any unconfirmed
    // leftovers, oldest write first.
    let mut staged: Vec<PathBuf> = std::fs::read_dir(&replaying)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_seal_file(p))
        .collect();
    sort_by_write_time(&mut staged);
    staged
}

/// Audit PR41a: order staged files oldest write first, name second.
///
/// Name order alone put a day file before the file set aside from the SAME
/// day (`<name>.<n>`, `set_aside_torn_file`), although every record in the
/// set-aside file was written first. A replay in that order wrote the older
/// records last. A file whose write time cannot be read sorts first, by name,
/// which is the order every file had before.
///
/// # Complexity
/// O(files log files) plus one `stat` per file. Cold: a directory listing.
fn sort_by_write_time(files: &mut [PathBuf]) {
    // O(1) EXEMPT: cold directory listing, once per scan or boot
    files.sort_by_cached_key(|path| {
        let written = std::fs::symlink_metadata(path)
            .and_then(|m| m.modified())
            .ok();
        (written, path.clone())
    });
}

/// `true` for a regular file named `seals_v4-*` or legacy `seals-*`, ending `.bin` or `.ndjson`.
/// Uses `symlink_metadata` so symlinks are never followed.
fn is_seal_file(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    (name.starts_with(SEAL_FILE_PREFIX) || name.starts_with(LEGACY_SEAL_FILE_PREFIX))
        && staged_kind(path).is_some()
}

/// Classifies a staged file by extension. Collision-suffixed names
/// (`seals-2026-08-11.bin.1`) keep their kind via the embedded extension.
fn staged_kind(path: &Path) -> Option<StagedKind> {
    let name = path.file_name().and_then(|n| n.to_str())?;
    // Split off every `.N` collision suffix and the `.overflow` suffix
    // `free_path` falls back to before classifying (PR40b-f: until 2026-10-04
    // only one `.N` was split, so an `.overflow` file or a copy renamed twice
    // was never staged, read or replayed).
    let base = crate::seal_spill::strip_copy_suffixes(name);
    if base.ends_with(".bin") {
        Some(StagedKind::Spill)
    } else if base.ends_with(".ndjson") {
        Some(StagedKind::Dlq)
    } else {
        None
    }
}

/// Numbered copies `free_path` probes (`name.1` .. `name.9999`) before it
/// falls back to time-tagged overflow names.
const FREE_PATH_NUMBERED_COPIES: u32 = 10_000;

/// Time-tagged overflow names `free_path` probes before it gives up.
const FREE_PATH_OVERFLOW_ATTEMPTS: u64 = 64;

/// Maximum byte size accepted when reading `boot-committed.summary` at boot.
const MAX_BOOT_SUMMARY_READ_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum byte size accepted when reading a staged NDJSON DLQ file whole.
const MAX_STAGED_DLQ_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum byte size accepted when reading or walking a staged binary spill file.
const MAX_STAGED_SPILL_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Opens a regular file read-only without following symlinks or blocking on a FIFO.
fn open_regular_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

/// Reads a regular file safely (`O_NOFOLLOW | O_NONBLOCK`, `is_file()`, bounded byte cap).
fn read_regular_file_capped(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = open_regular_file_nofollow(path)?;
    let mut out = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file {} exceeds read cap {max_bytes}", path.display()),
        ));
    }
    Ok(out)
}

/// `true` only when no directory entry (including a dangling symlink) occupies `path`.
fn path_is_free(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Returns a path in `dir` for `name` that does not exist yet: `dir/name`,
/// then `.1`, `.2`, … `.9999`, then `.overflow.<unix nanos>`. `None` when
/// every probe is taken; the caller then leaves the file where it is.
///
/// Never returns an existing path. `std::fs::rename` replaces its target, so
/// until 2026-10-11 the fixed `.overflow` fallback made every rename past the
/// 10,000th copy overwrite the previous one and lose its seals silently (seen
/// as `staging_the_live_file_while_appends_race_loses_no_seal` failing under
/// coverage). The overflow tag is digits, so `strip_copy_suffixes` still reads
/// the copy as a spill record file.
///
/// The probe and the rename are not atomic; one task renames into each of
/// `replaying/` and `archive/`, so nothing else takes the name in between.
///
/// # Complexity
/// O(copies already present), at most 10,000 + 64 `stat` calls. Cold: once
/// per staged or archived file.
#[cfg(test)]
fn free_path(dir: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    let base = dir.join(name);
    if path_is_free(&base) {
        return Some(base);
    }
    let stem = name.to_string_lossy().into_owned();
    // O(1) EXEMPT: bounded probe of a cold directory, once per staged file
    for suffix in 1..FREE_PATH_NUMBERED_COPIES {
        let candidate = dir.join(format!("{stem}.{suffix}"));
        if path_is_free(&candidate) {
            return Some(candidate);
        }
    }
    let first_tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        });
    // O(1) EXEMPT: bounded probe of a cold directory, once per staged file
    (0..FREE_PATH_OVERFLOW_ATTEMPTS)
        .map(|offset| {
            dir.join(format!(
                "{stem}.overflow.{}",
                first_tag.wrapping_add(offset)
            ))
        })
        .find(|candidate| path_is_free(candidate))
}

/// Atomically renames `src` into `dir` under `name`, or `<name>.<1..9999>`, or
/// `<name>.overflow.<nanos>`, using `RENAME_NOREPLACE` so concurrent staging
/// or archiving can never clobber an existing file or dangling symlink
/// (Wave 44 M2).
fn rename_to_free_path(src: &Path, dir: &Path, name: &std::ffi::OsStr) -> std::io::Result<PathBuf> {
    let first_tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        });
    rename_to_free_path_with(
        src,
        dir,
        name,
        FREE_PATH_NUMBERED_COPIES,
        FREE_PATH_OVERFLOW_ATTEMPTS,
        first_tag,
        crate::seal_spill::rename_noreplace,
    )
}

/// Inner implementation of [`rename_to_free_path`] parameterized by probe bounds
/// and atomic rename primitive so tests can deterministically cover collision,
/// overflow, exhaustion, and I/O error branches.
fn rename_to_free_path_with(
    src: &Path,
    dir: &Path,
    name: &std::ffi::OsStr,
    numbered_limit: u32,
    overflow_attempts: u64,
    first_tag: u64,
    rename_fn: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let base = dir.join(name);
    if path_is_free(&base) {
        match rename_fn(src, &base) {
            Ok(()) => return Ok(base),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let stem = name.to_string_lossy().into_owned();
    // O(1) EXEMPT: bounded probe of a cold directory, once per staged file
    for suffix in 1..numbered_limit {
        let candidate = dir.join(format!("{stem}.{suffix}"));
        if !path_is_free(&candidate) {
            continue;
        }
        match rename_fn(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    // O(1) EXEMPT: bounded probe of a cold directory, once per staged file
    for offset in 0..overflow_attempts {
        let candidate = dir.join(format!(
            "{stem}.overflow.{}",
            first_tag.wrapping_add(offset)
        ));
        if !path_is_free(&candidate) {
            continue;
        }
        match rename_fn(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free path in {dir:?} for {src:?}"),
    ))
}

/// What a walk over a staged spill file found besides its good seals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SpillWalk {
    /// Records of another format version, or whose checksum does not match.
    undecodable: usize,
    /// The checksum refusals among them.
    checksum_refused: usize,
}

/// Hands every decodable record of a staged spill file to `on_seal`, one at a
/// time, so nothing of the file is held. `None` when it cannot be opened or a
/// read fails: the caller then refuses to archive it.
///
/// Until 2026-08-21 an unopenable file read as "read fine, found nothing", so
/// the caller archived it as fully recovered and its seals were lost.
///
/// O(records), cold.
fn walk_staged_spill(path: &Path, on_seal: impl FnMut(SerializedSeal)) -> Option<SpillWalk> {
    walk_staged_spill_with_cap(path, MAX_STAGED_SPILL_FILE_BYTES, on_seal)
}

/// Inner implementation of [`walk_staged_spill`] enforcing `O_NOFOLLOW | O_NONBLOCK`,
/// regular-file validation, and a bounded total byte cap.
fn walk_staged_spill_with_cap(
    path: &Path,
    max_file_bytes: u64,
    mut on_seal: impl FnMut(SerializedSeal),
) -> Option<SpillWalk> {
    let Ok(file) = open_regular_file_nofollow(path) else {
        warn!(?path, "cannot open staged spill file");
        return None;
    };
    let mut reader = BufReader::new(file);
    let mut walk = SpillWalk::default();
    let mut bytes_walked = 0u64;
    let record_bytes = u64::try_from(SEAL_SPILL_RECORD_SIZE).unwrap_or(u64::MAX);
    // O(1) EXEMPT: begin — one pass over a staged file, cold
    loop {
        match next_spill_record(&mut reader, path)? {
            None => return Some(walk),
            Some(record) => {
                bytes_walked = bytes_walked.saturating_add(record_bytes);
                if bytes_walked > max_file_bytes {
                    error!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        ?path,
                        bytes_walked,
                        cap = max_file_bytes,
                        "seal recovery: staged spill file exceeded bounded read cap"
                    );
                    return None;
                }
                match record {
                    SpillRecordRead::Seal(seal) => on_seal(seal),
                    SpillRecordRead::OtherVersion => walk.undecodable += 1,
                    SpillRecordRead::ChecksumMismatch => {
                        walk.undecodable += 1;
                        walk.checksum_refused += 1;
                    }
                }
            }
        }
    }
    // O(1) EXEMPT: end
}

/// The next record of a staged spill file: `Some(None)` at its end, `None` on
/// a read error.
///
/// The end is `UnexpectedEof`: a clean end of file, or a truncated trailing
/// record (a torn write at the moment of the crash, reported once when the
/// file is archived: [`note_torn_tail`]). Nothing further is readable then.
///
/// ⚠ CORRECTED 2026-10-13 (audit DA-13a). ANY read error (EIO on a bad block,
/// ESTALE) used to end the walk like a clean end of file. The caller then
/// re-ingested the prefix and archived the file as fully recovered, and every
/// record after the error was in no table and on no counter. Any other error
/// is now reported: the caller keeps the file staged and logs it coded, the
/// same way `read_step` (the mid-session reader of the same files) does.
///
/// `decode_spill_record` applies the format gate, the same way for every spill
/// reader: the readable version RANGE (`seal_spill_version_is_readable`, audit
/// PR41c; before 2026-09-22 only version 0 was refused here, so a record from
/// the 24-frame ordinal space re-ingested as a bar of another timeframe), and
/// the checksum of a version-5 record. A refused record is counted and its
/// bytes are kept; nothing is destroyed.
fn next_spill_record(
    reader: &mut BufReader<std::fs::File>,
    path: &Path,
) -> Option<Option<SpillRecordRead>> {
    let mut buf = [0u8; SEAL_SPILL_RECORD_SIZE];
    match reader.read_exact(&mut buf) {
        Ok(()) => Some(Some(decode_spill_record(&buf))),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Some(None),
        Err(err) => {
            warn!(
                ?path,
                ?err,
                "seal recovery: read error in a staged spill file"
            );
            None
        }
    }
}

/// Decodes every fixed-size record in a staged spill file.
/// Returns `(records, undecodable_count)`.
#[cfg(test)]
fn read_staged_spill(path: &Path) -> Option<(Vec<SerializedSeal>, usize)> {
    let mut out = Vec::new();
    let walk = walk_staged_spill(path, |seal| out.push(seal))?;
    Some((out, walk.undecodable))
}

/// A staged file open for the boot drain, its records handed out in batches.
struct StagedFile {
    /// Seals the file holds.
    total: usize,
    /// Records that could not be decoded.
    undecodable: usize,
    source: StagedSource,
}

/// Where a [`StagedFile`]'s batches come from.
enum StagedSource {
    /// A spill file is streamed (2026-12-24): a whole session's outage is over
    /// a gigabyte, and it used to be read into one `Vec` first.
    Spill {
        reader: BufReader<std::fs::File>,
        path: PathBuf,
        batch: Vec<SerializedSeal>,
        read_failed: bool,
    },
    /// The last-resort dead-letter file is read whole.
    Dlq {
        records: Vec<SerializedSeal>,
        next: usize,
    },
}

impl StagedFile {
    /// Opens and checks the whole file, so a file that cannot be read to its
    /// end hands out nothing. A spill file is therefore read twice (the second
    /// time normally from the page cache). `None` as [`walk_staged_spill`],
    /// and for a file whose name says neither kind.
    fn open(path: &Path) -> Option<Self> {
        match staged_kind(path)? {
            StagedKind::Spill => {
                let mut total = 0usize;
                let walk = walk_staged_spill(path, |_| total += 1)?;
                note_checksum_refused(path, walk.checksum_refused);
                Some(Self {
                    total,
                    undecodable: walk.undecodable,
                    source: StagedSource::Spill {
                        reader: BufReader::new(open_regular_file_nofollow(path).ok()?),
                        path: path.to_path_buf(),
                        batch: Vec::new(),
                        read_failed: false,
                    },
                })
            }
            StagedKind::Dlq => {
                let (records, undecodable) = read_staged_dlq(path)?;
                Some(Self {
                    total: records.len(),
                    undecodable,
                    source: StagedSource::Dlq { records, next: 0 },
                })
            }
        }
    }

    /// The next at most `max` seals; `None` at the end of the file, or on a
    /// read error ([`Self::read_failed`]).
    fn next_batch(&mut self, max: usize) -> Option<&[SerializedSeal]> {
        match &mut self.source {
            StagedSource::Spill {
                reader,
                path,
                batch,
                read_failed,
            } => {
                batch.clear();
                // O(1) EXEMPT: at most one flush batch, boot drain, cold
                while batch.len() < max {
                    match next_spill_record(reader, path) {
                        Some(Some(SpillRecordRead::Seal(seal))) => batch.push(seal),
                        // Counted by `open`.
                        Some(Some(_)) => {}
                        Some(None) => break,
                        None => {
                            *read_failed = true;
                            return None;
                        }
                    }
                }
                (!batch.is_empty()).then_some(batch.as_slice())
            }
            StagedSource::Dlq { records, next } => {
                let from = *next;
                *next = from.saturating_add(max).min(records.len());
                records.get(from..*next).filter(|batch| !batch.is_empty())
            }
        }
    }

    /// The file read whole once but failed on the second pass: what it did not
    /// hand out is still only on disk.
    fn read_failed(&self) -> bool {
        matches!(
            self.source,
            StagedSource::Spill {
                read_failed: true,
                ..
            }
        )
    }
}

/// Counts and reports, once per file, a spill file that left `replaying/` with
/// a partial record at its end (2026-12-24).
///
/// The same count and line exist where a day file is opened for appending, but
/// after a crash the boot drain moves the day file away before anything opens
/// it, so the tear a crash leaves was read as a clean end and never reported.
fn note_torn_tail(path: &Path) {
    let record = u64::try_from(SEAL_SPILL_RECORD_SIZE).unwrap_or(u64::MAX);
    let partial = std::fs::symlink_metadata(path).map_or(0, |meta| meta.len() % record);
    if partial == 0 || staged_kind(path) != Some(StagedKind::Spill) {
        return;
    }
    metrics::counter!("tv_seal_spill_torn_tail_cut_total").increment(1);
    error!(
        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
        source = "seal_spill_torn_tail",
        ?path,
        partial_bytes = partial,
        "seal recovery: a spill file ended in a partial record (the process or the machine \
         died mid-write), so one candle being written then is not in this file"
    );
}

/// One coded line per file when records were refused for a checksum that does
/// not match their bytes (audit PR41c): each is a candle damaged on disk and
/// not replayed. Its bytes stay in the file, which is archived, not deleted.
fn note_checksum_refused(path: &Path, checksum_refused: usize) {
    if checksum_refused > 0 {
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            ?path,
            checksum_refused,
            "seal recovery: spilled records refused because their checksum does not match \
             their bytes (damaged on disk); each is one candle not replayed"
        );
    }
}

/// Decodes every NDJSON line in a staged DLQ file with a 64 KiB per-line cap
/// and a bounded total file byte cap.
/// Returns `(records, undecodable_count)`.
fn read_staged_dlq(path: &Path) -> Option<(Vec<SerializedSeal>, usize)> {
    read_staged_dlq_with_cap(path, MAX_STAGED_DLQ_FILE_BYTES)
}

/// Inner implementation of [`read_staged_dlq`] with explicit total byte cap.
fn read_staged_dlq_with_cap(
    path: &Path,
    max_file_bytes: u64,
) -> Option<(Vec<SerializedSeal>, usize)> {
    const MAX_STAGED_DLQ_LINE_BYTES: usize = 64 * 1024;
    let Ok(file) = open_regular_file_nofollow(path) else {
        warn!(?path, "cannot open staged dlq file");
        return None;
    };
    let mut reader = BufReader::new(file);
    let mut out = Vec::new();
    let mut undecodable = 0usize;
    let mut raw = Vec::new();
    let mut total_bytes_read = 0u64;
    loop {
        raw.clear();
        let mut overflowed = false;
        loop {
            let buf = match reader.fill_buf() {
                Ok([]) => break,
                Ok(b) => b,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    warn!(
                        ?path,
                        ?err,
                        "seal recovery: read error in a staged dlq file"
                    );
                    return None;
                }
            };
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                total_bytes_read =
                    total_bytes_read.saturating_add(u64::try_from(take).unwrap_or(u64::MAX));
                if total_bytes_read > max_file_bytes {
                    error!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        ?path,
                        total_bytes_read,
                        cap = max_file_bytes,
                        "seal recovery: staged dlq file exceeded bounded read cap"
                    );
                    return None;
                }
                if !overflowed {
                    if raw.len().saturating_add(take) <= MAX_STAGED_DLQ_LINE_BYTES {
                        raw.extend_from_slice(&buf[..take]);
                    } else {
                        overflowed = true;
                    }
                }
                reader.consume(take);
                break;
            }
            let len = buf.len();
            total_bytes_read =
                total_bytes_read.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
            if total_bytes_read > max_file_bytes {
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?path,
                    total_bytes_read,
                    cap = max_file_bytes,
                    "seal recovery: staged dlq file exceeded bounded read cap"
                );
                return None;
            }
            if !overflowed {
                if raw.len().saturating_add(len) <= MAX_STAGED_DLQ_LINE_BYTES {
                    raw.extend_from_slice(buf);
                } else {
                    overflowed = true;
                }
            }
            reader.consume(len);
        }
        if raw.is_empty() && !overflowed {
            break;
        }
        if overflowed {
            undecodable += 1;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&raw) else {
            undecodable += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SealDlqRecord>(line) {
            // The DLQ carried no format version until 2026-09-22, so a line
            // from the 24-frame era decoded into the nine-frame ordinal space
            // with no warning. `format_version` defaults to 0 on those lines,
            // below every real version, so they are refused here — counted,
            // and retained on disk in `archive/`.
            // 2026-10-01: a version-4 line is still read (no ordinal moved).
            Ok(record) if !seal_spill_version_is_readable(record.format_version) => {
                undecodable += 1;
            }
            Ok(record) => out.push(SerializedSeal::from(&record)),
            Err(_) => undecodable += 1,
        }
    }
    Some((out, undecodable))
}

/// Moves a confirmed file from `replaying/` to `archive/`, or to `refused/`
/// when `refused` (some of its seals were given up on, so the file is their
/// only copy and must outlive the archive's retention; PR40b-f).
fn archive_staged(path: &Path, refused: bool) -> std::io::Result<()> {
    let Some(replaying_dir) = path.parent() else {
        return Ok(());
    };
    let Some(root) = replaying_dir.parent() else {
        return Ok(());
    };
    let archive = root.join(if refused {
        SEAL_REFUSED_SUBDIR
    } else {
        SEAL_ARCHIVE_SUBDIR
    });
    std::fs::create_dir_all(&archive)?;
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    // Left in `replaying/` on error: the caller keeps it staged and retries, so
    // its seals are never lost to an overwrite.
    let target = rename_to_free_path(path, &archive, name)?;
    note_torn_tail(&target);
    crate::seal_spill::sync_directory(&archive)?;
    crate::seal_spill::sync_directory(replaying_dir)?;
    Ok(())
}

/// The narrow slice of [`ShadowCandleWriter`] the recovery drain needs.
///
/// Exists so the recovery path is testable end-to-end WITHOUT a live
/// QuestDB: `ShadowCandleWriter::for_test()` is permanently disconnected, so
/// its `flush()` can only ever fail, which would leave the success path — the
/// half that actually proves seals are re-ingested and files archived —
/// untestable and therefore unproven.
///
/// Cold path, static dispatch (`impl Trait`), no `dyn`, no allocation.
pub trait SealSink {
    /// Append one seal to the wire buffer.
    fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()>;
    /// Flush the wire buffer to the database.
    fn flush(&mut self) -> anyhow::Result<()>;
    /// Discard the retained buffer after a failed flush (poison recovery).
    fn discard_pending(&mut self);
}

impl SealSink for ShadowCandleWriter {
    fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
        Self::append_seal(self, seal)
    }
    fn flush(&mut self) -> anyhow::Result<()> {
        Self::flush(self)
    }
    fn discard_pending(&mut self) {
        Self::discard_pending(self);
    }
}

/// How long a staged recovery file whose seals the writer REFUSED stays staged
/// for another boot's retry (audit PR31a, 2026-09-27). Two days covers the next
/// trading morning's boot. Past it the refusal is in the data rather than the
/// moment, and re-reading the file every boot would re-send its good seals over
/// any newer bar with the same key.
pub const SEAL_REFUSED_FILE_RETRY_SECS: u64 = 2 * 24 * 60 * 60;

/// `true` when a staged file was last written more than
/// [`SEAL_REFUSED_FILE_RETRY_SECS`] ago. An unreadable time reads as young, so
/// the file is kept rather than archived on a guess.
fn staged_file_is_past_refusal_retry(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|written| std::time::SystemTime::now().duration_since(written).ok())
        .is_some_and(|age| age.as_secs() > SEAL_REFUSED_FILE_RETRY_SECS)
}

/// S1 (2026-10-02): the summary of committed copies a boot drain leaves when
/// it stops with files still staged, in the spill root beside `archive/`.
/// Not a `.bin`, so neither the spill retention sweep nor the cold upload
/// ever takes it for a seal file; the boot drain owns it alone.
pub const SEAL_BOOT_SUMMARY_FILE: &str = "boot-committed.summary";

/// Temporary name the summary is written under before the rename.
const SEAL_BOOT_SUMMARY_TMP: &str = "boot-committed.summary.tmp";

/// Seeds `written` from the summary a stopped drain left, if any. A missing
/// file is the normal case. An unreadable or damaged one is refused whole,
/// logged and counted: this drain then runs without that guard, exactly as
/// every drain ran before S1, and never stops for it.
///
/// # Complexity
/// O(bars in the file). Boot drain, once, cold.
fn seed_from_boot_summary(
    spill_dir: &Path,
    written: &mut BootWritten,
    outcome: &mut BootDrainOutcome,
) {
    seed_from_boot_summary_with_cap(spill_dir, written, outcome, MAX_BOOT_SUMMARY_READ_BYTES);
}

/// Inner implementation of [`seed_from_boot_summary`] with explicit byte cap.
fn seed_from_boot_summary_with_cap(
    spill_dir: &Path,
    written: &mut BootWritten,
    outcome: &mut BootDrainOutcome,
    max_bytes: u64,
) {
    let path = spill_dir.join(SEAL_BOOT_SUMMARY_FILE);
    let bytes = match read_regular_file_capped(&path, max_bytes) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            outcome.summary_refused += 1;
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                ?err,
                "seal recovery: the summary of copies an earlier boot committed cannot be \
                 read — this drain may write an older copy of a bar that boot committed"
            );
            return;
        }
    };
    match written.seed_from_bytes(&bytes) {
        Ok(seeded) => {
            outcome.summary_seeded += seeded.seeded;
            outcome.summary_refused += seeded.untracked;
            if seeded.untracked > 0 {
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    untracked = seeded.untracked,
                    "seal recovery: the earlier boot's summary holds more bars than this \
                     drain can track — an older copy of an untracked bar may be written"
                );
            }
            info!(
                seeded = seeded.seeded,
                "seal recovery: seeded the copies an earlier, stopped drain committed"
            );
        }
        Err(reason) => {
            outcome.summary_refused += 1;
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                ?reason,
                "seal recovery: the summary of copies an earlier boot committed is damaged \
                 and refused whole — this drain may write an older copy of a bar that boot \
                 committed"
            );
        }
    }
}

/// Writes the committed half of `written` to the summary (temp file, sync,
/// rename). A failure keeps any previous summary, which is a subset of this
/// one (it was seeded), and counts every committed bar it could not add.
///
/// # Complexity
/// O(bars) plus one file write. Boot drain, once, only when files stay staged.
fn persist_boot_summary(spill_dir: &Path, written: &BootWritten, outcome: &mut BootDrainOutcome) {
    let committed = written.committed_len();
    if committed == 0 {
        // Nothing committed and nothing seeded: there is nothing to guard.
        remove_boot_summary(spill_dir);
        return;
    }
    let (bytes, dropped) = written.encode_committed(SEAL_BOOT_WRITTEN_CAPACITY);
    if dropped > 0 {
        outcome.summary_not_persisted += dropped;
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            dropped,
            bound = SEAL_BOOT_WRITTEN_CAPACITY,
            "seal recovery: more committed bars than the summary bound — the next boot \
             may write an older copy of the bars left out"
        );
    }
    let path = spill_dir.join(SEAL_BOOT_SUMMARY_FILE);
    let tmp = spill_dir.join(SEAL_BOOT_SUMMARY_TMP);
    let result = std::fs::create_dir_all(spill_dir)
        .and_then(|()| crate::wal_applied_watermark::write_fresh(&tmp, &bytes))
        .and_then(|()| std::fs::rename(&tmp, &path));
    match result {
        Ok(()) => {
            // The rename is durable once the directory is: best effort.
            if let Err(err) = crate::seal_spill::sync_directory(spill_dir) {
                tracing::debug!(
                    ?spill_dir,
                    ?err,
                    "seal recovery: best-effort sync of spill dir after boot summary rename"
                );
            }
            info!(
                bars = committed - dropped,
                "seal recovery: summary of committed copies kept for the next boot"
            );
        }
        Err(err) => {
            outcome.summary_not_persisted += committed - dropped;
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                tracing::debug!(
                    ?tmp,
                    ?rm_err,
                    "seal recovery: best-effort cleanup of boot summary temp file"
                );
            }
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                ?err,
                bars = committed - dropped,
                "seal recovery: the summary of committed copies could not be written — the \
                 next boot may write an older copy of a bar this boot committed"
            );
        }
    }
}

/// Before a CONFIRMED spill file is archived, adds to the summary every bar it
/// holds a fuller copy of than a dead-letter file does (2026-12-24).
///
/// The dead-letter file is read at boot only, and a boot reads neither
/// `archive/` nor the database. So once the fuller copy was archived, the next
/// boot wrote the older dead-letter copy over the stored row, uncounted. Two
/// ways in, both closed here: a bar amended after its original was
/// dead-lettered (the amended copy is mirrored to the spill, replayed and
/// archived within the session), and a boot drain that stopped on the
/// dead-letter file after its spill file (since the watcher is expected in
/// production that drain records nothing as committed, by design, and nothing
/// recorded it later).
///
/// Only on confirmation, never on a bare ack: a false entry would refuse a
/// good copy. O(dead-letter lines + records of the file), cold; two directory
/// listings when there is no dead-letter file, the normal case.
///
/// Honest limits: an older copy in another SPILL file is not covered here; the
/// mid-session replay reads those itself and its ledger drops them. A file
/// with a `refused` seal adds nothing: it does not say WHICH seal the database
/// refused, and an entry for that one would refuse the only copy that lands.
fn keep_copies_fuller_than_dead_letters(
    confirmed: &Path,
    refused: bool,
    dead_letter_dir: Option<&Path>,
) {
    let Some(dead_letter_dir) = dead_letter_dir.filter(|_| !refused) else {
        return;
    };
    let spill_root = confirmed.parent().and_then(Path::parent);
    let (Some(spill_dir), Some(StagedKind::Spill)) = (spill_root, staged_kind(confirmed)) else {
        return;
    };
    let mut dead_lettered = BootWritten::new(SEAL_BOOT_WRITTEN_CAPACITY);
    let mut any = false;
    // O(1) EXEMPT: begin — cold, once per archived spill file
    for dir in [
        dead_letter_dir.to_path_buf(),
        dead_letter_dir.join(SEAL_REPLAYING_SUBDIR),
    ] {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if !is_seal_file(&path) || staged_kind(&path) != Some(StagedKind::Dlq) {
                continue;
            }
            for record in read_staged_dlq(&path).map_or_else(Vec::new, |(records, _)| records) {
                any |= dead_lettered.record(&record);
            }
        }
    }
    // O(1) EXEMPT: end
    if !any {
        return;
    }
    let mut fuller = Vec::new();
    if walk_staged_spill(confirmed, |seal| {
        if dead_lettered.holds_less_than(&seal) {
            fuller.push(seal);
        }
    })
    .is_none()
    {
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            path = ?confirmed,
            "seal replay: a confirmed file could not be read again — the next boot may write \
             an older dead-letter copy over a bar this file holds"
        );
    }
    if fuller.is_empty() {
        return;
    }
    let mut outcome = BootDrainOutcome::default();
    let mut written = BootWritten::new(SEAL_BOOT_WRITTEN_CAPACITY);
    seed_from_boot_summary(spill_dir, &mut written, &mut outcome);
    // O(1) EXEMPT: bars both files hold, cold
    for seal in &fuller {
        let _tracked = written.record(seal);
    }
    written.commit_pending();
    persist_boot_summary(spill_dir, &written, &mut outcome);
}

/// Removes the summary once no staged file is left to compare against.
fn remove_boot_summary(spill_dir: &Path) {
    let path = spill_dir.join(SEAL_BOOT_SUMMARY_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => info!("seal recovery: nothing left staged — summary of committed copies removed"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => warn!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            ?path,
            ?err,
            "seal recovery: the stale summary of committed copies could not be removed"
        ),
    }
}

/// Boot-time recovery: reads every orphaned spill / DLQ file back and
/// re-ingests it into QuestDB through `writer`.
///
/// Cold path — runs ONCE at writer-loop startup, before the drain ticker.
/// Allowed to allocate.
///
/// Stops at the first flush failure (QuestDB is down; the remaining files
/// stay staged for the next boot) and reports exactly how many seals are
/// still on disk rather than in the database.
///
/// With no runner to take them, a file flushed while a QuestDB watcher is
/// expected (DA-13a review) stays in `replaying/` until the next boot reads
/// it again. The production writer goes through
/// [`drain_recovered_seals_for_replay`], which hands such files to its
/// mid-session replay to archive once the watcher confirms them.
pub fn drain_recovered_seals<S: SealSink>(
    writer: &mut S,
    spill_dir: &Path,
    dlq_dir: &Path,
    max_batch: usize,
) -> BootDrainOutcome {
    let mut replay = MidSessionReplay::default();
    drain_recovered_seals_for_replay(writer, spill_dir, dlq_dir, max_batch, &mut replay)
}

/// [`drain_recovered_seals`] for the seal writer runner (DA-13a review): a
/// file every flush of which was acked while a QuestDB watcher is expected or
/// running is not archived here. It stays in `replaying/` and joins `replay`'s
/// awaiting list, so it is archived only once the watcher has reported
/// [`SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES`] clean probes behind its last flush,
/// exactly as a file the mid-session replay finished. With no watcher expected
/// (tests, a process that never spawns one) the file is archived at once.
///
/// Cold path, once per boot. Allowed to allocate.
pub fn drain_recovered_seals_for_replay<S: SealSink>(
    writer: &mut S,
    spill_dir: &Path,
    dlq_dir: &Path,
    max_batch: usize,
    replay: &mut MidSessionReplay,
) -> BootDrainOutcome {
    let outcome = drain_recovered_seals_once(
        writer,
        spill_dir,
        dlq_dir,
        max_batch,
        &boot_drain_probe,
        replay,
        chrono::Utc::now().timestamp(),
        crate::wal_applied_watermark::mono_nanos() / 1_000_000_000,
    );
    // PR40b-f: the retention sweep may now delete aged unreplayed files here.
    // Whatever the drain found, it has read the folder; a file it left
    // staged stays inside the age window or is reported when it ages out.
    crate::seal_spill::note_boot_drain_ran(spill_dir);
    outcome
}

/// What the boot drain reads of the QuestDB WAL-suspension watcher (DA-13a):
/// the process-wide view, three atomic loads.
///
/// In this crate's own unit tests it reads "no watcher": one of them starts a
/// real watcher against a closed port, whose failed probe sets the
/// process-wide flag at a moment no other test controls. The gate itself is
/// tested through [`drain_recovered_seals_once`] with an injected probe.
fn boot_drain_probe() -> ReplayProbe {
    #[cfg(not(test))]
    {
        ReplayProbe::current()
    }
    #[cfg(test)]
    {
        ReplayProbe::default()
    }
}

/// Reads the watcher once for the boot drain and feeds the reading to the
/// replay that will archive the files this drain hands it (DA-13a review).
/// A reading that turns suspect clears that replay's awaiting list
/// ([`MidSessionReplay::observe_probe`]), so the files already handed over
/// are counted back as held and pending here. O(1) plus, on that transition,
/// O(files handed over).
fn read_boot_probe(
    probe: &dyn Fn() -> ReplayProbe,
    replay: &mut MidSessionReplay,
    now_unix_secs: i64,
    outcome: &mut BootDrainOutcome,
) -> ReplayProbe {
    let reading = probe();
    // Wave-32 F08: a suspicion episode that started AND ended between two
    // probe reads reports `reading.suspect == false` while incrementing
    // `suspect_episodes`, so `observe_probe` rewinds the awaiting list and
    // returns `rewound > 0`. Roll back boot-drain accounting on EITHER.
    let rewound = replay.observe_probe(reading, now_unix_secs);
    if (reading.suspect || rewound > 0)
        && (outcome.files_awaiting_confirm > 0 || outcome.seals_awaiting_confirm > 0)
    {
        outcome.files_left_pending += outcome.files_awaiting_confirm;
        outcome.files_held_sink_suspect += outcome.files_awaiting_confirm;
        outcome.seals_left_pending += outcome.seals_awaiting_confirm;
        outcome.files_awaiting_confirm = 0;
        outcome.seals_awaiting_confirm = 0;
    }
    reading
}

/// Wave-33 Reviewer 3 #5: tracks `suspect_episodes` across files in
/// [`drain_recovered_seals_once`]. Whenever any probe reports a different
/// `suspect_episodes` than the previous probe (including a closed inter-file
/// suspicion episode where `reading.suspect == false` and
/// `replay.awaiting_archive` is empty), rolls back any remaining unconfirmed
/// awaiting counts into pending and clears unconfirmed bars from `written`.
fn observe_boot_episode(
    reading: ReplayProbe,
    last_seen_episode: &mut Option<u64>,
    written: &mut BootWritten,
    outcome: &mut BootDrainOutcome,
) -> bool {
    let episode_changed = last_seen_episode.is_some_and(|prev| reading.suspect_episodes != prev);
    *last_seen_episode = Some(reading.suspect_episodes);
    if episode_changed {
        if outcome.files_awaiting_confirm > 0 || outcome.seals_awaiting_confirm > 0 {
            outcome.files_left_pending += outcome.files_awaiting_confirm;
            outcome.files_held_sink_suspect += outcome.files_awaiting_confirm;
            outcome.seals_left_pending += outcome.seals_awaiting_confirm;
            outcome.files_awaiting_confirm = 0;
            outcome.seals_awaiting_confirm = 0;
        }
        written.rollback_unconfirmed();
    }
    episode_changed
}

/// The process's archive quiesce lock. In this crate's own unit tests a lock
/// of their own, so a drain here never makes a test of the process lock wait.
fn default_quiesce() -> &'static ArchiveQuiesce {
    #[cfg(not(test))]
    {
        crate::archive_quiesce::process_archive_quiesce()
    }
    #[cfg(test)]
    {
        static PRIVATE: ArchiveQuiesce = ArchiveQuiesce::new();
        &PRIVATE
    }
}

/// Seconds since the epoch in IST.
fn ist_secs(now_unix_secs: i64) -> i64 {
    now_unix_secs.saturating_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
}

/// Whether any of `seals` belongs to an IST day before today: a partition the
/// archiver may be copying right now. O(seals), cold.
fn holds_an_earlier_day(seals: &[BufferedSeal], now_unix_secs: i64) -> bool {
    let now = ist_secs(now_unix_secs);
    let today_start = now.saturating_sub(now.rem_euclid(86_400));
    seals
        .iter()
        .any(|s| i64::from(s.state.bucket_start_ist_secs) < today_start)
}

/// The writer's side of the archive lock for a whole boot drain: at most
/// [`replay_quiesce_wait`] behind the one partition an archive pass may have
/// in flight, a try only inside the capture window. Blocking: the boot drain
/// runs off the runtime worker, before the writer's ticker.
fn hold_for_boot_drain(
    quiesce: &'static ArchiveQuiesce,
    now_unix_secs: i64,
) -> Option<tokio::sync::RwLockReadGuard<'static, ()>> {
    let secs_of_day = u64::try_from(ist_secs(now_unix_secs).rem_euclid(86_400)).unwrap_or(0);
    let wait = replay_quiesce_wait(secs_of_day).unwrap_or_default();
    let began = std::time::Instant::now();
    loop {
        if let Some(guard) = quiesce.try_shared() {
            return Some(guard);
        }
        if began.elapsed() >= wait {
            return None;
        }
        std::thread::sleep(COPY_CLAIM_POLL);
    }
}

/// One boot drain; see [`drain_recovered_seals_for_replay`].
///
/// `probe` is read before each file, after each of its flushes, and once more
/// after its last (DA-13a). While it reads suspect the drain stops and leaves
/// the file staged: a WAL-suspended table answers 2xx and applies nothing, so
/// an archive then would move the only copy out of reach on the strength of an
/// ack that proves nothing. A suspicion seen after a file was handed over
/// takes it back (see [`read_boot_probe`]).
///
/// A file whose flushes were all acked is archived at once only when no
/// watcher is expected or running ([`ReplayProbe::is_running`] false). The
/// boot drain runs before the watcher's first verdict, so in production the
/// watcher is EXPECTED (`main.rs` marks it before the seal writer starts) and
/// the file goes to `replay`'s awaiting list instead. Past
/// [`SEAL_REPLAY_HELD_LIMIT`] it simply stays staged: the mid-session replay
/// reads a spill file again, and the next boot any file; the DEDUP keys
/// collapse the repeats.
///
/// Honest limits: the awaiting list lives in memory, so a crash before the
/// confirmation leaves the file in `replaying/` (re-read next boot, with the
/// summary of committed copies still on disk). The mid-session replay reads
/// only spill files, so a dead-letter file taken back by a suspicion waits in
/// `replaying/` for the next boot: kept, not lost.
#[allow(clippy::too_many_arguments)] // APPROVED: cold boot-drain helper taking injected probe + wall/monotonic clocks
fn drain_recovered_seals_once<S: SealSink>(
    writer: &mut S,
    spill_dir: &Path,
    dlq_dir: &Path,
    max_batch: usize,
    probe: &dyn Fn() -> ReplayProbe,
    replay: &mut MidSessionReplay,
    now_unix_secs: i64,
    mono_secs: u64,
) -> BootDrainOutcome {
    let drain_started = std::time::Instant::now();
    replay.dead_letter_dir = Some(dlq_dir.to_path_buf());
    let mut outcome = BootDrainOutcome::default();
    let batch = max_batch.max(1);

    let mut staged = stage_pending_files(spill_dir);
    if dlq_dir != spill_dir {
        staged.extend(stage_pending_files(dlq_dir));
    }
    outcome.files_staged = staged.len();
    if staged.is_empty() {
        // Nothing staged: no file is left that could hold an older copy.
        remove_boot_summary(spill_dir);
        return outcome;
    }

    info!(
        files = staged.len(),
        "seal recovery: replaying orphaned spill/DLQ files from disk"
    );

    // 2026-12-24 audit: these are mostly bars of earlier days, whose
    // partitions an archive pass may be copying and dropping. A fuller copy of
    // a stored bar changes neither count() nor max(ts), so the archiver's
    // recount cannot see it: keep the archiver out for the whole drain.
    let quiesce = replay.quiesce.unwrap_or_else(default_quiesce);
    let _no_new_archive = quiesce.intend_replay();
    let Some(_old_day_hold) = hold_for_boot_drain(quiesce, now_unix_secs) else {
        note_quiesce_held(QuiesceWriter::SealReplay);
        outcome.files_left_pending = staged.len();
        info!(
            files = staged.len(),
            "seal recovery: an archive pass is copying a partition — every file stays \
             staged (spill files are read again by the mid-session replay, dead-letter \
             files by the next boot)"
        );
        return outcome;
    };

    // Audit PR41a, Z6: the fullest copy of each bar (slot and bucket) written
    // so far in this drain, so the result does not depend on the order the
    // spill and dead-letter files are read in. Grown on demand, once per
    // boot, only when files are staged; past its cap a copy is written
    // untracked and counted, never dropped.
    let mut written = BootWritten::new(SEAL_BOOT_WRITTEN_CAPACITY);
    // S1 (2026-10-02): the record above used to live for one drain only. A
    // drain that committed a fuller copy, archived its file and then stopped
    // on a dead database left a file holding an OLDER copy staged, and the
    // next boot wrote it over the fuller row. The stopped drain now leaves a
    // summary of what it committed; seed from it before reading any file.
    seed_from_boot_summary(spill_dir, &mut written, &mut outcome);
    let mut halted = false;
    // DA-13a: set once the database reads suspect; every later file stays
    // staged and is counted as held for that reason.
    let mut held_suspect = false;
    let mut last_seen_episode: Option<u64> = None;
    for path in &staged {
        let mut file_start_episode = 0_u64;
        if !halted && !held_suspect {
            let awaiting_before = outcome
                .files_awaiting_confirm
                .saturating_add(outcome.seals_awaiting_confirm);
            let start_probe = read_boot_probe(probe, replay, now_unix_secs, &mut outcome);
            let episode_changed = observe_boot_episode(
                start_probe,
                &mut last_seen_episode,
                &mut written,
                &mut outcome,
            );
            let awaiting_after = outcome
                .files_awaiting_confirm
                .saturating_add(outcome.seals_awaiting_confirm);
            if !episode_changed && (start_probe.suspect || awaiting_after < awaiting_before) {
                written.rollback_unconfirmed();
            }
            file_start_episode = start_probe.suspect_episodes;
            if start_probe.suspect {
                // The database is suspect, so a flush would be acked without
                // being applied. Leave this and every later file staged.
                held_suspect = true;
            }
        }
        if halted || held_suspect {
            // QuestDB is down or suspect — count the untouched remainder
            // honestly instead of burning a bounded flush timeout per file.
            // Unread, so its seal count is unknown: files only, no seals.
            outcome.files_left_pending += 1;
            if held_suspect {
                outcome.files_held_sink_suspect += 1;
            }
            continue;
        }
        // A file we could not READ is never a file we may ARCHIVE.
        //
        // The defect this closes (found 2026-08-21): all three unreadable
        // paths — spill open failure, dlq open failure, and an unrecognised
        // filename — returned an empty record vec, which is byte-identical to
        // "read successfully, contained nothing". `file_ok` then stayed true,
        // the record loop did not run, and `archive_staged` renamed the file
        // out of `replaying/` into `archive/`. Boot counted `files_archived`
        // and printed its success line. Those seals never reached QuestDB and
        // the next boot could not retry them, because the file was no longer
        // staged. The unrecognised-filename arm did not even log.
        //
        // Leaving it staged means a permanently unreadable file is reported on
        // every boot. That is the correct trade: loud forever beats silent
        // once, and an operator can inspect and remove a named file, whereas
        // nobody can recover a seal that was archived as if it had landed.
        let Some(mut staged_file) = StagedFile::open(path) else {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                "seal recovery: staged file could not be read or classified — it is \
                 NOT archived and stays staged for the next boot. Every seal in it is \
                 unrecovered. Inspect the file: an unreadable one needs its permissions \
                 or disk checked, and a file with an unrecognised name does not belong \
                 in the staging directory at all."
            );
            outcome.files_left_pending += 1;
            continue;
        };
        let undecodable = staged_file.undecodable;
        let total = staged_file.total;
        outcome.records_undecodable += undecodable;
        outcome.seals_recovered += total;
        // This file's undecodable records, for the page and the `refused/` move
        // when it leaves `replaying/` (row 296: once, not per boot).
        let mut file_undecodable = undecodable;
        if undecodable > 0 {
            warn!(
                ?path,
                undecodable,
                "seal recovery: records could not be decoded — the file is kept for good in refused/"
            );
        }

        let mut committed = 0usize;
        let mut file_ok = true;
        // DA-13a review: the watcher turned suspect after one of this file's
        // flushes; the rest of the file is not sent.
        let mut suspect_mid_file = false;
        // The reading taken after this file's latest flush, if it had one.
        let mut last_read: Option<ReplayProbe> = None;
        // Seals of this file the writer refused. Until 2026-09-27 the refusal
        // was logged and skipped, the file was archived as if every seal had
        // landed, and the boot printed "every recovered seal re-ingested".
        let mut append_failed = 0usize;
        while let Some(chunk) = staged_file.next_batch(batch) {
            let mut appended = 0usize;
            for record in chunk {
                // Audit PR41a, Z6: a fuller copy of this bar was already
                // written in this drain (a dead-letter file can hold an older
                // copy than a spill file read before it, with other buckets of
                // the same slot in between). Writing this one would replace
                // the fuller row.
                if written.is_older(record) {
                    outcome.seals_superseded += 1;
                    continue;
                }
                let Some(seal) = record.try_into_buffered_seal() else {
                    // Forward-compat guard: unknown tf ordinal.
                    outcome.records_undecodable += 1;
                    file_undecodable += 1;
                    outcome.seals_recovered = outcome.seals_recovered.saturating_sub(1);
                    continue;
                };
                // 2026-09-19 — the RETIRED-FRAME GATE that stood here is GONE, and
                // the guarantee it provided is now carried by the format version.
                // It refused a seal whose timeframe no longer emitted, so a file
                // written when `candles_10s` / `_15s` / `_30s` / `_2m` still existed
                // could not re-ingest into a table this boot had just dropped. Two
                // things retired it together: `SEAL_SPILL_FORMAT_VERSION` moved to 4
                // when the nine-frame collapse RENUMBERED the ordinals, and the
                // version gates in `next_spill_record` / `read_staged_dlq` refuse
                // every record not written under it — so no record from the
                // 24-frame ordinal space reaches this loop. And every ordinal the
                // nine-frame table can decode IS one of the operator's nine, so the
                // predicate was tautologically true. A gate that can only return
                // true reads as a live filter to the next author; the version
                // refusal is the real one.
                //
                // ⚠ CORRECTED 2026-09-22 — until today this paragraph named
                // `seal_spill::read_all` as that refusal. It is not: `read_all`
                // has no production caller, and the two readers this loop DOES
                // use refused only version 0 (spill) and nothing at all (DLQ).
                // So the claim this gate was removed on was false for three days.
                // Both are now `!=` the live version, pinned by
                // `boot_drain_refuses_a_spill_record_from_another_format_version`
                // and `boot_drain_refuses_an_unversioned_dlq_line`.
                if let Err(append_err) = writer.append_seal(&seal) {
                    error!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        ?append_err,
                        security_id = seal.security_id,
                        "seal recovery: append failed for a recovered seal — its file \
                         stays staged for the next boot"
                    );
                    append_failed += 1;
                    continue;
                }
                if !written.record(record) {
                    outcome.seals_untracked += 1;
                }
                appended += 1;
            }
            if appended == 0 {
                continue;
            }
            match writer.flush() {
                Ok(()) => {
                    // Read after every flush BEFORE committing into the boot
                    // summary (Reviewer 2 MEDIUM #9 / Wave-33 H6), so a
                    // suspicion episode cannot promote unapplied bars into
                    // `written.committed`, and while a watcher is running bare
                    // 2xx acks are never persisted into `boot-committed.summary`.
                    let awaiting_before = outcome
                        .files_awaiting_confirm
                        .saturating_add(outcome.seals_awaiting_confirm);
                    let reading = read_boot_probe(probe, replay, now_unix_secs, &mut outcome);
                    let episode_changed = observe_boot_episode(
                        reading,
                        &mut last_seen_episode,
                        &mut written,
                        &mut outcome,
                    );
                    let awaiting_after = outcome
                        .files_awaiting_confirm
                        .saturating_add(outcome.seals_awaiting_confirm);
                    last_read = Some(reading);
                    if reading.suspect
                        || reading.suspect_episodes != file_start_episode
                        || episode_changed
                        || awaiting_after < awaiting_before
                    {
                        written.rollback_unconfirmed();
                        suspect_mid_file = true;
                        break;
                    }
                    committed += appended;
                    if reading.is_running() {
                        written.stage_pending_unconfirmed();
                    } else {
                        written.commit_pending();
                    }
                }
                Err(flush_err) => {
                    error!(
                        code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                        ?flush_err,
                        ?path,
                        pending = total.saturating_sub(committed),
                        "seal recovery: flush failed — file stays staged for the next boot"
                    );
                    // Poison-buffer recovery, same reasoning as `drain_once`.
                    writer.discard_pending();
                    // Not committed: never persisted as a fuller copy.
                    written.discard_pending();
                    file_ok = false;
                    break;
                }
            }
        }

        if file_ok && !suspect_mid_file && staged_file.read_failed() {
            // The file read whole a moment ago and now does not: it stays
            // staged, and the next reader sends it again from its start.
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                committed,
                pending = total.saturating_sub(committed),
                "seal recovery: a staged file stopped reading part-way — it is NOT archived \
                 and stays staged"
            );
            if last_read.is_some_and(ReplayProbe::is_running) {
                outcome.seals_awaiting_confirm += committed;
            } else {
                outcome.seals_reingested += committed;
            }
            outcome.seals_append_failed += append_failed;
            outcome.files_left_pending += 1;
            outcome.seals_left_pending += total.saturating_sub(committed);
            continue;
        }

        // DA-13a: every flush of this file was acked, but an ack from a
        // suspect sink proves nothing. Re-read the flag after the last flush;
        // if it is set (or an episode bumped mid-file), the file stays staged
        // and its seals count as pending, not re-ingested.
        let after = if file_ok && !suspect_mid_file {
            // Taken after the last flush already, unless the file had none.
            match last_read {
                Some(reading) => reading,
                None => {
                    let awaiting_before = outcome
                        .files_awaiting_confirm
                        .saturating_add(outcome.seals_awaiting_confirm);
                    let reading = read_boot_probe(probe, replay, now_unix_secs, &mut outcome);
                    let episode_changed = observe_boot_episode(
                        reading,
                        &mut last_seen_episode,
                        &mut written,
                        &mut outcome,
                    );
                    let awaiting_after = outcome
                        .files_awaiting_confirm
                        .saturating_add(outcome.seals_awaiting_confirm);
                    if !episode_changed && (reading.suspect || awaiting_after < awaiting_before) {
                        written.rollback_unconfirmed();
                    }
                    reading
                }
            }
        } else {
            ReplayProbe::default()
        };
        if file_ok
            && (suspect_mid_file || after.suspect || after.suspect_episodes != file_start_episode)
        {
            written.rollback_unconfirmed();
            outcome.files_left_pending += 1;
            outcome.files_held_sink_suspect += 1;
            outcome.seals_left_pending += total;
            outcome.seals_append_failed += append_failed;
            held_suspect = true;
            continue;
        }

        outcome.seals_append_failed += append_failed;

        if file_ok && append_failed > 0 && !staged_file_is_past_refusal_retry(path) {
            // The database is up (every flush landed), so the remaining files
            // are still worth trying: no `halted`. Re-reading this file on the
            // next boot re-sends the seals that did land, and the DEDUP key
            // collapses them.
            // Wave-33 Attacker 2 H6: when a watcher is running/expected, bare
            // ILP 2xx acks are unconfirmed — credit `committed` to
            // `seals_awaiting_confirm` rather than `seals_reingested`.
            if after.is_running() {
                outcome.seals_awaiting_confirm += committed;
            } else {
                outcome.seals_reingested += committed;
            }
            outcome.files_left_pending += 1;
            outcome.seals_left_pending += append_failed;
        } else if file_ok && after.is_running() {
            // DA-13a review: a watcher is expected or running, so the acks
            // are not proof until it confirms them. The file stays staged and
            // waits in the replay's list; its seals given up on (if any) are
            // reported when the replay moves it to `refused/`, once.
            if append_failed > 0 {
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?path,
                    append_failed,
                    retry_secs = SEAL_REFUSED_FILE_RETRY_SECS,
                    "seal recovery: seals in this file were refused on every boot for the \
                     whole retry window — NOT re-ingested; the file goes to refused/ once \
                     QuestDB confirms the rest"
                );
            }
            let unrecovered = file_undecodable.saturating_add(append_failed);
            if replay.adopt_boot_flushed(
                path.clone(),
                unrecovered,
                after.clean_probes,
                file_start_episode,
                mono_secs.saturating_add(drain_started.elapsed().as_secs()),
            ) {
                outcome.files_awaiting_confirm += 1;
                outcome.seals_awaiting_confirm += committed;
            } else {
                // The replay's list is full: the file stays staged and is
                // read again (the mid-session replay for a spill file, the
                // next boot for any). Nothing is lost by reading it twice.
                outcome.files_left_pending += 1;
                outcome.seals_left_pending += committed;
            }
        } else if file_ok {
            outcome.seals_reingested += committed;
            if append_failed > 0 {
                // Bounded retry: a file older than the retry window has been
                // refused on every boot since, so the refusal is in the data,
                // not the moment. Move it out (kept in refused/) rather
                // than re-send its good seals over newer bars every morning.
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?path,
                    append_failed,
                    retry_secs = SEAL_REFUSED_FILE_RETRY_SECS,
                    "seal recovery: seals in this file were refused on every boot for the \
                     whole retry window — NOT re-ingested; the file is kept for good in refused/"
                );
            }
            // PR40b-f: a file holding seals given up on is their only copy, so
            // it goes to `refused/`, which the retention sweep never deletes.
            let unrecovered = file_undecodable.saturating_add(append_failed);
            match archive_staged(path, unrecovered > 0) {
                Ok(()) => {
                    outcome.files_archived += 1;
                    if unrecovered > 0 {
                        outcome.files_refused += 1;
                        outcome.seals_unrecovered += unrecovered;
                    }
                }
                Err(err) => {
                    // Re-ingest succeeded but the rename did not. The file
                    // stays staged; the next boot re-reads it and QuestDB's
                    // DEDUP keys collapse the duplicate rows.
                    warn!(?path, ?err, "seal recovery: archive rename failed");
                    outcome.files_left_pending += 1;
                }
            }
        } else {
            // Wave-33 Reviewer 3 #5: when a watcher is running/expected,
            // earlier chunks flushed before this `flush_err` received only
            // unconfirmed bare 2xx acks and must NOT be credited as
            // `seals_reingested`.
            if last_read.is_some_and(ReplayProbe::is_running) {
                outcome.seals_awaiting_confirm += committed;
            } else {
                outcome.seals_reingested += committed;
            }
            outcome.files_left_pending += 1;
            outcome.seals_left_pending += total.saturating_sub(committed);
            halted = true;
        }
    }

    // S1: a drain that leaves files staged hands what it (and every earlier
    // stopped drain) committed to the next boot; one that leaves none removes
    // the summary, since no staged copy is left to compare.
    // DA-13a review: a file waiting for the watcher's confirmation is still
    // on disk too, and a later boot may read it again, so it keeps the
    // summary as a staged file does.
    if outcome.files_left_pending > 0 || outcome.files_awaiting_confirm > 0 {
        persist_boot_summary(spill_dir, &written, &mut outcome);
    } else {
        remove_boot_summary(spill_dir);
    }

    if outcome.files_left_pending > 0 {
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            files_pending = outcome.files_left_pending,
            files_held_sink_suspect = outcome.files_held_sink_suspect,
            files_awaiting_confirm = outcome.files_awaiting_confirm,
            seals_pending = outcome.seals_left_pending,
            seals_append_failed = outcome.seals_append_failed,
            seals_reingested = outcome.seals_reingested,
            seals_awaiting_confirm = outcome.seals_awaiting_confirm,
            "seal recovery INCOMPLETE — sealed candles are on DISK and NOT in QuestDB"
        );
    } else if outcome.seals_append_failed > 0 {
        error!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            seals_append_failed = outcome.seals_append_failed,
            seals_reingested = outcome.seals_reingested,
            files_archived = outcome.files_archived,
            "seal recovery finished with refused seals NOT re-ingested — their \
             bytes are kept for good in refused/"
        );
    } else if outcome.files_awaiting_confirm > 0 {
        info!(
            files_archived = outcome.files_archived,
            seals_reingested = outcome.seals_reingested,
            files_awaiting_confirm = outcome.files_awaiting_confirm,
            seals_awaiting_confirm = outcome.seals_awaiting_confirm,
            "seal recovery flushed every recovered seal — the files stay in replaying/ \
             until the QuestDB WAL-suspension watcher confirms them (two clean probes), \
             then they are archived"
        );
    } else {
        info!(
            files_archived = outcome.files_archived,
            seals_reingested = outcome.seals_reingested,
            records_undecodable = outcome.records_undecodable,
            "seal recovery complete — every recovered seal re-ingested"
        );
    }

    // Boot-only, so never on a hot path. A skipped record is NOT a re-ingested
    // one, and until 2026-09-22 the only summary of it was a field on the
    // `info!` success line above — so a boot that refused every record of a
    // pre-v4 spill file read as a clean recovery. Name it at `warn!` level,
    // with the module's own error code, so the skip is findable.
    if outcome.records_undecodable > 0 {
        warn!(
            code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
            records_undecodable = outcome.records_undecodable,
            current_format_version = SEAL_SPILL_FORMAT_VERSION,
            "seal recovery SKIPPED {} record(s) it could not decode — most often \
             files written by an older build in a different format. Those seals \
             were NOT re-ingested into QuestDB; their files stay on disk (archive/ \
             or replaying/) for inspection — this drain deletes nothing, and the \
             spill retention sweep removes them once they are older than its window. \
             The page for them is the AGGREGATOR-DROP-01 line with \
             source=seal_unrecovered",
            outcome.records_undecodable
        );
    }

    outcome
}

// ---------------------------------------------------------------------------
// Copies the boot drain left staged (2026-12-24)
// ---------------------------------------------------------------------------

/// Most records of the files left staged that the spill ledger is told about:
/// half of it, so a long outage's files leave room for this process's bars.
pub(crate) const STAGED_AT_BOOT_LEDGER_MAX: usize =
    crate::seal_spill::SEAL_SPILL_LEDGER_CAPACITY / 2;

/// Tells the spill ledger which bars the spill files still in `replaying/`
/// hold, so the mid-session replay cannot put an older copy over a fuller one
/// committed live since. Called after the boot drain, before any live flush.
///
/// Newest records first, at most `max` of them: a fuller copy can be missing
/// from these files only for the bars being written when the process died.
/// Past `max`, an older record is replayed unguarded, as all were before.
///
/// Cold, once per boot: one directory listing and at most `max` records read.
pub(crate) fn note_staged_copies_at_boot(
    spill: &crate::seal_spill::SealSpillWriter,
    spill_dir: &Path,
    max: usize,
) {
    let mut staged = live_spill_files(&spill_dir.join(SEAL_REPLAYING_SUBDIR));
    sort_by_write_time(&mut staged);
    let mut room = max;
    // O(1) EXEMPT: files the boot drain left staged, once per boot
    for path in staged.iter().rev() {
        let copies = staged_spill_tail(path, room);
        spill.note_staged_at_boot(&copies);
        room = room.saturating_sub(copies.len());
        if room == 0 {
            return;
        }
    }
}

/// The decodable seals among the last `max` records of a staged spill file; a
/// file that stops reading gives what came before. O(`max`), cold.
fn staged_spill_tail(path: &Path, max: usize) -> Vec<SerializedSeal> {
    use std::io::Seek;
    let mut tail = Vec::new();
    let record = u64::try_from(SEAL_SPILL_RECORD_SIZE).unwrap_or(u64::MAX);
    let max_u64 = u64::try_from(max).unwrap_or(u64::MAX);
    let Ok(mut file) = open_regular_file_nofollow(path) else {
        return tail;
    };
    let records = file.metadata().map_or(0, |meta| meta.len() / record);
    let from = records.saturating_sub(max_u64).saturating_mul(record);
    if file.seek(std::io::SeekFrom::Start(from)).is_err() {
        return tail;
    }
    let mut reader = BufReader::new(file);
    let mut seen = 0usize;
    // O(1) EXEMPT: at most `max` records, once per boot
    while seen < max
        && let Some(Some(read)) = next_spill_record(&mut reader, path)
    {
        seen += 1;
        if let SpillRecordRead::Seal(seal) = read {
            tail.push(seal);
        }
    }
    tail
}

// ---------------------------------------------------------------------------
// Mid-session spill replay (audit PR15, 2026-09-27)
// ---------------------------------------------------------------------------
//
// ## The gap this closes
//
// The boot drain above is the only reader of the seal spill. A seal rescued to
// disk at 10:05 therefore stayed out of `candles_*` until the NEXT boot, which
// on this box is the next trading morning: a whole session of candles missing
// from the database while the process that held them kept running. Measured
// 2026-08-20: `spilled: 541,519` in one session.
//
// ## The contract
//
// * **Health gate.** Nothing replays until the live writer has flushed
//   successfully and has not failed a flush for
//   [`SEAL_REPLAY_HEALTHY_SECS`]. A failed flush — live or replay — resets the
//   gate, so a flapping database is never fed a backlog.
// * **Live first.** A step runs only when the live drain left the ring empty.
//   The step itself runs on the writer's own cycle, so a live seal that
//   arrives during a replay flush waits in the channel for that flush, and
//   never loses its place to a replayed one. A cycle that catches up (next
//   point) starts no further step past 100 ms, so it holds the next live
//   cycle for at most that plus one step.
// * **Rate cap.** At most [`SEAL_REPLAY_SEALS_PER_CYCLE`] seals per writer
//   cycle (100 ms): ~5,000 seals a second, 541,519 in about two minutes.
//   Since 2026-10-21 the live flush is paced to once a second and the ring
//   holds seals in between, so with live traffic only one cycle a second
//   found the ring empty and the replay ran at 512 a second, a tenth of this
//   figure. The runner now counts the steps those held cycles skipped and
//   takes them on the cycle that empties the ring
//   (`SEAL_REPLAY_MAX_STEPS_PER_CYCLE`); the average is unchanged. The
//   figure is deliberately half the writer's measured capacity because the
//   database's WAL apply lag was still growing on 2026-09-08 (Assumed to hold
//   today; not re-measured).
// * **One bad record cannot stall the file.** A replay flush that fails halves
//   the next step (512 -> 256 -> ... -> 1) and a success doubles it back.
//   Two failures in a row at a step of ONE record, at the same position, skip
//   that record: it is counted as skipped, its bytes survive in `archive/`,
//   and an `error!` names it. Each failure also resets the health gate, so
//   isolating a poison record takes at least ten healthy minutes; a
//   database that is merely down never reaches a step of one.
// * **No loss while appending.** The live file is taken under the spill
//   writer's own append lock ([`SealSpillWriter::with_appends_paused`]), so a
//   seal appended at the same instant lands either in the staged file or in a
//   fresh one, never in a moved inode nothing reads.
// * **Same staging as boot.** Files move to `replaying/` and, once every
//   record is committed, to `archive/`. A crash mid-file leaves it in
//   `replaying/`, where the next boot (or this replay) reads it again, and the
//   candle tables' DEDUP keys `(ts, security_id, segment, feed)` collapse the
//   rows already written.
// * **A failed replay flush never re-spills.** The batch is discarded and the
//   file keeps its position, exactly as the boot drain does and for the same
//   reason: re-spilling a replayed seal would multiply it on disk.
//
// ## Honest limits
//
// * **Last write wins, so the spill ends on the fullest copy (audit PR41a).**
//   A replayed seal UPSERTs over whatever row the tables hold for its key. A
//   bar can be written more than once (a late tick amends the bar that just
//   sealed; the day-close seal can add carried volume), so until 2026-10-01 a
//   spilled original replayed over an amended copy written live meanwhile.
//   Now the spill writer keeps a ledger of the newest spilled bucket of every
//   slot (`seal_spill_ledger`): a fuller copy committed live is appended to
//   the spill behind the original, this replay drops a record the spill holds
//   a fuller copy of, and the boot drain never writes a copy less full than
//   one it already wrote. Counted on `tv_seal_spill_superseded_total{kind}`
//   and `tv_seal_writer_drain_total{kind="boot_superseded"}`.
//   A copy an earlier process left in `replaying/` is known too
//   (`note_staged_copies_at_boot`).
//   What is NOT covered: a crash between a live flush and its mirror append
//   (one drain cycle), and a mirror append that fails (counted as
//   `mirror_failed`, coded `error!`). In both, the next replay can still write
//   the older copy over the stored row. A dead-lettered original is covered
//   since 2026-12-24: before a confirmed spill file is archived, its fuller
//   copies of dead-lettered bars go to the boot summary, which the next boot
//   reads first (`keep_copies_fuller_than_dead_letters`). The boot drain does not read the
//   stored row to compare, because a database read per recovered seal is the
//   cost the spill exists to avoid.
// * **Clock steps.** A wall clock that steps backwards restarts the gate
//   (never opens it early), and makes a directory scan due at once.
//
// ## The database's word, not only the live writer's (audit PR41b)
//
// * **A health check reopens the gate.** The gate used to open only on clean
//   LIVE flushes, so a spill made after the last live write (the last flush
//   before the close failed) waited for the next boot. It now also opens
//   once the QuestDB WAL-suspension watcher has reported a clean probe after
//   the last failure and [`SEAL_REPLAY_HEALTHY_SECS`] have passed since it.
// * **A suspect table closes the gate and keeps the file.** An ILP `2xx` from
//   a WAL-suspended table is acknowledged and never applied (see
//   `wal_applied_watermark`). While the watcher reports a candle table suspended,
//   lagging, or itself blind, nothing replays. A file read to its end is not
//   archived until two more clean probes have reported, so one whole probe
//   ran after its last write. If suspicion begins first, the file is read
//   again, and so is the file being read: the DEDUP keys collapse what had
//   landed. Each is read again from its last CONFIRMED point (2026-12-24: two
//   clean probes and the durability lag behind it), not from its first record,
//   or a database that hiccups every few minutes would never let a large file
//   finish. Once a file has been parked the files are no longer replayed in
//   order, so until the backlog is empty each is read again whole. With no
//   watcher running (no probe ever seen), a finished file is archived at once,
//   as before.
// * **A flapping database is not a bad record.** A failed flush whose error is
//   the transport, the server's configuration, or the candle tables not yet
//   keyed says nothing about the record and never counts toward skipping it.
//   Any other failure at a step of one record counts as a strike, the first
//   one always and each later one only when the database accepted a write in
//   between (a clean live flush, or a clean probe, since the last failure).
//   Only [`SEAL_REPLAY_POISON_FAILURES`] strikes skip the record.
// * **One stuck file never holds the rest.** After
//   [`SEAL_REPLAY_STUCK_FAILURES`] failed flushes at one position with no
//   progress, the file is parked where it is for [`SEAL_REPLAY_PARK_SECS`] and
//   the replay moves to the next staged file. A parked file resumes at the
//   same position. Later files can then reach the database before an older
//   one; an older copy of a bucket the spill also holds newer is still dropped
//   by the PR41a ledger (a key the ledger could not track is not).
//
// ## The dead-letter file replays at boot only (audit row 36)
//
// Only the binary spill is replayed here. The NDJSON DLQ is the last-resort
// tier: a seal reaches it only when the spill append itself failed, which
// means the volume under the spill is failing. It also has no paused-append
// staging (`SealSpillWriter::with_appends_paused` has no DLQ counterpart), so
// moving its file mid-session could lose a seal appended at the same instant.
// So the DLQ stays with the boot drain: its seals are held on disk, not lost,
// and reach the candle tables on the next boot. Recorded in the plan as the
// decision for row 36.

/// How long the live writer must flush cleanly before a replay step may run.
pub const SEAL_REPLAY_HEALTHY_SECS: i64 = 60;

/// Most spilled seals re-ingested per replay step: one step per writer cycle
/// (every 100 ms), averaged over the cycles that hold live seals.
pub const SEAL_REPLAY_SEALS_PER_CYCLE: usize = 512;

/// Strikes against one record, at a step of one record and the same position,
/// before it is skipped as poison. A strike is a failure that was not the
/// transport (audit PR41b); after the first, only a failure that follows a
/// write the database accepted counts.
const SEAL_REPLAY_POISON_FAILURES: u32 = 2;

/// How often, while idle and healthy, the replay looks for spill files.
pub const SEAL_REPLAY_SCAN_EVERY_SECS: i64 = 30;

/// Files the replay gave up on for this process (unreadable, or the archive
/// rename failed). Bounded so a directory of broken files cannot grow it; past
/// the bound the replay stops looking for new files until the next boot.
const SEAL_REPLAY_SKIP_LIMIT: usize = 64;

/// Failed flushes at one position, with no progress, before the file is
/// parked and the replay moves on (audit PR41b). Nine halvings take a step
/// from [`SEAL_REPLAY_SEALS_PER_CYCLE`] down to one record, so twelve leaves
/// the poison isolation three attempts at a step of one before parking.
pub const SEAL_REPLAY_STUCK_FAILURES: u32 = 12;

/// How long a parked file waits before the replay resumes it (audit PR41b).
pub const SEAL_REPLAY_PARK_SECS: i64 = 600;

/// Most files parked, or read to their end and waiting for the database to
/// confirm them, at once. Same bound as [`SEAL_REPLAY_SKIP_LIMIT`]; a full list
/// keeps the file where it is rather than dropping it.
const SEAL_REPLAY_HELD_LIMIT: usize = SEAL_REPLAY_SKIP_LIMIT;

/// Clean probes that must report after a file's last write before it is
/// archived. Two, so one whole probe started after that write.
const SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES: u64 = 2;

/// What the QuestDB WAL-suspension watcher last reported about the candle
/// tables, as the replay reads it (audit PR41b, Wave-27 DA-13b; the candle
/// tables alone since 2026-12-24).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayProbe {
    /// Clean probes reported so far this process. `0` with `suspect == false`
    /// and `expected == false` means no watcher runs in this process, and the
    /// replay behaves as before PR41b.
    pub clean_probes: u64,
    /// `true` while a candle table is suspended or lagging, or the probe is
    /// blind.
    pub suspect: bool,
    /// DA-13a review: this process will run the watcher
    /// ([`crate::wal_applied_watermark::AppliedWatermark::mark_probe_expected`]),
    /// although it may not have reported yet. Before its first verdict
    /// `clean_probes == 0 && !suspect` reads exactly like "no watcher", and the
    /// replay used to archive on a bare 2xx in that window.
    pub expected: bool,
    /// Wave-27 (DA-13b): monotonic count of WAL-suspicion episodes observed.
    /// Any change between two reads proves a suspicion episode opened (even if
    /// it closed before the second read) and forces rewind + distrust.
    pub suspect_episodes: u64,
}

impl ReplayProbe {
    /// The process-global watcher's current view of the candle tables. A
    /// mid-read transition reports suspect
    /// ([`crate::candle_sink_view::CandleSinkView::read`]).
    #[must_use]
    pub fn current() -> Self {
        let wm = crate::wal_applied_watermark::applied_watermark();
        let candles = wm.candle_sink();
        Self {
            clean_probes: candles.clean_probes,
            suspect: candles.suspect,
            expected: wm.is_probe_expected(),
            suspect_episodes: candles.episodes,
        }
    }

    /// `true` once a watcher is expected or any probe has reported, clean or
    /// not: a finished file then waits for two clean probes behind it.
    const fn is_running(self) -> bool {
        self.expected || self.clean_probes > 0 || self.suspect
    }
}

/// Why a replay flush failed, as far as it bears on the record (audit PR41b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayFlushFailure {
    /// The transport, the server's configuration or authentication, or the
    /// candle tables not yet keyed. Says nothing about the record.
    Environment,
    /// The database answered and refused the batch, or the cause is unknown.
    Refused,
}

/// Returns `true` for the six `questdb::ErrorCode` variants that describe a
/// transport, auth, TLS, config, or protocol failure rather than a bad row.
fn is_environment_questdb_code(code: questdb::ErrorCode) -> bool {
    matches!(
        code,
        questdb::ErrorCode::SocketError
            | questdb::ErrorCode::CouldNotResolveAddr
            | questdb::ErrorCode::AuthError
            | questdb::ErrorCode::TlsError
            | questdb::ErrorCode::HttpNotSupported
            | questdb::ErrorCode::ConfigError
    )
}

/// Classify a replay flush failure. O(chain length), cold.
fn classify_replay_flush_failure(err: &anyhow::Error) -> ReplayFlushFailure {
    if err
        .downcast_ref::<crate::shadow_candle_writer::CandleTablesNotKeyed>()
        .is_some()
    {
        return ReplayFlushFailure::Environment;
    }
    if let Some(ilp_err) = err.downcast_ref::<crate::tick_ilp::TickIlpError>() {
        return match ilp_err {
            crate::tick_ilp::TickIlpError::Library(e) => {
                if is_environment_questdb_code(e.code()) {
                    ReplayFlushFailure::Environment
                } else {
                    ReplayFlushFailure::Refused
                }
            }
            crate::tick_ilp::TickIlpError::Send(e) => {
                if e.retryable || matches!(e.status, Some(401 | 403 | 404 | 429 | 500..=599)) {
                    ReplayFlushFailure::Environment
                } else {
                    ReplayFlushFailure::Refused
                }
            }
            crate::tick_ilp::TickIlpError::Encoder(_) => ReplayFlushFailure::Refused,
        };
    }
    match err
        .downcast_ref::<questdb::Error>()
        .map(questdb::Error::code)
    {
        Some(code) if is_environment_questdb_code(code) => ReplayFlushFailure::Environment,
        _ => ReplayFlushFailure::Refused,
    }
}

/// What one [`MidSessionReplay::step`] did. Every field maps to a
/// `tv_seal_replay_total{kind=...}` label emitted by the writer loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayOutcome {
    /// Live spill files moved into `replaying/` this step.
    pub files_staged: usize,
    /// Spilled seals a successful flush committed to QuestDB this step.
    pub seals_reingested: usize,
    /// Records that could not be decoded or appended. Their bytes survive in
    /// `archive/`.
    pub records_skipped: usize,
    /// Files fully replayed and moved to `archive/` this step.
    pub files_archived: usize,
    /// `true` when this step's flush failed. The file keeps its position and
    /// the health gate resets.
    pub flush_failed: bool,
    /// Files parked after [`SEAL_REPLAY_STUCK_FAILURES`] failed flushes at one
    /// position, so the next file could go ahead (audit PR41b).
    pub files_parked: usize,
    /// Files to be read again from their start because the database became
    /// suspect before it confirmed them (audit PR41b). Set by
    /// [`MidSessionReplay::observe_probe`]; the runner folds it in.
    pub files_rewound: usize,
}

impl ReplayOutcome {
    /// `true` if the step did nothing at all.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.files_staged == 0
            && self.seals_reingested == 0
            && self.records_skipped == 0
            && self.files_archived == 0
            && !self.flush_failed
            && self.files_parked == 0
            && self.files_rewound == 0
    }

    /// `true` if the step committed seals and nothing went wrong, so another
    /// step may follow it in the same writer cycle.
    pub(crate) const fn may_continue(&self) -> bool {
        self.seals_reingested > 0
            && !self.flush_failed
            && self.files_parked == 0
            && self.files_rewound == 0
    }

    /// Add a later step of the same writer cycle to this one.
    pub(crate) fn absorb(&mut self, later: Self) {
        self.files_staged += later.files_staged;
        self.seals_reingested += later.seals_reingested;
        self.records_skipped += later.records_skipped;
        self.files_archived += later.files_archived;
        self.flush_failed |= later.flush_failed;
        self.files_parked += later.files_parked;
        self.files_rewound += later.files_rewound;
    }
}

/// The file being replayed and how far into it the database has confirmed.
#[derive(Debug)]
struct ReplayCursor {
    path: PathBuf,
    /// Byte offset of the first record not yet committed. Always a multiple
    /// of [`SEAL_SPILL_RECORD_SIZE`].
    offset: u64,
    /// Records read per step, 1..=[`SEAL_REPLAY_SEALS_PER_CYCLE`]. Halved by
    /// a failed flush, doubled by a clean one.
    step_records: usize,
    /// Strikes against the record at `offset`, at a step of one record. See
    /// [`SEAL_REPLAY_POISON_FAILURES`].
    single_record_failures: u32,
    /// Failed flushes at `offset` since it last moved, of any kind and any
    /// step size. See [`SEAL_REPLAY_STUCK_FAILURES`].
    failures_at_offset: u32,
    /// `(clean live flushes, clean probes)` seen at the last failed flush.
    /// Either moving on since means the database accepted something in
    /// between.
    evidence_mark: (u64, u64),
    /// Some seal of this file was skipped (undecodable, or refused in every
    /// attempt): when finished the file goes to `refused/`, never `archive/`
    /// (PR40b-f).
    refused: bool,
    /// Byte offset below which every undecodable record has already been
    /// counted, so a step re-read after a failed flush or a rewind does not
    /// count (and page) the same record again (row 296).
    counted_through: u64,
    /// The same for a seal skipped as refused in every attempt.
    refused_counted_through: u64,
    /// The same for a seal the writer refused to append; moved only when
    /// the step that read it is committed.
    append_counted_through: u64,
    /// Everything before this offset is confirmed: two clean probes and the
    /// durability lag passed after its last flush with no suspicion episode.
    confirmed_offset: u64,
    /// Offsets written and not confirmed yet, oldest first, at most
    /// [`REPLAY_MARKS_MAX`].
    marks: Vec<ReplayMark>,
}

/// Every record before `offset` was flushed by the time of this mark.
#[derive(Clone, Copy, Debug)]
struct ReplayMark {
    offset: u64,
    clean_probes: u64,
    episode: u64,
    mono_secs: u64,
}

/// Least seconds between two marks of one file.
const REPLAY_MARK_EVERY_SECS: u64 = 10;
/// Most marks a file holds. A mark is confirmed about two minutes after it is
/// made, so 32 at one per ten seconds never fill while probes report.
const REPLAY_MARKS_MAX: usize = 32;

/// `true` once two clean probes and the durability lag have passed since
/// `(clean_probes, mono_secs)` with no suspicion episode after `episode`.
fn replay_write_confirmed(
    probe: ReplayProbe,
    now_mono_secs: u64,
    (clean_probes, episode, mono_secs): (u64, u64, u64),
) -> bool {
    probe.clean_probes >= clean_probes.saturating_add(SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES)
        && now_mono_secs
            >= mono_secs.saturating_add(crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS)
        && probe.suspect_episodes == episode
}

impl ReplayCursor {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            step_records: SEAL_REPLAY_SEALS_PER_CYCLE,
            single_record_failures: 0,
            failures_at_offset: 0,
            evidence_mark: (0, 0),
            refused: false,
            counted_through: 0,
            refused_counted_through: 0,
            append_counted_through: 0,
            confirmed_offset: 0,
            marks: Vec::new(),
        }
    }

    /// Go back to the last confirmed offset, or to the first record when
    /// `whole`. Returns `true` when that moved the offset.
    fn rewind(&mut self, whole: bool) -> bool {
        if whole {
            self.confirmed_offset = 0;
        }
        self.marks.clear();
        if self.offset <= self.confirmed_offset {
            return false;
        }
        self.offset = self.confirmed_offset;
        self.step_records = SEAL_REPLAY_SEALS_PER_CYCLE;
        self.single_record_failures = 0;
        self.failures_at_offset = 0;
        true
    }

    /// Move `confirmed_offset` up to the newest mark the watcher confirmed.
    /// O([`REPLAY_MARKS_MAX`]).
    fn confirm_marks(&mut self, probe: ReplayProbe, now_mono_secs: u64) {
        let confirmed = self
            .marks
            .iter()
            .take_while(|m| {
                replay_write_confirmed(
                    probe,
                    now_mono_secs,
                    (m.clean_probes, m.episode, m.mono_secs),
                )
            })
            .count();
        if let Some(last) = self.marks.drain(..confirmed).next_back() {
            self.confirmed_offset = last.offset;
        }
    }

    /// Remember that everything before `offset` is now written.
    fn mark_written(&mut self, probe: ReplayProbe, mono_secs: u64) {
        let due = self
            .marks
            .last()
            .is_none_or(|m| mono_secs >= m.mono_secs.saturating_add(REPLAY_MARK_EVERY_SECS));
        if due && self.marks.len() < REPLAY_MARKS_MAX {
            self.marks.push(ReplayMark {
                offset: self.offset,
                clean_probes: probe.clean_probes,
                episode: probe.suspect_episodes,
                mono_secs,
            });
        }
    }
}

/// A file set aside after it stopped making progress. Resumes at its cursor.
#[derive(Debug)]
struct ParkedFile {
    cursor: ReplayCursor,
    /// Monotonic second (`wal_applied_watermark::mono_nanos() / 1_000_000_000`)
    /// from which the replay may resume it.
    retry_at: u64,
}

/// A file read to its end, waiting for the database to confirm it.
#[derive(Debug)]
struct AwaitingArchive {
    path: PathBuf,
    /// The file holds a seal the replay skipped: it goes to `refused/`.
    refused: bool,
    /// Seals given up on that are still to be reported, once, when the file
    /// leaves `replaying/` (row 296). Non-zero only for a file the boot drain
    /// handed over (DA-13a review); the replay reports its own as it reads.
    unrecovered: usize,
    /// Clean probes reported when its last record was flushed.
    clean_probes_at_finish: u64,
    /// Wave-27 (DA-13b): suspicion episode count at finish; any increment
    /// invalidates confirmation even if suspicion cleared before the next check.
    first_episode: u64,
    /// Wave-31 (DA-13b): monotonic second at finish; file waits at least
    /// `WATERMARK_DURABILITY_LAG_SECS` on monotonic time before archival.
    finished_mono_secs: u64,
}

/// Mid-session replay of the seal spill. Owned by the seal writer runner and
/// stepped after the live drain: once per writer cycle, plus the steps that
/// cycles holding live seals skipped.
///
/// Cold path: runs on the writer loop inside `block_in_place`, never on the
/// frame drain. Each step opens the staged file, reads at most
/// [`SEAL_REPLAY_SEALS_PER_CYCLE`] records into a reused buffer and flushes
/// them once: O(records) per step, bounded by the cap. The parked and
/// awaiting lists hold at most [`SEAL_REPLAY_HELD_LIMIT`] files each and are
/// scanned linearly once per step at most.
#[derive(Debug, Default)]
pub struct MidSessionReplay {
    /// Wall-clock second of the first clean live flush since the last failure.
    healthy_since: Option<i64>,
    /// Wall-clock second of the last failed flush, live or replay.
    last_failure_secs: Option<i64>,
    /// Clean probes reported when that failure happened.
    clean_probes_at_failure: u64,
    /// Clean live flushes seen this process.
    live_ok_flushes: u64,
    /// The watcher's view as of the last [`Self::observe_probe`].
    probe: ReplayProbe,
    /// A suspicion began or ended since the last step (audit PR L, L2): the
    /// next step tells the spill ledger to stop trusting the commits it
    /// recorded, so an equal copy re-read after a false ack is written again.
    distrust_pending: bool,
    /// Wall-clock second of the last directory scan.
    last_scan: Option<i64>,
    /// Monotonic second (`wal_applied_watermark::mono_nanos() / 1_000_000_000`)
    /// observed by this replay for `WATERMARK_DURABILITY_LAG_SECS` and
    /// `SEAL_REPLAY_PARK_SECS` (immune to NTP wall-clock steps).
    mono_secs: u64,
    cursor: Option<ReplayCursor>,
    /// Files given up on for this process. See [`SEAL_REPLAY_SKIP_LIMIT`].
    skipped: Vec<PathBuf>,
    /// Files set aside after they stopped making progress.
    parked: Vec<ParkedFile>,
    /// Files read to their end, waiting for a clean probe behind them.
    awaiting_archive: Vec<AwaitingArchive>,
    /// The cursors of files this replay read to their end and has not
    /// archived, so one read again resumes at its confirmed offset. At most
    /// [`SEAL_REPLAY_HELD_LIMIT`]; past it a file is read again whole.
    finished: Vec<ReplayCursor>,
    /// A file was parked and the backlog has not been empty since, so files
    /// are not replayed in the order they were written.
    out_of_order: bool,
    /// The dead-letter folder, known once the boot drain ran. See
    /// [`keep_copies_fuller_than_dead_letters`].
    dead_letter_dir: Option<PathBuf>,
    /// Reused decode buffer, at most one step's worth of seals.
    batch: Vec<BufferedSeal>,
    /// The file offset of each seal in `batch`, same order, so a seal the
    /// writer refuses is counted once however often its step is re-read
    /// (row 296). Reused like `batch`.
    batch_offsets: Vec<u64>,
    /// The archive quiesce lock (2026-12-24): `None` is the process lock,
    /// tests set their own.
    quiesce: Option<&'static ArchiveQuiesce>,
    /// The last step waited for that lock, so one wait is counted once.
    quiesce_held: bool,
}

/// Spill files every live [`MidSessionReplay`] in this process holds parked
/// (plan item 51d). One replay runs in production, so this is its count; the
/// 1-minute cross-check reads it to tell a parked file from one still queued.
/// O(1).
static PARKED_REPLAY_FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Adds `delta` (+1 or -1) to [`PARKED_REPLAY_FILES`], never below zero. O(1).
fn note_parked_replay_files(delta: isize) {
    // The closure always returns Some, so the update cannot fail.
    PARKED_REPLAY_FILES
        .fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |n| Some(n.saturating_add_signed(delta)),
        )
        .ok();
}

/// How many spill files the mid-session replay holds parked after
/// [`SEAL_REPLAY_STUCK_FAILURES`] failed flushes (plan item 51d). O(1).
#[must_use]
pub fn parked_replay_files() -> usize {
    PARKED_REPLAY_FILES.load(std::sync::atomic::Ordering::Acquire)
}

impl Drop for MidSessionReplay {
    /// A replay that goes away takes its parked files out of the count. O(1).
    fn drop(&mut self) {
        let parked = self.parked.len();
        PARKED_REPLAY_FILES
            .fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |n| Some(n.saturating_sub(parked)),
            )
            .ok();
    }
}

impl MidSessionReplay {
    /// Feed one live drain outcome into the health gate.
    ///
    /// A cycle that popped seals and did not flush them is a failure and
    /// resets the gate. A clean flush starts the clock if it is not running.
    /// An idle cycle says nothing about the database and changes nothing.
    pub fn observe(&mut self, drain: &DrainOutcome, now_unix_secs: i64) {
        // A clock that stepped backwards restarts the gate rather than
        // leaving it shut until the clock catches up (or opening it early).
        if self
            .healthy_since
            .is_some_and(|since| now_unix_secs < since)
        {
            self.healthy_since = Some(now_unix_secs);
        }
        if let Some(last_failure) = self.last_failure_secs.as_mut() {
            *last_failure = (*last_failure).min(now_unix_secs);
        }
        if drain.ring_seals_popped > 0 && !drain.flushed_ok {
            self.note_failure(now_unix_secs);
        } else if drain.flushed_ok {
            self.live_ok_flushes = self.live_ok_flushes.saturating_add(1);
            if self.healthy_since.is_none() {
                self.healthy_since = Some(now_unix_secs);
            }
        }
    }

    /// Feed the QuestDB watcher's current view into the replay (audit PR41b).
    /// Returns how many files are to be read again, from their last confirmed
    /// record, because the database turned suspect before it confirmed them.
    ///
    /// O([`SEAL_REPLAY_HELD_LIMIT`]) on the transition into suspicion, O(1)
    /// otherwise.
    pub fn observe_probe(&mut self, probe: ReplayProbe, now_unix_secs: i64) -> usize {
        if let Some(last_failure) = self.last_failure_secs.as_mut() {
            *last_failure = (*last_failure).min(now_unix_secs);
        }
        let entering = probe.suspect && !self.probe.suspect;
        let episode_changed = probe.suspect_episodes != self.probe.suspect_episodes;
        if probe.suspect != self.probe.suspect || episode_changed {
            self.distrust_pending = true;
        }
        self.probe = probe;
        if probe.suspect {
            // Suspect: nothing replays, and the gate must be earned again.
            self.note_failure(now_unix_secs);
        }
        if !entering && !episode_changed {
            return 0;
        }
        // Every ack since the last clean probe may have been a lie, so what
        // was read since then is read again. The DEDUP keys collapse what did
        // land; the file is never archived on an unconfirmed read.
        // Resuming at the confirmed offset is safe only while the files are
        // read in order: a parked older file could otherwise put an older copy
        // over a confirmed row that is not read again.
        let whole = self.out_of_order;
        let mut rewound = 0usize;
        if let Some(cursor) = self.cursor.as_mut()
            && cursor.rewind(whole)
        {
            rewound += 1;
        }
        // O(1) EXEMPT: at most SEAL_REPLAY_HELD_LIMIT entries, once per suspicion
        for parked in &mut self.parked {
            if parked.cursor.rewind(whole) {
                rewound += 1;
            }
        }
        // A file waiting for confirmation leaves the list, so the next scan
        // picks it up again and reads it from its last confirmed record.
        rewound += self.awaiting_archive.len();
        self.awaiting_archive.clear();
        self.finished.retain_mut(|cursor| {
            cursor.rewind(whole);
            cursor.confirmed_offset > 0
        });
        if rewound > 0 {
            warn!(
                files_rewound = rewound,
                "seal replay: QuestDB reports a suspended or lagging table — files the \
                 replay wrote since the last clean check are read again from their last \
                 confirmed record once it is healthy"
            );
        }
        rewound
    }

    /// DA-13a/DA-13b: take a file the boot drain flushed while a QuestDB
    /// watcher is expected or running. It waits in the awaiting list until
    /// [`SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES`] clean probes AND
    /// `WATERMARK_DURABILITY_LAG_SECS` on monotonic time have passed with no
    /// suspicion episode.
    fn adopt_boot_flushed(
        &mut self,
        path: PathBuf,
        unrecovered: usize,
        clean_probes_at_finish: u64,
        first_episode: u64,
        finished_mono_secs: u64,
    ) -> bool {
        if self.awaiting_archive.len() >= SEAL_REPLAY_HELD_LIMIT {
            return false;
        }
        let mono = self.mono_secs.max(finished_mono_secs);
        self.mono_secs = mono;
        self.awaiting_archive.push(AwaitingArchive {
            path,
            refused: unrecovered > 0,
            unrecovered,
            clean_probes_at_finish,
            first_episode,
            finished_mono_secs: mono,
        });
        true
    }

    /// Close the gate and remember when, for the probe path to reopen it.
    fn note_failure(&mut self, now_unix_secs: i64) {
        self.healthy_since = None;
        self.last_failure_secs = Some(now_unix_secs);
        self.clean_probes_at_failure = self.probe.clean_probes;
    }

    /// `true` once the database is healthy enough to take a replay step:
    /// never while the watcher reports a suspect table; otherwise once the
    /// live writer has flushed cleanly for [`SEAL_REPLAY_HEALTHY_SECS`] with no
    /// failure since, or once a clean probe has reported after the last
    /// failure and [`SEAL_REPLAY_HEALTHY_SECS`] have passed since it.
    #[must_use]
    pub fn is_healthy(&self, now_unix_secs: i64) -> bool {
        if self.probe.suspect {
            return false;
        }
        let live = self
            .healthy_since
            .is_some_and(|since| now_unix_secs.saturating_sub(since) >= SEAL_REPLAY_HEALTHY_SECS);
        let quiet_since_failure = self.last_failure_secs.is_none_or(|at| {
            now_unix_secs >= at && now_unix_secs.saturating_sub(at) >= SEAL_REPLAY_HEALTHY_SECS
        });
        let probe = self.probe.clean_probes > self.clean_probes_at_failure && quiet_since_failure;
        live || probe
    }

    /// Conservatively reports whether running `observe(&DrainOutcome::default(), now)`,
    /// `observe_probe(probe, now)`, and `step(..., ring_is_empty, now)` could perform
    /// any blocking work (disk I/O, network I/O, or taking the spill writer's mutex).
    /// Returns `false` ONLY when every branch is provably pure in-memory work. O(1).
    #[must_use]
    pub(crate) fn step_may_block(
        &self,
        probe: ReplayProbe,
        ring_is_empty: bool,
        now_unix_secs: i64,
    ) -> bool {
        if self.distrust_pending
            || probe.suspect != self.probe.suspect
            || probe.suspect_episodes != self.probe.suspect_episodes
            || !self.awaiting_archive.is_empty()
        {
            return true;
        }
        if !ring_is_empty {
            return false;
        }
        let healthy = if probe.suspect {
            false
        } else {
            let live = self.healthy_since.is_some_and(|since| {
                let clamped = since.min(now_unix_secs);
                now_unix_secs.saturating_sub(clamped) >= SEAL_REPLAY_HEALTHY_SECS
            });
            let quiet_since_failure = self.last_failure_secs.is_none_or(|at| {
                let clamped = at.min(now_unix_secs);
                now_unix_secs.saturating_sub(clamped) >= SEAL_REPLAY_HEALTHY_SECS
            });
            live || (probe.clean_probes > self.clean_probes_at_failure && quiet_since_failure)
        };
        if !healthy {
            return false;
        }
        if self.cursor.is_some() {
            return true;
        }
        if self.skipped.len() >= SEAL_REPLAY_SKIP_LIMIT {
            return false;
        }
        self.last_scan.is_none_or(|at| {
            now_unix_secs < at || now_unix_secs.saturating_sub(at) >= SEAL_REPLAY_SCAN_EVERY_SECS
        })
    }

    /// The file currently being replayed, if any.
    #[cfg(test)]
    fn current_file(&self) -> Option<&Path> {
        self.cursor.as_ref().map(|c| c.path.as_path())
    }

    /// Run one replay step.
    ///
    /// `ring_is_empty` is whether the live drain left the ring empty this
    /// cycle; a step never runs behind live work. `WATERMARK_DURABILITY_LAG_SECS`
    /// archival confirmation and `SEAL_REPLAY_PARK_SECS` park timers are
    /// evaluated strictly on process monotonic seconds
    /// (`wal_applied_watermark::mono_nanos() / 1_000_000_000`).
    pub fn step<S: SealSink>(
        &mut self,
        writer: &mut S,
        spill: &crate::seal_spill::SealSpillWriter,
        spill_dir: &Path,
        ring_is_empty: bool,
        now_unix_secs: i64,
    ) -> ReplayOutcome {
        let mono_secs = crate::wal_applied_watermark::mono_nanos() / 1_000_000_000;
        self.step_at_mono(
            writer,
            spill,
            spill_dir,
            ring_is_empty,
            now_unix_secs,
            mono_secs,
        )
    }

    /// Inner step with explicit monotonic second for deterministic testing of
    /// `WATERMARK_DURABILITY_LAG_SECS` and `SEAL_REPLAY_PARK_SECS`.
    fn step_at_mono<S: SealSink>(
        &mut self,
        writer: &mut S,
        spill: &crate::seal_spill::SealSpillWriter,
        spill_dir: &Path,
        ring_is_empty: bool,
        now_unix_secs: i64,
        mono_secs: u64,
    ) -> ReplayOutcome {
        let mono_secs = self.mono_secs.max(mono_secs);
        self.mono_secs = mono_secs;
        if let Some(last_failure) = self.last_failure_secs.as_mut() {
            *last_failure = (*last_failure).min(now_unix_secs);
        }
        if std::mem::take(&mut self.distrust_pending) {
            spill.distrust_commits();
        }
        let mut outcome = ReplayOutcome::default();
        self.archive_confirmed(mono_secs, &mut outcome);
        if !self.probe.suspect {
            for cursor in self.cursor.iter_mut().chain(&mut self.finished) {
                cursor.confirm_marks(self.probe, mono_secs);
            }
        }
        if !ring_is_empty || !self.is_healthy(now_unix_secs) {
            return outcome;
        }
        if self.cursor.is_none() {
            // A clock that stepped backwards makes the scan due at once.
            let due = self.last_scan.is_none_or(|at| {
                now_unix_secs < at
                    || now_unix_secs.saturating_sub(at) >= SEAL_REPLAY_SCAN_EVERY_SECS
            });
            if !due || self.skipped.len() >= SEAL_REPLAY_SKIP_LIMIT {
                return outcome;
            }
            self.last_scan = Some(now_unix_secs);
            outcome.files_staged = stage_live_spill_files(spill, spill_dir);
            let Some(path) = self.next_staged_file(spill_dir, mono_secs) else {
                // Z6: every staged file is consumed. With nothing parked,
                // waiting for confirmation or given up on, every copy appended
                // up to the last clean staging has been replayed, so the spill
                // ledger can forget the bars that can no longer be written.
                if self.parked.is_empty()
                    && self.awaiting_archive.is_empty()
                    && self.skipped.is_empty()
                {
                    self.out_of_order = false;
                    self.finished.clear();
                    let forgotten = spill.forget_replayed();
                    if forgotten > 0 {
                        tracing::debug!(
                            forgotten,
                            "seal replay: spill ledger forgot bars whose copies are all replayed"
                        );
                    }
                }
                return outcome;
            };
            // A parked file resumes where it stopped.
            let cursor = match self.parked.iter().position(|p| p.cursor.path == path) {
                Some(at) => {
                    let mut cursor = self.parked.swap_remove(at).cursor;
                    note_parked_replay_files(-1);
                    cursor.failures_at_offset = 0;
                    info!(
                        ?path,
                        offset = cursor.offset,
                        "seal replay: resuming a parked spill file"
                    );
                    cursor
                }
                None => {
                    let again = self.finished.iter().position(|c| c.path == path);
                    let cursor = match again {
                        Some(at) => self.finished.swap_remove(at),
                        None => ReplayCursor::new(path),
                    };
                    info!(
                        path = ?cursor.path,
                        offset = cursor.offset,
                        files_staged = outcome.files_staged,
                        "seal replay: re-ingesting a spill file mid-session"
                    );
                    cursor
                }
            };
            self.cursor = Some(cursor);
        }
        self.advance(writer, spill, now_unix_secs, mono_secs, &mut outcome);
        outcome
    }

    /// Archive every file the database has confirmed: two clean probes AND
    /// `WATERMARK_DURABILITY_LAG_SECS` on monotonic time have passed since its
    /// last record was flushed, with no suspicion episode intervening.
    fn archive_confirmed(&mut self, mono_secs: u64, outcome: &mut ReplayOutcome) {
        let mono_secs = self.mono_secs.max(mono_secs);
        self.mono_secs = mono_secs;
        if self.probe.suspect || self.awaiting_archive.is_empty() {
            return;
        }
        let probe = self.probe;
        let mut i = 0usize;
        // O(1) EXEMPT: at most SEAL_REPLAY_HELD_LIMIT entries, cold writer cycle
        while i < self.awaiting_archive.len() {
            let entry = &self.awaiting_archive[i];
            let finished = (
                entry.clean_probes_at_finish,
                entry.first_episode,
                entry.finished_mono_secs,
            );
            if !replay_write_confirmed(probe, mono_secs, finished) {
                i += 1;
                continue;
            }
            let entry = self.awaiting_archive.swap_remove(i);
            self.finished.retain(|cursor| cursor.path != entry.path);
            keep_copies_fuller_than_dead_letters(
                &entry.path,
                entry.refused,
                self.dead_letter_dir.as_deref(),
            );
            match archive_staged(&entry.path, entry.refused) {
                Ok(()) => {
                    outcome.files_archived += 1;
                    outcome.records_skipped += entry.unrecovered;
                    info!(
                        path = ?entry.path,
                        refused = entry.refused,
                        "seal replay: spill file re-ingested, confirmed by QuestDB, archived"
                    );
                }
                Err(err) => {
                    warn!(path = ?entry.path, ?err, "seal replay: archive rename failed");
                    self.give_up_on(entry.path);
                }
            }
        }
    }

    /// Oldest staged spill file not given up on, not waiting for
    /// confirmation, and not parked (or parked and due on monotonic time).
    fn next_staged_file(&self, spill_dir: &Path, mono_secs: u64) -> Option<PathBuf> {
        let replaying = spill_dir.join(SEAL_REPLAYING_SUBDIR);
        // O(1) EXEMPT: cold directory listing, at most once per scan interval
        let mut staged: Vec<PathBuf> = std::fs::read_dir(&replaying)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_seal_file(p) && staged_kind(p) == Some(StagedKind::Spill))
            .filter(|p| !self.skipped.contains(p))
            .filter(|p| !self.awaiting_archive.iter().any(|a| &a.path == p))
            .filter(|p| {
                self.parked
                    .iter()
                    .find(|parked| &parked.cursor.path == p)
                    .is_none_or(|parked| mono_secs >= parked.retry_at)
            })
            .collect();
        sort_by_write_time(&mut staged);
        staged.into_iter().next()
    }

    /// Give up on the current file for this process. The next boot's drain
    /// retries it.
    fn skip_current(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            self.give_up_on(cursor.path);
        }
        // Scan again at once: another file may be waiting.
        self.last_scan = None;
    }

    fn give_up_on(&mut self, path: PathBuf) {
        self.skipped.push(path);
        if self.skipped.len() == SEAL_REPLAY_SKIP_LIMIT {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                files_skipped = SEAL_REPLAY_SKIP_LIMIT,
                "seal replay: gave up on too many spill files — the replay stops for \
                 this process and the next boot's drain retries them"
            );
        }
    }

    /// Replay up to one step's worth of records from the cursor.
    fn advance<S: SealSink>(
        &mut self,
        writer: &mut S,
        spill: &crate::seal_spill::SealSpillWriter,
        now_unix_secs: i64,
        mono_secs: u64,
        outcome: &mut ReplayOutcome,
    ) {
        self.advance_with_probe(
            writer,
            spill,
            now_unix_secs,
            mono_secs,
            outcome,
            &ReplayProbe::current,
        );
    }

    /// Inner step engine parameterized by probe reader so unit tests can drive
    /// pre/post flush probe transitions without mutating process-global state.
    fn advance_with_probe<S: SealSink, F: Fn() -> ReplayProbe>(
        &mut self,
        writer: &mut S,
        spill: &crate::seal_spill::SealSpillWriter,
        now_unix_secs: i64,
        mono_secs: u64,
        outcome: &mut ReplayOutcome,
        probe_fn: &F,
    ) {
        let Some(cursor) = self.cursor.as_ref() else {
            return;
        };
        // The last read of this step found a bar of an earlier day and the
        // archiver still holds the lock: do not read (and log a damaged
        // record of) the same step ten times a second meanwhile.
        let quiesce = self.quiesce.unwrap_or_else(default_quiesce);
        if self.quiesce_held && quiesce.try_shared().is_none() {
            return;
        }
        let path = cursor.path.clone();
        let offset = cursor.offset;
        let step_records = cursor.step_records;
        let Some((records_read, at_eof)) = self.read_step(&path, offset, step_records, outcome)
        else {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                "seal replay: a staged spill file could not be read — left staged for the \
                 next boot's drain"
            );
            self.skip_current();
            return;
        };

        // 2026-12-24 audit: a bar of an earlier day may belong to a partition
        // the archiver is copying right now. A fuller copy of a stored bar
        // changes neither count() nor max(ts), so it would be dropped with the
        // partition, unseen. Take the writer's side of the archive lock for
        // this step; while the archiver holds it the cursor stays and the
        // next cycle reads the step again (never a wait: this task also
        // writes the live candles).
        let _old_day_hold = if holds_an_earlier_day(&self.batch, now_unix_secs) {
            let Some(guard) = quiesce.try_shared() else {
                if !std::mem::replace(&mut self.quiesce_held, true) {
                    note_quiesce_held(QuiesceWriter::SealReplay);
                }
                return;
            };
            Some(guard)
        } else {
            None
        };
        self.quiesce_held = false;

        // Keep in `self.batch` only the seals handed to the writer, so a clean
        // flush can record exactly those as committed (Z6).
        // Refused seals of this step not counted by an earlier read of it
        // (row 296). Counted only once the step is committed below: a failed
        // flush re-reads the same records, which must not count them twice.
        let append_counted_through = self
            .cursor
            .as_ref()
            .map_or(0, |cursor| cursor.append_counted_through);
        let mut refused_in_step = 0usize;
        let mut fresh_refused = 0usize;
        let mut index = 0usize;
        let offsets = &self.batch_offsets;
        self.batch.retain(|seal| {
            let record_offset = offsets.get(index).copied().unwrap_or(u64::MAX);
            index += 1;
            // Audit PR41a, Z6: a fuller copy of this bar was already committed
            // (live, or by an earlier replay step: a later file replayed
            // before this parked one resumed). Writing this one would put the
            // older copy over the stored row. Counted by the spill.
            if spill.replay_is_superseded(seal) {
                return false;
            }
            if let Err(append_err) = writer.append_seal(seal) {
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?append_err,
                    security_id = seal.security_id,
                    "seal replay: append failed for a spilled seal"
                );
                refused_in_step += 1;
                if record_offset >= append_counted_through {
                    fresh_refused += 1;
                }
                return false;
            }
            true
        });
        let mut post_flush_clean_probes: Option<(u64, u64)> = None;
        let mut finish_mono_secs = mono_secs;
        let appended = self.batch.len();
        if appended > 0 {
            let pre = probe_fn();
            if pre.suspect {
                writer.discard_pending();
                outcome.files_rewound += self.observe_probe(pre, now_unix_secs);
                return;
            }
            let flush_started = std::time::Instant::now();
            if let Err(flush_err) = writer.flush() {
                writer.discard_pending();
                outcome.flush_failed = true;
                self.on_replay_flush_failed(&path, offset, &flush_err, mono_secs, outcome);
                self.note_failure(now_unix_secs);
                return;
            }
            // Wave-28 / Wave-32 F11: advance monotonic finish timestamp by
            // flush elapsed duration and capture `post.clean_probes` for
            // non-additive `.max(post.clean_probes)` baseline update.
            let elapsed_u64 = flush_started.elapsed().as_secs();
            let elapsed_i64 = i64::try_from(elapsed_u64).unwrap_or(0);
            finish_mono_secs = mono_secs.saturating_add(elapsed_u64);
            self.mono_secs = self.mono_secs.max(finish_mono_secs);
            let finish_now_secs = now_unix_secs.saturating_add(elapsed_i64);
            let post = probe_fn();
            if post.suspect || post.suspect_episodes != pre.suspect_episodes {
                outcome.files_rewound += self.observe_probe(post, finish_now_secs);
                return;
            }
            post_flush_clean_probes = Some((pre.clean_probes, post.clean_probes));
            outcome.seals_reingested += appended;
            spill.note_replay_commits(&self.batch);
            crate::seal_recent::note_committed(&self.batch);
        }

        let consumed =
            u64::try_from(records_read.saturating_mul(SEAL_SPILL_RECORD_SIZE)).unwrap_or(u64::MAX);
        outcome.records_skipped += fresh_refused;
        if let Some(cursor) = self.cursor.as_mut() {
            if refused_in_step > 0 {
                cursor.refused = true;
            }
            cursor.append_counted_through = cursor
                .append_counted_through
                .max(offset.saturating_add(consumed));
            cursor.offset = cursor.offset.saturating_add(consumed);
            cursor.single_record_failures = 0;
            cursor.failures_at_offset = 0;
            cursor.step_records = cursor
                .step_records
                .saturating_mul(2)
                .min(SEAL_REPLAY_SEALS_PER_CYCLE);
            if self.probe.is_running() {
                let mut written_at = self.probe;
                if let Some((_, post_clean)) = post_flush_clean_probes {
                    written_at.clean_probes = written_at.clean_probes.max(post_clean);
                }
                cursor.mark_written(written_at, finish_mono_secs);
            }
        }
        if at_eof {
            // Wave-32 F11: replace additive clean_probes delta with monotonic
            // `.max(post.clean_probes)` when a watcher is active (or advanced
            // during this flush), preventing both stale under-baselining and
            // synthetic over-inflation past real watcher counts.
            if let Some((pre_clean, post_clean)) = post_flush_clean_probes
                && (self.probe.is_running() || post_clean > pre_clean)
            {
                self.probe.clean_probes = self.probe.clean_probes.max(post_clean);
            }
            self.finish_file(path, finish_mono_secs, outcome);
        }
    }

    /// The file has been read to its end. With a QuestDB watcher running it
    /// waits for two clean probes + `WATERMARK_DURABILITY_LAG_SECS` on
    /// monotonic time behind it; without one it is archived now.
    fn finish_file(&mut self, path: PathBuf, mono_secs: u64, outcome: &mut ReplayOutcome) {
        let refused = self.cursor.as_ref().is_some_and(|cursor| cursor.refused);
        if self.probe.is_running() {
            if self.awaiting_archive.len() >= SEAL_REPLAY_HELD_LIMIT {
                // Hold the file at its end; the next step tries again once
                // the list has drained. Nothing is lost by waiting.
                return;
            }
            let mono = self.mono_secs.max(mono_secs);
            self.mono_secs = mono;
            self.awaiting_archive.push(AwaitingArchive {
                path,
                refused,
                unrecovered: 0,
                clean_probes_at_finish: self.probe.clean_probes,
                first_episode: self.probe.suspect_episodes,
                finished_mono_secs: mono,
            });
            if let Some(cursor) = self.cursor.take()
                && (cursor.confirmed_offset > 0 || !cursor.marks.is_empty())
                && self.finished.len() < SEAL_REPLAY_HELD_LIMIT
            {
                self.finished.push(cursor);
            }
            self.last_scan = None;
            return;
        }
        keep_copies_fuller_than_dead_letters(&path, refused, self.dead_letter_dir.as_deref());
        match archive_staged(&path, refused) {
            Ok(()) => {
                outcome.files_archived += 1;
                info!(
                    ?path,
                    refused,
                    "seal replay: spill file re-ingested and archived (to refused/ when it \
                     holds a skipped seal)"
                );
                self.cursor = None;
                self.last_scan = None;
            }
            Err(err) => {
                // Committed but not archived. Replaying it again would
                // only rewrite the same rows, so leave it for the boot.
                warn!(?path, ?err, "seal replay: archive rename failed");
                self.skip_current();
            }
        }
    }

    /// A replay flush failed: the file keeps its position and the next step
    /// reads half as many records, so a single record the database refuses is
    /// isolated instead of failing every step of the file forever. At a step
    /// of one record, [`SEAL_REPLAY_POISON_FAILURES`] strikes skip it (see the
    /// strike rule in the module notes). After [`SEAL_REPLAY_STUCK_FAILURES`]
    /// failures at one position the file is parked so the next can go ahead.
    fn on_replay_flush_failed(
        &mut self,
        path: &Path,
        offset: u64,
        flush_err: &anyhow::Error,
        mono_secs: u64,
        outcome: &mut ReplayOutcome,
    ) {
        let evidence_now = (self.live_ok_flushes, self.probe.clean_probes);
        let failure = classify_replay_flush_failure(flush_err);
        let Some(cursor) = self.cursor.as_mut() else {
            return;
        };
        cursor.failures_at_offset = cursor.failures_at_offset.saturating_add(1);
        let database_accepted_since =
            evidence_now.0 > cursor.evidence_mark.0 || evidence_now.1 > cursor.evidence_mark.1;
        cursor.evidence_mark = evidence_now;

        if cursor.step_records > 1 {
            cursor.step_records /= 2;
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?flush_err,
                ?path,
                offset,
                ?failure,
                next_step_records = cursor.step_records,
                "seal replay: flush failed — the file keeps its place, the next step reads \
                 half as many records, and the replay waits for the database to be healthy \
                 again"
            );
        } else {
            let strike = failure == ReplayFlushFailure::Refused
                && (cursor.single_record_failures == 0 || database_accepted_since);
            if strike {
                cursor.single_record_failures = cursor.single_record_failures.saturating_add(1);
            }
            if cursor.single_record_failures >= SEAL_REPLAY_POISON_FAILURES {
                let record_bytes = u64::try_from(SEAL_SPILL_RECORD_SIZE).unwrap_or(u64::MAX);
                cursor.refused = true;
                // Counted once: a rewind that reaches this record again skips
                // it again without a second page (row 296).
                if cursor.offset >= cursor.refused_counted_through {
                    outcome.records_skipped += 1;
                    cursor.refused_counted_through = cursor.offset.saturating_add(record_bytes);
                }
                cursor.offset = cursor.offset.saturating_add(record_bytes);
                cursor.single_record_failures = 0;
                cursor.failures_at_offset = 0;
                error!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    ?flush_err,
                    ?path,
                    offset,
                    "seal replay: the database refused this one spilled seal in every attempt, \
                     and accepted other writes in between — skipped; its bytes stay in the \
                     file, which is kept for good in refused/"
                );
                return;
            }
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?flush_err,
                ?path,
                offset,
                ?failure,
                strike,
                strikes = cursor.single_record_failures,
                "seal replay: flush of a single spilled seal failed — retried after the \
                 database is healthy again; a transport failure, or one with no write \
                 accepted since the last, is not held against the record"
            );
        }

        if cursor.failures_at_offset >= SEAL_REPLAY_STUCK_FAILURES
            && self.parked.len() < SEAL_REPLAY_HELD_LIMIT
            && let Some(mut cursor) = self.cursor.take()
        {
            cursor.failures_at_offset = 0;
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?path,
                offset,
                failures = SEAL_REPLAY_STUCK_FAILURES,
                retry_in_secs = SEAL_REPLAY_PARK_SECS,
                "seal replay: a spill file made no progress — parked where it stopped so the \
                 next staged file can go ahead; it resumes at the same record later"
            );
            let park_secs = u64::try_from(SEAL_REPLAY_PARK_SECS).unwrap_or(600);
            self.parked.push(ParkedFile {
                cursor,
                retry_at: mono_secs.saturating_add(park_secs),
            });
            note_parked_replay_files(1);
            self.out_of_order = true;
            self.last_scan = None;
            outcome.files_parked += 1;
        }
    }

    /// Decode up to `step_records` records starting at `offset` into
    /// `self.batch`. Returns `(records consumed, reached end of file)`, or
    /// `None` when the file cannot be opened, positioned or read.
    ///
    /// A torn trailing record (fewer than 128 bytes) ends the file, exactly as
    /// in [`next_spill_record`]: nothing is appended to a staged file, so a
    /// short tail can only be a write that never completed. Any OTHER read
    /// error is not an end of file and returns `None`, so the file is left
    /// staged for the boot drain rather than archived half-read.
    fn read_step(
        &mut self,
        path: &Path,
        offset: u64,
        step_records: usize,
        outcome: &mut ReplayOutcome,
    ) -> Option<(usize, bool)> {
        use std::io::Seek;
        let mut file = open_regular_file_nofollow(path).ok()?;
        file.seek(std::io::SeekFrom::Start(offset)).ok()?;
        let mut reader = BufReader::new(file);
        self.batch.clear();
        self.batch_offsets.clear();
        let mut buf = [0u8; SEAL_SPILL_RECORD_SIZE];
        let mut records_read = 0usize;
        // One coded line per step, not per record, however many are damaged.
        let mut checksum_refused = 0usize;
        let mut at_eof = false;
        let mut read_failed = false;
        while records_read < step_records {
            match reader.read_exact(&mut buf) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    at_eof = true;
                    break;
                }
                Err(err) => {
                    warn!(
                        ?path,
                        ?err,
                        "seal replay: read error in a staged spill file"
                    );
                    read_failed = true;
                    break;
                }
            }
            let record_offset = offset.saturating_add(
                u64::try_from(records_read.saturating_mul(SEAL_SPILL_RECORD_SIZE))
                    .unwrap_or(u64::MAX),
            );
            records_read += 1;
            // The same version and checksum gate as the boot drain.
            let skipped = match decode_spill_record(&buf) {
                SpillRecordRead::Seal(seal) => match seal.try_into_buffered_seal() {
                    Some(seal) => {
                        self.batch.push(seal);
                        self.batch_offsets.push(record_offset);
                        false
                    }
                    None => true,
                },
                SpillRecordRead::OtherVersion => true,
                SpillRecordRead::ChecksumMismatch => {
                    checksum_refused += 1;
                    true
                }
            };
            if skipped && let Some(cursor) = self.cursor.as_mut() {
                // Counted once per record: a step re-read after a failed
                // flush, or after a rewind, reads it again (row 296).
                cursor.refused = true;
                if record_offset >= cursor.counted_through {
                    outcome.records_skipped += 1;
                }
            }
        }
        if let Some(cursor) = self.cursor.as_mut() {
            let read_end = offset.saturating_add(
                u64::try_from(records_read.saturating_mul(SEAL_SPILL_RECORD_SIZE))
                    .unwrap_or(u64::MAX),
            );
            cursor.counted_through = cursor.counted_through.max(read_end);
        }
        note_checksum_refused(path, checksum_refused);
        if read_failed {
            self.batch.clear();
            return None;
        }
        // Exactly one step's worth read (or the end of the file): when a full
        // step was read the file may end right here, which the next step
        // discovers with a zero-record read.
        Some((records_read, at_eof))
    }
}

/// Moves every live `.bin` seal spill file in `spill_dir` into `replaying/`,
/// with appends paused, and returns how many moved.
///
/// The directory is created and listed WITHOUT the append lock; only the
/// renames run under it, so an appender waits for a handful of `rename(2)`
/// calls at most. A file created after the listing is staged by the next scan.
fn stage_live_spill_files(spill: &crate::seal_spill::SealSpillWriter, spill_dir: &Path) -> usize {
    let live = live_spill_files(spill_dir);
    if live.is_empty() {
        return 0;
    }
    let replaying = spill_dir.join(SEAL_REPLAYING_SUBDIR);
    if let Err(err) = std::fs::create_dir_all(&replaying) {
        warn!(
            ?replaying,
            ?err,
            "seal replay: cannot create the staging dir"
        );
        return 0;
    }
    let moved = spill.with_appends_paused(|| {
        let mut moved = 0usize;
        let mut every_rename_ok = true;
        for path in &live {
            let Some(name) = path.file_name() else {
                every_rename_ok = false;
                continue;
            };
            match rename_to_free_path(path, &replaying, name) {
                Ok(_) => moved += 1,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    every_rename_ok = false;
                    warn!(?path, "seal replay: no free staging name for a spill file");
                }
                Err(err) => {
                    every_rename_ok = false;
                    warn!(?path, ?err, "seal replay: cannot stage a spill file");
                }
            }
        }
        // Z6: the spill epoch closes only if NO live file is left behind. A
        // file created after the unlocked listing above, or one whose rename
        // failed, holds appends of the closing epoch; one more listing, under
        // the lock, says whether any is left. O(1) EXEMPT: one directory
        // listing per staging, at most once per scan interval.
        let moved_every_live_file = every_rename_ok && !has_any_live_spill_file(spill_dir);
        (moved, moved_every_live_file)
    });
    if moved > 0 {
        if let Err(err) = crate::seal_spill::sync_directory(&replaying) {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?replaying,
                ?err,
                "seal replay: failed syncing replaying directory after mid-session staging rename"
            );
        }
        if let Err(err) = crate::seal_spill::sync_directory(spill_dir) {
            error!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                ?spill_dir,
                ?err,
                "seal replay: failed syncing source directory after mid-session staging rename"
            );
        }
    }
    moved
}

/// Short-circuit check used under the append lock (stops on the first match
/// without collecting a `Vec`): `true` as soon as any live `.bin` seal spill
/// file is seen directly in `spill_dir`.
fn has_any_live_spill_file(spill_dir: &Path) -> bool {
    // O(1) EXEMPT: cold directory listing under staging pause, short-circuits on first match
    std::fs::read_dir(spill_dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let p = e.path();
            is_seal_file(&p) && staged_kind(&p) == Some(StagedKind::Spill)
        })
}

/// Every live `.bin` seal spill file directly in `spill_dir`.
fn live_spill_files(spill_dir: &Path) -> Vec<PathBuf> {
    // O(1) EXEMPT: cold directory listing, at most once per scan interval
    std::fs::read_dir(spill_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_seal_file(p) && staged_kind(p) == Some(StagedKind::Spill))
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// B2 (2026-09-22): the drain stages BOTH names - the current one it
    /// replays, and the legacy one whose stale records the version gate
    /// refuses and archives - and nothing else.
    #[test]
    fn the_drain_globs_the_current_and_the_legacy_prefix_only() {
        let dir = std::env::temp_dir().join(format!(
            "tv-seal-prefix-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, want) in [
            ("seals_v4-2026-09-22.bin", true),
            ("seals_v4-2026-09-22.ndjson", true),
            ("seals-2026-09-18.bin", true),
            ("seals-2026-09-18.ndjson", true),
            ("seals_v4-2026-09-22.bin.1", true),
            ("seals_v5-2026-09-22.bin", false),
            ("notes-2026-09-22.bin", false),
            ("seals_v4-2026-09-22.txt", false),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, b"x").unwrap();
            assert_eq!(is_seal_file(&p), want, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The three unreadable paths must be DISTINGUISHABLE from an empty file.
    ///
    /// This is the whole defect. Until 2026-08-21 an unopenable spill file, an
    /// unopenable DLQ file, and a file whose name could not be classified all
    /// produced an empty record vec — byte-identical to "read fine, contained
    /// nothing". The caller then archived the file as fully recovered, so
    /// every seal inside it was lost permanently AND could never be retried,
    /// while boot printed its success line.
    ///
    /// `None` vs `Some(empty)` is the entire fix, so it is what the test
    /// asserts.
    #[test]
    fn an_unreadable_staged_file_is_none_not_an_empty_recovery() {
        let dir = std::env::temp_dir().join(format!("tv-seal-unreadable-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // A path that does not exist cannot be opened.
        let missing = dir.join("seal-spill-2026-08-21.bin");
        let _ = std::fs::remove_file(&missing);
        assert!(
            read_staged_spill(&missing).is_none(),
            "an unopenable spill file must report NOT-READ, never an empty recovery — \
             an empty recovery gets the file archived and its seals lost"
        );

        let missing_dlq = dir.join("seal-dlq-2026-08-21.ndjson");
        let _ = std::fs::remove_file(&missing_dlq);
        assert!(
            read_staged_dlq(&missing_dlq).is_none(),
            "an unopenable dlq file must report NOT-READ"
        );

        // Non-vacuity: a file that EXISTS and is genuinely empty must read as
        // a successful recovery of zero records, not as unreadable. Without
        // this the fix could have been "always return None", which would stage
        // every file forever.
        let empty = dir.join("seal-spill-2026-08-20.bin");
        std::fs::write(&empty, b"").expect("write empty spill");
        let read = read_staged_spill(&empty);
        assert!(
            read.is_some(),
            "an EMPTY but readable file is a successful recovery of nothing, and must \
             still be archivable — otherwise it stages forever"
        );
        assert_eq!(read.map(|(r, u)| (r.len(), u)), Some((0, 0)));

        let empty_dlq = dir.join("seal-dlq-2026-08-20.ndjson");
        std::fs::write(&empty_dlq, b"").expect("write empty dlq");
        assert_eq!(
            read_staged_dlq(&empty_dlq).map(|(r, u)| (r.len(), u)),
            Some((0, 0))
        );

        let _ = std::fs::remove_file(&empty);
        let _ = std::fs::remove_file(&empty_dlq);
        let _ = std::fs::remove_dir(&dir);
    }

    /// A filename the classifier does not recognise must not be silently
    /// archived either — that arm did not even log before this change.
    #[test]
    fn an_unclassifiable_staged_filename_is_refused_by_the_classifier() {
        assert!(
            staged_kind(Path::new("/tmp/replaying/not-a-seal-file.txt")).is_none(),
            "the classifier must refuse an unrecognised name, so the caller can \
             refuse to archive it"
        );
    }

    /// The recovery loop must refuse to archive on the not-read path, and must
    /// say so with a coded error rather than a bare warn.
    #[test]
    fn the_recovery_loop_refuses_to_archive_what_it_could_not_read() {
        let src = include_str!("seal_writer_task.rs");
        // Split on the module header, NOT on `#[cfg(test)]`: that attribute
        // also appears inside a doc comment earlier in this file, which
        // truncated the scan to the first 271 lines and made this test fail
        // against code it never reached.
        let prod = src.split("\nmod tests {").next().unwrap_or(src);
        assert!(
            prod.contains("outcome.files_left_pending += 1;\n            continue;"),
            "the not-read arm must count the file as still pending and skip it, \
             never fall through to archive_staged"
        );
        assert!(
            prod.contains("could not be read or classified"),
            "the not-read arm must name what happened"
        );
    }

    /// The BOOT DRAIN — not `SealSpillWriter::read_all`, which has no
    /// production caller — must refuse a spill record from any other format
    /// version, OLDER or NEWER.
    ///
    /// Until 2026-09-22 this reader refused only byte-7 == 0, so a version-3
    /// record (24-frame ordinal space) re-ingested under the nine-frame
    /// numbering: ordinal 5 was `S1` and is now `M30`.
    #[test]
    fn boot_drain_refuses_a_spill_record_from_another_format_version() {
        let dir = std::env::temp_dir().join(format!("tv-seal-version-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seal-spill-2026-09-22.bin");

        let current =
            SerializedSeal::from(&mk_seal(13, 0, TfIndex::S1, 1_716_000_900, 102.5)).to_bytes();
        assert_eq!(current[7], SEAL_SPILL_FORMAT_VERSION);
        // 2026-10-01: the oldest readable version is 4, so "older" is the
        // version below it — the last one that renumbered the ordinals.
        let mut older = current;
        older[7] = crate::seal_spill::SEAL_SPILL_OLDEST_READABLE_VERSION - 1;
        let mut newer = current;
        newer[7] = SEAL_SPILL_FORMAT_VERSION + 1;
        let mut legacy_zero = current;
        legacy_zero[7] = 0;

        let mut bytes = Vec::new();
        for record in [current, older, newer, legacy_zero] {
            bytes.extend_from_slice(&record);
        }
        std::fs::write(&path, &bytes).expect("write spill");

        let (records, undecodable) = read_staged_spill(&path).expect("readable");
        assert_eq!(
            records.len(),
            1,
            "only the current-version record may be re-ingested"
        );
        assert_eq!(
            undecodable, 3,
            "the older, the newer (a rollback) and the version-0 record are all \
             refused and counted — never decoded under the wrong ordinal space"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// The DLQ had no format version at all until 2026-09-22, so every line it
    /// ever wrote decoded under whatever ordinal space the reading binary had.
    /// A line with no `format_version` (every pre-2026-09-22 line) and a line
    /// stamped with another version must both be refused; a line this build
    /// writes must survive.
    #[test]
    fn boot_drain_refuses_an_unversioned_dlq_line() {
        let dir = std::env::temp_dir().join(format!("tv-seal-dlq-version-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seal-dlq-2026-09-22.ndjson");

        let written = SealDlqRecord::from(&SerializedSeal::from(&mk_seal(
            13,
            0,
            TfIndex::M1,
            1_716_000_900,
            102.5,
        )));
        assert_eq!(
            written.format_version, SEAL_SPILL_FORMAT_VERSION,
            "every line this build writes is stamped"
        );
        let current_line = serde_json::to_string(&written).expect("serialise");

        let mut unversioned: serde_json::Value =
            serde_json::from_str(&current_line).expect("round-trip");
        if let Some(map) = unversioned.as_object_mut() {
            map.remove("format_version");
        }
        let mut rollback = written.clone();
        rollback.format_version = SEAL_SPILL_FORMAT_VERSION + 1;

        let body = format!(
            "{current_line}\n{}\n{}\n",
            serde_json::to_string(&unversioned).expect("serialise"),
            serde_json::to_string(&rollback).expect("serialise"),
        );
        std::fs::write(&path, body).expect("write dlq");

        let (records, undecodable) = read_staged_dlq(&path).expect("readable");
        assert_eq!(records.len(), 1, "only the stamped current line survives");
        assert_eq!(
            undecodable, 2,
            "an unversioned line and a newer-version line are both refused and counted"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Audit PR41c, re-pinned 2026-10-22 (plan item 62): the boot drain
    /// REFUSES a version-5 record (the build before this one wrote it, under
    /// the old timeframe ordinals) and a damaged current record, without
    /// losing the records after them. Until 2026-10-22 a version-4 record was
    /// still read; `S3`/`S5` leaving `TfIndex` renumbered the frames after them.
    #[test]
    fn boot_drain_refuses_an_old_version_record_and_a_damaged_one() {
        let dir = std::env::temp_dir().join(format!("tv-seal-pr41c-boot-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seals_v4-2026-10-01.bin");

        let good = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 1_716_000_900, 102.5));
        let after = SerializedSeal::from(&mk_seal(14, 0, TfIndex::M1, 1_716_000_900, 103.5));
        let mut v5 = good.to_bytes();
        v5[7] = 5;
        crate::seal_spill::reseal_record_for_test(&mut v5);
        let mut damaged = good.to_bytes();
        damaged[64] ^= 0x40;

        let mut bytes = Vec::new();
        for record in [good.to_bytes(), v5, damaged, after.to_bytes()] {
            bytes.extend_from_slice(&record);
        }
        std::fs::write(&path, &bytes).expect("write spill");

        let (records, undecodable) = read_staged_spill(&path).expect("readable");
        assert_eq!(records, vec![good, after]);
        assert_eq!(
            undecodable, 2,
            "the old-version record and the damaged record are refused and counted"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Audit PR41c: a dead-letter line stamped version 4 is still read.
    #[test]
    fn boot_drain_reads_a_v4_dlq_line() {
        let dir = std::env::temp_dir().join(format!("tv-seal-pr41c-dlq-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seals_v4-2026-10-01.ndjson");
        let mut line = SealDlqRecord::from(&SerializedSeal::from(&mk_seal(
            13,
            0,
            TfIndex::M1,
            1_716_000_900,
            102.5,
        )));
        line.format_version = crate::seal_spill::SEAL_SPILL_OLDEST_READABLE_VERSION;
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&line).expect("serialise")),
        )
        .expect("write dlq");
        let (records, undecodable) = read_staged_dlq(&path).expect("readable");
        assert_eq!((records.len(), undecodable), (1, 0));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
    use std::path::PathBuf;
    use tickvault_common::feed::Feed;
    use tickvault_trading::candles::{LiveCandleState, TfIndex};

    fn temp_pair(name: &str) -> (PathBuf, PathBuf) {
        let mut spill = std::env::temp_dir();
        let mut dlq = std::env::temp_dir();
        spill.push(format!(
            "tickvault-seal-writer-task-spill-{}-{}",
            name,
            std::process::id()
        ));
        dlq.push(format!(
            "tickvault-seal-writer-task-dlq-{}-{}",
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
    fn test_drain_once_returns_idle_when_ring_is_empty() {
        let (spill, dlq) = temp_pair("idle");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, jan1_noon_utc());
        assert!(outcome.is_idle());
        assert_eq!(outcome.ring_seals_popped, 0);
        assert!(!outcome.flushed_ok);
        assert!(!outcome.has_rescues());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_reusing_matches_drain_once_and_reuses_its_buffer() {
        // 2026-10-30 O(1) sweep: the runner's kept buffer must give the same
        // outcome as a fresh one, leave nothing behind, and not grow again on
        // a cycle no bigger than the largest before it.
        let now = jan1_noon_utc();
        let (spill_a, dlq_a) = temp_pair("into-a");
        let (spill_b, dlq_b) = temp_pair("into-b");
        let mut fresh = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            16,
            spill_a.clone(),
            dlq_a.clone(),
        );
        let mut kept = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            16,
            spill_b.clone(),
            dlq_b.clone(),
        );
        let mut writer_a = ShadowCandleWriter::for_test();
        let mut writer_b = ShadowCandleWriter::for_test();
        let mut buffer: Vec<BufferedSeal> = Vec::new();
        let mut capacity_after_first = 0;
        for (round, count) in [5_u64, 3, 5].into_iter().enumerate() {
            for i in 0..count {
                let seal = mk_seal(
                    100 + i,
                    0,
                    TfIndex::M1,
                    1_716_023_700 + (round as u32) * 60,
                    100.0 + i as f64,
                );
                fresh.submit(seal, now);
                kept.submit(seal, now);
            }
            let a = drain_once(&mut fresh, &mut writer_a, 8, now);
            let b = drain_once_reusing(&mut kept, &mut writer_b, 8, now, &mut buffer);
            assert_eq!(a, b, "round {round}: same outcome with a kept buffer");
            assert!(buffer.is_empty(), "round {round}: the buffer is cleared");
            if round == 0 {
                capacity_after_first = buffer.capacity();
                assert!(capacity_after_first >= 5);
            } else {
                assert_eq!(
                    buffer.capacity(),
                    capacity_after_first,
                    "round {round}: no regrowth on a cycle no bigger than the first"
                );
            }
        }
        cleanup(&spill_a, &dlq_a);
        cleanup(&spill_b, &dlq_b);
    }

    #[test]
    fn test_drain_once_with_max_drain_zero_is_idle() {
        let (spill, dlq) = temp_pair("max-zero");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        pipeline.submit(
            mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0),
            jan1_noon_utc(),
        );
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 0, jan1_noon_utc());
        assert!(outcome.is_idle());
        assert_eq!(pipeline.ring_len(), 1, "ring untouched on max_drain=0");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_caps_at_max_drain() {
        // Ring has 5 seals, max_drain is 3 → only 3 popped.
        let (spill, dlq) = temp_pair("cap");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        for i in 0..5 {
            pipeline.submit(
                mk_seal(
                    13 + i,
                    0,
                    TfIndex::M1,
                    1_716_023_700 + i as u32,
                    100.0 + i as f64,
                ),
                jan1_noon_utc(),
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 3, jan1_noon_utc());
        assert_eq!(outcome.ring_seals_popped, 3);
        assert_eq!(pipeline.ring_len(), 2, "2 seals must remain in ring");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_disconnected_writer_rescues_all_to_spill() {
        // ShadowCandleWriter::for_test() always errs on flush. With
        // a healthy spill dir, every popped seal must rescue to
        // spill (tier 2) successfully.
        let (spill, dlq) = temp_pair("rescue-spill");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..5 {
            pipeline.submit(
                mk_seal(
                    13 + i,
                    0,
                    TfIndex::M1,
                    1_716_023_700 + i as u32,
                    100.0 + i as f64,
                ),
                now,
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome.ring_seals_popped, 5);
        assert!(!outcome.flushed_ok, "disconnected writer can't flush");
        assert_eq!(outcome.rescued_to_spill, 5);
        assert_eq!(outcome.rescued_to_dlq, 0);
        assert_eq!(outcome.rescued_dropped, 0);
        assert_eq!(pipeline.ring_len(), 0, "ring fully drained");

        // Verify spill file actually contains the 5 evicted seals.
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = spill_writer.read_all(now).expect("read");
        assert_eq!(drained.len(), 5);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_reusing_keeps_its_scratch_capacity_across_cycles() {
        // 2026-10-30 (owner: per-seal work under 1 us, no allocation per
        // seal): the live runner keeps one rescue buffer. Each call leaves it
        // empty, and a second batch no larger than the first reuses the same
        // memory. The failed flush (disconnected writer) also walks the rescue
        // branch, which now drains the buffer instead of consuming it.
        let (spill, dlq) = temp_pair("reusing-scratch");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(16, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        let mut writer = ShadowCandleWriter::for_test();
        let mut scratch: Vec<BufferedSeal> = Vec::new();
        let mut first_ptr = None;
        for (cycle, batch) in [(0_u32, 6_usize), (1, 6), (2, 3)] {
            for i in 0..batch {
                pipeline.submit(
                    mk_seal(
                        100 + i as u64,
                        0,
                        TfIndex::M1,
                        1_716_023_700 + cycle * 60 + i as u32,
                        100.0,
                    ),
                    now,
                );
            }
            let outcome = drain_once_reusing(&mut pipeline, &mut writer, 16, now, &mut scratch);
            assert_eq!(outcome.ring_seals_popped, batch, "cycle {cycle}");
            assert_eq!(outcome.rescued_to_spill, batch, "cycle {cycle}");
            assert!(scratch.is_empty(), "cycle {cycle} left seals in the buffer");
            assert!(
                scratch.capacity() >= 6,
                "cycle {cycle} dropped the capacity"
            );
            match first_ptr {
                None => first_ptr = Some(scratch.as_ptr()),
                Some(ptr) => assert_eq!(ptr, scratch.as_ptr(), "cycle {cycle} reallocated"),
            }
        }
        // Idle: nothing popped, buffer untouched.
        let outcome = drain_once_reusing(&mut pipeline, &mut writer, 16, now, &mut scratch);
        assert!(outcome.is_idle());
        assert_eq!(Some(scratch.as_ptr()), first_ptr);

        // Growth past the kept capacity is exact, never a doubling: a buffer
        // holding 6 that then takes a full 16-seal batch keeps 16, not 32.
        // `Vec::reserve` would take max(2 x 6, 16) = 16 here too, so the case
        // that tells them apart is next: 9 kept, then 16 wanted.
        let mut grown: Vec<BufferedSeal> = Vec::with_capacity(9);
        for (cycle, batch) in [(10_u32, 16_usize), (11, 16)] {
            for i in 0..batch {
                pipeline.submit(
                    mk_seal(
                        200 + i as u64,
                        0,
                        TfIndex::M1,
                        1_716_023_700 + cycle * 60 + i as u32,
                        100.0,
                    ),
                    now,
                );
            }
            let outcome = drain_once_reusing(&mut pipeline, &mut writer, 16, now, &mut grown);
            assert_eq!(outcome.ring_seals_popped, batch, "cycle {cycle}");
            assert!(
                grown.capacity() <= 16,
                "cycle {cycle}: the kept buffer grew to {} seals, past max_drain = 16 \
                 (a doubling reserve gives 18 from a capacity of 9)",
                grown.capacity()
            );
        }
        cleanup(&spill, &dlq);
    }

    /// Deep audit DA-14: a flush-failure rescue refused at the seal disk
    /// floor is counted as a drop AND as a floor refusal, so the cycle page
    /// can say the disk is full rather than that two writes failed.
    #[test]
    fn test_regression_da14_rescue_refused_at_the_floor_is_counted_as_such() {
        let (spill, dlq) = temp_pair("da14-rescue-floor");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        pipeline.set_free_probe_for_test(|_| Some(1024 * 1024 * 1024));
        let now = jan1_noon_utc();
        for i in 0..5 {
            pipeline.submit(
                mk_seal(13 + i, 0, TfIndex::M1, 1_716_023_700 + i as u32, 100.0),
                now,
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.rescued_dropped, 5, "every refusal is still a drop");
        assert_eq!(
            outcome.rescued_dropped_below_floor, 5,
            "and each one is counted as refused at the floor"
        );
        assert_eq!(outcome.rescued_to_spill + outcome.rescued_to_dlq, 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_discards_writer_buffer_after_flush_failure_rescue() {
        // Poison-buffer regression (2026-07-06 hostile-review fix): after a
        // failed flush drain_once rescues the popped seals to spill/DLQ and
        // MUST discard the writer's retained ILP buffer. Otherwise (a) a
        // server-rejected row replays on every later flush — one poisoned row
        // permanently kills candle persistence — and (b) the buffer grows
        // without bound during a sustained outage, wedging at the questdb-rs
        // 100 MiB max_buf_size even after QuestDB recovers.
        let (spill, dlq) = temp_pair("discard-after-rescue");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0), now);
        pipeline.submit(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0), now);
        let mut writer = ShadowCandleWriter::for_test();

        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome.ring_seals_popped, 2);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.rescued_to_spill, 2, "both durably rescued");
        assert_eq!(
            writer.pending_count(),
            0,
            "writer pending MUST be discarded after rescue (poison-proof)"
        );
        assert_eq!(
            writer.buffer_byte_count(),
            0,
            "writer ILP buffer MUST be empty after rescue — no cross-cycle replay/growth"
        );

        // A SECOND failed cycle must not accumulate the first cycle's bytes:
        // the buffer is bounded to one drain batch forever.
        pipeline.submit(mk_seal(51, 0, TfIndex::M1, 1_716_024_900, 300.0), now);
        let outcome2 = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome2.ring_seals_popped, 1);
        assert_eq!(outcome2.rescued_to_spill, 1);
        assert_eq!(writer.buffer_byte_count(), 0, "still clean after cycle 2");
        assert_eq!(writer.pending_count(), 0);

        // All 3 seals are durably in spill — nothing was lost by discarding.
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = spill_writer.read_all(now).expect("read");
        assert_eq!(drained.len(), 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_disconnected_writer_rescues_to_dlq_when_spill_blocked() {
        // Block tier-2 spill by pointing it at a regular file (so
        // create_dir_all errs); tier-3 DLQ has a real dir → rescue
        // lands in DLQ.
        let mut spill_blocker = std::env::temp_dir();
        spill_blocker.push(format!(
            "tickvault-seal-writer-task-spill-blocker-{}-{}",
            "rescue-dlq",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_blocker);
        let _ = std::fs::remove_dir_all(&spill_blocker);
        std::fs::write(&spill_blocker, b"not a dir").expect("create blocker");

        let (_spill_unused, dlq) = temp_pair("rescue-dlq");
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            8,
            spill_blocker.clone(),
            dlq.clone(),
        );
        let now = jan1_noon_utc();
        for i in 0..3 {
            pipeline.submit(
                mk_seal(
                    13 + i,
                    0,
                    TfIndex::M1,
                    1_716_023_700 + i as u32,
                    100.0 + i as f64,
                ),
                now,
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome.ring_seals_popped, 3);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.rescued_to_spill, 0);
        assert_eq!(outcome.rescued_to_dlq, 3);
        assert_eq!(outcome.rescued_dropped, 0);

        // Verify DLQ file actually contains 3 records.
        let dlq_writer = crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
        let drained = dlq_writer.read_all(now).expect("read");
        assert_eq!(drained.len(), 3);

        let _ = std::fs::remove_file(&spill_blocker);
        cleanup(&spill_blocker, &dlq);
    }

    #[test]
    fn test_drain_once_disconnected_writer_drops_when_spill_and_dlq_blocked() {
        // Block BOTH tier-2 + tier-3 → rescued_dropped counter
        // increments for every popped seal.
        let mut spill_blocker = std::env::temp_dir();
        spill_blocker.push(format!(
            "tickvault-seal-writer-task-spill-blocker2-{}-{}",
            "rescue-dropped",
            std::process::id()
        ));
        let mut dlq_blocker = std::env::temp_dir();
        dlq_blocker.push(format!(
            "tickvault-seal-writer-task-dlq-blocker-{}-{}",
            "rescue-dropped",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&spill_blocker);
        let _ = std::fs::remove_dir_all(&spill_blocker);
        let _ = std::fs::remove_file(&dlq_blocker);
        let _ = std::fs::remove_dir_all(&dlq_blocker);
        std::fs::write(&spill_blocker, b"file").expect("blocker");
        std::fs::write(&dlq_blocker, b"file").expect("blocker");

        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            8,
            spill_blocker.clone(),
            dlq_blocker.clone(),
        );
        let now = jan1_noon_utc();
        for i in 0..2 {
            pipeline.submit(
                mk_seal(
                    13 + i,
                    0,
                    TfIndex::M1,
                    1_716_023_700 + i as u32,
                    100.0 + i as f64,
                ),
                now,
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome.ring_seals_popped, 2);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.rescued_to_spill, 0);
        assert_eq!(outcome.rescued_to_dlq, 0);
        assert_eq!(
            outcome.rescued_dropped, 2,
            "both seals MUST count as dropped when spill+DLQ blocked"
        );

        let _ = std::fs::remove_file(&spill_blocker);
        let _ = std::fs::remove_file(&dlq_blocker);
    }

    #[test]
    fn test_drain_outcome_default_is_zeroed_idle() {
        let o = DrainOutcome::default();
        assert!(o.is_idle());
        assert!(!o.has_rescues());
        assert_eq!(o.ring_seals_popped, 0);
        assert!(!o.flushed_ok);
        assert_eq!(o.rescued_to_spill, 0);
        assert_eq!(o.rescued_to_dlq, 0);
        assert_eq!(o.rescued_dropped, 0);
    }

    #[test]
    fn test_drain_outcome_is_idle_returns_false_when_seals_popped() {
        let o = DrainOutcome {
            ring_seals_popped: 1,
            ..DrainOutcome::default()
        };
        assert!(!o.is_idle());
    }

    #[test]
    fn test_drain_outcome_has_rescues_for_each_kind() {
        for o in [
            DrainOutcome {
                rescued_to_spill: 1,
                ..DrainOutcome::default()
            },
            DrainOutcome {
                rescued_to_dlq: 1,
                ..DrainOutcome::default()
            },
            DrainOutcome {
                rescued_dropped: 1,
                ..DrainOutcome::default()
            },
        ] {
            assert!(o.has_rescues(), "{o:?} must report has_rescues");
        }
    }

    #[test]
    fn test_drain_once_does_not_re_buffer_rescued_seals_in_ring() {
        // FIFO invariant: rescued seals MUST go straight to spill,
        // NOT back into the ring. Verify ring_len returns to 0 even
        // though flush failed.
        let (spill, dlq) = temp_pair("no-rebuffer");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0), now);
        pipeline.submit(mk_seal(25, 0, TfIndex::M1, 1_716_024_300, 200.0), now);
        let mut writer = ShadowCandleWriter::for_test();
        drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(
            pipeline.ring_len(),
            0,
            "rescued seals MUST go to spill, NOT re-buffer into ring"
        );
        cleanup(&spill, &dlq);
    }

    /// Audit PR31a: a flush refused because the candle tables are not yet
    /// keyed is not a database failure, but its seals must still reach the
    /// spill — the quieter log line must never mean a quieter rescue.
    #[test]
    fn drain_once_rescues_every_seal_when_the_candle_tables_are_not_keyed() {
        static LOCAL_KEYED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        let (spill, dlq) = temp_pair("unkeyed");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(64, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..3 {
            pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700 + i, 100.0), now);
        }
        let mut writer = ShadowCandleWriter::for_test().with_keyed_for_test(&LOCAL_KEYED);
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert!(!outcome.flushed_ok);
        assert_eq!(outcome.ring_seals_popped, 3);
        assert_eq!(
            outcome.rescued_to_spill + outcome.rescued_to_dlq,
            3,
            "every refused seal must be rescued"
        );
        assert_eq!(
            writer.pending_count(),
            0,
            "the refused buffer is discarded after rescue"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn drain_once_leaves_the_remainder_in_the_ring_when_the_cap_binds() {
        // The prod defect this pins, 2026-08-20: the drain sat at EXACTLY
        // `cycles × max_drain` for hours while 61% of sealed candles went to
        // disk instead of the database, and NOTHING said the cap was the
        // reason. `flush_failures` was 0, `dropped` was 0, seals were being
        // submitted and rows written — every existing counter looked healthy.
        //
        // The cap binding and the cap fitting must be distinguishable, because
        // their fixes are opposite: one raises a constant, the other means the
        // database genuinely cannot keep up.
        let (spill, dlq) = temp_pair("cap-binds");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(64, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..10 {
            pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700 + i, 100.0), now);
        }
        let mut writer = ShadowCandleWriter::for_test();

        // Cap of 4 against 10 waiting: takes exactly 4, and 6 stay queued.
        let outcome = drain_once(&mut pipeline, &mut writer, 4, now);
        assert_eq!(
            outcome.ring_seals_popped, 4,
            "the cap must bind at exactly its value"
        );
        assert_eq!(
            pipeline.ring_len(),
            6,
            "the remainder must still be in the ring, not silently gone"
        );

        cleanup(&spill, &dlq);
    }

    #[test]
    fn drain_once_takes_everything_when_the_cap_does_not_bind() {
        // The other half of the same distinction. A generous cap against a
        // short ring must drain it completely and leave nothing behind —
        // otherwise "the cap binds" could never be told apart from "there was
        // nothing more to take", which is precisely the confusion that let the
        // live ceiling hide.
        let (spill, dlq) = temp_pair("cap-free");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(64, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        for i in 0..3 {
            pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700 + i, 100.0), now);
        }
        let mut writer = ShadowCandleWriter::for_test();

        let outcome = drain_once(&mut pipeline, &mut writer, 4_096, now);
        assert_eq!(outcome.ring_seals_popped, 3, "all three taken");
        assert_eq!(pipeline.ring_len(), 0, "ring fully drained");

        cleanup(&spill, &dlq);
    }

    #[test]
    fn drain_once_reserves_for_what_waits_not_for_the_cap() {
        // With the cap at 16,384 a mostly-empty ring would reserve ~2.4 MB
        // ten times a second for a handful of seals. The reservation follows
        // `ring_len` instead — asserted through behaviour, since capacity
        // itself is not observable from here: a huge cap against one seal must
        // still pop exactly one and drain the ring, with no panic and no
        // re-allocation path taken.
        let (spill, dlq) = temp_pair("cap-reserve");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0), now);
        let mut writer = ShadowCandleWriter::for_test();

        let outcome = drain_once(&mut pipeline, &mut writer, 16_384, now);
        assert_eq!(outcome.ring_seals_popped, 1);
        assert_eq!(pipeline.ring_len(), 0);

        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_drain_once_preserves_seal_identity_through_rescue() {
        // I-P1-11 + payload integrity: same security_id with two
        // different segments rescues both records to spill, distinct.
        let (spill, dlq) = temp_pair("identity");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let now = jan1_noon_utc();
        pipeline.submit(mk_seal(13, 0, TfIndex::M1, 1_716_023_700, 100.0), now);
        pipeline.submit(mk_seal(13, 1, TfIndex::M1, 1_716_024_300, 200.0), now);
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 16, now);
        assert_eq!(outcome.ring_seals_popped, 2);
        assert_eq!(outcome.rescued_to_spill, 2);

        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let drained = spill_writer.read_all(now).expect("read");
        assert_eq!(drained.len(), 2);
        // First popped = oldest = seg 0 (added first).
        assert_eq!(drained[0].security_id, 13);
        assert_eq!(drained[0].exchange_segment_code, 0);
        assert_eq!(drained[0].close, 100.0);
        assert_eq!(drained[1].security_id, 13);
        assert_eq!(drained[1].exchange_segment_code, 1);
        assert_eq!(drained[1].close, 200.0);
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // Mid-session spill replay (audit PR15)
    // -----------------------------------------------------------------------

    /// A sink that records what it committed and can be told to fail flushes.
    #[derive(Default)]
    struct ReplaySink {
        pending: Vec<u32>,
        committed: Vec<u32>,
        fail_flushes: usize,
        flushes: usize,
        /// A bucket the database refuses: any flush carrying it fails.
        poison: Option<u32>,
        /// Report the poison bucket's failure as a transport error (audit
        /// PR41b), as a flapping connection would, instead of a refusal.
        poison_as_socket: bool,
    }

    impl SealSink for ReplaySink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            self.pending.push(seal.state.bucket_start_ist_secs);
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            self.flushes += 1;
            if self.fail_flushes > 0 {
                self.fail_flushes -= 1;
                anyhow::bail!("injected flush failure");
            }
            if self.poison.is_some_and(|p| self.pending.contains(&p)) {
                if self.poison_as_socket {
                    return Err(anyhow::Error::new(questdb::Error::new(
                        questdb::ErrorCode::SocketError,
                        "injected: connection reset",
                    ))
                    .context("shadow flush: ILP send failed after reconnect retries"));
                }
                anyhow::bail!("injected poison row");
            }
            self.committed.append(&mut self.pending);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.pending.clear();
        }
    }

    fn healthy_drain() -> DrainOutcome {
        DrainOutcome {
            ring_seals_popped: 1,
            flushed_ok: true,
            ..DrainOutcome::default()
        }
    }

    fn failed_drain() -> DrainOutcome {
        DrainOutcome {
            ring_seals_popped: 1,
            flushed_ok: false,
            ..DrainOutcome::default()
        }
    }

    fn spill_n(writer: &crate::seal_spill::SealSpillWriter, n: u32, now: i64) {
        for i in 0..n {
            let seal = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, i, 101.5));
            writer.append_seal(&seal, now).expect("spill append");
        }
    }

    fn count_bin(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter(|e| is_seal_file(&e.path()))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn replay_waits_for_sixty_seconds_of_clean_flushes() {
        let (spill, dlq) = temp_pair("replay-health-gate");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 10, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();

        // Nothing observed yet: no clock, no replay.
        assert!(
            replay
                .step(&mut sink, &writer, &spill, true, t0 + 600)
                .is_idle()
        );
        replay.observe(&healthy_drain(), t0);
        assert!(
            replay
                .step(
                    &mut sink,
                    &writer,
                    &spill,
                    true,
                    t0 + SEAL_REPLAY_HEALTHY_SECS - 1
                )
                .is_idle(),
            "59 healthy seconds are not 60"
        );
        assert_eq!(
            count_bin(&spill),
            1,
            "the live file is untouched before the gate opens"
        );

        let out = replay.step(
            &mut sink,
            &writer,
            &spill,
            true,
            t0 + SEAL_REPLAY_HEALTHY_SECS,
        );
        assert_eq!(out.files_staged, 1);
        assert_eq!(out.seals_reingested, 10);
        assert_eq!(out.files_archived, 1);
        assert_eq!(sink.committed, (0..10).collect::<Vec<_>>());
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_failed_live_flush_resets_the_health_gate() {
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        replay.observe(&healthy_drain(), t0);
        assert!(replay.is_healthy(t0 + 60));
        replay.observe(&failed_drain(), t0 + 61);
        assert!(
            !replay.is_healthy(t0 + 200),
            "a failure must restart the clock"
        );
        // An idle cycle says nothing about the database.
        replay.observe(&DrainOutcome::default(), t0 + 62);
        assert!(!replay.is_healthy(t0 + 300));
        replay.observe(&healthy_drain(), t0 + 400);
        assert!(!replay.is_healthy(t0 + 459));
        assert!(replay.is_healthy(t0 + 460));
    }

    #[test]
    fn replay_never_runs_behind_live_work() {
        let (spill, dlq) = temp_pair("replay-live-first");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 5, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        assert!(
            replay
                .step(&mut sink, &writer, &spill, false, t0 + 120)
                .is_idle(),
            "a ring with live seals waiting must not be delayed by a replay"
        );
        assert_eq!(count_bin(&spill), 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_is_rate_capped_per_step() {
        let (spill, dlq) = temp_pair("replay-rate-cap");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let total = u32::try_from(SEAL_REPLAY_SEALS_PER_CYCLE * 2 + 452).expect("fits");
        spill_n(&writer, total, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        let now = t0 + 60;

        let first = replay.step(&mut sink, &writer, &spill, true, now);
        assert_eq!(first.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE);
        assert_eq!(first.files_archived, 0);
        let second = replay.step(&mut sink, &writer, &spill, true, now);
        assert_eq!(second.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE);
        let third = replay.step(&mut sink, &writer, &spill, true, now);
        assert_eq!(third.seals_reingested, 452);
        assert_eq!(third.files_archived, 1);
        assert_eq!(sink.flushes, 3, "one flush per step");
        assert_eq!(sink.committed, (0..total).collect::<Vec<_>>());
        assert!(replay.current_file().is_none());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_failed_replay_flush_keeps_the_position_and_waits_for_health() {
        let (spill, dlq) = temp_pair("replay-flush-fail");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let total = u32::try_from(SEAL_REPLAY_SEALS_PER_CYCLE + 10).expect("fits");
        spill_n(&writer, total, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);

        let ok = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert_eq!(ok.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE);
        sink.fail_flushes = 1;
        let failed = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert!(failed.flush_failed);
        assert_eq!(failed.seals_reingested, 0);
        assert!(
            sink.pending.is_empty(),
            "the failed batch must be discarded, not retained"
        );
        assert!(!replay.is_healthy(t0 + 61));
        assert!(
            replay
                .step(&mut sink, &writer, &spill, true, t0 + 100)
                .is_idle(),
            "no replay until the database is healthy again"
        );
        let staged = replay
            .current_file()
            .expect("the file keeps its place")
            .to_path_buf();
        assert!(staged.exists(), "a failed flush must leave the file staged");
        assert_eq!(
            count_bin(&spill),
            0,
            "a failed replay must never re-spill what it read"
        );

        replay.observe(&healthy_drain(), t0 + 200);
        let resumed = replay.step(&mut sink, &writer, &spill, true, t0 + 260);
        assert_eq!(
            resumed.seals_reingested, 10,
            "resumes at the first uncommitted record"
        );
        assert_eq!(resumed.files_archived, 1);
        assert_eq!(
            sink.committed,
            (0..total).collect::<Vec<_>>(),
            "each seal committed once"
        );
        cleanup(&spill, &dlq);
    }

    /// Drive the replay until it archives the file or `max_steps` run out,
    /// reopening the health gate after every failed step exactly as a healthy
    /// live writer would. Returns the summed outcome.
    fn run_replay_to_end(
        replay: &mut MidSessionReplay,
        sink: &mut ReplaySink,
        writer: &crate::seal_spill::SealSpillWriter,
        spill: &Path,
        mut now: i64,
        max_steps: usize,
    ) -> ReplayOutcome {
        let mut total = ReplayOutcome::default();
        replay.observe(&healthy_drain(), now);
        for _ in 0..max_steps {
            now += SEAL_REPLAY_HEALTHY_SECS;
            let step = replay.step(sink, writer, spill, true, now);
            total.seals_reingested += step.seals_reingested;
            total.records_skipped += step.records_skipped;
            total.files_archived += step.files_archived;
            if step.flush_failed {
                replay.observe(&healthy_drain(), now);
            }
            if total.files_archived > 0 {
                break;
            }
        }
        total
    }

    #[test]
    fn one_poison_record_is_isolated_and_skipped_and_every_other_record_lands() {
        let (spill, dlq) = temp_pair("replay-poison");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let total = u32::try_from(SEAL_REPLAY_SEALS_PER_CYCLE + 300).expect("fits");
        spill_n(&writer, total, t0);
        let poison = 777;
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            poison: Some(poison),
            ..ReplaySink::default()
        };

        let sum = run_replay_to_end(&mut replay, &mut sink, &writer, &spill, t0, 200);

        assert_eq!(
            sum.files_archived, 1,
            "the file must not stall on one bad row"
        );
        assert_eq!(
            sum.records_skipped, 1,
            "exactly the poison record is skipped"
        );
        let expected: Vec<u32> = (0..total).filter(|b| *b != poison).collect();
        assert_eq!(
            sink.committed, expected,
            "every other record lands, in order"
        );
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------
    // Audit PR41b: flap vs bad record, stuck files, the QuestDB watcher.
    // -----------------------------------------------------------------

    /// Spill `n` seals with buckets `first..first + n`, into the day file of
    /// `now`.
    fn spill_range(writer: &crate::seal_spill::SealSpillWriter, first: u32, n: u32, now: i64) {
        for i in first..first + n {
            let seal = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, i, 101.5));
            writer.append_seal(&seal, now).expect("spill append");
        }
    }

    /// One healthy-gated step every `SEAL_REPLAY_HEALTHY_SECS`, reopening the
    /// gate with a clean live flush after a failed step. Stops when `done`.
    fn drive(
        replay: &mut MidSessionReplay,
        sink: &mut ReplaySink,
        writer: &crate::seal_spill::SealSpillWriter,
        spill: &Path,
        now: &mut i64,
        max_steps: usize,
        done: impl Fn(&ReplayOutcome, &ReplaySink) -> bool,
    ) -> ReplayOutcome {
        let mut total = ReplayOutcome::default();
        replay.observe(&healthy_drain(), *now);
        for _ in 0..max_steps {
            *now += SEAL_REPLAY_HEALTHY_SECS;
            let step = replay.step_at_mono(
                sink,
                writer,
                spill,
                true,
                *now,
                u64::try_from(*now).unwrap_or(0),
            );
            total.seals_reingested += step.seals_reingested;
            total.records_skipped += step.records_skipped;
            total.files_archived += step.files_archived;
            total.files_parked += step.files_parked;
            if step.flush_failed {
                replay.observe(&healthy_drain(), *now);
            }
            if done(&total, sink) {
                break;
            }
        }
        total
    }

    #[test]
    fn classify_replay_flush_failure_tells_the_transport_from_a_refusal() {
        let socket = anyhow::Error::new(questdb::Error::new(
            questdb::ErrorCode::SocketError,
            "Broken pipe",
        ))
        .context("shadow flush: ILP send failed after reconnect retries");
        assert_eq!(
            classify_replay_flush_failure(&socket),
            ReplayFlushFailure::Environment,
            "a transport failure under a context layer is still the transport"
        );
        let refused = anyhow::Error::new(questdb::Error::new(
            questdb::ErrorCode::ServerFlushError,
            "Could not flush buffer: bad value [line: 1]",
        ))
        .context("shadow flush: ILP send failed (non-connection)");
        assert_eq!(
            classify_replay_flush_failure(&refused),
            ReplayFlushFailure::Refused
        );
        let not_keyed = anyhow::Error::new(crate::shadow_candle_writer::CandleTablesNotKeyed);
        assert_eq!(
            classify_replay_flush_failure(&not_keyed),
            ReplayFlushFailure::Environment,
            "tables not yet keyed is the database's state, not the record's"
        );
        for code in [
            questdb::ErrorCode::CouldNotResolveAddr,
            questdb::ErrorCode::AuthError,
            questdb::ErrorCode::TlsError,
            questdb::ErrorCode::HttpNotSupported,
            questdb::ErrorCode::ConfigError,
        ] {
            let err = anyhow::Error::new(questdb::Error::new(code, "x"));
            assert_eq!(
                classify_replay_flush_failure(&err),
                ReplayFlushFailure::Environment,
                "{code:?}"
            );
        }
        assert_eq!(
            classify_replay_flush_failure(&anyhow::anyhow!("unknown")),
            ReplayFlushFailure::Refused,
            "an unknown cause can be the record"
        );
    }

    #[test]
    fn classify_replay_flush_failure_classifies_real_shadow_writer_flush_on_both_encoders() {
        use std::io::{Read, Write};
        static KEYED_TRUE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

        fn spawn_one_shot_http(status_line: &'static str, body: &'static str) -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind http mock");
            let port = listener.local_addr().expect("addr").port();
            std::thread::spawn(move || {
                // Handle up to 6 requests (covers initial + reconnect retries).
                for _ in 0..6 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            port
        }

        // Grab a guaranteed-closed port by binding and immediately dropping.
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed");
            l.local_addr().expect("addr").port()
        };

        let mk_cfg = |http_port: u16| tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port,
            pg_port: 1,
            ilp_port: 1,
        };

        let row = crate::shadow_seal_columns::ShadowSealRow {
            table_name: "candles_1m",
            timestamp_ist_nanos: 1_716_023_700_i64 * 1_000_000_000,
            security_id: 42,
            segment: "NSE_EQ",
            feed: "dhan",
            open: 100.0,
            high: 105.0,
            low: 99.0,
            close: 102.0,
            volume: 10,
            oi: 0,
            tick_count: 1,
            close_pct_from_prev_day: 0.0,
            open_pct: 0.0,
            change_pct: 0.0,
            open_gap_pct: 0.0,
            total_buy_qty: 5,
            total_sell_qty: 5,
            open_latency_ns: None,
            close_latency_ns: None,
            window_span_latency_ns: None,
        };

        for encoder in [
            crate::tick_ilp::TickIlpEncoder::Library,
            crate::tick_ilp::TickIlpEncoder::Own,
        ] {
            // 1. Transport error (connection refused) -> Environment on BOTH encoders.
            let cfg_closed = mk_cfg(closed_port);
            let mut w = crate::shadow_candle_writer::ShadowCandleWriter::new_with_encoder(
                &cfg_closed,
                encoder,
            )
            .expect("writer")
            .with_keyed_for_test(&KEYED_TRUE);
            w.append_row(&row).expect("append");
            let err = w.flush().expect_err("closed port must fail");
            assert_eq!(
                classify_replay_flush_failure(&err),
                ReplayFlushFailure::Environment,
                "connection-refused from ShadowCandleWriter::flush ({encoder:?}) must classify as Environment, got {err:#}"
            );

            // 2. HTTP 400 Bad Request -> Refused on BOTH encoders.
            let bad_port = spawn_one_shot_http("400 Bad Request", "bad line");
            let cfg_bad = mk_cfg(bad_port);
            let mut w_bad = crate::shadow_candle_writer::ShadowCandleWriter::new_with_encoder(
                &cfg_bad, encoder,
            )
            .expect("writer")
            .with_keyed_for_test(&KEYED_TRUE);
            w_bad.append_row(&row).expect("append");
            let err_bad = w_bad.flush().expect_err("400 must fail");
            assert_eq!(
                classify_replay_flush_failure(&err_bad),
                ReplayFlushFailure::Refused,
                "HTTP 400 from ShadowCandleWriter::flush ({encoder:?}) must classify as Refused, got {err_bad:#}"
            );

            // 3. HTTP 401 Unauthorized -> Environment on BOTH encoders.
            let auth_port = spawn_one_shot_http("401 Unauthorized", "denied");
            let cfg_auth = mk_cfg(auth_port);
            let mut w_auth = crate::shadow_candle_writer::ShadowCandleWriter::new_with_encoder(
                &cfg_auth, encoder,
            )
            .expect("writer")
            .with_keyed_for_test(&KEYED_TRUE);
            w_auth.append_row(&row).expect("append");
            let err_auth = w_auth.flush().expect_err("401 must fail");
            assert_eq!(
                classify_replay_flush_failure(&err_auth),
                ReplayFlushFailure::Environment,
                "HTTP 401 from ShadowCandleWriter::flush ({encoder:?}) must classify as Environment, got {err_auth:#}"
            );
        }

        // 4. Own encoder HTTP 503/429/404 -> Environment, and retryable Send reconnect error -> Environment.
        for status_line in [
            "503 Service Unavailable",
            "429 Too Many Requests",
            "404 Not Found",
        ] {
            let port = spawn_one_shot_http(status_line, "unavailable");
            let cfg = mk_cfg(port);
            let mut w = crate::shadow_candle_writer::ShadowCandleWriter::new_with_encoder(
                &cfg,
                crate::tick_ilp::TickIlpEncoder::Own,
            )
            .expect("writer")
            .with_keyed_for_test(&KEYED_TRUE);
            w.append_row(&row).expect("append");
            let err = w.flush().expect_err("status must fail");
            assert_eq!(
                classify_replay_flush_failure(&err),
                ReplayFlushFailure::Environment,
                "Own encoder HTTP {status_line} must classify as Environment, got {err:#}"
            );
        }
    }

    #[test]
    fn a_transport_failure_never_skips_a_record_and_a_stuck_file_is_parked_so_the_next_goes_ahead()
    {
        let (spill, dlq) = temp_pair("replay-stuck-park");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        // Two day files: the first holds a record whose every flush dies on
        // the connection, the second is clean.
        spill_range(&writer, 0, 40, t0);
        spill_range(&writer, 10_000, 30, t0 + 86_400);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            poison: Some(17),
            poison_as_socket: true,
            ..ReplaySink::default()
        };
        let mut now = t0 + 2 * 86_400;
        let total = drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            200,
            |_, sink| sink.committed.contains(&10_029),
        );

        assert_eq!(
            total.records_skipped, 0,
            "a transport failure is never held against the record"
        );
        assert_eq!(total.files_parked, 1, "the stuck file is parked once");
        let second: Vec<u32> = (10_000..10_030).collect();
        assert!(
            second.iter().all(|b| sink.committed.contains(b)),
            "the next file went ahead of the stuck one"
        );
        assert!(
            !sink.committed.contains(&17),
            "the record that never flushed is not reported as written"
        );
        let parked = replay.parked.first().expect("the stuck file is parked");
        assert_eq!(
            parked.cursor.offset,
            17 * SEAL_SPILL_RECORD_SIZE as u64,
            "the parked file keeps its place at the stuck record"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_parked_file_resumes_at_its_record_after_the_park_window() {
        let (spill, dlq) = temp_pair("replay-park-resume");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 20, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            poison: Some(5),
            poison_as_socket: true,
            ..ReplaySink::default()
        };
        let mut now = t0 + 100;
        drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            200,
            |total, _| total.files_parked > 0,
        );
        assert_eq!(replay.parked.len(), 1);
        assert_eq!(sink.committed, (0..5).collect::<Vec<u32>>());

        // The connection heals. Inside the park window the file waits.
        sink.poison = None;
        replay.observe(&healthy_drain(), now);
        now += SEAL_REPLAY_HEALTHY_SECS;
        let early = replay.step_at_mono(
            &mut sink,
            &writer,
            &spill,
            true,
            now,
            u64::try_from(now).unwrap_or(0),
        );
        assert_eq!(early.seals_reingested, 0, "parked until its retry time");
        // Forward NTP wall-clock jump must NOT bypass the monotonic park window.
        let ntp_forward = replay.step_at_mono(
            &mut sink,
            &writer,
            &spill,
            true,
            now + SEAL_REPLAY_PARK_SECS + 3_600,
            u64::try_from(now).unwrap_or(0),
        );
        assert_eq!(
            ntp_forward.seals_reingested, 0,
            "forward NTP jump must not unpark before monotonic retry_at"
        );

        now += SEAL_REPLAY_PARK_SECS;
        let total = drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            50,
            |total, _| total.files_archived > 0,
        );
        assert_eq!(total.files_archived, 1);
        assert_eq!(
            sink.committed,
            (0..20).collect::<Vec<u32>>(),
            "resumed at the stuck record: nothing re-sent, nothing missed"
        );
        assert!(replay.parked.is_empty());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_replay_probe_current_reads_the_process_watermark() {
        let wm = crate::wal_applied_watermark::applied_watermark();
        let probe = ReplayProbe::current();
        // The watcher is not running under test, so the counter can only be
        // what the global reports; read both and compare.
        assert_eq!(probe.clean_probes, wm.clean_probe_count());
        assert_eq!(probe.suspect, wm.is_sink_suspect());
        assert_eq!(probe.expected, wm.is_probe_expected());
        assert!(
            !ReplayProbe::default().is_running(),
            "no probe seen reads as no watcher"
        );
    }

    #[test]
    fn a_clean_probe_reopens_the_gate_without_live_traffic() {
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        replay.observe(&healthy_drain(), t0);
        replay.observe(&failed_drain(), t0 + 10);
        assert!(
            !replay.is_healthy(t0 + 3_600),
            "no live flush and no probe: the gate stays shut"
        );

        let probe = ReplayProbe {
            clean_probes: 1,
            suspect: false,
            ..ReplayProbe::default()
        };
        assert_eq!(replay.observe_probe(probe, t0 + 20), 0);
        assert!(
            !replay.is_healthy(t0 + 10 + SEAL_REPLAY_HEALTHY_SECS - 1),
            "a clean probe still waits out the quiet period after the failure"
        );
        assert!(
            replay.is_healthy(t0 + 10 + SEAL_REPLAY_HEALTHY_SECS),
            "a clean probe after the failure reopens the gate"
        );

        // A probe count that has not moved since a failure is not evidence.
        replay.observe(&failed_drain(), t0 + 200);
        assert!(!replay.is_healthy(t0 + 3_600));
    }

    #[test]
    fn a_suspect_table_closes_the_gate() {
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        replay.observe(&healthy_drain(), t0);
        assert!(replay.is_healthy(t0 + SEAL_REPLAY_HEALTHY_SECS));
        replay.observe_probe(
            ReplayProbe {
                clean_probes: 3,
                suspect: true,
                ..ReplayProbe::default()
            },
            t0 + SEAL_REPLAY_HEALTHY_SECS,
        );
        replay.observe(&healthy_drain(), t0 + 100);
        assert!(
            !replay.is_healthy(t0 + 1_000),
            "clean live flushes do not outvote a suspended table"
        );
    }

    #[test]
    fn a_finished_file_waits_for_two_clean_probes_before_it_is_archived() {
        let (spill, dlq) = temp_pair("replay-archive-confirm");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 10, t0);
        let mut replay = MidSessionReplay::default();
        let mut probe = ReplayProbe {
            clean_probes: 1,
            suspect: false,
            ..ReplayProbe::default()
        };
        replay.observe_probe(probe, t0);
        let mut sink = ReplaySink::default();
        let mut now = t0 + 100;
        let read = drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            10,
            |_, sink| sink.committed.len() == 10,
        );
        // Advance 1s to discover EOF only if the final batch did not already hit it.
        if replay.awaiting_archive.is_empty() {
            now += 1;
            let end = replay.step_at_mono(
                &mut sink,
                &writer,
                &spill,
                true,
                now,
                u64::try_from(now).unwrap_or(0),
            );
            assert_eq!(end.files_archived, 0);
        }
        assert_eq!(read.files_archived, 0);
        assert_eq!(replay.awaiting_archive.len(), 1, "read, not yet confirmed");
        let finished_mono = u64::try_from(now).unwrap_or(0);

        probe.clean_probes = 2;
        replay.observe_probe(probe, now);
        let one = replay.step_at_mono(&mut sink, &writer, &spill, true, now + 1, finished_mono + 1);
        assert_eq!(one.files_archived, 0, "one probe may have started earlier");

        probe.clean_probes = 3;
        replay.observe_probe(probe, now);
        let early =
            replay.step_at_mono(&mut sink, &writer, &spill, true, now + 2, finished_mono + 2);
        assert_eq!(
            early.files_archived, 0,
            "two probes inside 60s durability lag must still hold the file"
        );
        // Forward NTP wall-clock jump must NOT bypass 60s monotonic lag.
        let ntp_forward = replay.step_at_mono(
            &mut sink,
            &writer,
            &spill,
            true,
            now + 3_600,
            finished_mono + 2,
        );
        assert_eq!(
            ntp_forward.files_archived, 0,
            "forward NTP jump must not bypass monotonic durability lag"
        );
        // Backward NTP wall-clock jump must NOT freeze confirmation once monotonic lag elapses.
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let two = replay.step_at_mono(
            &mut sink,
            &writer,
            &spill,
            true,
            now - 3_600,
            finished_mono + lag,
        );
        assert_eq!(
            two.files_archived, 1,
            "two clean probes + 60s monotonic lag confirm the file even under backward NTP jump"
        );
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 1);
        assert_eq!(sink.committed.len(), 10, "nothing written twice");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn suspicion_before_confirmation_reads_the_file_again_from_its_start() {
        let (spill, dlq) = temp_pair("replay-suspect-rewind");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 10, t0);
        let mut replay = MidSessionReplay::default();
        replay.observe_probe(
            ReplayProbe {
                clean_probes: 1,
                suspect: false,
                ..ReplayProbe::default()
            },
            t0,
        );
        let mut sink = ReplaySink::default();
        let mut now = t0 + 100;
        drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            10,
            |_, sink| sink.committed.len() == 10,
        );
        now += SEAL_REPLAY_HEALTHY_SECS;
        replay.step_at_mono(
            &mut sink,
            &writer,
            &spill,
            true,
            now,
            u64::try_from(now).unwrap_or(0),
        );
        assert_eq!(replay.awaiting_archive.len(), 1);

        // The table turns suspect: every ack since the last clean probe may
        // have been a lie.
        let rewound = replay.observe_probe(
            ReplayProbe {
                clean_probes: 1,
                suspect: true,
                ..ReplayProbe::default()
            },
            now,
        );
        assert_eq!(rewound, 1);
        assert!(replay.awaiting_archive.is_empty());
        let while_suspect = replay.step(&mut sink, &writer, &spill, true, now + 600);
        assert!(
            while_suspect.is_idle(),
            "nothing replays into a suspect table"
        );

        // Healthy again: the file is read from its start.
        replay.observe_probe(
            ReplayProbe {
                clean_probes: 2,
                suspect: false,
                ..ReplayProbe::default()
            },
            now + 700,
        );
        now += 700;
        let again = drive(
            &mut replay,
            &mut sink,
            &writer,
            &spill,
            &mut now,
            10,
            |_, sink| sink.committed.len() == 20,
        );
        assert_eq!(again.seals_reingested, 10, "every record written again");
        let mut expected: Vec<u32> = (0..10).collect();
        expected.extend(0..10);
        assert_eq!(sink.committed, expected);
        assert_eq!(
            count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)),
            0,
            "still unconfirmed"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn observe_probe_rewinds_the_file_being_read_and_every_parked_file_on_suspicion() {
        // Field assignment, not struct update: `MidSessionReplay` has a
        // `Drop` (plan item 51d), so its fields cannot be moved out of a
        // default value.
        let mut replay = MidSessionReplay::default();
        replay.cursor = Some(ReplayCursor {
            offset: 4 * SEAL_SPILL_RECORD_SIZE as u64,
            ..ReplayCursor::new(PathBuf::from("a.bin"))
        });
        replay.parked.push(ParkedFile {
            cursor: ReplayCursor {
                offset: 9 * SEAL_SPILL_RECORD_SIZE as u64,
                ..ReplayCursor::new(PathBuf::from("b.bin"))
            },
            retry_at: 0,
        });
        let suspect = ReplayProbe {
            clean_probes: 0,
            suspect: true,
            ..ReplayProbe::default()
        };
        assert_eq!(replay.observe_probe(suspect, 10), 2);
        assert_eq!(replay.cursor.as_ref().map(|c| c.offset), Some(0));
        assert_eq!(replay.parked[0].cursor.offset, 0);
        assert_eq!(
            replay.observe_probe(suspect, 11),
            0,
            "only the transition into suspicion rewinds"
        );
    }

    #[test]
    fn a_failed_replay_flush_halves_the_next_step_and_a_success_doubles_it() {
        let (spill, dlq) = temp_pair("replay-step-halving");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let total = u32::try_from(SEAL_REPLAY_SEALS_PER_CYCLE * 4).expect("fits");
        spill_n(&writer, total, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            fail_flushes: 1,
            ..ReplaySink::default()
        };
        replay.observe(&healthy_drain(), t0);
        assert!(
            replay
                .step(&mut sink, &writer, &spill, true, t0 + 60)
                .flush_failed
        );

        replay.observe(&healthy_drain(), t0 + 100);
        let half = replay.step(&mut sink, &writer, &spill, true, t0 + 160);
        assert_eq!(half.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE / 2);
        let full = replay.step(&mut sink, &writer, &spill, true, t0 + 160);
        assert_eq!(full.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE);
        let capped = replay.step(&mut sink, &writer, &spill, true, t0 + 160);
        assert_eq!(
            capped.seals_reingested, SEAL_REPLAY_SEALS_PER_CYCLE,
            "doubling never goes past the rate cap"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn a_database_that_keeps_failing_never_skips_a_record() {
        // Every flush fails: the step halves down to one record, and the
        // single-record failures are counted, but the gate resets on each so
        // the file is never given up on while the writer is not healthy.
        let (spill, dlq) = temp_pair("replay-never-skip-while-down");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 50, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            fail_flushes: usize::MAX,
            ..ReplaySink::default()
        };
        replay.observe(&healthy_drain(), t0);
        let first = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert!(first.flush_failed);
        // The live writer is failing too: no healthy drain is observed, so
        // the replay never runs again, whatever the clock says.
        replay.observe(&failed_drain(), t0 + 61);
        for minute in 2..30 {
            let step = replay.step(&mut sink, &writer, &spill, true, t0 + minute * 60);
            assert!(step.is_idle(), "a failing database is never fed a backlog");
        }
        assert_eq!(sink.flushes, 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_is_healthy_needs_a_clean_flush_and_sixty_seconds() {
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        assert!(!replay.is_healthy(t0), "no flush seen yet");
        replay.observe(&healthy_drain(), t0);
        assert!(!replay.is_healthy(t0 + SEAL_REPLAY_HEALTHY_SECS - 1));
        assert!(replay.is_healthy(t0 + SEAL_REPLAY_HEALTHY_SECS));
        replay.observe(&failed_drain(), t0 + SEAL_REPLAY_HEALTHY_SECS);
        assert!(!replay.is_healthy(t0 + 10 * SEAL_REPLAY_HEALTHY_SECS));
    }

    #[test]
    fn a_clock_that_steps_backwards_restarts_the_gate_and_makes_a_scan_due() {
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        replay.observe(&healthy_drain(), t0);
        assert!(replay.is_healthy(t0 + 60));
        // The clock jumps back an hour.
        let back = t0 - 3_600;
        replay.observe(&healthy_drain(), back);
        assert!(!replay.is_healthy(back + 59), "never opens early");
        assert!(
            replay.is_healthy(back + 60),
            "reopens after sixty seconds of the new clock, not after an hour"
        );

        let (spill, dlq) = temp_pair("replay-clock-back");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let mut sink = ReplaySink::default();
        // A scan at t0 finds nothing and records the scan time.
        replay.observe(&healthy_drain(), t0);
        assert!(
            replay
                .step(&mut sink, &writer, &spill, true, t0 + 60)
                .is_idle()
        );
        spill_n(&writer, 3, t0);
        // Back in time: the scan is due at once rather than in an hour.
        replay.observe(&healthy_drain(), back);
        let step = replay.step(&mut sink, &writer, &spill, true, back + 60);
        assert_eq!(step.seals_reingested, 3);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_skips_records_from_another_format_version_and_still_archives() {
        let (spill, dlq) = temp_pair("replay-version-gate");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        // Append a record claiming an older format, then two good ones.
        let path = writer.spill_path(t0);
        let mut stale = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 99, 1.0)).to_bytes();
        stale[7] = crate::seal_spill::SEAL_SPILL_OLDEST_READABLE_VERSION.wrapping_sub(1);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open");
            f.write_all(&stale).expect("write");
        }
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert_eq!(out.seals_reingested, 3);
        assert_eq!(out.records_skipped, 1);
        assert_eq!(out.files_archived, 1);
        cleanup(&spill, &dlq);
    }

    /// Audit PR41c: the mid-session replay skips a damaged record, counts it,
    /// and re-ingests the records on both sides of it.
    #[test]
    fn replay_skips_a_damaged_record_and_reingests_the_rest() {
        let (spill, dlq) = temp_pair("replay-damaged");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        let path = writer.spill_path(t0);
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[SEAL_SPILL_RECORD_SIZE + 64] ^= 0x01;
        std::fs::write(&path, &bytes).expect("write");
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert_eq!(out.seals_reingested, 2);
        assert_eq!(out.records_skipped, 1);
        assert_eq!(out.files_archived, 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_treats_a_torn_tail_as_the_end_of_the_file() {
        // Nothing appends to a staged file, so a short tail can only be a
        // write that never completed: the whole records before it are
        // re-ingested and the file is archived.
        let (spill, dlq) = temp_pair("replay-torn-tail");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(writer.spill_path(t0))
                .expect("open");
            f.write_all(&[9u8; 50]).expect("torn bytes");
        }
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert_eq!(out.seals_reingested, 3);
        assert_eq!(out.files_archived, 1);
        assert_eq!(sink.committed, vec![0, 1, 2]);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_scans_at_most_once_per_interval_while_idle() {
        let (spill, dlq) = temp_pair("replay-scan-interval");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        // First scan finds nothing.
        assert!(
            replay
                .step(&mut sink, &writer, &spill, true, t0 + 60)
                .is_idle()
        );
        spill_n(&writer, 4, t0);
        assert!(
            replay
                .step(
                    &mut sink,
                    &writer,
                    &spill,
                    true,
                    t0 + 60 + SEAL_REPLAY_SCAN_EVERY_SECS - 1
                )
                .is_idle(),
            "the directory is not re-read inside the scan interval"
        );
        let out = replay.step(
            &mut sink,
            &writer,
            &spill,
            true,
            t0 + 60 + SEAL_REPLAY_SCAN_EVERY_SECS,
        );
        assert_eq!(out.seals_reingested, 4);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_free_path_never_returns_an_existing_path_past_the_numbered_copies() {
        // 2026-10-11: past `.9999` free_path returned a fixed `.overflow`, and
        // `rename` replaced it, so every later staged or archived copy
        // overwrote the one before and lost its seals.
        let (dir, dlq) = temp_pair("free-path-overflow");
        std::fs::create_dir_all(&dir).expect("dir");
        let name = std::ffi::OsStr::new("seals_v5-2026-10-11.bin");
        std::fs::write(dir.join(name), b"x").expect("base");
        for suffix in 1..FREE_PATH_NUMBERED_COPIES {
            std::fs::write(dir.join(format!("seals_v5-2026-10-11.bin.{suffix}")), b"x")
                .expect("copy");
        }
        // The fixed name the old fallback returned.
        std::fs::write(dir.join("seals_v5-2026-10-11.bin.overflow"), b"x").expect("old");

        let first = free_path(&dir, name).expect("a free overflow name");
        assert!(!first.exists(), "never an existing path: {first:?}");
        assert_eq!(staged_kind(&first), Some(StagedKind::Spill));
        std::fs::write(&first, b"x").expect("take it");

        let second = free_path(&dir, name).expect("another free overflow name");
        assert!(!second.exists(), "never an existing path: {second:?}");
        assert_ne!(first, second);
        cleanup(&dir, &dlq);
    }

    #[test]
    fn staging_the_live_file_while_appends_race_loses_no_seal() {
        // The no-loss contract of `with_appends_paused`: an appender racing
        // the stage lands every record either in a staged file or in the
        // fresh live file, never in a moved inode nothing reads.
        let (spill, dlq) = temp_pair("replay-stage-race");
        let writer = std::sync::Arc::new(
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone()),
        );
        let t0 = jan1_noon_utc();
        const TOTAL: u32 = 20_000;
        let appender = {
            let writer = std::sync::Arc::clone(&writer);
            std::thread::spawn(move || spill_n(&writer, TOTAL, t0))
        };
        let mut staged = 0usize;
        while !appender.is_finished() {
            staged += stage_live_spill_files(&writer, &spill);
        }
        appender.join().expect("appender must not panic");
        staged += stage_live_spill_files(&writer, &spill);
        assert!(staged >= 1);

        let replaying = spill.join(SEAL_REPLAYING_SUBDIR);
        let mut bytes = 0u64;
        for entry in std::fs::read_dir(&replaying)
            .expect("staging dir")
            .flatten()
        {
            let len = entry.metadata().expect("meta").len();
            assert_eq!(len % SEAL_SPILL_RECORD_SIZE as u64, 0, "no torn record");
            bytes += len;
        }
        assert_eq!(count_bin(&spill), 0, "everything was staged");
        assert_eq!(
            bytes,
            u64::from(TOTAL) * SEAL_SPILL_RECORD_SIZE as u64,
            "every appended seal must be in a staged file"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn staging_with_appends_paused_sends_the_next_seal_to_a_fresh_live_file() {
        // Audit PR40c. The race test above cannot fail when the pause is
        // removed: its appender almost never holds the lock at the instant of
        // a rename. This one is deterministic. The first appends leave the
        // writer holding an open handle on the live file; staging moves that
        // file. The pause drops the handle, so the next append opens a fresh
        // live file. If `with_appends_paused` ran its closure without closing
        // the handle, the next seal would go into the MOVED inode, a file the
        // replay may already have read and archived, and nothing would ever
        // read it again. Verified by hand on 2026-09-27: with the `*open = None`
        // line removed from `with_appends_paused`, this test fails on the first
        // assertion below while the race test above still passes.
        let (spill, dlq) = temp_pair("replay-stage-pause");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        assert_eq!(stage_live_spill_files(&writer, &spill), 1);
        assert_eq!(count_bin(&spill), 0, "the live file was staged");

        let late = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 7, 101.5));
        writer.append_seal(&late, t0).expect("spill append");

        let live_len = std::fs::metadata(writer.spill_path(t0))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(
            live_len, SEAL_SPILL_RECORD_SIZE as u64,
            "a seal appended after staging must open a fresh live file"
        );
        let replaying = spill.join(SEAL_REPLAYING_SUBDIR);
        let staged: Vec<u64> = std::fs::read_dir(&replaying)
            .expect("staging dir")
            .flatten()
            .map(|e| e.metadata().expect("meta").len())
            .collect();
        assert_eq!(
            staged,
            vec![3 * SEAL_SPILL_RECORD_SIZE as u64],
            "the staged file keeps exactly the seals written before the pause"
        );
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // Audit PR41a — a replayed candle never replaces a fuller one
    // -----------------------------------------------------------------------

    /// A sink that records `(bucket, tick_count)` of what it committed.
    #[derive(Default)]
    struct CopySink {
        pending: Vec<(u32, u32)>,
        committed: Vec<(u32, u32)>,
    }

    impl SealSink for CopySink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            self.pending
                .push((seal.state.bucket_start_ist_secs, seal.state.tick_count));
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            self.committed.append(&mut self.pending);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.pending.clear();
        }
    }

    fn copy_with_ticks(bucket: u32, ticks: u32) -> BufferedSeal {
        let mut seal = mk_seal(13, 2, TfIndex::M1, bucket, 101.5);
        seal.state.tick_count = ticks;
        seal
    }

    #[test]
    fn pr41a_mid_session_replay_writes_only_the_fuller_copy() {
        let (spill, dlq) = temp_pair("pr41a-replay");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        // The original spills (ring full, database up), then the amended copy
        // commits live and the writer appends it behind the original.
        let original = copy_with_ticks(600, 4);
        let amended = copy_with_ticks(600, 5);
        writer
            .append_seal(&SerializedSeal::from(&original), t0)
            .expect("spill original");
        assert_eq!(writer.note_live_commits(&[amended], t0), 1);

        let mut replay = MidSessionReplay::default();
        let mut sink = CopySink::default();
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(
            &mut sink,
            &writer,
            &spill,
            true,
            t0 + SEAL_REPLAY_HEALTHY_SECS,
        );
        assert_eq!(out.files_archived, 1);
        // Audit PR L, L2 (2026-10-26): the amended copy mirrored behind the
        // original equals the live commit, so it is not written again either
        // (re-writing it only replaced the live row's receipt delays with
        // unknown ones). Until then this read `seals_reingested == 1`.
        assert_eq!(out.seals_reingested, 0);
        assert_eq!(out.records_skipped, 0, "a superseded copy is not a loss");
        assert!(
            sink.committed.is_empty(),
            "the original is never written, and the committed amend is not re-written"
        );
        cleanup(&spill, &dlq);
    }

    /// The previous run spilled a bar and died before its late tick. This run
    /// commits the fuller bar live while the old file is still staged, and the
    /// replay of that file must not replace it.
    #[test]
    fn test_regression_a_file_left_staged_at_boot_never_replaces_a_fuller_live_commit() {
        let (spill, dlq) = temp_pair("staged-at-boot");
        let t0 = jan1_noon_utc();
        let before = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&before, &copy_with_ticks(600, 50), t0);
        drop(before);
        let mut down = S1DyingSink {
            pending: Vec::new(),
            committed: Vec::new(),
            ok_flushes: 0,
        };
        let boot = drain_recovered_seals(&mut down, &spill, &dlq, 64);
        assert_eq!(boot.files_left_pending, 1);

        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        note_staged_copies_at_boot(&writer, &spill, STAGED_AT_BOOT_LEDGER_MAX);
        let mut sink = CopySink::default();
        let live = copy_with_ticks(600, 51);
        sink.append_seal(&live).expect("append");
        sink.flush().expect("flush");
        writer.note_live_commits(&[live], t0);

        let mut replay = MidSessionReplay::default();
        replay.observe(&healthy_drain(), t0);
        let mut archived = 0;
        for step in 1..=4 {
            let now = t0 + step * SEAL_REPLAY_HEALTHY_SECS;
            archived += replay
                .step(&mut sink, &writer, &spill, true, now)
                .files_archived;
        }
        assert!(archived >= 1, "the old file was read");
        assert_eq!(z6_final_ticks(&sink.committed, 600), Some(51));
        cleanup(&spill, &dlq);
    }

    /// Only the newest records are recorded, across files and within one.
    #[test]
    fn test_note_staged_copies_at_boot_takes_the_newest_records_first() {
        let (spill, dlq) = temp_pair("staged-at-boot-room");
        let t0 = jan1_noon_utc();
        let before = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        // Three bars in the first file, two in the second.
        for minutes in [0..3_u32, 3..5] {
            for minute in minutes {
                z6_spill(&before, &copy_with_ticks(600 + minute * 60, 4), t0);
            }
            assert_eq!(stage_live_spill_files(&before, &spill), 1);
        }
        for (max, known) in [(0, 0), (1, 1), (2, 2), (3, 3), (5, 5), (64, 5)] {
            let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(dlq.clone());
            note_staged_copies_at_boot(&writer, &spill, max);
            let committed: Vec<BufferedSeal> = (0..5_u32)
                .map(|minute| copy_with_ticks(600 + minute * 60, 5))
                .collect();
            assert_eq!(writer.note_live_commits(&committed, t0), known, "max {max}");
            assert_eq!(
                writer.replay_is_superseded(&copy_with_ticks(840, 4)),
                known > 0,
                "max {max}: the newest record"
            );
        }
        cleanup(&spill, &dlq);
    }

    fn private_quiesce() -> &'static ArchiveQuiesce {
        Box::leak(Box::new(ArchiveQuiesce::new()))
    }

    /// Regression (2026-12-24 audit): a replayed bar of an earlier day was
    /// posted while the archiver was between its export and its drop. A
    /// fuller copy of a stored bar changes neither count() nor max(ts), so the
    /// partition was dropped with the correction in it. It is now held back
    /// until the archiver lets go; a bar of today never waits.
    #[tokio::test]
    async fn test_regression_old_day_seal_waits_for_the_archiver() {
        let (spill, dlq) = temp_pair("quiesce-replay");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let now_ist = u32::try_from(ist_secs(t0)).expect("fits");
        let yesterday = now_ist - 86_400;
        writer
            .append_seal(&SerializedSeal::from(&copy_with_ticks(yesterday, 5)), t0)
            .expect("spill");
        let lock = private_quiesce();
        let mut replay = MidSessionReplay::default();
        replay.quiesce = Some(lock);
        let mut sink = CopySink::default();
        replay.observe(&healthy_drain(), t0);
        let now = t0 + SEAL_REPLAY_HEALTHY_SECS;

        let archiver = lock
            .hold_writers(std::time::Duration::ZERO)
            .await
            .expect("free lock");
        for _ in 0..3 {
            let out = replay.step(&mut sink, &writer, &spill, true, now);
            assert_eq!((out.seals_reingested, out.files_archived), (0, 0));
        }
        assert!(sink.committed.is_empty() && sink.pending.is_empty());
        drop(archiver);

        let out = replay.step(&mut sink, &writer, &spill, true, now);
        assert_eq!((out.seals_reingested, out.files_archived), (1, 1));
        assert_eq!(sink.committed, vec![(yesterday, 5)]);
        assert!(
            lock.hold_writers(std::time::Duration::ZERO).await.is_some(),
            "the step let go of the lock"
        );

        // A bar of today is written whatever the archiver holds.
        assert!(holds_an_earlier_day(&[copy_with_ticks(yesterday, 1)], t0));
        assert!(!holds_an_earlier_day(&[copy_with_ticks(now_ist, 1)], t0));
        cleanup(&spill, &dlq);
    }

    /// Regression (2026-12-24 audit): the boot drain takes the same lock, and
    /// on a miss leaves every file staged for a later reader.
    #[tokio::test]
    async fn test_regression_boot_drain_leaves_files_staged_while_the_archiver_copies() {
        let (spill, dlq) = temp_pair("quiesce-boot");
        // 10:00 IST: a try only, so the test never sleeps.
        let t0 = jan1_noon_utc() - 27_000;
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        writer
            .append_seal(&SerializedSeal::from(&copy_with_ticks(600, 5)), t0)
            .expect("spill");
        let lock = private_quiesce();
        let mut replay = MidSessionReplay::default();
        replay.quiesce = Some(lock);
        let mut sink = CopySink::default();
        let archiver = lock
            .hold_writers(std::time::Duration::ZERO)
            .await
            .expect("free lock");
        let drain = |sink: &mut CopySink, replay: &mut MidSessionReplay| {
            drain_recovered_seals_once(sink, &spill, &dlq, 64, &ReplayProbe::default, replay, t0, 1)
        };
        let held = drain(&mut sink, &mut replay);
        assert_eq!((held.files_left_pending, held.files_archived), (1, 0));
        assert!(sink.committed.is_empty());
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 1);
        drop(archiver);
        let done = drain(&mut sink, &mut replay);
        assert_eq!((done.files_left_pending, done.files_archived), (0, 1));
        assert_eq!(sink.committed, vec![(600, 5)]);
        assert!(!lock.replay_registered(), "the intent ends with the drain");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn pr41a_boot_drain_never_writes_an_older_copy_after_a_fuller_one() {
        let (spill, dlq) = temp_pair("pr41a-boot");
        let t0 = jan1_noon_utc();
        // The fuller copy is in the spill; an older copy sits in a dead-letter
        // file written later (the shape the file order cannot fix).
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        spill_writer
            .append_seal(&SerializedSeal::from(&copy_with_ticks(600, 5)), t0)
            .expect("spill fuller");
        let dlq_writer = crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
        dlq_writer
            .append_record(
                &SealDlqRecord::from(&SerializedSeal::from(&copy_with_ticks(600, 4))),
                t0,
            )
            .expect("dlq older");

        let mut sink = CopySink::default();
        let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(outcome.seals_recovered, 2);
        assert_eq!(outcome.seals_reingested, 1);
        assert_eq!(outcome.seals_superseded, 1);
        assert_eq!(
            outcome.files_archived, 2,
            "a superseded copy does not hold its file"
        );
        assert_eq!(sink.committed, vec![(600, 5)]);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn pr41a_boot_drain_writes_both_copies_when_the_older_comes_first() {
        let (spill, dlq) = temp_pair("pr41a-boot-order");
        let t0 = jan1_noon_utc();
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        // A fresh writer has no ledger, so both copies land in file order.
        for seal in [
            copy_with_ticks(600, 4),
            copy_with_ticks(600, 5),
            copy_with_ticks(660, 1),
        ] {
            spill_writer
                .append_seal(&SerializedSeal::from(&seal), t0)
                .expect("spill");
        }
        let mut sink = CopySink::default();
        let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(outcome.seals_superseded, 0);
        // The fuller copy is written last, so it is the one the table keeps.
        assert_eq!(sink.committed, vec![(600, 4), (600, 5), (660, 1)]);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn pr41a_staged_files_replay_oldest_write_first() {
        let (spill, dlq) = temp_pair("pr41a-write-order");
        // Name order puts the day file before its set-aside part, although
        // the set-aside part was written first.
        let day = spill.join("seals_v4-2026-10-01.bin");
        let aside = spill.join("seals_v4-2026-10-01.bin.1");
        std::fs::write(&day, b"").expect("day file");
        std::fs::write(&aside, b"").expect("aside file");
        let earlier =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_759_300_000);
        let later = earlier + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&aside)
            .and_then(|f| f.set_modified(earlier))
            .expect("aside mtime");
        std::fs::File::options()
            .write(true)
            .open(&day)
            .and_then(|f| f.set_modified(later))
            .expect("day mtime");
        let mut files = vec![day.clone(), aside.clone()];
        sort_by_write_time(&mut files);
        assert_eq!(files, vec![aside, day]);
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // Z6 — the fullest copy of a bar wins, whatever order its copies replay in
    // -----------------------------------------------------------------------

    /// The tick count of the LAST row the sink committed for `bucket`: the
    /// row the candle table keeps under its last-write-wins DEDUP key.
    fn z6_final_ticks(committed: &[(u32, u32)], bucket: u32) -> Option<u32> {
        committed
            .iter()
            .rev()
            .find(|(b, _)| *b == bucket)
            .map(|(_, ticks)| *ticks)
    }

    fn z6_spill(writer: &crate::seal_spill::SealSpillWriter, seal: &BufferedSeal, now: i64) {
        writer
            .append_seal(&SerializedSeal::from(seal), now)
            .expect("spill append");
    }

    fn z6_dead_letter(dlq: &Path, seal: &BufferedSeal, now: i64) {
        crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(dlq.to_path_buf())
            .append_record(&SealDlqRecord::from(&SerializedSeal::from(seal)), now)
            .expect("dlq append");
    }

    /// Path A: the original spilled, then a LATER bucket of the same slot
    /// spilled, then the amend committed live. The old one-entry-per-slot
    /// ledger had replaced the original's entry with the later bucket's, so
    /// the amend was never mirrored and the boot drain ended on the original.
    #[test]
    fn test_regression_z6_later_bucket_spilled_does_not_hide_amend() {
        let (spill, dlq) = temp_pair("z6-path-a");
        let t0 = jan1_noon_utc();
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&writer, &copy_with_ticks(600, 4), t0);
        z6_spill(&writer, &copy_with_ticks(660, 1), t0);
        assert_eq!(
            writer.note_live_commits(&[copy_with_ticks(600, 5)], t0),
            1,
            "the amend of the earlier bar must be mirrored behind its original"
        );
        drop(writer);

        let mut sink = CopySink::default();
        drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(z6_final_ticks(&sink.committed, 600), Some(5));
        assert_eq!(z6_final_ticks(&sink.committed, 660), Some(1));
        cleanup(&spill, &dlq);
    }

    /// Path C at boot: the spill and the dead-letter file each hold a copy of
    /// one bar, with a later bucket of the same slot between them. Either way
    /// round, the drain's final row is the fuller copy.
    #[test]
    fn test_regression_z6_boot_drain_keeps_fullest_across_spill_and_dlq_with_intervening_bucket() {
        for (spilled, dead_lettered) in [(5, 4), (4, 5)] {
            let (spill, dlq) = temp_pair(&format!("z6-path-c-boot-{spilled}"));
            let t0 = jan1_noon_utc();
            let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
            z6_spill(&writer, &copy_with_ticks(600, spilled), t0);
            z6_spill(&writer, &copy_with_ticks(660, 1), t0);
            drop(writer);
            z6_dead_letter(&dlq, &copy_with_ticks(600, dead_lettered), t0);

            let mut sink = CopySink::default();
            let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
            assert_eq!(
                z6_final_ticks(&sink.committed, 600),
                Some(5),
                "spill copy {spilled}, dead-letter copy {dead_lettered}: {:?}",
                sink.committed
            );
            assert_eq!(
                z6_final_ticks(&sink.committed, 660),
                Some(1),
                "the later bucket between them is its own bar and is written"
            );
            assert_eq!(outcome.seals_untracked, 0);
            cleanup(&spill, &dlq);
        }
    }

    // -----------------------------------------------------------------------
    // S1 — the older-copy guard survives a drain that stops on a dead database
    // -----------------------------------------------------------------------

    /// A sink recording `(bucket, ticks)` that lets `ok_flushes` flushes
    /// land and fails every one after (the database dies mid-drain).
    struct S1DyingSink {
        pending: Vec<(u32, u32)>,
        committed: Vec<(u32, u32)>,
        ok_flushes: usize,
    }

    impl SealSink for S1DyingSink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            self.pending
                .push((seal.state.bucket_start_ist_secs, seal.state.tick_count));
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            if self.ok_flushes == 0 {
                anyhow::bail!("connection refused");
            }
            self.ok_flushes -= 1;
            self.committed.append(&mut self.pending);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.pending.clear();
        }
    }

    /// Boot 1 commits the 5-tick copy from a spill file and archives it, then
    /// the database dies on the dead-letter file, which also holds a 4-tick
    /// copy of the same bar. Boot 2 must not write the 4-tick copy over the
    /// 5-tick row, although it never re-reads the archived spill file.
    #[test]
    fn test_regression_s1_older_copy_left_staged_by_a_stopped_drain_is_refused_next_boot() {
        let (spill, dlq) = temp_pair("s1-two-boots");
        let t0 = jan1_noon_utc();
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&writer, &copy_with_ticks(600, 5), t0);
        drop(writer);
        let dlq_writer = crate::seal_dlq::SealDlqWriter::with_dlq_dir_for_test(dlq.clone());
        for seal in [copy_with_ticks(600, 4), copy_with_ticks(720, 1)] {
            dlq_writer
                .append_record(&SealDlqRecord::from(&SerializedSeal::from(&seal)), t0)
                .expect("dlq append");
        }
        drop(dlq_writer);

        let mut boot1 = S1DyingSink {
            pending: Vec::new(),
            committed: Vec::new(),
            ok_flushes: 1,
        };
        let first = drain_recovered_seals(&mut boot1, &spill, &dlq, 64);
        assert_eq!(boot1.committed, vec![(600, 5)]);
        assert_eq!(first.files_archived, 1, "the spill file is archived");
        assert_eq!(
            first.files_left_pending, 1,
            "the dead-letter file stays staged"
        );
        assert_eq!(first.summary_not_persisted, 0);
        assert!(
            spill.join(SEAL_BOOT_SUMMARY_FILE).is_file(),
            "a stopped drain leaves its summary"
        );

        let mut boot2 = CopySink::default();
        let second = drain_recovered_seals(&mut boot2, &spill, &dlq, 64);
        assert_eq!(second.summary_seeded, 1);
        assert_eq!(second.seals_superseded, 1, "the refusal is counted");
        assert_eq!(
            boot2.committed,
            vec![(720, 1)],
            "the 4-tick copy never replaces the 5-tick row"
        );
        assert_eq!(second.files_left_pending, 0);
        assert!(
            !spill.join(SEAL_BOOT_SUMMARY_FILE).exists(),
            "a drain that finishes removes the summary"
        );
        cleanup(&spill, &dlq);
    }

    /// The guard is carried through more than one stopped drain: boot 2 also
    /// dies, and boot 3 still refuses the older copy.
    #[test]
    fn test_regression_s1_summary_survives_two_stopped_drains() {
        let (spill, dlq) = temp_pair("s1-three-boots");
        let t0 = jan1_noon_utc();
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&writer, &copy_with_ticks(600, 5), t0);
        drop(writer);
        // First dead-letter file: the one each dying boot stops on.
        z6_dead_letter(&dlq, &copy_with_ticks(720, 1), t0);
        let first = dlq.join("seals_v4-2026-01-01-a.ndjson");
        std::fs::rename(dlq.join("seals_v4-2026-01-01.ndjson"), &first).expect("rename");
        // Second dead-letter file, behind it: the older copy no dying boot reaches.
        z6_dead_letter(&dlq, &copy_with_ticks(600, 4), t0);
        let second = dlq.join("seals_v4-2026-01-01.ndjson");
        let earlier =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_759_300_000);
        for (path, offset) in [(&first, 0u64), (&second, 60)] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|f| f.set_modified(earlier + std::time::Duration::from_secs(offset)))
                .expect("mtime");
        }

        let mut boot1 = S1DyingSink {
            pending: Vec::new(),
            committed: Vec::new(),
            ok_flushes: 1,
        };
        drain_recovered_seals(&mut boot1, &spill, &dlq, 64);
        assert_eq!(boot1.committed, vec![(600, 5)]);

        let mut boot2 = S1DyingSink {
            pending: Vec::new(),
            committed: Vec::new(),
            ok_flushes: 0,
        };
        let second = drain_recovered_seals(&mut boot2, &spill, &dlq, 64);
        assert!(second.files_left_pending > 0);
        assert!(spill.join(SEAL_BOOT_SUMMARY_FILE).is_file());

        let mut boot3 = CopySink::default();
        let third = drain_recovered_seals(&mut boot3, &spill, &dlq, 64);
        assert_eq!(third.summary_seeded, 1);
        assert_eq!(z6_final_ticks(&boot3.committed, 600), None);
        assert_eq!(z6_final_ticks(&boot3.committed, 720), Some(1));
        cleanup(&spill, &dlq);
    }

    /// A damaged summary is refused whole and counted; the drain still runs.
    #[test]
    fn test_regression_s1_damaged_summary_is_refused_and_the_drain_still_runs() {
        let (spill, dlq) = temp_pair("s1-damaged");
        let t0 = jan1_noon_utc();
        std::fs::create_dir_all(&spill).expect("spill dir");
        std::fs::write(spill.join(SEAL_BOOT_SUMMARY_FILE), b"garbage").expect("summary");
        z6_dead_letter(&dlq, &copy_with_ticks(600, 4), t0);
        let mut sink = CopySink::default();
        let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(outcome.summary_refused, 1);
        assert_eq!(outcome.summary_seeded, 0);
        assert_eq!(sink.committed, vec![(600, 4)]);
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        cleanup(&spill, &dlq);
    }

    /// A drain with nothing staged removes a leftover summary.
    #[test]
    fn test_regression_s1_nothing_staged_removes_a_leftover_summary() {
        let (spill, dlq) = temp_pair("s1-empty");
        std::fs::create_dir_all(&spill).expect("spill dir");
        std::fs::write(spill.join(SEAL_BOOT_SUMMARY_FILE), b"x").expect("summary");
        let mut sink = CopySink::default();
        let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert!(outcome.is_clean());
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        cleanup(&spill, &dlq);
    }

    /// A sink recording `(bucket, ticks)` whose flushes die on the
    /// connection while they carry the `poison` bucket, so the replay parks
    /// the file at that record (audit PR41b).
    #[derive(Default)]
    struct Z6ParkingSink {
        pending: Vec<(u32, u32)>,
        committed: Vec<(u32, u32)>,
        poison: Option<u32>,
    }

    impl SealSink for Z6ParkingSink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            self.pending
                .push((seal.state.bucket_start_ist_secs, seal.state.tick_count));
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            if self
                .poison
                .is_some_and(|p| self.pending.iter().any(|(b, _)| *b == p))
            {
                return Err(anyhow::Error::new(questdb::Error::new(
                    questdb::ErrorCode::SocketError,
                    "injected: connection reset",
                ))
                .context("shadow flush: ILP send failed after reconnect retries"));
            }
            self.committed.append(&mut self.pending);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.pending.clear();
        }
    }

    /// Path D: file F1 holds the original behind a record that cannot flush,
    /// so F1 is parked; file F2 holds the amend and a later bucket of the
    /// same slot, and replays first. When F1 resumes, the original must be
    /// dropped: the old ledger compared it with the later bucket and wrote it
    /// over the amend.
    #[test]
    fn test_regression_z6_parked_file_resumed_after_later_bucket_skips_older_copy() {
        let (spill, dlq) = temp_pair("z6-path-d");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        // F1 (day t0): a stuck record, then the original.
        z6_spill(&writer, &copy_with_ticks(540, 1), t0);
        z6_spill(&writer, &copy_with_ticks(600, 4), t0);
        // F2 (the next day's file): the amend, then a later bucket.
        z6_spill(&writer, &copy_with_ticks(600, 5), t0 + 86_400);
        z6_spill(&writer, &copy_with_ticks(660, 1), t0 + 86_400);

        let mut replay = MidSessionReplay::default();
        let mut sink = Z6ParkingSink {
            poison: Some(540),
            ..Z6ParkingSink::default()
        };
        let mut now = t0 + 2 * 86_400;
        replay.observe(&healthy_drain(), now);
        for _ in 0..200 {
            now += SEAL_REPLAY_HEALTHY_SECS;
            let step = replay.step_at_mono(
                &mut sink,
                &writer,
                &spill,
                true,
                now,
                u64::try_from(now).unwrap_or(0),
            );
            if step.flush_failed {
                replay.observe(&healthy_drain(), now);
            }
            if sink.committed.iter().any(|(b, _)| *b == 660) {
                break;
            }
        }
        assert_eq!(replay.parked.len(), 1, "F1 is parked at the stuck record");
        assert_eq!(z6_final_ticks(&sink.committed, 600), Some(5));

        // The connection heals and F1 resumes after its park window.
        sink.poison = None;
        now += SEAL_REPLAY_PARK_SECS;
        replay.observe(&healthy_drain(), now);
        // Driven until F1 is read to its end and archived, so the original
        // behind the stuck record is certainly read back (the step size is
        // down to one record after the failures, so committing the stuck
        // record alone does not mean the original was reached).
        let mut archived = 0usize;
        for _ in 0..50 {
            now += SEAL_REPLAY_HEALTHY_SECS;
            archived += replay
                .step_at_mono(
                    &mut sink,
                    &writer,
                    &spill,
                    true,
                    now,
                    u64::try_from(now).unwrap_or(0),
                )
                .files_archived;
            if archived > 0 {
                break;
            }
        }
        assert_eq!(archived, 1, "F1 resumed and was read to its end");
        assert!(replay.parked.is_empty());
        assert!(
            sink.committed.contains(&(540, 1)),
            "F1 resumed: {:?}",
            sink.committed
        );
        assert_eq!(
            z6_final_ticks(&sink.committed, 600),
            Some(5),
            "the resumed file must not write the original over the amend: {:?}",
            sink.committed
        );
        assert!(!sink.committed.contains(&(600, 4)));
        cleanup(&spill, &dlq);
    }

    /// Where one copy of a bar is written before the boot drain reads it.
    #[derive(Clone, Copy, Debug)]
    enum Z6Tier {
        Spill,
        DeadLetter,
    }

    static Z6_PROPTEST_CASE: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        /// Any mix of copies of two bars of one slot, written to the spill
        /// and the dead-letter file in any order: the boot drain's final row
        /// for each bar is its fullest copy.
        #[test]
        fn z6_any_replay_order_ends_on_fullest_copy(
            copies in proptest::collection::vec(
                (
                    proptest::prelude::prop_oneof![
                        proptest::prelude::Just(600_u32),
                        proptest::prelude::Just(660_u32),
                    ],
                    1_u32..=6,
                    proptest::prelude::prop_oneof![
                        proptest::prelude::Just(Z6Tier::Spill),
                        proptest::prelude::Just(Z6Tier::DeadLetter),
                    ],
                ),
                1..12,
            )
        ) {
            let case = Z6_PROPTEST_CASE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (spill, dlq) = temp_pair(&format!("z6-proptest-{case}"));
            let t0 = jan1_noon_utc();
            let writer =
                crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
            for (bucket, ticks, tier) in &copies {
                let seal = copy_with_ticks(*bucket, *ticks);
                match tier {
                    Z6Tier::Spill => z6_spill(&writer, &seal, t0),
                    Z6Tier::DeadLetter => z6_dead_letter(&dlq, &seal, t0),
                }
            }
            drop(writer);

            let mut sink = CopySink::default();
            drain_recovered_seals(&mut sink, &spill, &dlq, 64);
            cleanup(&spill, &dlq);
            for bucket in [600_u32, 660] {
                let fullest = copies
                    .iter()
                    .filter(|(b, _, _)| *b == bucket)
                    .map(|(_, ticks, _)| *ticks)
                    .max();
                proptest::prop_assert_eq!(
                    z6_final_ticks(&sink.committed, bucket),
                    fullest,
                    "bucket {}: {:?} from {:?}",
                    bucket,
                    &sink.committed,
                    &copies
                );
            }
        }
    }

    #[test]
    fn staging_reads_overflow_and_twice_renamed_copies() {
        // PR40b-f: only one `.N` suffix was split, so a `.bin.overflow` file
        // (free_path's last resort) or a copy renamed twice (`.bin.1.1`) was
        // never staged, read or replayed.
        for name in [
            "seals_v4-2026-10-01.bin.overflow",
            "seals_v4-2026-10-01.bin.1.1",
        ] {
            assert!(
                matches!(staged_kind(Path::new(name)), Some(StagedKind::Spill)),
                "{name} must classify as a spill file"
            );
        }
        let dir = std::env::temp_dir().join(format!(
            "tv-seal-stage-overflow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("seals_v4-2026-10-01.bin.overflow"), b"").expect("write");
        let staged = stage_pending_files(&dir);
        assert_eq!(
            staged.len(),
            1,
            "the overflow file must be staged: {staged:?}"
        );
        assert!(staged[0].starts_with(dir.join(SEAL_REPLAYING_SUBDIR)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_boot_drain_lets_the_retention_sweep_delete_unreplayed_files() {
        // PR40b-f: the sweep holds aged unreplayed files until the boot drain
        // has read the folder, whatever the drain found.
        let dir = std::env::temp_dir().join(format!(
            "tv-seal-drain-marks-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(!crate::seal_spill::boot_drain_ran(&dir));
        let mut sink = ReplaySink::default();
        let _ = drain_recovered_seals(&mut sink, &dir, &dir, 8);
        assert!(crate::seal_spill::boot_drain_ran(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------
    // PR40b-f: files holding seals a recovery path gave up on go to
    // refused/, are paged once, and a skip is counted once.
    // -----------------------------------------------------------------

    /// A sink whose writer refuses one bucket at append time.
    #[derive(Default)]
    struct RefuseAppendSink {
        refuse: u32,
        pending: Vec<u32>,
        committed: Vec<u32>,
    }

    impl SealSink for RefuseAppendSink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            if seal.state.bucket_start_ist_secs == self.refuse {
                anyhow::bail!("injected append refusal");
            }
            self.pending.push(seal.state.bucket_start_ist_secs);
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            self.committed.append(&mut self.pending);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.pending.clear();
        }
    }

    /// Flips one byte inside record `index` of the spill day file of `now`.
    fn damage_record(writer: &crate::seal_spill::SealSpillWriter, now: i64, index: usize) {
        let path = writer.spill_path(now);
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[SEAL_SPILL_RECORD_SIZE * index + 64] ^= 0x01;
        std::fs::write(&path, &bytes).expect("write");
    }

    #[test]
    fn boot_drain_moves_a_file_with_an_undecodable_record_to_refused_and_reports_it_once() {
        let (spill, dlq) = temp_pair("pr40bf-boot-refused");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 3, t0);
        damage_record(&writer, t0, 1);
        spill_range(&writer, 10, 2, t0 + 86_400);

        let mut sink = ReplaySink::default();
        let first = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(first.files_archived, 2);
        assert_eq!(
            (first.files_refused, first.seals_unrecovered),
            (1, 1),
            "the damaged file is refused and its one record reported"
        );
        assert_eq!(first.files_left_pending, 0);
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 1);
        assert_eq!(sink.committed, vec![0, 2, 10, 11]);

        // The next boot never reads refused/ again, so nothing is paged twice.
        let second = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!((second.files_refused, second.seals_unrecovered), (0, 0));
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn boot_drain_leaves_a_young_refused_append_pending_and_does_not_report_it_unrecovered() {
        let (spill, dlq) = temp_pair("pr40bf-boot-pending");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 3, t0);
        let mut sink = RefuseAppendSink {
            refuse: 1,
            ..RefuseAppendSink::default()
        };
        let outcome = drain_recovered_seals(&mut sink, &spill, &dlq, 64);
        assert_eq!(
            (outcome.files_left_pending, outcome.seals_left_pending),
            (1, 1)
        );
        assert_eq!(
            (outcome.files_refused, outcome.seals_unrecovered),
            (0, 0),
            "a seal the next boot retries is pending, not given up on"
        );
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 0);
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 1);
        assert_eq!(sink.committed, vec![0, 2]);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_moves_a_file_with_a_skipped_record_to_refused_not_archive() {
        let (spill, dlq) = temp_pair("pr40bf-replay-refused");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        damage_record(&writer, t0, 1);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(&mut sink, &writer, &spill, true, t0 + 60);
        assert_eq!((out.seals_reingested, out.records_skipped), (2, 1));
        assert_eq!(out.files_archived, 1);
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_counts_a_damaged_record_once_when_a_failed_flush_reads_it_again() {
        let (spill, dlq) = temp_pair("pr40bf-replay-once");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 3, t0);
        damage_record(&writer, t0, 1);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            fail_flushes: 2,
            ..ReplaySink::default()
        };
        let sum = run_replay_to_end(&mut replay, &mut sink, &writer, &spill, t0, 50);
        assert_eq!(sink.flushes, 3, "two failed reads, then one that lands");
        assert_eq!(sum.records_skipped, 1, "one damaged record, counted once");
        assert_eq!(sum.seals_reingested, 2);
        assert_eq!(sum.files_archived, 1);
        assert_eq!(sink.committed, vec![0, 2]);
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn replay_moves_a_file_with_a_poison_record_to_refused_and_counts_it_once() {
        let (spill, dlq) = temp_pair("pr40bf-replay-poison");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_n(&writer, 40, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink {
            poison: Some(17),
            ..ReplaySink::default()
        };
        let sum = run_replay_to_end(&mut replay, &mut sink, &writer, &spill, t0, 200);
        assert_eq!(sum.files_archived, 1);
        assert_eq!(sum.records_skipped, 1);
        assert_eq!(sink.committed.len(), 39);
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 0);
        cleanup(&spill, &dlq);
    }

    /// Plan item 51d: the parked-file count the readiness wait reads moves
    /// with every park and unpark in production, and a dropped replay gives
    /// its parked files back.
    #[test]
    fn test_parked_replay_files_counts_every_park_and_unpark() {
        let src = include_str!("seal_writer_task.rs");
        let prod = src.split("\nmod tests {").next().unwrap_or(src);
        assert_eq!(prod.matches("self.parked.push(").count(), 1);
        assert_eq!(prod.matches("note_parked_replay_files(1);").count(), 1);
        let park = prod.find("self.parked.push(").expect("park");
        let noted = prod.find("note_parked_replay_files(1);").expect("noted");
        assert!(
            park < noted && noted - park < 400,
            "noted right after the park"
        );
        assert_eq!(prod.matches("self.parked.swap_remove(").count(), 1);
        let unpark = prod.find("self.parked.swap_remove(").expect("unpark");
        let unnoted = prod.find("note_parked_replay_files(-1);").expect("unnoted");
        assert!(unpark < unnoted && unnoted - unpark < 200);
        for removal in [
            ".parked.remove(",
            ".parked.retain(",
            ".parked.clear(",
            ".parked.pop(",
        ] {
            assert!(
                !prod.contains(removal),
                "{removal} must also move the count"
            );
        }
        let drop = prod
            .split("impl Drop for MidSessionReplay {")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap_or("");
        assert!(drop.contains("self.parked.len()"));
        assert!(drop.contains("saturating_sub(parked)"));
    }

    // -----------------------------------------------------------------------
    // DA-13a — the boot drain never archives on an ack it cannot trust, and
    // never reads an I/O error as the end of a file
    // -----------------------------------------------------------------------

    // Regression: 2026-10-13 — DA-13a. The boot drain archived a staged file
    // on any 2xx flush, including one from a WAL-suspended table that applies
    // nothing; the mid-session replay already waited for clean probes.
    #[test]
    fn test_regression_da13a_boot_drain_holds_every_file_while_the_sink_is_suspect() {
        let (spill, dlq) = temp_pair("da13a-suspect-start");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        spill_range(&writer, 0, 3, t0);
        spill_range(&writer, 10, 2, t0 + 86_400);

        let mut sink = ReplaySink::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &suspect_probe,
            &mut MidSessionReplay::default(),
            t0,
            m0,
        );
        assert_eq!(out.files_archived, 0, "nothing archived on a suspect sink");
        assert_eq!(out.files_left_pending, 2);
        assert_eq!(out.files_held_sink_suspect, 2);
        assert_eq!(out.seals_reingested, 0);
        // DA-13a review: both files were held UNREAD, so their seal count is
        // unknown and none is claimed as pending.
        assert_eq!(out.seals_left_pending, 0);
        assert_eq!(sink.flushes, 0, "no flush into a suspect sink");
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 2);

        // Once the sink is clean the next drain re-ingests and archives both.
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &ReplayProbe::default,
            &mut MidSessionReplay::default(),
            t0,
            m0,
        );
        assert_eq!(out.files_archived, 2);
        assert_eq!(out.files_held_sink_suspect, 0);
        assert_eq!(out.seals_reingested, 5);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_boot_drain_keeps_a_file_staged_when_the_sink_turns_suspect_after_its_flush()
     {
        let (spill, dlq) = temp_pair("da13a-suspect-after");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        spill_range(&writer, 0, 3, t0);
        spill_range(&writer, 10, 2, t0 + 86_400);

        // Clean before the first file's flush, suspect when it is checked
        // again before the archive.
        let reads = std::cell::Cell::new(0u32);
        let suspect = || {
            reads.set(reads.get() + 1);
            ReplayProbe {
                suspect: reads.get() > 1,
                ..ReplayProbe::default()
            }
        };
        let mut sink = ReplaySink::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &suspect,
            &mut MidSessionReplay::default(),
            t0,
            m0,
        );
        assert_eq!(sink.committed, vec![0, 1, 2], "the first file was flushed");
        assert_eq!(
            out.files_archived, 0,
            "but not archived: the ack proves nothing"
        );
        assert_eq!(
            out.seals_reingested, 0,
            "acked seals are not counted as landed"
        );
        assert_eq!(out.seals_left_pending, 3);
        assert_eq!(out.files_left_pending, 2);
        assert_eq!(out.files_held_sink_suspect, 2);
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 2);
        cleanup(&spill, &dlq);
    }

    // Regression: 2026-10-13 — DA-13a. Any read error ended the staged spill
    // walk like a clean end of file, so the prefix was re-ingested and the
    // file archived as fully recovered.
    #[test]
    fn test_regression_da13a_read_staged_spill_returns_none_on_a_read_error() {
        let (spill, dlq) = temp_pair("da13a-read-err");
        // A directory opens on Linux and every read fails with EISDIR: a read
        // error that is not `UnexpectedEof`.
        let dir_path = spill.join("seals_v5-20260101.bin");
        std::fs::create_dir_all(&dir_path).expect("mkdir");
        assert!(read_staged_spill(&dir_path).is_none());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_read_staged_spill_still_stops_at_a_torn_tail() {
        let (spill, dlq) = temp_pair("da13a-torn");
        std::fs::create_dir_all(&spill).expect("mkdir");
        let path = spill.join("seals_v5-20260101.bin");
        let seal = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 7, 101.5));
        let mut bytes = seal.to_bytes().to_vec();
        bytes.extend_from_slice(&[0u8; SEAL_SPILL_RECORD_SIZE / 2]);
        std::fs::write(&path, &bytes).expect("write");
        let (records, undecodable) = read_staged_spill(&path).expect("torn tail is readable");
        assert_eq!(records.len(), 1);
        assert_eq!(undecodable, 0);
        cleanup(&spill, &dlq);
    }

    // Regression: 2026-10-13 — DA-13a. A read error that does not advance the
    // reader made `lines()` return it forever, so the boot drain spun before
    // its first cycle. Run on a thread so a regression fails instead of hanging.
    #[test]
    fn test_regression_da13a_read_staged_dlq_returns_none_on_a_read_error_instead_of_spinning() {
        let (spill, dlq) = temp_pair("da13a-dlq-err");
        let dir_path = dlq.join("seals-dlq-20260101.ndjson");
        std::fs::create_dir_all(&dir_path).expect("mkdir");
        let (tx, rx) = std::sync::mpsc::channel();
        let probe = dir_path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_staged_dlq(&probe).is_none());
        });
        let returned_none = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("read_staged_dlq must return, not spin on a read error");
        assert!(returned_none);
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // DA-13a review — the boot drain runs before the watcher's first verdict,
    // so it archives only after the watcher confirms
    // -----------------------------------------------------------------------

    fn suspect_probe() -> ReplayProbe {
        ReplayProbe {
            suspect: true,
            ..ReplayProbe::default()
        }
    }

    /// The production state at boot: the watcher is expected (marked before
    /// the seal writer starts) and has not reported yet.
    fn expected_probe() -> ReplayProbe {
        ReplayProbe {
            expected: true,
            ..ReplayProbe::default()
        }
    }

    fn clean(clean_probes: u64) -> ReplayProbe {
        ReplayProbe {
            clean_probes,
            expected: true,
            ..ReplayProbe::default()
        }
    }

    /// Two spill files (3 + 2 seals) and one dead-letter file (1 seal).
    fn da13a_review_fixture(name: &str) -> (PathBuf, PathBuf, i64) {
        let (spill, dlq) = temp_pair(name);
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        spill_range(&writer, 0, 3, t0);
        spill_range(&writer, 10, 2, t0 + 86_400);
        z6_dead_letter(&dlq, &mk_seal(13, 0, TfIndex::M1, 50, 101.5), t0);
        (spill, dlq, t0)
    }

    fn archive_now(replay: &mut MidSessionReplay, probe: ReplayProbe, now: i64) -> ReplayOutcome {
        let mut outcome = ReplayOutcome {
            files_rewound: replay.observe_probe(probe, now),
            ..ReplayOutcome::default()
        };
        replay.archive_confirmed(u64::try_from(now).unwrap_or(0), &mut outcome);
        outcome
    }

    // Regression: 2026-10-13 — DA-13a review. In production the boot drain
    // runs before the WAL-suspension watcher's first verdict, when
    // `clean_probes == 0 && !suspect`: the suspect gate never fired and every
    // flushed file was archived on a 2xx a suspended table may have sent.
    #[test]
    fn test_regression_da13a_boot_drain_archives_nothing_before_the_expected_watcher_reports() {
        let (spill, dlq, t0) = da13a_review_fixture("da13a-rv-expected");
        let m0 = u64::try_from(t0).unwrap_or(0);
        let mut sink = ReplaySink::default();
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(sink.committed.len(), 6, "every seal was flushed");
        assert_eq!(out.files_archived, 0, "but nothing archived on a bare 2xx");
        assert_eq!(out.files_awaiting_confirm, 3);
        assert_eq!(out.seals_awaiting_confirm, 6);
        assert_eq!(out.seals_reingested, 0, "acked is not confirmed");
        assert_eq!((out.files_left_pending, out.seals_left_pending), (0, 0));
        assert_eq!(replay.awaiting_archive.len(), 3);
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 2);
        assert_eq!(count_bin(&dlq.join(SEAL_REPLAYING_SUBDIR)), 1);
        // Wave-33 Attacker 2 H6: bars flushed while a watcher is running/expected
        // are unconfirmed and MUST NOT be persisted into `boot-committed.summary`
        // (an unconfirmed summary could suppress older copies on the next boot
        // after a silent WAL suspension).
        assert!(
            !spill.join(SEAL_BOOT_SUMMARY_FILE).exists(),
            "unconfirmed watcher-gated flushes must not persist into boot-committed.summary"
        );

        // The watcher is expected but never reports: nothing is archived.
        for at in 0..5 {
            let o = archive_now(&mut replay, expected_probe(), t0 + at);
            assert_eq!(o.files_archived, 0);
        }
        // One clean probe may have started before the flush: not enough.
        assert_eq!(
            archive_now(&mut replay, clean(1), t0 + 60).files_archived,
            0
        );
        // The second confirms every file, the dead-letter one included.
        assert_eq!(
            archive_now(&mut replay, clean(2), t0 + 120).files_archived,
            3
        );
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 0);
        assert_eq!(count_bin(&dlq.join(SEAL_REPLAYING_SUBDIR)), 0);
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 2);
        assert_eq!(count_bin(&dlq.join(SEAL_ARCHIVE_SUBDIR)), 1);
        // Archived exactly once.
        assert_eq!(
            archive_now(&mut replay, clean(9), t0 + 600).files_archived,
            0
        );
        assert!(replay.awaiting_archive.is_empty());
        assert_eq!(sink.committed.len(), 6, "nothing written twice");
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_boot_drain_files_are_taken_back_when_suspicion_comes_before_confirmation()
     {
        let (spill, dlq, t0) = da13a_review_fixture("da13a-rv-late-suspect");
        let m0 = u64::try_from(t0).unwrap_or(0);
        let mut sink = ReplaySink::default();
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(out.files_awaiting_confirm, 3);
        assert_eq!(
            archive_now(&mut replay, clean(1), t0 + 60).files_archived,
            0
        );
        // Suspect before the second clean probe: every file is taken back.
        let suspect = ReplayProbe {
            clean_probes: 1,
            suspect: true,
            expected: true,
            ..ReplayProbe::default()
        };
        let o = archive_now(&mut replay, suspect, t0 + 120);
        assert_eq!((o.files_archived, o.files_rewound), (0, 3));
        assert!(replay.awaiting_archive.is_empty());
        // Clean again: nothing archived without a re-read.
        assert_eq!(
            archive_now(&mut replay, clean(5), t0 + 600).files_archived,
            0
        );
        assert_eq!(count_bin(&spill.join(SEAL_ARCHIVE_SUBDIR)), 0);
        assert_eq!(count_bin(&dlq.join(SEAL_ARCHIVE_SUBDIR)), 0);
        // The spill files are read again by the mid-session replay; the
        // dead-letter file stays staged for the next boot (kept, not lost).
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 2);
        assert_eq!(count_bin(&dlq.join(SEAL_REPLAYING_SUBDIR)), 1);
        let next = replay
            .next_staged_file(&spill, m0 + 600)
            .expect("a spill file to re-read");
        assert_eq!(staged_kind(&next), Some(StagedKind::Spill));
        assert!(replay.next_staged_file(&dlq, m0 + 600).is_none());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_boot_drain_takes_back_handed_over_files_when_it_sees_suspicion() {
        let (spill, dlq, t0) = da13a_review_fixture("da13a-rv-drain-suspect");
        let m0 = u64::try_from(t0).unwrap_or(0);
        // Clean (expected) through the first file, suspect from the second.
        let reads = std::cell::Cell::new(0u32);
        let probe = || {
            reads.set(reads.get() + 1);
            ReplayProbe {
                suspect: reads.get() > 2,
                expected: true,
                ..ReplayProbe::default()
            }
        };
        let mut sink = ReplaySink::default();
        let mut replay = MidSessionReplay::default();
        let out =
            drain_recovered_seals_once(&mut sink, &spill, &dlq, 64, &probe, &mut replay, t0, m0);
        assert_eq!(
            sink.committed,
            vec![0, 1, 2],
            "only the first file was sent"
        );
        assert_eq!(
            (out.files_awaiting_confirm, out.seals_awaiting_confirm),
            (0, 0)
        );
        assert!(
            replay.awaiting_archive.is_empty(),
            "the handed-over file is taken back"
        );
        assert_eq!(out.files_archived, 0);
        assert_eq!(out.files_left_pending, 3);
        assert_eq!(out.files_held_sink_suspect, 3);
        assert_eq!(out.seals_left_pending, 3, "only the file that was read");
        assert_eq!(out.seals_reingested, 0);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_boot_drain_leaves_a_file_staged_past_the_held_limit() {
        let (spill, dlq) = temp_pair("da13a-rv-held-limit");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        spill_range(&writer, 0, 4, t0);
        let mut replay = MidSessionReplay::default();
        for i in 0..SEAL_REPLAY_HELD_LIMIT {
            assert!(replay.adopt_boot_flushed(PathBuf::from(format!("x{i}.bin")), 0, 0, 0, m0));
        }
        assert!(!replay.adopt_boot_flushed(PathBuf::from("full.bin"), 0, 0, 0, m0));
        let mut sink = ReplaySink::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(out.files_archived, 0);
        assert_eq!(out.files_awaiting_confirm, 0);
        assert_eq!((out.files_left_pending, out.seals_left_pending), (1, 4));
        assert_eq!(replay.awaiting_archive.len(), SEAL_REPLAY_HELD_LIMIT);
        assert_eq!(
            count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)),
            1,
            "kept staged"
        );
        // Wave-33 H6: watcher-gated flushes are unconfirmed and must not persist
        // into boot-committed.summary.
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_a_crash_before_confirmation_leaves_every_file_for_the_next_boot() {
        let (spill, dlq, t0) = da13a_review_fixture("da13a-rv-crash");
        let m0 = u64::try_from(t0).unwrap_or(0);
        let mut sink = ReplaySink::default();
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(out.files_awaiting_confirm, 3);
        // The process dies: the awaiting list is gone with it.
        drop(replay);
        assert_eq!(count_bin(&spill.join(SEAL_REPLAYING_SUBDIR)), 2);
        assert_eq!(count_bin(&dlq.join(SEAL_REPLAYING_SUBDIR)), 1);
        // Wave-33 H6: crash before watcher confirmation must NOT leave
        // unconfirmed bars in boot-committed.summary.
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        // The next boot (no watcher here) reads every file again and archives.
        let mut next = ReplaySink::default();
        let out = drain_recovered_seals_once(
            &mut next,
            &spill,
            &dlq,
            64,
            &ReplayProbe::default,
            &mut MidSessionReplay::default(),
            t0 + 86_400,
            m0 + 86_400,
        );
        assert_eq!(out.files_archived, 3);
        assert_eq!(out.seals_reingested, 6);
        assert_eq!(
            next.committed.len(),
            6,
            "every seal re-sent; DEDUP collapses them"
        );
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_boot_drain_with_no_watcher_archives_at_once() {
        let (spill, dlq, t0) = da13a_review_fixture("da13a-rv-no-watcher");
        let m0 = u64::try_from(t0).unwrap_or(0);
        let mut sink = ReplaySink::default();
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &ReplayProbe::default,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(out.files_archived, 3);
        assert_eq!(out.seals_reingested, 6);
        assert_eq!(out.files_awaiting_confirm, 0);
        assert!(replay.awaiting_archive.is_empty());
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_a_handed_over_refused_file_reports_its_unrecovered_seals_once_when_moved()
     {
        let mut replay = MidSessionReplay::default();
        let (spill, dlq) = temp_pair("da13a-rv-refused");
        let replaying = spill.join(SEAL_REPLAYING_SUBDIR);
        std::fs::create_dir_all(&replaying).expect("mkdir");
        let path = replaying.join(format!("{SEAL_FILE_PREFIX}2026-01-01.bin"));
        std::fs::write(&path, b"").expect("write");
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        assert!(replay.adopt_boot_flushed(path, 2, 0, 0, m0));
        assert_eq!(archive_now(&mut replay, clean(1), t0).records_skipped, 0);
        let moved = archive_now(&mut replay, clean(2), t0 + 60);
        assert_eq!((moved.files_archived, moved.records_skipped), (1, 2));
        assert_eq!(count_bin(&spill.join(SEAL_REFUSED_SUBDIR)), 1);
        assert_eq!(
            archive_now(&mut replay, clean(3), t0 + 120).records_skipped,
            0
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_regression_da13a_runner_boot_drain_hands_files_to_its_own_replay() {
        let src = include_str!("seal_writer_runner.rs");
        let prod = src.split("\nmod tests {").next().unwrap_or(src);
        let body = prod
            .split("pub fn boot_drain(&mut self)")
            .nth(1)
            .and_then(|s| s.split("\n    }\n").next())
            .unwrap_or("");
        assert!(body.contains("drain_recovered_seals_for_replay("));
        assert!(body.contains("&mut self.replay"));
        let main = include_str!("../../app/src/main.rs");
        let mark = main
            .find("applied_watermark().mark_probe_expected()")
            .expect("main.rs marks the watcher expected");
        let seal = main
            .find("\n    spawn_seal_writer_loop(&config.questdb, &config.tick_storage);")
            .expect("main.rs spawns the seal writer");
        assert!(
            mark < seal,
            "marked before the seal writer's boot drain can run"
        );
        assert!(main.contains("spawn_supervised_wal_suspension_watcher("));
    }

    // ---- plan item US1-C: one spill write per failed cycle -----------------

    /// A failed candle flush rescues the whole popped run with one spill
    /// write, not one per seal, and every seal is still counted.
    #[test]
    fn test_us1c_flush_failure_rescue_makes_one_disk_write() {
        let (spill, dlq) = temp_pair("us1c-one-write");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(64, spill.clone(), dlq.clone());
        pipeline.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        let now = jan1_noon_utc();
        for i in 0..40u32 {
            pipeline.submit(
                mk_seal(
                    1_000 + u64::from(i),
                    0,
                    TfIndex::M1,
                    1_716_023_700 + i * 60,
                    100.0,
                ),
                now,
            );
        }
        let mut writer = ShadowCandleWriter::for_test();
        let outcome = drain_once(&mut pipeline, &mut writer, 64, now);
        assert!(!outcome.flushed_ok, "the test writer has no server");
        assert_eq!(outcome.ring_seals_popped, 40);
        assert_eq!(outcome.rescued_to_spill, 40);
        assert_eq!(outcome.rescued_to_dlq + outcome.rescued_dropped, 0);
        assert_eq!(
            pipeline.spill_handle().disk_writes_for_test(),
            1,
            "one write(2) for the whole failed cycle"
        );
        cleanup(&spill, &dlq);
    }

    /// The shutdown ring rescue writes in chunks of at most
    /// `RESCUE_BATCH_MAX_SEALS`, oldest first, and loses nothing.
    #[test]
    fn test_us1c_rescue_ring_batches_in_bounded_chunks() {
        let (spill, dlq) = temp_pair("us1c-ring-chunks");
        let total = 2 * RESCUE_BATCH_MAX_SEALS + 5;
        let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            total + 10,
            spill.clone(),
            dlq.clone(),
        );
        pipeline.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        let now = jan1_noon_utc();
        for i in 0..total {
            let i = u32::try_from(i).expect("fits");
            pipeline.submit(
                mk_seal(u64::from(i) + 1, 0, TfIndex::M1, 1_716_023_700, 100.0),
                now,
            );
        }
        let outcome = rescue_ring(&mut pipeline, now);
        assert_eq!(outcome.rescued_to_spill, total);
        assert_eq!(pipeline.ring_len(), 0);
        assert_eq!(
            pipeline.spill_handle().disk_writes_for_test(),
            3,
            "two full groups, then the 5 left over"
        );
        let ids: Vec<u64> = pipeline
            .spill_handle()
            .read_all(now)
            .expect("read spill")
            .iter()
            .map(|s| s.security_id)
            .collect();
        assert_eq!(ids.len(), total);
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "oldest first, in order"
        );
        // The chunk buffer is kept for the next rescue, emptied.
        let kept = pipeline.take_rescue_chunk();
        assert!(kept.is_empty() && kept.capacity() >= RESCUE_BATCH_MAX_SEALS);
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_wave27_read_staged_dlq_caps_oversized_and_invalid_utf8_lines() {
        let (spill, dlq) = temp_pair("wave27-staged-dlq-cap");
        std::fs::create_dir_all(&dlq).expect("mkdir");
        let path = dlq.join("seals_v4-2026-12-13.ndjson");
        let serialized = crate::seal_spill::SerializedSeal::from(&mk_seal(
            42,
            0,
            TfIndex::M1,
            1_716_023_700,
            105.0,
        ));
        let valid = crate::seal_dlq::SealDlqRecord::from(&serialized);
        let mut bytes = vec![b'A'; 70 * 1024];
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xFF, 0xFE, b'\n']);
        bytes.extend_from_slice(serde_json::to_string(&valid).expect("json").as_bytes());
        bytes.push(b'\n');
        bytes.extend(std::iter::repeat_n(b'B', 70 * 1024));
        std::fs::write(&path, &bytes).expect("write");
        let (seals, undecodable) = read_staged_dlq(&path).expect("read_staged_dlq succeeds");
        assert_eq!(seals.len(), 1);
        assert_eq!(seals[0].security_id, 42);
        assert_eq!(
            undecodable, 3,
            "two oversized lines + one invalid UTF-8 line"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_wave27_rescue_one_starts_with_const_and_skip_limit() {
        // 1) Runtime coverage of starts_with_const across match, prefix-too-long, and mismatch.
        assert!(starts_with_const("seals_v4-2026-12-13.bin", "seals_v4-"));
        assert!(!starts_with_const("abc", "abcd"));
        assert!(!starts_with_const("seals_v4-2026-12-13.bin", "seals-"));

        // 2) Exercise rescue_one across Spilled, DlqWritten, DroppedBelowFloor, and Dropped.
        let (spill, dlq) = temp_pair("wave27-rescue-one");
        let now = jan1_noon_utc();
        let mut outcome = DrainOutcome::default();

        let mut p_spill =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(4, spill.clone(), dlq.clone());
        p_spill.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        rescue_one(
            &p_spill,
            &mut outcome,
            mk_seal(1, 0, TfIndex::M1, 1_716_023_700, 100.0),
            now,
        );
        assert_eq!(outcome.rescued_to_spill, 1);

        // Below free-space floor drops into rescued_dropped_below_floor (fresh pipeline avoids probe cache).
        let mut p_floor =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(4, spill.clone(), dlq.clone());
        p_floor.set_free_probe_for_test(|_| Some(0));
        rescue_one(
            &p_floor,
            &mut outcome,
            mk_seal(2, 0, TfIndex::M1, 1_716_023_700, 100.0),
            now,
        );
        assert_eq!(outcome.rescued_dropped_below_floor, 1);
        assert_eq!(outcome.rescued_dropped, 1);

        // Blocking spill dir with a regular file escalates rescue_one to DLQ.
        let blocked_spill = spill.with_extension("blocked");
        std::fs::write(&blocked_spill, b"not-a-dir").expect("blocker file");
        let mut p_dlq = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            4,
            blocked_spill.clone(),
            dlq.clone(),
        );
        p_dlq.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        rescue_one(
            &p_dlq,
            &mut outcome,
            mk_seal(3, 0, TfIndex::M1, 1_716_023_700, 100.0),
            now,
        );
        assert_eq!(outcome.rescued_to_dlq, 1);

        // Blocking both spill and DLQ yields SubmitOutcome::Dropped.
        let blocked_dlq = dlq.with_extension("blocked");
        std::fs::write(&blocked_dlq, b"not-a-dir").expect("dlq blocker file");
        let mut p_drop = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
            4,
            blocked_spill.clone(),
            blocked_dlq.clone(),
        );
        p_drop.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        rescue_one(
            &p_drop,
            &mut outcome,
            mk_seal(4, 0, TfIndex::M1, 1_716_023_700, 100.0),
            now,
        );
        assert_eq!(outcome.rescued_dropped, 2);

        // 3) Exercise MidSessionReplay::skip_current and SEAL_REPLAY_SKIP_LIMIT boundary.
        let mut replay = MidSessionReplay::default();
        for i in 0..SEAL_REPLAY_SKIP_LIMIT {
            replay.cursor = Some(ReplayCursor::new(PathBuf::from(format!(
                "seals_v4-skip-{i}.bin"
            ))));
            replay.last_scan = Some(now);
            replay.skip_current();
            assert!(replay.cursor.is_none());
            assert!(replay.last_scan.is_none());
        }
        assert_eq!(replay.skipped.len(), SEAL_REPLAY_SKIP_LIMIT);

        let _ = std::fs::remove_file(&blocked_spill);
        let _ = std::fs::remove_file(&blocked_dlq);
        cleanup(&spill, &dlq);
    }

    /// Wave-32 F08: a suspicion episode that started AND ended between two
    /// boot-probe reads reports `suspect == false` while bumping
    /// `suspect_episodes`, so `observe_probe` rewinds the awaiting list
    /// (`rewound > 0`). `read_boot_probe` MUST roll back `files_awaiting_confirm`
    /// and `seals_awaiting_confirm` into `files_left_pending`,
    /// `files_held_sink_suspect`, and `seals_left_pending`.
    #[test]
    fn test_wave32_f08_read_boot_probe_rolls_back_on_closed_episode_rewind() {
        let mut replay = MidSessionReplay::default();
        let initial = ReplayProbe {
            clean_probes: 5,
            suspect: false,
            expected: true,
            suspect_episodes: 1,
        };
        assert_eq!(replay.observe_probe(initial, 100), 0);
        replay.awaiting_archive.push(AwaitingArchive {
            path: PathBuf::from("seals_v4-f08-a.bin"),
            refused: false,
            unrecovered: 0,
            clean_probes_at_finish: 5,
            first_episode: 1,
            finished_mono_secs: 100,
        });
        replay.awaiting_archive.push(AwaitingArchive {
            path: PathBuf::from("seals_v4-f08-b.bin"),
            refused: false,
            unrecovered: 0,
            clean_probes_at_finish: 5,
            first_episode: 1,
            finished_mono_secs: 100,
        });

        let mut outcome = BootDrainOutcome {
            files_awaiting_confirm: 2,
            seals_awaiting_confirm: 7,
            ..BootDrainOutcome::default()
        };
        // Transient episode opened AND closed: `suspect == false`, `suspect_episodes == 2`.
        let post_closed_ep = ReplayProbe {
            clean_probes: 6,
            suspect: false,
            expected: true,
            suspect_episodes: 2,
        };
        let got = read_boot_probe(&|| post_closed_ep, &mut replay, 120, &mut outcome);
        assert_eq!(got, post_closed_ep);
        assert!(
            replay.awaiting_archive.is_empty(),
            "observe_probe must clear awaiting_archive on episode bump"
        );
        assert_eq!(outcome.files_awaiting_confirm, 0);
        assert_eq!(outcome.seals_awaiting_confirm, 0);
        assert_eq!(outcome.files_left_pending, 2);
        assert_eq!(outcome.files_held_sink_suspect, 2);
        assert_eq!(outcome.seals_left_pending, 7);
    }

    /// Wave-32 F11: `MidSessionReplay::advance` updates `self.probe.clean_probes`
    /// via `.max(post.clean_probes)` rather than additive delta, so a running
    /// replay whose probe is behind catches up to `post.clean_probes` AND a
    /// replay already above `post.clean_probes` is never synthetically inflated.
    #[test]
    fn test_wave32_f11_advance_uses_max_clean_probes_not_additive_delta() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct BumpProbeOnFlushSink {
            probes: Arc<AtomicU64>,
        }
        impl SealSink for BumpProbeOnFlushSink {
            fn append_seal(&mut self, _seal: &BufferedSeal) -> anyhow::Result<()> {
                Ok(())
            }
            fn flush(&mut self) -> anyhow::Result<()> {
                // Simulate a clean probe arriving during flush!
                self.probes.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
            fn discard_pending(&mut self) {}
        }

        let (spill_dir, dlq_dir) = temp_pair("wave32-f11");
        let spill = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill_dir.clone());
        let replaying = spill_dir.join(SEAL_REPLAYING_SUBDIR);
        std::fs::create_dir_all(&replaying).expect("mkdir replaying");

        let probes = Arc::new(AtomicU64::new(10));
        let probe_reader = {
            let probes = Arc::clone(&probes);
            move || ReplayProbe {
                clean_probes: probes.load(Ordering::Acquire),
                suspect: false,
                expected: true,
                suspect_episodes: 0,
            }
        };

        // Case 1: `self.probe.clean_probes` starts at 1 (stale below global 10);
        // flush advances watcher to 11 -> `.max(11)` catches up to 11 (NOT 1 + 1 = 2!).
        let seal = SerializedSeal::from(&mk_seal(11, 0, TfIndex::M1, 1_716_023_700, 100.0));
        assert!(spill.append_seal(&seal, 1_716_023_700).is_ok());
        let staged_path = stage_pending_files(&spill_dir)
            .pop()
            .expect("staged file 1");

        let mut replay = MidSessionReplay::default();
        replay.observe_probe(
            ReplayProbe {
                clean_probes: 1,
                suspect: false,
                expected: true,
                suspect_episodes: 0,
            },
            1_716_023_700,
        );
        replay.cursor = Some(ReplayCursor::new(staged_path));
        let mut sink = BumpProbeOnFlushSink {
            probes: Arc::clone(&probes),
        };
        let mut out = ReplayOutcome::default();
        replay.advance_with_probe(
            &mut sink,
            &spill,
            1_716_023_700,
            500,
            &mut out,
            &probe_reader,
        );
        assert_eq!(
            replay.probe.clean_probes, 11,
            "F11: stale clean_probes must catch up via max(post.clean_probes)"
        );

        // Case 2: `self.probe.clean_probes` is already ahead at 50 while watcher
        // moves 11 -> 12 -> `.max(12)` MUST keep 50 (NOT add +1 to become 51!).
        let seal2 = SerializedSeal::from(&mk_seal(12, 0, TfIndex::M1, 1_716_023_760, 101.0));
        assert!(spill.append_seal(&seal2, 1_716_023_760 + 86_400).is_ok());
        let staged_path2 = stage_pending_files(&spill_dir)
            .into_iter()
            .find(|p| p != &replay.awaiting_archive[0].path)
            .expect("staged file 2");
        replay.probe.clean_probes = 50;
        replay.cursor = Some(ReplayCursor::new(staged_path2));
        replay.advance_with_probe(
            &mut sink,
            &spill,
            1_716_023_760,
            501,
            &mut out,
            &probe_reader,
        );
        assert_eq!(
            replay.probe.clean_probes, 50,
            "F11: max(post.clean_probes) must NEVER add a delta above an already-higher baseline"
        );
        cleanup(&spill_dir, &dlq_dir);
    }

    #[test]
    fn test_wave33_h6_partial_flush_credits_seals_awaiting_confirm_and_never_persists_unconfirmed_summary()
     {
        struct PartialAppendFailSink {
            reject_bucket: u32,
            pending: Vec<u32>,
            committed: Vec<u32>,
        }
        impl SealSink for PartialAppendFailSink {
            fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
                if seal.state.bucket_start_ist_secs == self.reject_bucket {
                    anyhow::bail!("injected append_seal refusal");
                }
                self.pending.push(seal.state.bucket_start_ist_secs);
                Ok(())
            }
            fn flush(&mut self) -> anyhow::Result<()> {
                self.committed.append(&mut self.pending);
                Ok(())
            }
            fn discard_pending(&mut self) {
                self.pending.clear();
            }
        }

        let (spill, dlq) = temp_pair("wave33-h6-partial");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        // Write 3 bars: buckets 0, 1, 2; reject bucket 2 on append_seal.
        spill_range(&writer, 0, 3, t0);
        let mut sink = PartialAppendFailSink {
            reject_bucket: 2,
            pending: Vec::new(),
            committed: Vec::new(),
        };
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(sink.committed, vec![0, 1]);
        assert_eq!(
            out.seals_awaiting_confirm, 2,
            "H6: committed bars under a running watcher must credit seals_awaiting_confirm"
        );
        assert_eq!(
            out.seals_reingested, 0,
            "H6: unconfirmed bars under a running watcher must NOT credit seals_reingested"
        );
        assert_eq!(out.seals_append_failed, 1);
        assert_eq!(out.files_left_pending, 1);
        assert!(
            !spill.join(SEAL_BOOT_SUMMARY_FILE).exists(),
            "H6: unconfirmed watcher-gated bars must NEVER persist into boot-committed.summary"
        );
        cleanup(&spill, &dlq);
    }

    /// Wave-33 Reviewer 3 #5 (part 1): a suspicion episode that opens AND closes
    /// between File 1 (whose unconfirmed seals were NOT adopted into
    /// `replay.awaiting_archive`, e.g., partial `append_failed`) and File 2
    /// MUST still roll back `outcome.seals_awaiting_confirm` into
    /// `outcome.seals_left_pending` and roll back `written`'s unconfirmed bars
    /// so File 2 is not suppressed as `seals_superseded`.
    #[test]
    fn test_wave33_r3_inter_file_closed_suspicion_episode_rolls_back_awaiting_seals_and_written() {
        struct PartialAppendFailSink {
            reject_bucket: u32,
            pending: Vec<u32>,
            committed: Vec<u32>,
        }
        impl SealSink for PartialAppendFailSink {
            fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
                if seal.state.bucket_start_ist_secs == self.reject_bucket {
                    anyhow::bail!("injected append_seal refusal");
                }
                self.pending.push(seal.state.bucket_start_ist_secs);
                Ok(())
            }
            fn flush(&mut self) -> anyhow::Result<()> {
                self.committed.append(&mut self.pending);
                Ok(())
            }
            fn discard_pending(&mut self) {
                self.pending.clear();
            }
        }

        let (spill, dlq) = temp_pair("wave33-r3-inter-file-ep");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);

        // File 1 (day 1): fuller bar for bucket 0 (10 ticks, vol 2000), bucket 1,
        // and bucket 2 (rejected by append_seal so File 1 is NOT adopted into
        // `replay.awaiting_archive`, leaving `files_awaiting_confirm == 0` while
        // `seals_awaiting_confirm == 2`).
        let mut fuller_b0 = mk_seal(13, 0, TfIndex::M1, 0, 101.5);
        fuller_b0.state.tick_count = 10;
        fuller_b0.state.volume = 2_000;
        writer
            .append_seal(&SerializedSeal::from(&fuller_b0), t0)
            .expect("append fuller b0");
        writer
            .append_seal(
                &SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 1, 101.5)),
                t0,
            )
            .expect("append b1");
        writer
            .append_seal(
                &SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 2, 101.5)),
                t0,
            )
            .expect("append b2");

        // File 2 (day 2, written by an independent writer instance so File 1's
        // in-memory ledger does not suppress writing the older bar to disk):
        // older copy of bucket 0 (5 ticks, vol 1000). If File 1's unconfirmed
        // bar is NOT rolled back on the inter-file episode bump, `written.is_older`
        // would falsely suppress File 2's bar!
        let writer_day2 =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let mut older_b0 = mk_seal(13, 0, TfIndex::M1, 0, 101.5);
        older_b0.state.tick_count = 5;
        older_b0.state.volume = 1_000;
        writer_day2
            .append_seal(&SerializedSeal::from(&older_b0), t0 + 86_400)
            .expect("append older b0");

        // Probe calls 1..=2 (File 1 start & post-flush): episode 1, clean.
        // Probe calls 3+ (File 2 start & post-flush): episode 2, clean (closed
        // suspicion episode between File 1 and File 2).
        let reads = std::cell::Cell::new(0u32);
        let probe = || {
            let n = reads.get() + 1;
            reads.set(n);
            if n <= 2 {
                ReplayProbe {
                    clean_probes: 1,
                    suspect: false,
                    expected: true,
                    suspect_episodes: 1,
                }
            } else {
                ReplayProbe {
                    clean_probes: 2,
                    suspect: false,
                    expected: true,
                    suspect_episodes: 2,
                }
            }
        };

        let mut sink = PartialAppendFailSink {
            reject_bucket: 2,
            pending: Vec::new(),
            committed: Vec::new(),
        };
        let mut replay = MidSessionReplay::default();
        let out =
            drain_recovered_seals_once(&mut sink, &spill, &dlq, 64, &probe, &mut replay, t0, m0);
        assert_eq!(
            out.seals_superseded, 0,
            "R3 #5: inter-file episode bump must roll back written.unconfirmed so File 2 is not suppressed"
        );
        assert_eq!(sink.committed, vec![0, 1, 0]);
        assert_eq!(out.files_awaiting_confirm, 1, "only File 2 awaits confirm");
        assert_eq!(
            out.seals_awaiting_confirm, 1,
            "R3 #5: File 1's 2 awaiting seals must roll back; only File 2's 1 seal awaits confirm"
        );
        assert_eq!(
            out.seals_left_pending, 3,
            "R3 #5: File 1's 1 append_failed + 2 rolled-back seals must be counted pending"
        );
        assert_eq!(out.seals_reingested, 0);
        assert!(!spill.join(SEAL_BOOT_SUMMARY_FILE).exists());
        cleanup(&spill, &dlq);
    }

    /// Wave-33 Reviewer 3 #5 (part 2): when chunk 1 flushes OK under a running
    /// watcher and chunk 2 fails with `flush_err`, chunk 1's unconfirmed bare
    /// 2xx acks MUST credit `outcome.seals_awaiting_confirm` rather than
    /// `outcome.seals_reingested`.
    #[test]
    fn test_wave33_r3_partial_flush_err_under_watcher_credits_seals_awaiting_confirm_not_reingested()
     {
        struct FailSecondFlushSink {
            flushes: usize,
            pending: Vec<u32>,
            committed: Vec<u32>,
        }
        impl SealSink for FailSecondFlushSink {
            fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
                self.pending.push(seal.state.bucket_start_ist_secs);
                Ok(())
            }
            fn flush(&mut self) -> anyhow::Result<()> {
                self.flushes += 1;
                if self.flushes >= 2 {
                    anyhow::bail!("injected chunk-2 flush failure");
                }
                self.committed.append(&mut self.pending);
                Ok(())
            }
            fn discard_pending(&mut self) {
                self.pending.clear();
            }
        }

        let (spill, dlq) = temp_pair("wave33-r3-partial-flush-err");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        spill_range(&writer, 0, 4, t0);

        let mut sink = FailSecondFlushSink {
            flushes: 0,
            pending: Vec::new(),
            committed: Vec::new(),
        };
        let mut replay = MidSessionReplay::default();
        let out = drain_recovered_seals_once(
            &mut sink,
            &spill,
            &dlq,
            2,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(sink.committed, vec![0, 1]);
        assert_eq!(
            out.seals_reingested, 0,
            "R3 #5: partial flush_err under watcher must NEVER credit seals_reingested"
        );
        assert_eq!(
            out.seals_awaiting_confirm, 2,
            "R3 #5: chunk-1 committed seals under watcher must credit seals_awaiting_confirm"
        );
        assert_eq!(out.seals_left_pending, 2);
        assert_eq!(out.files_left_pending, 1);
        assert!(
            !spill.join(SEAL_BOOT_SUMMARY_FILE).exists(),
            "unconfirmed bars must not persist into boot-committed.summary"
        );
        cleanup(&spill, &dlq);
    }

    // -----------------------------------------------------------------------
    // 2026-12-24 audit: bounded boot reads, torn tails, dead-letter copies
    // -----------------------------------------------------------------------

    /// The boot drain holds one batch of a spill file at a time.
    #[test]
    fn test_regression_staged_spill_file_is_streamed_in_batches() {
        let (spill, dlq) = temp_pair("stream-batches");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        spill_range(&writer, 0, 10, jan1_noon_utc());
        let path = live_spill_files(&spill).pop().expect("one day file");
        let mut file = StagedFile::open(&path).expect("readable");
        assert_eq!((file.total, file.undecodable), (10, 0));
        let mut seen = Vec::new();
        while let Some(batch) = file.next_batch(4) {
            assert!(batch.len() <= 4, "never more than one batch in memory");
            seen.extend(batch.iter().map(|s| s.bucket_start_ist_secs));
        }
        assert_eq!(seen, (0..10).collect::<Vec<u32>>(), "every seal, in order");
        assert!(!file.read_failed());
        cleanup(&spill, &dlq);
    }

    /// Adds up every increment of the torn-tail counter.
    struct TornTailRecorder(std::sync::Arc<std::sync::atomic::AtomicU64>);

    struct TornTailCounter(std::sync::Arc<std::sync::atomic::AtomicU64>);

    impl metrics::CounterFn for TornTailCounter {
        fn increment(&self, value: u64) {
            self.0
                .fetch_add(value, std::sync::atomic::Ordering::Relaxed);
        }
        fn absolute(&self, _: u64) {}
    }

    impl metrics::Recorder for TornTailRecorder {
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
            if key.name() == "tv_seal_spill_torn_tail_cut_total" {
                metrics::Counter::from_arc(std::sync::Arc::new(TornTailCounter(
                    std::sync::Arc::clone(&self.0),
                )))
            } else {
                metrics::Counter::noop()
            }
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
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

    /// A crash mid-append leaves a partial record; the next boot moves the
    /// file away before anything opens it for appending, so the count must
    /// come from the drain.
    #[test]
    fn test_regression_torn_tail_left_by_a_crash_is_counted_by_the_boot_drain() {
        let (spill, dlq) = temp_pair("torn-at-boot");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        spill_range(&writer, 0, 3, jan1_noon_utc());
        drop(writer);
        let path = live_spill_files(&spill).pop().expect("one day file");
        let mut bytes = std::fs::read(&path).expect("read");
        bytes.extend_from_slice(&[7u8; SEAL_SPILL_RECORD_SIZE / 2]);
        std::fs::write(&path, &bytes).expect("tear");

        let total = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let recorder = TornTailRecorder(std::sync::Arc::clone(&total));
        let mut sink = CopySink::default();
        let first = metrics::with_local_recorder(&recorder, || {
            drain_recovered_seals(&mut sink, &spill, &dlq, 64)
        });
        assert_eq!((first.files_archived, first.seals_reingested), (1, 3));
        assert_eq!(total.load(std::sync::atomic::Ordering::Relaxed), 1);
        let _second = metrics::with_local_recorder(&recorder, || {
            drain_recovered_seals(&mut sink, &spill, &dlq, 64)
        });
        assert_eq!(
            total.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "once per file"
        );
        cleanup(&spill, &dlq);
    }

    /// The original of a bar is dead-lettered, the bar is amended and stored,
    /// and its mirror is replayed and archived within the session. The next
    /// boot reads only the dead-letter file and must not write the original
    /// over the stored row.
    #[test]
    fn test_regression_dead_lettered_original_never_replaces_an_amend_archived_mid_session() {
        let (spill, dlq) = temp_pair("dead-letter-amend");
        let t0 = jan1_noon_utc();
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let mut replay = MidSessionReplay::default();
        let mut sink = CopySink::default();
        // The process's boot drain: nothing on disk, the folders are known.
        assert!(
            drain_recovered_seals_for_replay(&mut sink, &spill, &dlq, 64, &mut replay).is_clean()
        );

        let original = copy_with_ticks(600, 4);
        writer.note_dead_lettered(&SerializedSeal::from(&original));
        z6_dead_letter(&dlq, &original, t0);
        assert_eq!(
            writer.note_live_commits(&[copy_with_ticks(600, 5)], t0),
            1,
            "the amend is mirrored to the spill"
        );
        replay.observe(&healthy_drain(), t0);
        let out = replay.step(
            &mut sink,
            &writer,
            &spill,
            true,
            t0 + SEAL_REPLAY_HEALTHY_SECS,
        );
        assert_eq!(out.files_archived, 1, "the mirror is archived mid-session");
        drop(writer);

        let mut next_boot = CopySink::default();
        let outcome = drain_recovered_seals(&mut next_boot, &spill, &dlq, 64);
        assert_eq!(outcome.seals_superseded, 1, "the refusal is counted");
        assert!(
            next_boot.committed.is_empty(),
            "the 4-tick original never replaces the 5-tick row: {:?}",
            next_boot.committed
        );
        cleanup(&spill, &dlq);
    }

    /// A file with a refused seal cannot say which seal the database holds, so
    /// it vouches for none: the next boot still writes the dead-letter copy.
    #[test]
    fn test_keep_copies_fuller_than_dead_letters_skips_a_file_with_a_refused_seal() {
        let (spill, dlq) = temp_pair("dead-letter-refused");
        let t0 = jan1_noon_utc();
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&writer, &copy_with_ticks(600, 5), t0);
        drop(writer);
        z6_dead_letter(&dlq, &copy_with_ticks(600, 4), t0);
        let staged = stage_pending_files(&spill).pop().expect("one staged file");
        let summary = spill.join(SEAL_BOOT_SUMMARY_FILE);
        keep_copies_fuller_than_dead_letters(&staged, true, Some(&dlq));
        assert!(!summary.exists(), "a refused file adds nothing");
        keep_copies_fuller_than_dead_letters(&staged, false, None);
        assert!(!summary.exists(), "no dead-letter folder known yet");
        keep_copies_fuller_than_dead_letters(&staged, false, Some(&dlq));
        assert!(summary.exists(), "a clean file records its fuller copy");
        cleanup(&spill, &dlq);
    }

    /// S1 as production runs it, with a watcher expected: boot 1 flushes the
    /// spill file, dies on the dead-letter file, and the watcher confirms the
    /// spill file later. Boot 2 must still refuse the older copy.
    #[test]
    fn test_regression_s1_summary_is_written_when_the_watcher_confirms_the_file() {
        let (spill, dlq) = temp_pair("s1-watcher");
        let t0 = jan1_noon_utc();
        let m0 = u64::try_from(t0).unwrap_or(0);
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        z6_spill(&writer, &copy_with_ticks(600, 5), t0);
        z6_spill(&writer, &copy_with_ticks(660, 9), t0);
        drop(writer);
        z6_dead_letter(&dlq, &copy_with_ticks(600, 4), t0);
        z6_dead_letter(&dlq, &copy_with_ticks(720, 1), t0);

        let mut boot1 = S1DyingSink {
            pending: Vec::new(),
            committed: Vec::new(),
            ok_flushes: 1,
        };
        let mut replay = MidSessionReplay::default();
        let first = drain_recovered_seals_once(
            &mut boot1,
            &spill,
            &dlq,
            64,
            &expected_probe,
            &mut replay,
            t0,
            m0,
        );
        assert_eq!(
            (first.files_awaiting_confirm, first.files_left_pending),
            (1, 1)
        );
        assert!(
            !spill.join(SEAL_BOOT_SUMMARY_FILE).exists(),
            "a bare ack is never recorded as committed"
        );
        assert_eq!(
            archive_now(&mut replay, clean(1), t0 + 60).files_archived,
            0
        );
        assert_eq!(
            archive_now(&mut replay, clean(2), t0 + 600).files_archived,
            1
        );

        let mut boot2 = CopySink::default();
        let second = drain_recovered_seals(&mut boot2, &spill, &dlq, 64);
        assert_eq!(
            second.summary_seeded, 1,
            "only the bar the dead-letter file holds too"
        );
        assert_eq!(second.seals_superseded, 1);
        assert_eq!(boot2.committed, vec![(720, 1)]);
        cleanup(&spill, &dlq);
    }

    static CANDLES_KEYED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    /// One live cycle of two in-session candles under a fixed verdict on the
    /// candle tables, against the real writer.
    fn drain_under(
        pipeline: &mut SealAbsorptionPipeline,
        writer: &mut ShadowCandleWriter,
        first_bucket: u32,
        reading: CandleSinkReading,
        now: i64,
    ) -> DrainOutcome {
        for i in 0..2 {
            pipeline.submit(mk_seal(13, 0, TfIndex::M1, first_bucket + i, 100.0), now);
        }
        drain_once_reading(pipeline, writer, 16, now, &mut Vec::new(), || reading)
    }

    /// 09:30 IST on a trading day, as the IST seconds a bucket carries.
    fn in_session_bucket() -> u32 {
        chrono::Utc
            .with_ymd_and_hms(2026, 9, 24, 9, 30, 0)
            .single()
            .and_then(|t| u32::try_from(t.timestamp()).ok())
            .expect("fits u32")
    }

    /// Regression, 2026-12-24: a lagging table, or one failed health check,
    /// sent every candle to the disk only. Every cycle must reach QuestDB, and
    /// keep its copy on disk. Bite: return before the flush while suspect.
    #[test]
    fn test_regression_a_suspect_table_never_stops_the_candles_reaching_questdb() {
        let now = jan1_noon_utc();
        for (lag_only, label) in [(true, "suspect-lag"), (false, "suspect-blind")] {
            let questdb = crate::faulty_questdb::FaultyQuestDb::healthy();
            let mut writer = ShadowCandleWriter::new(&questdb.config())
                .expect("writer")
                .with_keyed_for_test(&CANDLES_KEYED);
            let (spill, dlq) = temp_pair(label);
            let mut pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
                8,
                spill.clone(),
                dlq.clone(),
            );
            pipeline.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
            let reading = CandleSinkReading {
                suspect: true,
                lag_only,
                episodes: 1,
                unsafe_episodes: u64::from(!lag_only),
                clean_probes: 5,
            };
            for cycle in 0..3u32 {
                let first = in_session_bucket() + cycle * 10;
                let out = drain_under(&mut pipeline, &mut writer, first, reading, now);
                assert!(!out.flushed_ok, "an answer under suspicion is not proof");
                assert_eq!((out.rescued_to_spill, out.rescued_dropped), (2, 0));
                assert_eq!(questdb.acked().len(), cycle as usize + 1, "{label}");
            }
            // The disk has no room: late, not lost, while it is only lag.
            pipeline = SealAbsorptionPipeline::with_capacity_and_dirs_for_test(
                8,
                spill.clone(),
                dlq.clone(),
            );
            pipeline.set_free_probe_for_test(|_| Some(0));
            let first = in_session_bucket() + 100;
            let out = drain_under(&mut pipeline, &mut writer, first, reading, now);
            assert_eq!(questdb.acked().len(), 4);
            assert_eq!(out.rescued_dropped, if lag_only { 0 } else { 2 });
            cleanup(&spill, &dlq);
        }
    }

    /// Regression, 2026-12-25: a bar spilled while its table lagged was then
    /// amended with the disk below the floor. The fuller copy reached QuestDB
    /// and nothing else, so the replay after the lag put the older one back.
    /// Bite: drop `note_live_commits` from the no-room branch.
    #[test]
    fn test_regression_an_amended_bar_below_the_floor_still_follows_its_spilled_copy() {
        let now = jan1_noon_utc();
        let questdb = crate::faulty_questdb::FaultyQuestDb::healthy();
        let mut writer = ShadowCandleWriter::new(&questdb.config())
            .expect("writer")
            .with_keyed_for_test(&CANDLES_KEYED);
        let (spill, dlq) = temp_pair("suspect-lag-amended");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        let lagging = CandleSinkReading {
            suspect: true,
            lag_only: true,
            episodes: 1,
            unsafe_episodes: 0,
            clean_probes: 5,
        };
        let mut drain = |pipeline: &mut SealAbsorptionPipeline, bucket: u32, ticks: u32, at| {
            let mut seal = mk_seal(13, 0, TfIndex::M1, bucket, 100.0);
            seal.state.tick_count = ticks;
            pipeline.submit(seal, at);
            drain_once_reading(pipeline, &mut writer, 16, at, &mut Vec::new(), || lagging)
        };

        let bar = in_session_bucket();
        pipeline.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        assert_eq!(drain(&mut pipeline, bar, 5, now).rescued_to_spill, 1);
        // The disk fills in the same episode; a minute is past the probe cache.
        pipeline.set_free_probe_for_test(|_| Some(0));
        for (bucket, ticks) in [(bar, 6), (bar + 60, 5)] {
            let out = drain(&mut pipeline, bucket, ticks, now + 60);
            assert_eq!((out.rescued_to_spill, out.rescued_dropped), (0, 0));
        }
        assert_eq!(questdb.acked().len(), 3);

        let on_disk: Vec<(u32, u32)> =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone())
                .read_all(now)
                .expect("read the spill")
                .iter()
                .map(|s| (s.bucket_start_ist_secs, s.tick_count))
                .collect();
        // Only the amended bar is added; a bar with no older copy is not.
        assert_eq!(on_disk, vec![(bar, 5), (bar, 6)]);
        cleanup(&spill, &dlq);
    }

    /// A database that fails its writes costs one failed send per five minutes
    /// of a suspicion episode, not one per cycle, and the next episode tries
    /// again at once. Without the retry a table suspended all day plus one
    /// failed send would keep every candle on the disk again.
    #[test]
    fn test_a_failed_send_under_suspicion_waits_before_the_next_try() {
        let questdb =
            crate::faulty_questdb::FaultyQuestDb::start(crate::faulty_questdb::Fault::Refuse);
        let mut writer = ShadowCandleWriter::new(&questdb.config())
            .expect("writer")
            .with_keyed_for_test(&CANDLES_KEYED);
        let (spill, dlq) = temp_pair("suspect-failed-send");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(8, spill.clone(), dlq.clone());
        pipeline.set_free_probe_for_test(|_| Some(64 * 1024 * 1024 * 1024));
        let mut first = in_session_bucket();
        for (episodes, after_secs, want_sends) in [
            (1, 0, 1),
            (1, 1, 1),
            (1, 299, 1),
            (1, 300, 2),
            (1, 301, 2),
            (2, 302, 3),
            (2, 303, 3),
        ] {
            let reading = CandleSinkReading {
                suspect: true,
                lag_only: false,
                episodes,
                unsafe_episodes: episodes,
                clean_probes: 0,
            };
            let now = jan1_noon_utc() + after_secs;
            let out = drain_under(&mut pipeline, &mut writer, first, reading, now);
            assert_eq!(out.rescued_to_spill, 2);
            assert_eq!(questdb.faults_met(), want_sends);
            first += 10;
        }
        cleanup(&spill, &dlq);
    }

    /// Regression, 2026-12-24: every suspicion episode sent the replay back to
    /// the first record, so a file that takes longer to read than the gap
    /// between two episodes never finished. Here the file needs 240 s of
    /// reading and one check in five is bad (180 s of reading per gap).
    /// Bite: rewind to 0 in `observe_probe`.
    #[test]
    fn test_regression_a_database_that_hiccups_every_five_minutes_still_drains_the_file() {
        let (spill, dlq) = temp_pair("replay-confirmed-offset");
        let writer = crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(spill.clone());
        let t0 = jan1_noon_utc();
        let total = u32::try_from(SEAL_REPLAY_SEALS_PER_CYCLE * 40).expect("fits");
        spill_n(&writer, total, t0);
        let mut replay = MidSessionReplay::default();
        let mut sink = ReplaySink::default();
        let mut probe = ReplayProbe {
            expected: true,
            ..ReplayProbe::default()
        };
        let mut archived_at = None;
        // One step every six seconds, for two hours.
        for tick in 0..1_200i64 {
            let secs = tick * 6;
            if secs % 60 == 0 {
                probe.suspect = (secs / 60) % 5 == 4;
                if probe.suspect {
                    probe.suspect_episodes += 1;
                } else {
                    probe.clean_probes += 1;
                }
            }
            replay.observe_probe(probe, t0 + secs);
            let mono = 1_000 + u64::try_from(secs).expect("positive");
            let out = replay.step_at_mono(&mut sink, &writer, &spill, true, t0 + secs, mono);
            if out.files_archived > 0 {
                archived_at = Some(secs);
                break;
            }
        }
        assert!(archived_at.is_some(), "the file never finished");
        assert!(replay.finished.is_empty() && replay.awaiting_archive.is_empty());
        let landed: std::collections::BTreeSet<u32> = sink.committed.iter().copied().collect();
        assert_eq!(landed.len(), total as usize, "no record was skipped");
        cleanup(&spill, &dlq);
    }

    /// What is confirmed stays confirmed; what is not is read again. A parked
    /// file breaks the order, so then every file is read again whole.
    #[test]
    fn test_observe_probe_rewinds_to_the_confirmed_offset_only_while_in_order() {
        let clean = |clean_probes| ReplayProbe {
            clean_probes,
            ..ReplayProbe::default()
        };
        for (out_of_order, want) in [(false, 1_280), (true, 0)] {
            let mut cursor = ReplayCursor::new(PathBuf::from("a.bin"));
            cursor.offset = 1_280;
            cursor.mark_written(clean(3), 100);
            cursor.offset = 2_560;
            cursor.mark_written(clean(3), 105); // too soon for another mark
            cursor.mark_written(clean(4), 120);
            cursor.confirm_marks(clean(4), 1_000);
            assert_eq!(cursor.confirmed_offset, 0, "one clean probe is not two");
            cursor.confirm_marks(clean(5), 159);
            assert_eq!(cursor.confirmed_offset, 0, "inside the durability lag");
            cursor.confirm_marks(clean(5), 1_000);
            assert_eq!(cursor.confirmed_offset, 1_280);
            cursor.confirm_marks(
                ReplayProbe {
                    suspect_episodes: 1,
                    ..clean(9)
                },
                1_000,
            );
            assert_eq!(cursor.confirmed_offset, 1_280, "an episode voids a mark");

            let mut replay = MidSessionReplay::default();
            replay.out_of_order = out_of_order;
            replay.cursor = Some(cursor);
            let suspect = ReplayProbe {
                suspect: true,
                ..clean(5)
            };
            assert_eq!(replay.observe_probe(suspect, 10), 1);
            assert_eq!(replay.cursor.as_ref().map(|c| c.offset), Some(want));
        }
    }

    #[test]
    fn test_wave42_chaos_h5_m3_backward_clock_clamp_and_symlink_rejection() {
        // Chaos H5: backward wall-clock jump clamps last_failure_secs so replay
        // does not stay unhealthy for the entire duration of the backward jump.
        let mut replay = MidSessionReplay::default();
        let failed = DrainOutcome {
            ring_seals_popped: 1,
            flushed_ok: false,
            ..DrainOutcome::default()
        };
        replay.observe(&failed, 10_000);
        assert!(!replay.is_healthy(10_000));
        // Clock jumps backwards by 5,000 seconds; observe_probe clamps last_failure_secs.
        let _ = replay.observe_probe(
            ReplayProbe {
                clean_probes: 1,
                ..ReplayProbe::default()
            },
            5_000,
        );
        assert!(
            !replay.is_healthy(5_000),
            "still inside quiet window right after backward step"
        );
        assert!(
            replay.is_healthy(5_000 + SEAL_REPLAY_HEALTHY_SECS),
            "Chaos H5: replay must recover after quiet window from clamped timestamp"
        );

        // Chaos M3: is_seal_file rejects symlinks and free_path skips dangling symlinks.
        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!(
                "tv-wave42-chaos-m3-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create dir");
            let real = dir.join("real.bin");
            std::fs::write(&real, b"x").expect("write real");
            let sym_seal = dir.join("seals_v4-2026-12-25.bin");
            std::os::unix::fs::symlink(&real, &sym_seal).expect("symlink seal");
            assert!(
                !is_seal_file(&sym_seal),
                "Chaos M3: is_seal_file must reject symlinks"
            );

            let dangling = dir.join("seals_v4-2026-12-26.bin");
            std::os::unix::fs::symlink(dir.join("does-not-exist"), &dangling)
                .expect("dangling symlink");
            let chosen =
                free_path(&dir, std::ffi::OsStr::new("seals_v4-2026-12-26.bin")).expect("free");
            assert_ne!(
                chosen, dangling,
                "Chaos M3: free_path must not collide with a dangling symlink"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_wave45_rename_to_free_path_collisions_overflow_and_errors() {
        let (dir, unused) = temp_pair("w45-rename-free");
        std::fs::create_dir_all(&dir).expect("create dir");
        let name = std::ffi::OsStr::new("seals_v4-2026-12-27.bin");

        // 1. Direct free base path succeeds via rename_to_free_path.
        let src1 = dir.join("src1.bin");
        std::fs::write(&src1, b"first").expect("write src1");
        let moved1 = rename_to_free_path(&src1, &dir, name).expect("base move");
        assert_eq!(moved1, dir.join(name));
        assert_eq!(std::fs::read(&moved1).expect("read moved1"), b"first");

        // 2. Numbered collision loop skips occupied .1 and picks .2.
        std::fs::write(dir.join("seals_v4-2026-12-27.bin.1"), b"taken1").expect("occupy .1");
        let src2 = dir.join("src2.bin");
        std::fs::write(&src2, b"second").expect("write src2");
        let moved2 = rename_to_free_path(&src2, &dir, name).expect("numbered move");
        assert_eq!(moved2, dir.join("seals_v4-2026-12-27.bin.2"));
        assert_eq!(std::fs::read(&moved2).expect("read moved2"), b"second");

        // 3. Overflow loop when all numbered slots (1..3) are occupied; skips occupied overflow.42.
        std::fs::write(dir.join("seals_v4-2026-12-27.bin.overflow.42"), b"ov0")
            .expect("occupy overflow 42");
        let src3 = dir.join("src3.bin");
        std::fs::write(&src3, b"third").expect("write src3");
        let moved3 = rename_to_free_path_with(
            &src3,
            &dir,
            name,
            3,
            4,
            42,
            crate::seal_spill::rename_noreplace,
        )
        .expect("overflow move");
        assert_eq!(moved3, dir.join("seals_v4-2026-12-27.bin.overflow.43"));
        assert_eq!(std::fs::read(&moved3).expect("read moved3"), b"third");

        // 4. Exhaustion of base + numbered + overflow returns AlreadyExists.
        std::fs::write(dir.join("seals_v4-2026-12-27.bin.overflow.44"), b"ov2").expect("ov44");
        std::fs::write(dir.join("seals_v4-2026-12-27.bin.overflow.45"), b"ov3").expect("ov45");
        let src4 = dir.join("src4.bin");
        std::fs::write(&src4, b"fourth").expect("write src4");
        let exhausted = rename_to_free_path_with(
            &src4,
            &dir,
            name,
            3,
            4,
            42,
            crate::seal_spill::rename_noreplace,
        )
        .expect_err("exhausted slots must fail");
        assert_eq!(exhausted.kind(), std::io::ErrorKind::AlreadyExists);

        // 5. Simulated AlreadyExists races on base, numbered, and overflow slots.
        let race_dir = dir.join("race");
        std::fs::create_dir_all(&race_dir).expect("race dir");
        let race_src = race_dir.join("src.bin");
        std::fs::write(&race_src, b"race").expect("write race src");
        let calls = std::cell::Cell::new(0u32);
        let race_err = rename_to_free_path_with(&race_src, &race_dir, name, 3, 2, 100, |_, _| {
            calls.set(calls.get() + 1);
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "raced",
            ))
        })
        .expect_err("all races must return AlreadyExists");
        assert_eq!(race_err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(calls.get(), 5, "base + 2 numbered + 2 overflow");

        // 6. Non-AlreadyExists I/O errors propagate immediately at base, numbered, and overflow.
        let io_base = rename_to_free_path_with(&race_src, &race_dir, name, 3, 2, 100, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "base eacces",
            ))
        })
        .expect_err("base IO error");
        assert_eq!(io_base.kind(), std::io::ErrorKind::PermissionDenied);

        std::fs::write(race_dir.join(name), b"block base").expect("block base");
        let io_num = rename_to_free_path_with(&race_src, &race_dir, name, 3, 2, 100, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "num eacces",
            ))
        })
        .expect_err("numbered IO error");
        assert_eq!(io_num.kind(), std::io::ErrorKind::PermissionDenied);

        std::fs::write(race_dir.join("seals_v4-2026-12-27.bin.1"), b"b1").expect("b1");
        std::fs::write(race_dir.join("seals_v4-2026-12-27.bin.2"), b"b2").expect("b2");
        let io_ov = rename_to_free_path_with(&race_src, &race_dir, name, 3, 2, 100, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "ov eacces",
            ))
        })
        .expect_err("overflow IO error");
        assert_eq!(io_ov.kind(), std::io::ErrorKind::PermissionDenied);

        cleanup(&dir, &unused);
    }

    #[test]
    fn test_wave45_nofollow_nonblock_and_bounded_caps_in_seal_writer_task() {
        let (dir, unused) = temp_pair("w45-nofollow-caps");
        std::fs::create_dir_all(&dir).expect("create dir");

        // Regular file open + capped read succeeds within cap and fails above cap.
        let regular = dir.join("regular.bin");
        std::fs::write(&regular, b"0123456789").expect("write regular");
        assert_eq!(
            read_regular_file_capped(&regular, 10).expect("within cap"),
            b"0123456789"
        );
        let cap_err = read_regular_file_capped(&regular, 9).expect_err("above cap");
        assert_eq!(cap_err.kind(), std::io::ErrorKind::InvalidData);

        // Directory rejected as non-regular file.
        let sub = dir.join("subdir");
        std::fs::create_dir_all(&sub).expect("create subdir");
        let dir_err = open_regular_file_nofollow(&sub).expect_err("dir must fail");
        assert_eq!(dir_err.kind(), std::io::ErrorKind::InvalidInput);

        // Spill walk cap rejection & DLQ read cap rejection (both newline and non-newline chunk paths).
        let spill_path = dir.join("seals_v4-2026-12-27.bin");
        let rec =
            SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 1_716_000_900, 100.0)).to_bytes();
        let mut two_recs = Vec::new();
        two_recs.extend_from_slice(&rec);
        two_recs.extend_from_slice(&rec);
        std::fs::write(&spill_path, &two_recs).expect("write two recs");
        let cap_one = u64::try_from(SEAL_SPILL_RECORD_SIZE).expect("fits");
        assert!(
            walk_staged_spill_with_cap(&spill_path, cap_one, |_| {}).is_none(),
            "spill walk must fail closed when exceeding bounded cap"
        );
        assert!(
            walk_staged_spill_with_cap(&spill_path, cap_one * 2, |_| {}).is_some(),
            "spill walk succeeds at exact cap"
        );

        let dlq_nl = dir.join("seals_v4-2026-12-27.ndjson");
        std::fs::write(&dlq_nl, b"{\"bad\":1}\n{\"bad\":2}\n").expect("write dlq");
        assert!(read_staged_dlq_with_cap(&dlq_nl, 5).is_none());
        let dlq_no_nl = dir.join("seals_v4-2026-12-28.ndjson");
        std::fs::write(&dlq_no_nl, b"{\"bad\":1234567890}").expect("write dlq no nl");
        assert!(read_staged_dlq_with_cap(&dlq_no_nl, 5).is_none());

        // Boot summary read cap rejection increments summary_refused.
        std::fs::write(dir.join(SEAL_BOOT_SUMMARY_FILE), vec![0u8; 64]).expect("summary");
        let mut written = BootWritten::new(16);
        let mut boot_out = BootDrainOutcome::default();
        seed_from_boot_summary_with_cap(&dir, &mut written, &mut boot_out, 16);
        assert_eq!(boot_out.summary_refused, 1);

        // staged_spill_tail respects max bound and missing path.
        assert_eq!(staged_spill_tail(&spill_path, 1).len(), 1);
        assert!(staged_spill_tail(&dir.join("missing.bin"), 4).is_empty());

        #[cfg(unix)]
        {
            let sym = dir.join("seals_v4-2026-12-27-sym.bin");
            std::os::unix::fs::symlink(&spill_path, &sym).expect("symlink");
            assert!(open_regular_file_nofollow(&sym).is_err());
            assert!(walk_staged_spill(&sym, |_| {}).is_none());
            assert!(StagedFile::open(&sym).is_none());
            assert!(staged_spill_tail(&sym, 4).is_empty());

            let sym_dlq = dir.join("seals_v4-2026-12-27-sym.ndjson");
            std::os::unix::fs::symlink(&dlq_nl, &sym_dlq).expect("symlink dlq");
            assert!(read_staged_dlq(&sym_dlq).is_none());

            let mut replay = MidSessionReplay::default();
            let mut ro = ReplayOutcome::default();
            assert!(replay.read_step(&sym, 0, 4, &mut ro).is_none());

            // FIFO must fail non-blockingly with InvalidInput rather than hanging.
            let fifo = dir.join("seals_v4-2026-12-27-fifo.bin");
            crate::test_fifo::create_fifo(&fifo).expect("create fifo");
            let fifo_err = open_regular_file_nofollow(&fifo).expect_err("FIFO must fail");
            assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);
        }

        cleanup(&dir, &unused);
    }

    #[test]
    fn test_wave45_recovery_cold_paths_and_outcome_helpers() {
        let (dir, dlq_dir) = temp_pair("w45-cold-paths");
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::create_dir_all(&dlq_dir).expect("create dlq_dir");

        // stage_pending_files on nonexistent dir and blocked replaying path.
        assert!(stage_pending_files(&dir.join("does-not-exist")).is_empty());
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(&blocked).expect("blocked dir");
        std::fs::write(blocked.join(SEAL_REPLAYING_SUBDIR), b"not-a-dir").expect("block replaying");
        assert!(stage_pending_files(&blocked).is_empty());

        // stage_live_spill_files when replaying dir cannot be created.
        let spill_writer =
            crate::seal_spill::SealSpillWriter::with_spill_dir_for_test(blocked.clone());
        std::fs::write(blocked.join("seals_v4-2026-12-27.bin"), b"x").expect("live file");
        assert_eq!(stage_live_spill_files(&spill_writer, &blocked), 0);

        // archive_staged early-return guards on degenerate paths.
        archive_staged(Path::new("/"), false).expect("root path no-op");
        archive_staged(Path::new("bare.bin"), false).expect("no root no-op");

        // remove_boot_summary error branch (directory occupies summary path) + persist failure branch.
        let summary_as_dir = dir.join(SEAL_BOOT_SUMMARY_FILE);
        std::fs::create_dir_all(&summary_as_dir).expect("summary dir");
        remove_boot_summary(&dir);
        assert!(summary_as_dir.is_dir());

        let mut written = BootWritten::new(16);
        let seal = SerializedSeal::from(&mk_seal(13, 0, TfIndex::M1, 1_716_000_900, 101.0));
        assert!(written.record(&seal));
        written.commit_pending();
        let mut out = BootDrainOutcome::default();
        persist_boot_summary(&dir, &written, &mut out);
        assert_eq!(out.summary_not_persisted, 1);

        // keep_copies_fuller_than_dead_letters early returns + unreadable confirmed spill path.
        keep_copies_fuller_than_dead_letters(Path::new("x.bin"), true, Some(&dlq_dir));
        keep_copies_fuller_than_dead_letters(Path::new("x.txt"), false, Some(&dlq_dir));
        let dlq_file = dlq_dir.join("seals_v4-2026-12-27.ndjson");
        let dlq_rec = SealDlqRecord {
            format_version: SEAL_SPILL_FORMAT_VERSION,
            security_id: 13,
            tf_ordinal: 1,
            bucket_start_ist_secs: 1_716_000_900,
            tick_count: 1,
            open: 101.0,
            high: 101.0,
            low: 101.0,
            close: 101.0,
            ..SealDlqRecord::default()
        };
        std::fs::write(
            &dlq_file,
            format!("{}\n", serde_json::to_string(&dlq_rec).expect("json")),
        )
        .expect("write dlq");
        let missing_confirmed = dir
            .join(SEAL_REPLAYING_SUBDIR)
            .join("seals_v4-2026-12-27.bin");
        keep_copies_fuller_than_dead_letters(&missing_confirmed, false, Some(&dlq_dir));

        // Outcome helper methods.
        assert!(BootDrainOutcome::default().is_clean());
        assert!(ReplayOutcome::default().is_idle());
        let mut ro = ReplayOutcome {
            seals_reingested: 2,
            ..ReplayOutcome::default()
        };
        assert!(!ro.is_idle());
        assert!(ro.may_continue());
        ro.absorb(ReplayOutcome {
            files_staged: 1,
            records_skipped: 1,
            files_archived: 1,
            flush_failed: true,
            files_parked: 1,
            files_rewound: 1,
            seals_reingested: 3,
        });
        assert!(!ro.may_continue());
        assert_eq!(ro.seals_reingested, 5);

        let mut d1 = DrainOutcome {
            ring_seals_popped: 2,
            flushed_ok: true,
            ..DrainOutcome::default()
        };
        assert!(!d1.is_idle());
        assert!(!d1.has_rescues());
        d1.accumulate(&DrainOutcome {
            ring_seals_popped: 1,
            flushed_ok: false,
            rescued_to_spill: 1,
            ..DrainOutcome::default()
        });
        assert!(!d1.flushed_ok);
        assert!(d1.has_rescues());
        assert!(!staged_file_is_past_refusal_retry(&dir.join("missing.bin")));

        cleanup(&dir, &dlq_dir);
    }

    #[test]
    fn test_drain_cap_saturated_caches_counter_handle_per_pipeline() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct CapRec {
            registrations: Arc<AtomicU64>,
            increments: Arc<AtomicU64>,
        }
        struct CapHandle(Arc<AtomicU64>);
        impl metrics::CounterFn for CapHandle {
            fn increment(&self, v: u64) {
                self.0.fetch_add(v, Ordering::Relaxed);
            }
            fn absolute(&self, v: u64) {
                self.0.store(v, Ordering::Relaxed);
            }
        }
        impl metrics::Recorder for CapRec {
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
                if key.name() == "tv_seal_drain_cap_saturated_total" {
                    self.registrations.fetch_add(1, Ordering::Relaxed);
                    metrics::Counter::from_arc(Arc::new(CapHandle(Arc::clone(&self.increments))))
                } else {
                    metrics::Counter::noop()
                }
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

        let (spill, dlq) = temp_pair("drain-cap-cache");
        let mut pipeline =
            SealAbsorptionPipeline::with_capacity_and_dirs_for_test(16, spill.clone(), dlq.clone());
        let mut writer = ShadowCandleWriter::for_test();
        let now = jan1_noon_utc();
        for i in 0..5u32 {
            let _ = pipeline.submit(
                mk_seal(13, 0, TfIndex::M1, 1_716_000_000 + i * 60, 100.0),
                now,
            );
        }

        let registrations = Arc::new(AtomicU64::new(0));
        let increments = Arc::new(AtomicU64::new(0));
        let rec = CapRec {
            registrations: Arc::clone(&registrations),
            increments: Arc::clone(&increments),
        };
        let mut scratch = Vec::new();
        metrics::with_local_recorder(&rec, || {
            let d1 = drain_once_reusing(&mut pipeline, &mut writer, 2, now, &mut scratch);
            assert_eq!(d1.ring_seals_popped, 2);
            let d2 = drain_once_reusing(&mut pipeline, &mut writer, 2, now, &mut scratch);
            assert_eq!(d2.ring_seals_popped, 2);
            let d3 = drain_once_reusing(&mut pipeline, &mut writer, 2, now, &mut scratch);
            assert_eq!(d3.ring_seals_popped, 1);
        });
        assert_eq!(
            registrations.load(Ordering::Relaxed),
            1,
            "tv_seal_drain_cap_saturated_total must be resolved once per pipeline"
        );
        assert_eq!(
            increments.load(Ordering::Relaxed),
            2,
            "first two drains hit cap with remaining ring seals; third did not"
        );
        cleanup(&spill, &dlq);
    }

    #[test]
    fn test_step_may_block_is_conservative_for_all_blocking_conditions() {
        let mut replay = MidSessionReplay::default();
        let clean_probe = ReplayProbe::default();
        let now = jan1_noon_utc();

        // Unhealthy, no awaiting files, no distrust, same probe -> non-blocking.
        assert!(!replay.step_may_block(clean_probe, true, now));
        assert!(!replay.step_may_block(clean_probe, false, now));

        // Probe suspect transition -> conservatively blocking (distrust_pending).
        let suspect_probe = ReplayProbe {
            suspect: true,
            suspect_episodes: 1,
            clean_probes: 0,
            ..ReplayProbe::default()
        };
        assert!(replay.step_may_block(suspect_probe, true, now));

        // Steady-state suspect probe (already observed, distrust flushed) ->
        // unhealthy, so replay will not run and the tick is non-blocking.
        let mut suspect_replay = MidSessionReplay::default();
        suspect_replay.observe_probe(suspect_probe, now);
        assert!(
            suspect_replay.step_may_block(suspect_probe, true, now),
            "distrust_pending after observing suspect transition must force blocking"
        );
        suspect_replay.distrust_pending = false;
        assert!(
            !suspect_replay.step_may_block(suspect_probe, true, now),
            "steady-state suspect probe must be unhealthy and non-blocking"
        );

        // Failure quiet-window gate (`last_failure_secs = Some(..)`):
        // clean probe reopens only once SEAL_REPLAY_HEALTHY_SECS have elapsed.
        let mut failed_replay = MidSessionReplay::default();
        failed_replay.observe(
            &DrainOutcome {
                ring_seals_popped: 1,
                flushed_ok: false,
                ..DrainOutcome::default()
            },
            now,
        );
        let recovered_probe = ReplayProbe {
            clean_probes: 1,
            ..ReplayProbe::default()
        };
        assert!(
            !failed_replay.step_may_block(
                recovered_probe,
                true,
                now + SEAL_REPLAY_HEALTHY_SECS - 1
            ),
            "within SEAL_REPLAY_HEALTHY_SECS of failure -> unhealthy and non-blocking"
        );
        assert!(
            failed_replay.step_may_block(recovered_probe, true, now + SEAL_REPLAY_HEALTHY_SECS),
            "past SEAL_REPLAY_HEALTHY_SECS of failure with clean probe -> healthy and blocking"
        );

        // Become healthy after SEAL_REPLAY_HEALTHY_SECS.
        replay.observe(&healthy_drain(), now);
        assert!(
            !replay.step_may_block(clean_probe, true, now + SEAL_REPLAY_HEALTHY_SECS - 1),
            "not healthy yet"
        );
        assert!(
            replay.step_may_block(clean_probe, true, now + SEAL_REPLAY_HEALTHY_SECS),
            "healthy + scan due -> blocking"
        );
        assert!(
            !replay.step_may_block(clean_probe, false, now + SEAL_REPLAY_HEALTHY_SECS),
            "non-empty ring skips replay scan -> non-blocking"
        );

        // Once scanned recently, idle ticks between scan intervals are non-blocking.
        let t_scan = now + SEAL_REPLAY_HEALTHY_SECS;
        replay.last_scan = Some(t_scan);
        assert!(!replay.step_may_block(clean_probe, true, t_scan));
        assert!(!replay.step_may_block(
            clean_probe,
            true,
            t_scan + SEAL_REPLAY_SCAN_EVERY_SECS - 1
        ));
        assert!(replay.step_may_block(clean_probe, true, t_scan + SEAL_REPLAY_SCAN_EVERY_SECS));

        // Hit SEAL_REPLAY_SKIP_LIMIT -> scan is permanently suppressed (non-blocking).
        replay.skipped = (0..SEAL_REPLAY_SKIP_LIMIT)
            .map(|i| PathBuf::from(format!("skipped-{i}.bin")))
            .collect();
        assert!(
            !replay.step_may_block(clean_probe, true, t_scan + SEAL_REPLAY_SCAN_EVERY_SECS),
            "reaching SEAL_REPLAY_SKIP_LIMIT suppresses scans -> non-blocking"
        );
        replay.skipped.clear();

        // Active cursor with empty ring -> blocking even if scan wasn't due.
        replay.cursor = Some(ReplayCursor::new(PathBuf::from("dummy.bin")));
        assert!(replay.step_may_block(clean_probe, true, t_scan));
        assert!(!replay.step_may_block(clean_probe, false, t_scan));
        replay.cursor = None;

        // Awaiting archive confirmation -> blocking even when ring is non-empty.
        assert!(replay.adopt_boot_flushed(PathBuf::from("await.bin"), 0, 0, 0, 1));
        assert!(replay.step_may_block(clean_probe, false, t_scan));
        assert!(replay.step_may_block(clean_probe, true, t_scan));
    }
}
