//! The WAL snapshot gate for hour-path tables (plan item PR AA, step 2;
//! owner Quote 51, 2026-11-07).
//!
//! # What changes, and why
//!
//! Every other table is archived only while QuestDB has applied EVERY WAL
//! transaction of the whole table (`writerTxn == sequencerTxn`). On a busy
//! depth table that is almost never true for long: the live writer commits
//! several times a second, so the exact check refused the whole table on
//! 233 attempts between 3 and 7 Nov and 15 pressure episodes freed nothing.
//!
//! For an OLD hour the question is narrower: has QuestDB applied every
//! transaction that could hold a row of THAT hour? The live drain writes
//! only into the current hour. Every writer that can post into an old hour
//! (the boot WAL refold, the WAL catch-up drain, the spill replays, the
//! after-close depth pass and the after-close contract name repair) takes
//! the shared side of the archive quiesce lock
//! ([`crate::archive_quiesce`]). (The archiver takes the other side on
//! this gate, and on the day path for a table the contract name repair can
//! rewrite; see that module.) So, with that lock held by the archiver,
//! an old hour's rows are all in transactions that already exist, and
//! waiting until `writerTxn >= S` (S = `sequencerTxn` read UNDER the lock)
//! proves they are applied, whatever the live writer commits meanwhile.
//!
//! # The protocol, per partition ([`archive_with_snapshot_gate`])
//!
//! 1. Pre-wait without the lock: read S0, wait until `writerTxn >= S0`
//!    (shortens the time the lock is held later).
//! 2. Take the archiver side of the quiesce lock, waiting at most
//!    `archive_quiesce_wait_secs`. On timeout the partition is kept and
//!    counted (`quiesce_busy`); the daily leg gives the attempt back.
//! 3. In-flight check ([`hour_in_flight_verdict`]): the hour is held when any
//!    of its frames is still on its way to QuestDB (unapplied ranges,
//!    after-close depth marks, a rescue batch, not yet acknowledged, a clock
//!    that stepped back, or a frame still on its way anywhere in the window
//!    of a wall-clock step recorded near the hour, `crate::wal_clock_step`). For a table on the hour path that was not
//!    forced past a pending spill file, the archiver also reads the table's
//!    own spill folder again here, under the lock (PR AA review): a batch
//!    rescued to a spill file counts as acknowledged, so only the folder
//!    shows its rows are not in QuestDB yet.
//! 4. Read S UNDER the lock and wait until `writerTxn >= S`, at most
//!    `archive_wal_snapshot_wait_secs`. A timeout keeps the partition and
//!    blocks the table for the rest of the run.
//! 5. Export, checksummed upload, verify, acknowledged audit row (unchanged).
//! 6. Read a fresh S2 and wait the same way, re-check the in-flight state,
//!    re-count (`count()` and `max(ts)` must match the verified tally), drop,
//!    then release the lock.
//!
//! Every refusal keeps the partition. Nothing here weakens the
//! verify-before-drop type state ([`VerifiedArchive`]).
//!
//! # Which tables
//!
//! [`snapshot_gate_table`]: the two depth tables, whose `ts` is the frame's
//! ARRIVAL time in IST (`market_depth`, and `market_depth_book`, both
//! stamped `received_at + IST offset` by the depth writer), in every pass.
//! Since step 3 of PR AA, also every table on the hour path in that pass
//! (`super::hour_path::uses_snapshot_gate`: `tick_quotes` and
//! `feed_aux_packets` under pressure, `ticks` only behind its switch); their
//! acknowledgements are the tick sink's ([`sink_for_table`]). Every other
//! table keeps the exact gate.
//!
//! # Complexity
//!
//! Cold path only: one archive partition at a time. Each WAL read is one
//! `wal_tables()` query (O(tables)); the wait polls every
//! [`SNAPSHOT_POLL`]. The in-flight check is O(`UNAPPLIED_BUCKETS` + 32 +
//! `DEFERRED_BUCKETS` + 16) atomic loads, once or twice per partition. Never
//! on the frame drain, never per tick.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tracing::{error, info, warn};

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;
use tickvault_common::error_code::ErrorCode;

use super::{
    ArchiveOutcome, ArchiveRunSummary, DEPTH_TABLES, PartitionStep, RangeTally, VerifiedArchive,
    note_depth_partition_held, partition_range_bounds, partition_range_naive,
};
use crate::wal_applied_watermark::{AppliedSink, AppliedSnapshot, REPLAY_REORDER_SLACK_SEQ};
use crate::wal_deferred_depth::DeferredDepthSnapshot;
use crate::wal_suspension_watcher::WalTableRow;

/// How often a snapshot wait re-reads `wal_tables()`.
pub(crate) const SNAPSHOT_POLL: Duration = Duration::from_secs(SNAPSHOT_POLL_SECS);

/// [`SNAPSHOT_POLL`] in seconds.
pub(crate) const SNAPSHOT_POLL_SECS: u64 = 2;

/// Margin added past an hour's end when mapping it to frame sequences: a
/// row's `ts` comes from the frame's receipt instant (a monotonic anchor)
/// and its frame sequence from the wall clock at mint, so the two can differ
/// by a little.
pub(crate) const RECEIPT_SLOP_NANOS: u64 = 2_000_000_000;

/// A frame sequence this far ahead of the wall clock means the clock stepped
/// back (or the counter ran ahead of it), so frame sequences no longer map
/// to receipt hours and nothing can be proven about an hour.
pub(crate) const CLOCK_AHEAD_LIMIT_NANOS: u64 = 1_000_000_000;

// 2026-11-23 (PR24a): a frame-counter lead at or below
// `COUNTER_LEAD_RECORD_NANOS` opens no lead episode and a clock move at or
// below `CLOCK_STEP_MIN_NANOS` records no step, so both together must stay
// inside the receipt slop an hour's frame span already allows.
const _: () = assert!(
    crate::wal_clock_step::CLOCK_STEP_MIN_NANOS + crate::wal_clock_step::COUNTER_LEAD_RECORD_NANOS
        < RECEIPT_SLOP_NANOS
);

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Whether `table` is archived through the snapshot gate in EVERY pass. The
/// two depth tables only (their `ts` is the arrival instant in IST). A table
/// on the hour path in one pass also takes the gate in that pass
/// (`super::hour_path::uses_snapshot_gate`); every other table keeps the
/// exact `writerTxn == sequencerTxn` gate. Pure, O(1).
#[must_use]
pub(crate) fn snapshot_gate_table(table: &str) -> bool {
    DEPTH_TABLES.contains(&table)
}

/// The applied-watermark sink whose acknowledgements cover `table`'s rows.
/// Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_snapshot_gate_tables_are_the_depth_tables_only
pub(crate) fn sink_for_table(table: &str) -> AppliedSink {
    if DEPTH_TABLES.contains(&table) {
        AppliedSink::Depth
    } else {
        AppliedSink::Ticks
    }
}

/// The frame-sequence span `[lo, hi]` (inclusive) that can hold a row of one
/// IST partition: the partition's UTC start less one reorder slack, to its
/// UTC end plus [`RECEIPT_SLOP_NANOS`] and one reorder slack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HourFrameSpan {
    pub(crate) lo: u64,
    pub(crate) hi: u64,
}

/// Maps a partition name (IST, `YYYY-MM-DD` or `YYYY-MM-DDTHH`) to the frame
/// sequences that can carry its rows. A frame sequence is the wall clock in
/// UTC nanoseconds at receipt; the partition is IST, so its bounds move back
/// by the IST offset. `None` for a malformed name or a span before the Unix
/// epoch (the caller keeps the partition). Pure, O(1).
#[must_use]
pub(crate) fn hour_frame_seq_span(partition: &str) -> Option<HourFrameSpan> {
    let (start, end) = partition_range_naive(partition)?;
    let offset = i64::from(IST_UTC_OFFSET_SECONDS);
    let start_utc = start.and_utc().timestamp().checked_sub(offset)?;
    let end_utc = end.and_utc().timestamp().checked_sub(offset)?;
    let start_nanos = u64::try_from(start_utc).ok()?.checked_mul(NANOS_PER_SEC)?;
    let end_nanos = u64::try_from(end_utc).ok()?.checked_mul(NANOS_PER_SEC)?;
    Some(HourFrameSpan {
        lo: start_nanos.saturating_sub(REPLAY_REORDER_SLACK_SEQ),
        hi: end_nanos
            .saturating_add(RECEIPT_SLOP_NANOS)
            .saturating_add(REPLAY_REORDER_SLACK_SEQ),
    })
}

/// Pure per-session cutoff in IST seconds of day for [`last_depth_arrival_ist`].
///
/// When `mcx_enabled` is `true`, `mcx_persist_end_secs_of_day_ist` ALREADY
/// includes `MCX_ARRIVAL_GRACE_SECS` (`23:34` summer / `23:59` winter); never
/// double-add `ARRIVAL_GRACE_TAIL_SECS`. When `mcx_enabled` is `false`
/// (NSE-only `15:45 IST` persist end), add `ARRIVAL_GRACE_TAIL_SECS` (`15:49
/// IST`) so the cutoff matches `arrival_row_is_in_an_open_window`. Pure, O(1).
#[must_use]
fn last_depth_arrival_ist_with_mcx(session_date: chrono::NaiveDate, mcx_enabled: bool) -> i64 {
    use tickvault_common::constants::{ARRIVAL_GRACE_TAIL_SECS, TICK_PERSIST_END_SECS_OF_DAY_IST};
    use tickvault_common::session_window::mcx_persist_end_secs_of_day_ist;
    if mcx_enabled {
        i64::from(mcx_persist_end_secs_of_day_ist(session_date))
    } else {
        i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) + i64::from(ARRIVAL_GRACE_TAIL_SECS)
    }
}

/// The latest IST instant a depth row can be received before the next
/// regular session opens at 09:00 IST (PR AA review finding 12, Wave 48
/// Choice B MCX parity, RT2 #1): `mcx_persist_end_secs_of_day_ist(session_date)`
/// ALREADY includes `MCX_ARRIVAL_GRACE_SECS` (`240 s`, giving `23:34:00 IST`
/// US-DST summer / `23:59:00 IST` winter), or at least
/// `MUHURAT_PERSIST_END_SECS_OF_DAY_IST + ARRIVAL_GRACE_TAIL_SECS` when
/// Muhurat applies. Keeping `mcx_last` strictly before `24:00` ensures `{D}T23`
/// is excluded from `drain_hold` on BOTH summer and winter nights. Before 09:00
/// the session day is yesterday, judged by `muhurat_yesterday`; `None` (no
/// calendar) keeps the Muhurat floor as well. Pure, O(1).
#[must_use]
pub(crate) fn last_depth_arrival_ist(
    now_ist: chrono::NaiveDateTime,
    muhurat_active: bool,
    muhurat_yesterday: Option<bool>,
) -> chrono::NaiveDateTime {
    use tickvault_common::constants::{
        ARRIVAL_GRACE_TAIL_SECS, MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
        TICK_PERSIST_START_SECS_OF_DAY_IST,
    };
    use tickvault_common::market_hours::mcx_subscription_enabled;
    let midnight = now_ist.date().and_time(chrono::NaiveTime::MIN);
    let since_midnight = now_ist - midnight;
    let before_open =
        since_midnight < chrono::TimeDelta::seconds(i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST));
    let (day_start, session_date) = if before_open {
        let prev = now_ist.date().pred_opt().unwrap_or(now_ist.date());
        (midnight - chrono::TimeDelta::days(1), prev)
    } else {
        (midnight, now_ist.date())
    };
    let session_last = last_depth_arrival_ist_with_mcx(session_date, mcx_subscription_enabled());
    let muhurat_last =
        i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + i64::from(ARRIVAL_GRACE_TAIL_SECS);
    let last_secs = if before_open {
        if muhurat_yesterday == Some(false) {
            session_last
        } else {
            session_last.max(muhurat_last)
        }
    } else if muhurat_active {
        session_last.max(muhurat_last)
    } else {
        session_last
    };
    day_start + chrono::TimeDelta::seconds(last_secs)
}

/// Whether no depth acknowledgement can pass `partition`'s NotAcked line
/// before the next session opens (PR AA review finding 12), so no pass
/// tonight can copy it and the drain hold must not wait for it.
///
/// A depth row is refused once its arrival is past
/// [`last_depth_arrival_ist`], so every depth ack until 09:00 carries a frame
/// sequence of at most that instant plus [`RECEIPT_SLOP_NANOS`]. When that is
/// at or below the gate's own line (`span.hi + REPLAY_REORDER_SLACK_SEQ`,
/// [`hour_in_flight_verdict`]), the hour reads `NotAcked` all night. Depth
/// tables only: the tick sink can still acknowledge while the main feed
/// delivers. `false` for a malformed name or when `clock_trusted` is false (a
/// recorded wall-clock step or a frame counter ahead of the wall breaks the
/// arrival-to-sequence mapping): the hour then stays counted. Pure, O(1).
#[must_use]
pub(crate) fn depth_hour_cannot_clear_tonight(
    table: &str,
    partition: &str,
    now_ist: chrono::NaiveDateTime,
    muhurat_active: bool,
    muhurat_yesterday: Option<bool>,
    clock_trusted: bool,
) -> bool {
    if !clock_trusted || !DEPTH_TABLES.contains(&table) {
        return false;
    }
    let Some(span) = hour_frame_seq_span(partition) else {
        return false;
    };
    let last = last_depth_arrival_ist(now_ist, muhurat_active, muhurat_yesterday);
    let Some(last_utc) = last
        .and_utc()
        .timestamp()
        .checked_sub(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|s| u64::try_from(s).ok())
        .and_then(|s| s.checked_mul(NANOS_PER_SEC))
    else {
        return false;
    };
    let max_future_ack = last_utc.saturating_add(RECEIPT_SLOP_NANOS);
    max_future_ack <= span.hi.saturating_add(REPLAY_REORDER_SLACK_SEQ)
}

/// Whether this process's clock maps arrivals to frame sequences (finding
/// 12): no wall-clock step window recorded and the frame counter not ahead of
/// the wall. Cold, O(1).
#[must_use]
pub(crate) fn process_depth_ack_bound_trusted() -> bool {
    depth_ack_bound_trusted(
        crate::wal_clock_step::clock_step_windows().is_recorded(),
        crate::ws_frame_spill::current_frame_seq(),
        crate::wal_applied_watermark::wall_nanos(),
    )
}

/// [`process_depth_ack_bound_trusted`] over its three readings (review of
/// finding 12: the wrapper had no test). Trusted only with no step window
/// recorded and `last_frame_seq` at most [`CLOCK_AHEAD_LIMIT_NANOS`] ahead
/// of `wall_nanos`, the same lead [`hour_in_flight_verdict`] reads as
/// `ClockAhead` past. Pure, O(1).
#[must_use]
pub(crate) fn depth_ack_bound_trusted(
    step_window_recorded: bool,
    last_frame_seq: u64,
    wall_nanos: u64,
) -> bool {
    !step_window_recorded && last_frame_seq <= wall_nanos.saturating_add(CLOCK_AHEAD_LIMIT_NANOS)
}

/// One reading of a table's WAL against a snapshot target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalSnapshotVerdict {
    /// `writerTxn >= target`: every transaction that existed at the snapshot
    /// is applied.
    Reached { writer_txn: i64, target: i64 },
    /// Still applying; a wait that ends here is a `snapshot_timeout`.
    Behind { writer_txn: i64, target: i64 },
    /// WAL apply is suspended.
    Suspended,
    /// `partition_archive_audit` WAL apply is suspended (Wave-28 DB-C2):
    /// refuse fail-closed so verified archive receipts cannot vanish in a
    /// suspended audit WAL.
    AuditSuspended,
    /// The table is not in `wal_tables()`.
    NotReported,
    /// The row lacks `writerTxn` or `sequencerTxn`.
    TxnUnreadable,
    /// `wal_tables()` itself could not be read.
    ProbeFailed,
}

impl WalSnapshotVerdict {
    /// Stable label for logs and the `cause` metric label. `Behind` is only
    /// reported once a wait ran out, hence `snapshot_timeout`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Reached { .. } => "reached",
            Self::Behind { .. } => "snapshot_timeout",
            Self::Suspended => "suspended",
            Self::AuditSuspended => "audit_suspended",
            Self::NotReported => "not_reported",
            Self::TxnUnreadable => "txn_unreadable",
            Self::ProbeFailed => "probe_failed",
        }
    }
}

/// The snapshot target for `table`: its current `sequencerTxn`. Fail-closed:
/// a missing, suspended or unreadable row is the refusal itself. Pure,
/// O(rows).
// TEST-EXEMPT: covered by test_wal_snapshot_verdict_truth_table
pub(crate) fn snapshot_target(
    rows: &[WalTableRow],
    table: &str,
) -> Result<i64, WalSnapshotVerdict> {
    // O(1) EXEMPT: begin — one wal_tables() row per table (tens of rows),
    // cold, at most a few times per archived partition.
    let Some(row) = rows.iter().find(|r| r.name == table) else {
        return Err(WalSnapshotVerdict::NotReported);
    };
    // O(1) EXEMPT: end
    if row.suspended {
        return Err(WalSnapshotVerdict::Suspended);
    }
    match (row.writer_txn, row.sequencer_txn) {
        (Some(_), Some(sequencer_txn)) => Ok(sequencer_txn),
        _ => Err(WalSnapshotVerdict::TxnUnreadable),
    }
}

/// Classifies `table`'s WAL against a FIXED snapshot `target`. Only a
/// non-suspended row whose `writerTxn` has reached the target is
/// [`WalSnapshotVerdict::Reached`]; later commits (a larger `sequencerTxn`)
/// do not matter. Pure, O(rows).
pub(crate) fn wal_snapshot_verdict(
    rows: &[WalTableRow],
    table: &str,
    target: i64,
) -> WalSnapshotVerdict {
    // O(1) EXEMPT: begin — as in `snapshot_target`.
    let Some(row) = rows.iter().find(|r| r.name == table) else {
        return WalSnapshotVerdict::NotReported;
    };
    // O(1) EXEMPT: end
    if row.suspended {
        return WalSnapshotVerdict::Suspended;
    }
    match (row.writer_txn, row.sequencer_txn) {
        (Some(writer_txn), Some(_)) if writer_txn >= target => {
            WalSnapshotVerdict::Reached { writer_txn, target }
        }
        (Some(writer_txn), Some(_)) => WalSnapshotVerdict::Behind { writer_txn, target },
        _ => WalSnapshotVerdict::TxnUnreadable,
    }
}

/// How many [`SNAPSHOT_POLL`] waits fit in `wait_secs` (rounded up, so any
/// non-zero wait polls at least once). Pure, O(1).
#[must_use]
pub(crate) const fn snapshot_polls_for(wait_secs: u64) -> u32 {
    let polls = wait_secs.div_ceil(SNAPSHOT_POLL_SECS);
    if polls > u32::MAX as u64 {
        u32::MAX
    } else {
        // APPROVED: cast — bounded by the check above.
        polls as u32
    }
}

/// Why an old hour cannot be archived right now, or `Clear`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InFlightVerdict {
    /// Nothing of the hour is on its way to QuestDB.
    Clear,
    /// The after-close depth pass still has rows of this hour to write back.
    DeferredDepth,
    /// The process has no WAL bound, so no frame record can answer (fail
    /// closed; normally only before the lane binds its WAL at boot).
    WalNotBound,
    /// A frame of the hour is recorded as captured but not applied (shed,
    /// rescue failure, a suspicion episode, a boot tail).
    Unapplied,
    /// A rescue batch that can hold a frame of the hour is not yet settled.
    RescueFloor,
    /// The table's sink has not acknowledged past the hour's last frame plus
    /// one reorder slack.
    NotAcked,
    /// The newest frame sequence is ahead of the wall clock, so frame
    /// sequences no longer map to hours.
    ClockAhead,
    /// A wall-clock step this process (or the one before it: the window is
    /// persisted) recorded overlaps the hour, and a frame check holds a
    /// frame somewhere in the step's window: the hour's rows can carry frame
    /// sequences outside its own span, so its own span cannot clear it (PR AA
    /// review, finding 2). Held until every frame of the window is
    /// acknowledged and unmarked.
    ClockStepped,
    /// The table's own spill folder holds a file the spill replay has not
    /// read yet (PR AA review). A rescued batch counts as acknowledged, so
    /// none of the frame checks above sees its rows; the folder is read
    /// again under the quiesce lock, where no replay can be posting.
    SpillPending,
}

impl InFlightVerdict {
    /// Stable label for logs and the `cause` metric label.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::DeferredDepth => "deferred_depth",
            Self::WalNotBound => "wal_not_bound",
            Self::Unapplied => "unapplied",
            Self::RescueFloor => "rescue_floor",
            Self::NotAcked => "not_acked",
            Self::ClockAhead => "clock_ahead",
            Self::ClockStepped => "clock_stepped",
            Self::SpillPending => "spill_pending",
        }
    }
}

/// Everything [`hour_in_flight_verdict`] reads, taken by the caller so the
/// verdict stays pure.
pub(crate) struct InFlightInputs<'a> {
    /// Whether this process's applied watermark is bound to a WAL directory.
    pub(crate) wal_bound: bool,
    /// The applied-watermark state (unapplied buckets and ranges).
    pub(crate) applied: &'a AppliedSnapshot,
    /// After-close depth marks; `Some` for a depth table only.
    pub(crate) deferred: Option<&'a DeferredDepthSnapshot>,
    /// The lowest held rescue floor of the table's sink (`u64::MAX`: none).
    pub(crate) rescue_floor_lowest: u64,
    /// The raw acknowledged high-water mark of the table's sink.
    pub(crate) acked_high: u64,
    /// The newest frame sequence minted in this process.
    pub(crate) last_frame_seq: u64,
    /// The wall clock now, UTC nanoseconds.
    pub(crate) wall_nanos: u64,
    /// The wall-clock step windows this process recorded (UTC nanos), empty
    /// when none (`crate::wal_clock_step::clock_step_windows`).
    pub(crate) clock_step: crate::wal_clock_step::StepWindows,
}

/// Whether any row of the hour spanning `span` may still be on its way to
/// QuestDB. Fail-closed: every check that cannot answer holds the hour.
/// Checked in a fixed order; the first hit is the reason. Pure, O(1) plus
/// the snapshot lookups (bounded tables).
#[must_use]
// TEST-EXEMPT: covered by test_in_flight_clear_when_nothing_is_on_its_way
pub(crate) fn hour_in_flight_verdict(
    span: HourFrameSpan,
    inputs: &InFlightInputs<'_>,
) -> InFlightVerdict {
    // Deferred depth first: the after-close pass clears these, so a hold for
    // this reason is "stand aside", never a failure.
    if let Some(deferred) = inputs.deferred
        && deferred.segment_is_deferred(span.lo, Some(span.hi))
    {
        return InFlightVerdict::DeferredDepth;
    }
    if !inputs.wal_bound {
        return InFlightVerdict::WalNotBound;
    }
    // Deferred depth for `span` was already evaluated above; avoid scanning it twice.
    if let Some(verdict) = frame_hold_checks(span, inputs, false, true) {
        return verdict;
    }
    if inputs.last_frame_seq > inputs.wall_nanos.saturating_add(CLOCK_AHEAD_LIMIT_NANOS) {
        return InFlightVerdict::ClockAhead;
    }
    // PR AA review finding 2 (reworked on its recheck): an hour a recorded
    // clock step reaches is judged against the step's whole window too, since
    // its rows can carry any sequence of the window. ⚠ CHANGED 2026-11-16:
    // each recorded window separately, so an hour is judged only against the
    // windows it overlaps, never against every hour between two unrelated
    // steps.
    for window in inputs.clock_step.overlapping(span.lo, span.hi) {
        let widened = HourFrameSpan {
            lo: span.lo.min(window.0),
            hi: span.hi.max(window.1),
        };
        if frame_hold_checks(widened, inputs, true, true).is_some() {
            return InFlightVerdict::ClockStepped;
        }
    }
    InFlightVerdict::Clear
}

/// The frame checks of [`hour_in_flight_verdict`] over `span`: after-close
/// depth marks, unapplied frames, a rescue floor, and an acknowledgement
/// that has not passed `span`. The first hit, or `None`. Pure, O(1) plus
/// the snapshot lookups.
fn frame_hold_checks(
    span: HourFrameSpan,
    inputs: &InFlightInputs<'_>,
    check_deferred: bool,
    check_unapplied: bool,
) -> Option<InFlightVerdict> {
    if check_deferred
        && let Some(deferred) = inputs.deferred
        && deferred.segment_is_deferred(span.lo, Some(span.hi))
    {
        return Some(InFlightVerdict::DeferredDepth);
    }
    if check_unapplied && inputs.applied.range_has_unapplied(span.lo, span.hi) {
        return Some(InFlightVerdict::Unapplied);
    }
    if inputs.rescue_floor_lowest <= span.hi {
        return Some(InFlightVerdict::RescueFloor);
    }
    // Every frame up to `hi` was handed to the sink before any frame past
    // `hi + slack` (reordering is bounded by the slack), and the sink acks
    // batches in order, so an ack past that point covers the whole span.
    if inputs.acked_high <= span.hi.saturating_add(REPLAY_REORDER_SLACK_SEQ) {
        return Some(InFlightVerdict::NotAcked);
    }
    None
}

/// Whether nothing the step window `window` can have displaced is still on
/// its way, for BOTH sinks: every frame check of [`frame_hold_checks`] reads
/// clear over the window for the tick inputs and for the depth inputs (which
/// carry the after-close marks). Then the window protects nothing and may be
/// dropped. Pure, O(1) plus the snapshot lookups.
#[must_use]
pub(crate) fn clock_step_window_settled(
    window: (u64, u64),
    ticks: &InFlightInputs<'_>,
    depth: &InFlightInputs<'_>,
) -> bool {
    let span = HourFrameSpan {
        lo: window.0,
        hi: window.1,
    };
    let same_applied = std::ptr::eq(ticks.applied, depth.applied);
    ticks.wal_bound
        && frame_hold_checks(span, ticks, true, true).is_none()
        && frame_hold_checks(span, depth, true, !same_applied).is_none()
}

/// The process state [`process_in_flight_verdict`] reads, borrowed so a test
/// can pass instances it owns (PR AA review finding 9): the global
/// watermark, mark table and step log are shared by every test in the
/// binary, so a test over them could assert only what any answer satisfies.
/// ⚠ CHANGED 2026-11-23 (PR24a): the wall and the newest frame sequence are
/// read ONCE, first (wall before the sequence), then the pending lead
/// episode is recorded, then the windows are read. Cold.
pub(crate) struct ProcessInFlightState<'a> {
    /// The applied watermark (the process one: `applied_watermark()`).
    pub(crate) watermark: &'a crate::wal_applied_watermark::AppliedWatermark,
    /// The after-close depth marks (the process one: `deferred_depth()`).
    pub(crate) deferred: &'a crate::wal_deferred_depth::DeferredDepth,
    /// The recorded wall-clock step windows.
    pub(crate) clock_window: &'a dyn Fn() -> crate::wal_clock_step::StepWindows,
    /// Drops one step window when settled; whether it was dropped.
    pub(crate) retire_clock_window: &'a dyn Fn((u64, u64), bool) -> bool,
    /// The newest frame sequence minted in this process.
    pub(crate) last_frame_seq: &'a dyn Fn() -> u64,
    /// The wall clock now, UTC nanoseconds.
    pub(crate) wall_nanos: &'a dyn Fn() -> u64,
    /// Records the pending frame-counter lead episode as a step window
    /// (`(wall, newest frame sequence)`; the process one:
    /// `wal_clock_step::record_pending_counter_lead`), so a lead the tick
    /// writer has not sampled (a writer stalled during it) is a window
    /// before the verdict reads them (2026-11-23, PR24a).
    pub(crate) record_pending_lead: &'a dyn Fn(u64, u64),
}

/// [`hour_in_flight_verdict`] over this process's live state: the applied
/// watermark, the after-close depth marks (depth tables only), the rescue
/// floors, the newest frame sequence and the wall clock. Cold, O(bounded
/// tables).
#[must_use]
pub(crate) fn process_in_flight_verdict(table: &str, span: HourFrameSpan) -> InFlightVerdict {
    process_in_flight_verdict_on(
        &ProcessInFlightState {
            watermark: crate::wal_applied_watermark::applied_watermark(),
            deferred: crate::wal_deferred_depth::deferred_depth(),
            clock_window: &crate::wal_clock_step::clock_step_windows,
            retire_clock_window: &crate::wal_clock_step::retire_clock_step_window_if_settled,
            last_frame_seq: &crate::ws_frame_spill::current_frame_seq,
            wall_nanos: &crate::wal_applied_watermark::wall_nanos,
            record_pending_lead: &crate::wal_clock_step::record_pending_counter_lead,
        },
        table,
        span,
    )
}

/// [`process_in_flight_verdict`] over `state`. Cold, O(bounded tables).
///
/// ⚠ CHANGED 2026-11-23 (PR24a): (1) it records the pending frame-counter
/// lead episode before it reads the step windows, so the verdict itself
/// turns a lead into a window even when the tick writer did not sample it;
/// (2) it reads the sink's acknowledged high-water mark capped at the wall
/// (`acked_high.min(wall)`), in the verdict and in the window settlement
/// alike. A frame sequence the counter minted ahead of the wall maps to no
/// receipt hour, so an acknowledgement past the wall proves nothing about
/// hours the wall has not reached. The cap is monotone: it can only hold
/// more and only delay a window's retirement. The STORED watermark is not
/// capped (it seeds the frame counter at the next boot, and lowering that
/// seed could mint `capture_seq` values already in the DEDUP key).
#[must_use]
pub(crate) fn process_in_flight_verdict_on(
    state: &ProcessInFlightState<'_>,
    table: &str,
    span: HourFrameSpan,
) -> InFlightVerdict {
    let wall = (state.wall_nanos)();
    let last_frame_seq = (state.last_frame_seq)();
    (state.record_pending_lead)(wall, last_frame_seq);
    let watermark = state.watermark;
    let applied = watermark.snapshot();
    let sink = sink_for_table(table);
    let is_depth_table = DEPTH_TABLES.contains(&table);
    let acked_high = match sink {
        AppliedSink::Depth => applied.hwm_depth,
        AppliedSink::Ticks => applied.hwm_ticks,
    }
    .min(wall);
    let mut clock_step = (state.clock_window)();
    // Take ONE `DeferredDepth` snapshot and share it between clock-step window
    // settlement and the table verdict (halves RAM & lock/scan cost when both
    // paths need deferred-depth marks).
    let deferred_snap =
        (is_depth_table || clock_step.is_recorded()).then(|| state.deferred.snapshot());
    // PR AA finding 2 recheck: a step window that holds nothing on its way
    // for either sink is dropped (and the drop persisted), so a window from
    // a step long ago does not keep judging later hours against all of it.
    // ⚠ CHANGED 2026-11-16: each window is judged and retired on its own
    // (at most `MAX_STEP_WINDOWS`), so a new step never keeps an old,
    // settled one alive.
    if clock_step.is_recorded() {
        let sink_inputs = |sink: AppliedSink, deferred| InFlightInputs {
            wal_bound: watermark.is_bound(),
            applied: &applied,
            deferred,
            rescue_floor_lowest: watermark.rescue_floor_lowest(sink),
            acked_high: match sink {
                AppliedSink::Depth => applied.hwm_depth,
                AppliedSink::Ticks => applied.hwm_ticks,
            }
            .min(wall),
            last_frame_seq: 0,
            wall_nanos: 0,
            clock_step: crate::wal_clock_step::StepWindows::EMPTY,
        };
        let ticks_inputs = sink_inputs(AppliedSink::Ticks, None);
        let depth_inputs = sink_inputs(AppliedSink::Depth, deferred_snap.as_ref());
        let mut retired = false;
        for window in clock_step.iter() {
            let settled = clock_step_window_settled(window, &ticks_inputs, &depth_inputs);
            retired |= (state.retire_clock_window)(window, settled);
        }
        if retired {
            clock_step = (state.clock_window)();
        }
    }
    let inputs = InFlightInputs {
        wal_bound: watermark.is_bound(),
        applied: &applied,
        deferred: is_depth_table.then_some(deferred_snap.as_ref()).flatten(),
        rescue_floor_lowest: watermark.rescue_floor_lowest(sink),
        acked_high,
        last_frame_seq,
        wall_nanos: wall,
        clock_step,
    };
    hour_in_flight_verdict(span, &inputs)
}

/// How the archiver reads in-flight state; the process reader in production,
/// a scripted one in tests.
pub(crate) type InFlightReader = Arc<dyn Fn(&str, HourFrameSpan) -> InFlightVerdict + Send + Sync>;

/// A partition copied to S3 and verified, waiting for its drop.
#[derive(Debug)]
pub(crate) struct CopiedPartition {
    /// The verify-before-drop type state.
    pub(crate) proof: VerifiedArchive,
    /// Where the bytes live in S3.
    pub(crate) s3_key: String,
    /// Whether THIS run uploaded the object (only then may a mismatch delete
    /// it).
    pub(crate) uploaded_this_run: bool,
    /// `count()` and `max(ts)` read right after the export.
    pub(crate) verified_tally: Option<RangeTally>,
}

/// The archiver's I/O, so the snapshot protocol can be driven by a scripted
/// fake in tests (call order, waits, failures) and by
/// [`super::PartitionArchiver`] in production.
pub(crate) trait ArchiveIo {
    /// What holds the old-hour writers out while it lives.
    type Hold: Send;

    /// One `wal_tables()` read.
    fn read_wal_rows(&mut self) -> impl Future<Output = Result<Vec<WalTableRow>>> + Send;

    /// The archiver side of the quiesce lock, waiting at most `wait`.
    fn hold_old_hour_writers(
        &mut self,
        wait: Duration,
    ) -> impl Future<Output = Option<Self::Hold>> + Send;

    /// The in-flight state of `table`'s hour spanning `span`, now.
    fn in_flight_now(&mut self, table: &str, span: HourFrameSpan) -> InFlightVerdict;

    /// Waits `duration` between WAL reads.
    fn pause_for(&mut self, duration: Duration) -> impl Future<Output = ()> + Send;

    /// Export, checksummed upload, verify and the acknowledged `verified`
    /// audit row. `None` after a recorded failure (partition kept).
    fn copy_and_verify(
        &mut self,
        table: &str,
        partition: &str,
        start: &str,
        end: &str,
        summary: &mut ArchiveRunSummary,
    ) -> impl Future<Output = Option<CopiedPartition>> + Send;

    /// Records that a DROP of `table`'s `partition` may follow, with its size
    /// (PR AA review finding 11). Called BEFORE the last-moment recount,
    /// never between the recount and the DROP: the recount is the proof the
    /// partition still matches its S3 copy, and nothing slow may run after
    /// it (review of the finding-11 fix, 2026-11-09).
    fn note_drop_intent(&mut self, table: &str, partition: &str)
    -> impl Future<Output = ()> + Send;

    /// `count()` and `max(ts)` over the partition range now.
    fn recount_range(
        &mut self,
        table: &str,
        start: &str,
        end: &str,
    ) -> impl Future<Output = Option<RangeTally>> + Send;

    /// Deletes an S3 object this run uploaded.
    fn delete_own_upload(&mut self, key: &str) -> impl Future<Output = Result<()>> + Send;

    /// Records one kept partition (counter, audit row, coded error).
    fn note_failure(
        &mut self,
        table: &str,
        partition: &str,
        outcome: ArchiveOutcome,
        detail: &str,
        summary: &mut ArchiveRunSummary,
    );

    /// Commits the durable `verified` audit row and (when applicable) the
    /// Brutex amend record AFTER the pre-drop recount proves the partition
    /// unchanged and BEFORE `drop_verified` (Wave-33 Attacker 2 C1).
    ///
    /// Returning `false` means commit failed (and the implementation already
    /// recorded the failure); the caller MUST withhold the drop and MUST NOT
    /// delete the S3 object (an already-emitted audit or amend record may
    /// reference its key).
    fn commit_verified_records(
        &mut self,
        _table: &str,
        _partition: &str,
        _copied: &CopiedPartition,
        _summary: &mut ArchiveRunSummary,
    ) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// Whether `table` has applied every row accepted so far, asked by an
    /// UNQUIESCED caller after the records of the copy are committed and just
    /// before the last recount (2026-12-24 audit): a recount sees applied
    /// rows only, so a row accepted during that commit was dropped with the
    /// partition. The default suits callers no writer runs beside.
    fn wal_applied_before_drop(
        &mut self,
        _table: &str,
        _partition: &str,
    ) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// The DROP, with its audit row and counters.
    fn drop_verified(
        &mut self,
        copied: CopiedPartition,
        summary: &mut ArchiveRunSummary,
    ) -> impl Future<Output = ()> + Send;
}

/// The per-run settings of the snapshot gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotGate {
    /// Longest wait for the quiesce lock.
    pub(crate) quiesce_wait: Duration,
    /// Polls allowed per snapshot wait.
    pub(crate) snapshot_polls: u32,
}

impl SnapshotGate {
    /// From `[partition_retention]` (`archive_quiesce_wait_secs`,
    /// `archive_wal_snapshot_wait_secs`). Pure, O(1).
    #[must_use]
    pub(crate) fn from_config(cfg: &tickvault_common::config::PartitionRetentionConfig) -> Self {
        Self {
            quiesce_wait: Duration::from_secs(cfg.archive_quiesce_wait_secs),
            snapshot_polls: snapshot_polls_for(cfg.archive_wal_snapshot_wait_secs),
        }
    }
}

/// Failed `wal_tables()` reads one snapshot wait may repeat, in all
/// (2026-12-24 audit): one busy moment of QuestDB used to end a wait of up to
/// 300 s at once and skip the table for the run. Each retry waits one
/// [`SNAPSHOT_POLL`] and one request, so a wait holding the quiesce lock grows
/// by about a minute at most.
const SNAPSHOT_PROBE_RETRIES: u32 = 2;

/// Repeats of the pre-drop recount while the quiesce lock is held, when it
/// got no answer (2026-12-24 audit).
const PRE_DROP_RECOUNT_RETRIES: u32 = 2;

/// `wal_tables()`, repeated after a failed read while `retries` lasts.
async fn read_wal_rows_retried<I: ArchiveIo>(
    io: &mut I,
    retries: &mut u32,
) -> Option<Vec<WalTableRow>> {
    loop {
        match io.read_wal_rows().await {
            Ok(rows) => return Some(rows),
            Err(_) if *retries > 0 => {
                *retries -= 1;
                io.pause_for(SNAPSHOT_POLL).await;
            }
            Err(_) => return None,
        }
    }
}

/// Reads `table`'s `sequencerTxn` NOW and waits until `writerTxn` reaches
/// it, at most `polls` pauses of [`SNAPSHOT_POLL`]. Returns the last verdict
/// (`Reached` on success). The target is read once, at the call, so a
/// caller holding the quiesce lock gets a target taken under the lock (after
/// a failed first read, a later one: never earlier than the call).
// TEST-EXEMPT: covered by test_snapshot_timeout_keeps_and_blocks_the_table_with_bounded_polls
pub(crate) async fn wait_for_snapshot<I: ArchiveIo>(
    io: &mut I,
    table: &str,
    polls: u32,
) -> WalSnapshotVerdict {
    let mut probe_retries = SNAPSHOT_PROBE_RETRIES;
    let Some(rows) = read_wal_rows_retried(io, &mut probe_retries).await else {
        return WalSnapshotVerdict::ProbeFailed;
    };
    // Wave-28 DB-C2 / Wave-30: if `partition_archive_audit` turned
    // WAL-suspended, refuse fail-closed (both pre-export and pre-drop) so
    // Step 4's verified receipt cannot vanish into a suspended audit WAL.
    if super::wal_apply_verdict(&rows, super::PARTITION_ARCHIVE_AUDIT_TABLE)
        == super::WalApplyVerdict::Suspended
    {
        return WalSnapshotVerdict::AuditSuspended;
    }
    let target = match snapshot_target(&rows, table) {
        Ok(target) => target,
        Err(refusal) => return refusal,
    };
    let mut verdict = wal_snapshot_verdict(&rows, table, target);
    let mut used: u32 = 0;
    loop {
        match verdict {
            WalSnapshotVerdict::Behind { .. } if used < polls => {}
            other => {
                // PR AA step 6 (AA-6): how long this wait took, local
                // `/metrics` only.
                #[allow(clippy::cast_precision_loss)]
                // APPROVED: a poll count times 2 s, far below 2^53
                let waited = (u64::from(used) * SNAPSHOT_POLL_SECS) as f64;
                metrics::gauge!(super::WAL_SNAPSHOT_WAIT_GAUGE).set(waited);
                return other;
            }
        }
        io.pause_for(SNAPSHOT_POLL).await;
        used = used.saturating_add(1);
        verdict = match read_wal_rows_retried(io, &mut probe_retries).await {
            Some(rows)
                if super::wal_apply_verdict(&rows, super::PARTITION_ARCHIVE_AUDIT_TABLE)
                    == super::WalApplyVerdict::Suspended =>
            {
                WalSnapshotVerdict::AuditSuspended
            }
            Some(rows) => wal_snapshot_verdict(&rows, table, target),
            None => WalSnapshotVerdict::ProbeFailed,
        };
    }
}

/// Archives one hour-path partition through the snapshot protocol (see the
/// module docs). Every refusal keeps the partition.
// TEST-EXEMPT: covered by test_happy_path_drops_once_with_the_writers_held_out
pub(crate) async fn archive_with_snapshot_gate<I: ArchiveIo>(
    io: &mut I,
    table: &'static str,
    partition: &str,
    gate: SnapshotGate,
    summary: &mut ArchiveRunSummary,
) -> PartitionStep {
    let (Some((start, end)), Some(span)) = (
        partition_range_bounds(partition),
        hour_frame_seq_span(partition),
    ) else {
        io.note_failure(
            table,
            partition,
            ArchiveOutcome::ExportFailed,
            "unparseable partition name (no time range or frame span)",
            summary,
        );
        return PartitionStep::Done;
    };

    // 1. Pre-wait, WITHOUT the lock: only to shorten the locked wait later.
    let pre = wait_for_snapshot(io, table, snapshot_polls_or_one(gate)).await;
    if !matches!(pre, WalSnapshotVerdict::Reached { .. }) {
        note_snapshot_refused(table, partition, "pre_wait", pre);
        return PartitionStep::WalNotAppliedBeforeExport;
    }

    // 2. Hold every writer that can post into an old hour.
    let Some(hold) = io.hold_old_hour_writers(gate.quiesce_wait).await else {
        note_quiesce_busy(table, partition, gate.quiesce_wait, summary);
        return PartitionStep::QuiesceBusy;
    };

    // 3. Nothing of the hour may still be on its way to QuestDB.
    let in_flight = io.in_flight_now(table, span);
    if in_flight != InFlightVerdict::Clear {
        note_in_flight(table, partition, "pre_export", in_flight, summary);
        return PartitionStep::Held;
    }

    // 4. The snapshot, read UNDER the lock: every transaction that can hold
    //    a row of this hour exists now, so reaching it proves them applied.
    let snapshot = wait_for_snapshot(io, table, gate.snapshot_polls).await;
    if !matches!(snapshot, WalSnapshotVerdict::Reached { .. }) {
        note_snapshot_refused(table, partition, "snapshot", snapshot);
        return PartitionStep::WalNotAppliedBeforeExport;
    }

    // 5. Export, upload, verify, audit (unchanged).
    let Some(copied) = io
        .copy_and_verify(table, partition, &start, &end, summary)
        .await
    else {
        return PartitionStep::Done;
    };

    // 6. A fresh snapshot and the in-flight state again, then the recount
    //    and the drop. A refusal here keeps the partition AND the S3 object:
    //    the object is a correct copy of what was applied at the export, and
    //    the next run reuses it or writes a content-addressed sidecar.
    let before_drop = wait_for_snapshot(io, table, gate.snapshot_polls).await;
    if !matches!(before_drop, WalSnapshotVerdict::Reached { .. }) {
        metrics::counter!("tv_partition_drop_withheld_total").increment(1);
        note_snapshot_refused(table, partition, "pre_drop", before_drop);
        return PartitionStep::WalNotAppliedBeforeDrop;
    }
    let in_flight = io.in_flight_now(table, span);
    if in_flight != InFlightVerdict::Clear {
        metrics::counter!("tv_partition_drop_withheld_total").increment(1);
        note_in_flight(table, partition, "pre_drop", in_flight, summary);
        return PartitionStep::Done;
    }
    let step =
        recheck_and_drop_inner(io, table, partition, &start, &end, copied, summary, false).await;
    drop(hold);
    step
}

/// The pre-wait gets at least one poll even when the configured snapshot
/// wait is 0, so a table one transaction behind does not fail before the
/// locked wait is even tried. Pure, O(1).
const fn snapshot_polls_or_one(gate: SnapshotGate) -> u32 {
    if gate.snapshot_polls == 0 {
        1
    } else {
        gate.snapshot_polls
    }
}

/// The last-moment recount and the DROP for UNQUIESCED callers (`process_one`,
/// `quarantine_copy`): runs a pre-commit recount (deleting own upload when it
/// disagrees, before audit/amend), commits verified audit & Brutex amend records,
/// then runs a second post-commit recount immediately before DROP (withholding
/// DROP WITHOUT deleting the already-referenced S3 upload on mismatch).
// TEST-EXEMPT: covered by test_pre_drop_recount_mismatch_keeps_and_deletes_own_upload
pub(crate) async fn recheck_and_drop<I: ArchiveIo>(
    io: &mut I,
    table: &str,
    partition: &str,
    start: &str,
    end: &str,
    copied: CopiedPartition,
    summary: &mut ArchiveRunSummary,
) -> PartitionStep {
    recheck_and_drop_inner(io, table, partition, start, end, copied, summary, true).await
}

#[allow(clippy::too_many_arguments)] // APPROVED: cold archive-drop helper sharing pre-commit + optional post-commit recount across quiesced/unquiesced gates
async fn recheck_and_drop_inner<I: ArchiveIo>(
    io: &mut I,
    table: &str,
    partition: &str,
    start: &str,
    end: &str,
    copied: CopiedPartition,
    summary: &mut ArchiveRunSummary,
    recheck_after_commit: bool,
) -> PartitionStep {
    // Review of the finding-11 fix (2026-11-09): the drop-tally size listing
    // runs HERE, before the recount, so the recount stays the last query
    // before the DROP. Recording a partition the recount then keeps is
    // harmless: it is still listed, so the session reading counts it from
    // the listing.
    io.note_drop_intent(table, partition).await;
    let mut recheck = io.recount_range(table, start, end).await;
    if !recheck_after_commit {
        // Quiesced callers only: no writer can post into this hour while the
        // lock is held, so asking again loses nothing. An unquiesced caller
        // (`process_one`) asks once, because a row acknowledged but not yet
        // applied after its WAL check would be invisible to a later recount.
        let mut retries = PRE_DROP_RECOUNT_RETRIES;
        while recheck.is_none() && retries > 0 {
            retries -= 1;
            io.pause_for(SNAPSHOT_POLL).await;
            recheck = io.recount_range(table, start, end).await;
        }
    }
    match recheck {
        Some(ref now)
            if Some(now) == copied.verified_tally.as_ref() && now.rows == copied.proof.rows => {}
        other => {
            let verified_max = copied
                .verified_tally
                .as_ref()
                .and_then(|t| t.max_ts.clone())
                .unwrap_or_default();
            metrics::counter!("tv_partition_drop_withheld_total").increment(1);
            let detail = match other {
                Some(now) => {
                    // Only a recount that DISAGREES makes the copy stale.
                    let object = stale_object_outcome(io, table, partition, &copied).await;
                    // The object before the timestamps: the stored detail is
                    // cut at 300 characters, and the key must survive.
                    format!(
                        "partition CHANGED between verify and drop, KEPT and re-exported next \
                         run: verified {} rows, now {}; {object}; max ts '{verified_max}' -> \
                         '{}'",
                        copied.proof.rows,
                        now.rows,
                        now.max_ts.unwrap_or_default()
                    )
                }
                // No answer says nothing about the copy, so the object stays
                // for the next run to reuse (2026-12-24 audit: it was deleted
                // here, although the partition may not have changed at all).
                None => format!(
                    "pre-drop recount UNAVAILABLE (verified {} rows) — cannot prove the \
                     partition is unchanged, so the drop is withheld and retried next run; \
                     the S3 object is kept: {}",
                    copied.proof.rows, copied.s3_key
                ),
            };
            io.note_failure(
                table,
                partition,
                ArchiveOutcome::CountMismatch,
                &detail,
                summary,
            );
            return PartitionStep::Done;
        }
    }
    // Wave-33 Attacker 2 C1: commit verified audit row and Brutex amend record
    // ONLY AFTER the pre-drop recount proves the partition unchanged (and while
    // the quiesce lock is held on snapshot-gate tables), and BEFORE DROP. If
    // commit fails, withhold the drop and NEVER call `delete_own_upload`: once
    // an audit or amend record may reference `copied.s3_key`, the object must
    // remain durable in S3.
    if !io
        .commit_verified_records(table, partition, &copied, summary)
        .await
    {
        metrics::counter!("tv_partition_drop_withheld_total").increment(1);
        return PartitionStep::Done;
    }
    if recheck_after_commit {
        // 2026-12-24 audit: proven applied BEFORE the recount below, so a row
        // accepted while the records were committing is either counted by it
        // or keeps the partition. The S3 object stays: the records name it.
        if !io.wal_applied_before_drop(table, partition).await {
            metrics::counter!("tv_partition_drop_withheld_total").increment(1);
            return PartitionStep::WalNotAppliedBeforeDrop;
        }
        // Wave-33 Reviewer 3 #3: for unquiesced tables (`process_one`), re-verify
        // `count()` and `max(ts)` immediately AFTER `commit_verified_records` and
        // BEFORE `drop_verified` so an unquiesced write landing during audit/amend
        // commit cannot be silently dropped. Because an audit or amend record now
        // references `copied.s3_key`, a mismatch or unavailable recount here
        // withholds DROP and MUST NOT call `io.delete_own_upload(...)` (C1).
        let post_commit_recheck = io.recount_range(table, start, end).await;
        match post_commit_recheck {
            Some(ref now)
                if Some(now) == copied.verified_tally.as_ref() && now.rows == copied.proof.rows => {
            }
            other => {
                let verified_max = copied
                    .verified_tally
                    .as_ref()
                    .and_then(|t| t.max_ts.clone())
                    .unwrap_or_default();
                let detail = match other {
                    Some(now) => format!(
                        "partition CHANGED during verified-record commit (before drop): verified {} \
                         rows (max ts '{verified_max}'), now {} rows (max ts '{}') — a writer \
                         touched this partition while audit/amend records were committing. The \
                         partition is KEPT, the already-referenced S3 object is preserved, and it \
                         is re-exported next run",
                        copied.proof.rows,
                        now.rows,
                        now.max_ts.unwrap_or_default()
                    ),
                    None => format!(
                        "post-commit pre-drop recount UNAVAILABLE (verified {} rows) — cannot prove \
                         the partition stayed unchanged during audit/amend commit, so the drop is \
                         withheld, the S3 object is preserved, and it is retried next run",
                        copied.proof.rows
                    ),
                };
                metrics::counter!("tv_partition_drop_withheld_total").increment(1);
                io.note_failure(
                    table,
                    partition,
                    ArchiveOutcome::CountMismatch,
                    &detail,
                    summary,
                );
                return PartitionStep::Done;
            }
        }
    }
    io.drop_verified(copied, summary).await;
    PartitionStep::Done
}

/// Removes the now stale object THIS run uploaded and says what really
/// happened to it, for the permanent audit row (2026-12-24 audit: the row
/// said "removed" before the delete was tried, and on prod the box role has no
/// delete permission, so the object stays). An object an earlier run wrote is
/// never touched.
async fn stale_object_outcome<I: ArchiveIo>(
    io: &mut I,
    table: &str,
    partition: &str,
    copied: &CopiedPartition,
) -> String {
    let key = copied.s3_key.as_str();
    if !copied.uploaded_this_run {
        return format!("stale S3 object left in place (an earlier run wrote it): {key}");
    }
    match io.delete_own_upload(key).await {
        Ok(()) => format!("stale S3 object removed: {key}"),
        Err(err) => {
            warn!(
                table,
                partition,
                s3_key = %key,
                error = %format!("{err:#}"),
                "could not remove the stale archive object after a pre-drop mismatch — it \
                 stays under this key, and the next run stores the full copy beside it under \
                 a content-addressed key"
            );
            format!("stale S3 object LEFT in place (delete refused): {key}")
        }
    }
}

/// Counts and logs a snapshot wait that did not reach its target. The
/// partition is kept and (by the caller's step) the table is skipped for the
/// rest of the run.
fn note_snapshot_refused(
    table: &str,
    partition: &str,
    stage: &'static str,
    verdict: WalSnapshotVerdict,
) {
    metrics::counter!(
        "tv_partition_archive_skipped_total",
        "reason" => "wal_not_applied",
        "cause" => verdict.as_str(),
        "stage" => stage
    )
    .increment(1);
    match verdict {
        WalSnapshotVerdict::Behind { writer_txn, target } => {
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                partition,
                stage,
                writer_txn,
                target,
                "partition archive: QuestDB did not apply the WAL snapshot inside the wait — \
                 partition KEPT and the table skipped this run; the next run retries"
            );
        }
        WalSnapshotVerdict::Suspended => {
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                partition,
                stage,
                "partition archive: table is WAL-SUSPENDED — partition KEPT and the table \
                 skipped (see WAL-SUSPEND-01)"
            );
        }
        WalSnapshotVerdict::AuditSuspended => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                audit_table = super::PARTITION_ARCHIVE_AUDIT_TABLE,
                partition,
                stage,
                "partition archive: partition_archive_audit WAL is SUSPENDED mid-run — \
                 partition KEPT so verified receipt cannot vanish in a suspended WAL"
            );
        }
        WalSnapshotVerdict::Reached { .. }
        | WalSnapshotVerdict::NotReported
        | WalSnapshotVerdict::TxnUnreadable
        | WalSnapshotVerdict::ProbeFailed => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                partition,
                stage,
                cause = verdict.as_str(),
                "partition archive: wal_tables() does not let the WAL snapshot be proven \
                 applied — partition KEPT and the table skipped this run (fail-closed)"
            );
        }
    }
}

/// Counts a partition kept because the quiesce lock could not be taken in
/// time (an old-hour writer is busy). Not a failure: a later pass archives it.
fn note_quiesce_busy(
    table: &str,
    partition: &str,
    waited: Duration,
    summary: &mut ArchiveRunSummary,
) {
    summary.held_quiesce_busy = summary.held_quiesce_busy.saturating_add(1);
    count_quiesce_busy_held(1);
    info!(
        table,
        partition,
        waited_secs = waited.as_secs(),
        "partition archive: a replay or the after-close depth pass is writing old hours — \
         partition KEPT for a later pass (not a failure)"
    );
}

/// Adds `n` to `tv_partition_archive_skipped_total{reason="quiesce_busy"}`.
/// The one place its labels are written. Local `/metrics` only. O(1).
// TEST-EXEMPT: covered by test_quiesce_timeout_keeps_the_partition_and_exports_nothing
pub(crate) fn count_quiesce_busy_held(n: u64) {
    metrics::counter!(
        "tv_partition_archive_skipped_total",
        "reason" => "quiesce_busy",
        "cause" => "writers_busy",
        "stage" => "pre_snapshot"
    )
    .increment(n);
}

/// Counts and logs an hour held because some of its rows may still be on
/// their way to QuestDB. Deferred-depth holds go on the existing
/// `deferred_depth_pass` series and `held_deferred_depth` (the daily leg and
/// the pressure leg read them as "stand aside").
fn note_in_flight(
    table: &str,
    partition: &str,
    stage: &'static str,
    verdict: InFlightVerdict,
    summary: &mut ArchiveRunSummary,
) {
    if verdict == InFlightVerdict::DeferredDepth {
        note_depth_partition_held(summary);
        info!(
            table,
            partition,
            stage,
            "partition archive: the after-close depth pass still has rows of this hour to \
             write back — partition KEPT until they are in (not a failure)"
        );
        return;
    }
    summary.held_in_flight = summary.held_in_flight.saturating_add(1);
    metrics::counter!(
        "tv_partition_archive_skipped_total",
        "reason" => "in_flight",
        "cause" => verdict.as_str(),
        "stage" => stage
    )
    .increment(1);
    match verdict {
        InFlightVerdict::ClockAhead
        | InFlightVerdict::ClockStepped
        | InFlightVerdict::WalNotBound => {
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                partition,
                stage,
                cause = verdict.as_str(),
                "partition archive: frame sequences cannot be mapped to this hour (no WAL \
                 bound, or the clock stepped back) — partition KEPT (fail-closed)"
            );
        }
        InFlightVerdict::Clear
        | InFlightVerdict::DeferredDepth
        | InFlightVerdict::Unapplied
        | InFlightVerdict::RescueFloor
        | InFlightVerdict::NotAcked
        | InFlightVerdict::SpillPending => {
            info!(
                table,
                partition,
                stage,
                cause = verdict.as_str(),
                "partition archive: rows of this hour may still be on their way to QuestDB — \
                 partition KEPT for a later pass"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_quiesce::ArchiveQuiesce;
    use crate::wal_applied_watermark::AppliedWatermark;
    use crate::wal_deferred_depth::{DeferredDepth, ShedDepth};

    const SEC: u64 = NANOS_PER_SEC;
    const DEPTH: &str = "market_depth";
    const PARTITION: &str = "2026-11-07T10";

    fn row(name: &str, suspended: bool, writer: Option<i64>, seq: Option<i64>) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended,
            writer_txn: writer,
            sequencer_txn: seq,
            error_tag: None,
            error_message: None,
        }
    }

    // ---- wal_snapshot_verdict / snapshot_target ------------------------

    #[test]
    fn test_wal_snapshot_verdict_truth_table() {
        let rows = [
            row("lagging", false, Some(5), Some(9)),
            row("equal", false, Some(9), Some(9)),
            row("above", false, Some(12), Some(15)),
            row("suspended", true, Some(9), Some(9)),
            row("no_writer", false, None, Some(9)),
            row("no_seq", false, Some(9), None),
        ];
        assert_eq!(
            wal_snapshot_verdict(&rows, "lagging", 9),
            WalSnapshotVerdict::Behind {
                writer_txn: 5,
                target: 9
            }
        );
        assert_eq!(
            wal_snapshot_verdict(&rows, "equal", 9),
            WalSnapshotVerdict::Reached {
                writer_txn: 9,
                target: 9
            }
        );
        // Later commits (sequencerTxn 15) do not matter once the writer has
        // passed the snapshot target.
        assert_eq!(
            wal_snapshot_verdict(&rows, "above", 10),
            WalSnapshotVerdict::Reached {
                writer_txn: 12,
                target: 10
            }
        );
        assert_eq!(
            wal_snapshot_verdict(&rows, "suspended", 9),
            WalSnapshotVerdict::Suspended
        );
        assert_eq!(
            wal_snapshot_verdict(&rows, "no_writer", 9),
            WalSnapshotVerdict::TxnUnreadable
        );
        assert_eq!(
            wal_snapshot_verdict(&rows, "no_seq", 9),
            WalSnapshotVerdict::TxnUnreadable
        );
        assert_eq!(
            wal_snapshot_verdict(&rows, "absent", 9),
            WalSnapshotVerdict::NotReported
        );

        assert_eq!(snapshot_target(&rows, "lagging"), Ok(9));
        assert_eq!(snapshot_target(&rows, "above"), Ok(15));
        assert_eq!(
            snapshot_target(&rows, "suspended"),
            Err(WalSnapshotVerdict::Suspended)
        );
        assert_eq!(
            snapshot_target(&rows, "no_writer"),
            Err(WalSnapshotVerdict::TxnUnreadable)
        );
        assert_eq!(
            snapshot_target(&rows, "absent"),
            Err(WalSnapshotVerdict::NotReported)
        );
    }

    #[test]
    fn test_wal_snapshot_verdict_labels_are_stable_and_distinct() {
        let all = [
            WalSnapshotVerdict::Reached {
                writer_txn: 0,
                target: 0,
            },
            WalSnapshotVerdict::Behind {
                writer_txn: 0,
                target: 0,
            },
            WalSnapshotVerdict::Suspended,
            WalSnapshotVerdict::AuditSuspended,
            WalSnapshotVerdict::NotReported,
            WalSnapshotVerdict::TxnUnreadable,
            WalSnapshotVerdict::ProbeFailed,
        ];
        let labels: Vec<&str> = all.iter().map(|v| v.as_str()).collect();
        assert_eq!(
            labels,
            [
                "reached",
                "snapshot_timeout",
                "suspended",
                "audit_suspended",
                "not_reported",
                "txn_unreadable",
                "probe_failed"
            ]
        );
    }

    #[test]
    fn test_snapshot_polls_for_rounds_up() {
        assert_eq!(snapshot_polls_for(0), 0);
        assert_eq!(snapshot_polls_for(1), 1);
        assert_eq!(snapshot_polls_for(2), 1);
        assert_eq!(snapshot_polls_for(3), 2);
        assert_eq!(snapshot_polls_for(300), 150);
        assert_eq!(snapshot_polls_for(u64::MAX), u32::MAX);
        let cfg = tickvault_common::config::PartitionRetentionConfig::default();
        let gate = SnapshotGate::from_config(&cfg);
        assert_eq!(gate.quiesce_wait, Duration::from_secs(120));
        assert_eq!(gate.snapshot_polls, 150);
    }

    // ---- hour_frame_seq_span -------------------------------------------

    fn span_of(start_utc: u64, end_utc: u64) -> HourFrameSpan {
        HourFrameSpan {
            lo: start_utc * SEC - REPLAY_REORDER_SLACK_SEQ,
            hi: end_utc * SEC + RECEIPT_SLOP_NANOS + REPLAY_REORDER_SLACK_SEQ,
        }
    }

    /// The UTC epochs below were computed with `date -u -d`, not with the
    /// chrono call under test.
    #[test]
    fn test_hour_frame_seq_span_maps_ist_hours_to_utc_frame_sequences() {
        // 10:00 IST = 04:30 UTC.
        assert_eq!(
            hour_frame_seq_span("2026-11-07T10"),
            Some(span_of(1_794_025_800, 1_794_029_400))
        );
        // IST midnight: 2026-11-07T00 IST = 2026-11-06 18:30 UTC.
        assert_eq!(
            hour_frame_seq_span("2026-11-07T00"),
            Some(span_of(1_793_989_800, 1_793_993_400))
        );
        // Across UTC midnight: 05:00 IST = 23:30 UTC the day before, ending
        // 00:30 UTC.
        assert_eq!(
            hour_frame_seq_span("2026-11-07T05"),
            Some(span_of(1_794_007_800, 1_794_011_400))
        );
        // Month rollover: the hour ends at 2026-12-01T00 IST.
        assert_eq!(
            hour_frame_seq_span("2026-11-30T23"),
            Some(span_of(1_796_059_800, 1_796_063_400))
        );
        // A day partition spans the whole IST day.
        assert_eq!(
            hour_frame_seq_span("2026-11-07"),
            Some(span_of(1_793_989_800, 1_793_989_800 + 86_400))
        );
    }

    #[test]
    fn test_hour_frame_seq_span_refuses_garbage_and_pre_epoch() {
        assert_eq!(hour_frame_seq_span(""), None);
        assert_eq!(hour_frame_seq_span("2026-11-07T24"), None);
        assert_eq!(hour_frame_seq_span("not-a-date"), None);
        // 1970-01-01T00 IST starts before the Unix epoch in UTC.
        assert_eq!(hour_frame_seq_span("1970-01-01T00"), None);
    }

    #[test]
    fn test_snapshot_gate_tables_are_the_depth_tables_only() {
        assert!(snapshot_gate_table("market_depth"));
        assert!(snapshot_gate_table("market_depth_book"));
        for table in [
            "ticks",
            "tick_quotes",
            "feed_aux_packets",
            "candles_1m",
            "order_audit",
        ] {
            assert!(!snapshot_gate_table(table), "{table} keeps the exact gate");
        }
        assert_eq!(sink_for_table("market_depth"), AppliedSink::Depth);
        assert_eq!(sink_for_table("market_depth_book"), AppliedSink::Depth);
        assert_eq!(sink_for_table("ticks"), AppliedSink::Ticks);
    }

    // ---- hour_in_flight_verdict ----------------------------------------

    fn clear_inputs(applied: &AppliedSnapshot, span: HourFrameSpan) -> InFlightInputs<'_> {
        InFlightInputs {
            wal_bound: true,
            applied,
            deferred: None,
            rescue_floor_lowest: u64::MAX,
            acked_high: span.hi + REPLAY_REORDER_SLACK_SEQ + 1,
            last_frame_seq: span.hi + 3_600 * SEC,
            wall_nanos: span.hi + 3_600 * SEC,
            clock_step: crate::wal_clock_step::StepWindows::EMPTY,
        }
    }

    fn the_span() -> HourFrameSpan {
        hour_frame_seq_span(PARTITION).expect("span")
    }

    #[test]
    fn test_in_flight_clear_when_nothing_is_on_its_way() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        assert_eq!(
            hour_in_flight_verdict(span, &clear_inputs(&applied, span)),
            InFlightVerdict::Clear
        );
    }

    #[test]
    fn test_in_flight_holds_an_hour_with_after_close_depth_marks() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        let marks = DeferredDepth::new_for_tests();
        // A frame in the middle of the hour was shed under load.
        marks.note_shed(span.lo + 1_800 * SEC, ShedDepth::Inline);
        let snapshot = marks.snapshot();
        let inputs = InFlightInputs {
            deferred: Some(&snapshot),
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::DeferredDepth
        );
        // A mark a day later does not hold this hour.
        let later = DeferredDepth::new_for_tests();
        later.note_shed(span.hi + 86_400 * SEC, ShedDepth::Inline);
        let later_snapshot = later.snapshot();
        let inputs = InFlightInputs {
            deferred: Some(&later_snapshot),
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::Clear
        );
    }

    #[test]
    fn test_in_flight_holds_when_no_wal_is_bound() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        let inputs = InFlightInputs {
            wal_bound: false,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::WalNotBound
        );
    }

    #[test]
    fn test_in_flight_holds_an_hour_with_unapplied_frames() {
        let span = the_span();
        let watermark = AppliedWatermark::new_for_tests();
        watermark.note_unapplied(span.lo + 600 * SEC);
        let applied = watermark.snapshot();
        assert_eq!(
            hour_in_flight_verdict(span, &clear_inputs(&applied, span)),
            InFlightVerdict::Unapplied
        );
    }

    #[test]
    fn test_in_flight_holds_while_a_rescue_batch_can_carry_the_hour() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        for floor in [span.lo, span.hi, 1] {
            let inputs = InFlightInputs {
                rescue_floor_lowest: floor,
                ..clear_inputs(&applied, span)
            };
            assert_eq!(
                hour_in_flight_verdict(span, &inputs),
                InFlightVerdict::RescueFloor,
                "floor {floor}"
            );
        }
        // A floor after the hour does not hold it.
        let inputs = InFlightInputs {
            rescue_floor_lowest: span.hi + 1,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::Clear
        );
        // The watermark accessor reports the lowest held floor.
        let watermark = AppliedWatermark::new_for_tests();
        assert_eq!(watermark.rescue_floor_lowest(AppliedSink::Depth), u64::MAX);
        let floor = watermark.hold_rescue_floor(AppliedSink::Depth, 700, 900);
        assert!(floor.is_some());
        assert_eq!(watermark.rescue_floor_lowest(AppliedSink::Depth), 700);
        assert_eq!(watermark.rescue_floor_lowest(AppliedSink::Ticks), u64::MAX);
        assert!(!watermark.is_bound(), "a test instance is never bound");
    }

    #[test]
    fn test_in_flight_holds_until_the_sink_acks_past_the_hour_and_its_slack() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        for acked in [0, span.lo, span.hi, span.hi + REPLAY_REORDER_SLACK_SEQ] {
            let inputs = InFlightInputs {
                acked_high: acked,
                ..clear_inputs(&applied, span)
            };
            assert_eq!(
                hour_in_flight_verdict(span, &inputs),
                InFlightVerdict::NotAcked,
                "acked {acked}"
            );
        }
        let inputs = InFlightInputs {
            acked_high: span.hi + REPLAY_REORDER_SLACK_SEQ + 1,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::Clear
        );
    }

    #[test]
    fn test_in_flight_holds_when_the_clock_stepped_back() {
        let applied = AppliedSnapshot::default();
        let span = the_span();
        let base = clear_inputs(&applied, span);
        let inputs = InFlightInputs {
            last_frame_seq: base.wall_nanos + CLOCK_AHEAD_LIMIT_NANOS + 1,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::ClockAhead
        );
        let inputs = InFlightInputs {
            last_frame_seq: base.wall_nanos + CLOCK_AHEAD_LIMIT_NANOS,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::Clear
        );
    }

    /// PR AA review finding 2. A 600 s step back at 11:05 IST: rows land in
    /// hour 10 with frame sequences of about 11:05, so a mark on them is
    /// outside hour 10's span. Every frame check reads clear (acked past the
    /// span, no ranges, counter not ahead of the wall); only the recorded
    /// step holds the hour. UTC epochs computed with `date -u -d`.
    #[test]
    fn test_in_flight_holds_an_hour_near_a_backward_clock_step() {
        let applied = AppliedSnapshot::default();
        let span = hour_frame_seq_span("2026-11-07T10").expect("span");
        // 2026-11-07 11:05:00 IST = 05:35:00 UTC.
        let step_at = 1_794_029_700 * SEC;
        let window = crate::wal_clock_step::step_window(step_at - 30 * SEC, step_at, 600 * SEC);
        let stepped = InFlightInputs {
            clock_step: window.into(),
            ..clear_inputs(&applied, span)
        };
        assert!(stepped.last_frame_seq <= stepped.wall_nanos);
        assert_eq!(
            hour_in_flight_verdict(span, &stepped),
            InFlightVerdict::ClockStepped
        );
        // The same inputs with no step recorded read clear.
        assert_eq!(
            hour_in_flight_verdict(span, &clear_inputs(&applied, span)),
            InFlightVerdict::Clear
        );
        // An hour the window does not reach is not held for it.
        let far = hour_frame_seq_span("2026-11-07T08").expect("span");
        let far_inputs = InFlightInputs {
            clock_step: window.into(),
            ..clear_inputs(&applied, far)
        };
        assert_eq!(
            hour_in_flight_verdict(far, &far_inputs),
            InFlightVerdict::Clear
        );
    }

    /// PR AA review finding 2. A 600 s step forward at 11:59:45 IST: frame
    /// sequences jump to about 12:09:45 while receipts stay in hour 11 until
    /// the anchor refresh, so hour 11 is held.
    #[test]
    fn test_in_flight_holds_an_hour_near_a_forward_clock_step() {
        let applied = AppliedSnapshot::default();
        let span = hour_frame_seq_span("2026-11-07T11").expect("span");
        // 2026-11-07 11:59:45 IST = 06:29:45 UTC.
        let step_at = 1_794_032_985 * SEC;
        let inputs = InFlightInputs {
            clock_step: crate::wal_clock_step::step_window(step_at - 30 * SEC, step_at, 600 * SEC)
                .into(),
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::ClockStepped
        );
    }

    /// Recheck of finding 2: the step hold ends once nothing of the window
    /// is on its way (acknowledged past it, unmarked), and a mark anywhere in
    /// the window keeps it, although the mark lies outside the hour's own
    /// span. A 600 s step back at 11:05 IST.
    #[test]
    fn test_in_flight_step_hold_follows_the_frames_of_the_window() {
        let span = hour_frame_seq_span("2026-11-07T10").expect("span");
        // 2026-11-07 11:05:00 IST = 05:35:00 UTC.
        let step_at = 1_794_029_700 * SEC;
        let window = crate::wal_clock_step::step_window(step_at - 30 * SEC, step_at, 600 * SEC)
            .expect("a step");
        let past_window = window.1 + REPLAY_REORDER_SLACK_SEQ + 1;
        let applied = AppliedSnapshot::default();
        let settled = InFlightInputs {
            clock_step: Some(window).into(),
            acked_high: past_window,
            last_frame_seq: past_window,
            wall_nanos: past_window,
            ..clear_inputs(&applied, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &settled),
            InFlightVerdict::Clear,
            "nothing of the window is on its way"
        );
        // A row of hour 10 shed with a sequence of about 11:05.
        let watermark = AppliedWatermark::new_for_tests();
        watermark.note_unapplied_range(step_at - 5 * SEC, step_at);
        let marked = watermark.snapshot();
        let held = InFlightInputs {
            applied: &marked,
            ..settled
        };
        assert_eq!(
            hour_in_flight_verdict(span, &held),
            InFlightVerdict::ClockStepped
        );
        // The mark is outside the hour's own span: without the step it reads
        // clear, which is the defect.
        let unstepped = InFlightInputs {
            clock_step: crate::wal_clock_step::StepWindows::EMPTY,
            applied: &marked,
            ..settled
        };
        assert_eq!(
            hour_in_flight_verdict(span, &unstepped),
            InFlightVerdict::Clear
        );
    }

    /// Regression: recheck of PR AA finding 2 (2026-11-08). A forward step
    /// of 600 s 10 s after the last anchor refresh (11:59:40 IST), seen by a
    /// refresh that ran 60 s late (a busy ring starves the timer arm). Rows
    /// received 11:59:50 to 12:00:00 are in hour 11 with sequences of about
    /// 12:10. The window used to start at `new - S - 30 s` = 12:00:10, past
    /// hour 11's span, so a mark on those rows read clear. It now starts at
    /// the previous anchor.
    #[test]
    fn test_regression_late_refresh_forward_step_holds_the_hour_it_began_in() {
        let span = hour_frame_seq_span("2026-11-07T11").expect("span");
        // 2026-11-07 11:59:40 IST = 06:29:40 UTC.
        let old_anchor = 1_794_032_980 * SEC;
        let new_anchor = old_anchor + 60 * SEC + 600 * SEC;
        let window = crate::wal_clock_step::step_window(old_anchor, new_anchor, 600 * SEC);
        let past_window = window.expect("a step").1 + REPLAY_REORDER_SLACK_SEQ + 1;
        // Rows received at 11:59:55 IST carry sequences of 12:09:55 IST.
        let watermark = AppliedWatermark::new_for_tests();
        let shed_seq = old_anchor + 15 * SEC + 600 * SEC;
        watermark.note_unapplied_range(shed_seq, shed_seq + SEC);
        let marked = watermark.snapshot();
        let inputs = InFlightInputs {
            applied: &marked,
            clock_step: window.into(),
            acked_high: past_window,
            last_frame_seq: past_window,
            wall_nanos: past_window,
            ..clear_inputs(&marked, span)
        };
        assert_eq!(
            hour_in_flight_verdict(span, &inputs),
            InFlightVerdict::ClockStepped
        );
        // The window seen from the new anchor alone misses the hour.
        let seen_only = InFlightInputs {
            clock_step: crate::wal_clock_step::step_window(new_anchor, new_anchor, 600 * SEC)
                .into(),
            ..inputs
        };
        assert_eq!(
            hour_in_flight_verdict(span, &seen_only),
            InFlightVerdict::Clear
        );
    }

    #[test]
    fn test_clock_step_window_settled_needs_both_sinks_clear() {
        let window = (1_000 * SEC, 2_000 * SEC);
        let past = window.1 + REPLAY_REORDER_SLACK_SEQ + 1;
        let applied = AppliedSnapshot::default();
        let span = HourFrameSpan {
            lo: window.0,
            hi: window.1,
        };
        let clear = InFlightInputs {
            acked_high: past,
            ..clear_inputs(&applied, span)
        };
        assert!(clock_step_window_settled(window, &clear, &clear));
        let behind = InFlightInputs {
            acked_high: window.1,
            ..clear_inputs(&applied, span)
        };
        assert!(
            !clock_step_window_settled(window, &clear, &behind),
            "depth behind"
        );
        assert!(
            !clock_step_window_settled(window, &behind, &clear),
            "ticks behind"
        );
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(window.0 + 10 * SEC, ShedDepth::Inline);
        let snapshot = marks.snapshot();
        let marked = InFlightInputs {
            deferred: Some(&snapshot),
            ..clear
        };
        assert!(
            !clock_step_window_settled(window, &clear, &marked),
            "a depth mark"
        );
        let unbound = InFlightInputs {
            wal_bound: false,
            ..clear
        };
        assert!(!clock_step_window_settled(window, &unbound, &clear));
    }

    #[test]
    fn test_in_flight_labels_are_stable_and_distinct() {
        let all = [
            InFlightVerdict::Clear,
            InFlightVerdict::DeferredDepth,
            InFlightVerdict::WalNotBound,
            InFlightVerdict::Unapplied,
            InFlightVerdict::RescueFloor,
            InFlightVerdict::NotAcked,
            InFlightVerdict::ClockAhead,
            InFlightVerdict::ClockStepped,
            InFlightVerdict::SpillPending,
        ];
        let mut labels: Vec<&str> = all.iter().map(|v| v.as_str()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), all.len());
    }

    fn ist(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .and_then(|date| date.and_hms_opt(h, min, s))
            .expect("valid IST instant")
    }

    /// PR AA review finding 12: the depth hours no ack can clear before the
    /// next session, on a normal day, a Muhurat day, after midnight, and at
    /// the 09:00 switch; never a tick-sink table, a malformed name, or with
    /// an untrusted clock.
    #[test]
    fn test_last_depth_arrival_ist_and_depth_hour_cannot_clear_tonight_boundaries() {
        let cannot = |table: &str, p: &str, now, muhurat, trusted| {
            depth_hour_cannot_clear_tonight(table, p, now, muhurat, None, trusted)
        };
        // Winter date (2026-11-09): MCX persist end = 23:59:00 IST (already graced by
        // MCX_ARRIVAL_GRACE_SECS; no double grace). T14..T22 CAN clear tonight; T23 (ends 24:00)
        // cannot clear tonight so drain_hold never wedges on winter nights (RT2 #1).
        let winter_evening = ist(2026, 11, 9, 18, 30, 0);
        assert_eq!(
            last_depth_arrival_ist(winter_evening, false, None),
            ist(2026, 11, 9, 23, 59, 0)
        );
        for hour in 14..=22 {
            let p = format!("2026-11-09T{hour:02}");
            assert!(
                !cannot(DEPTH, &p, winter_evening, false, true),
                "winter evening hour {p} must stay counted for drain_hold"
            );
            assert!(
                !cannot("market_depth_book", &p, winter_evening, false, true),
                "winter evening book hour {p} must stay counted for drain_hold"
            );
        }
        assert!(
            cannot(DEPTH, "2026-11-09T23", winter_evening, false, true),
            "winter T23 depth hour cannot clear under 23:59 graced end and must be excluded"
        );
        assert!(
            cannot(
                "market_depth_book",
                "2026-11-09T23",
                winter_evening,
                false,
                true
            ),
            "winter T23 depth book hour cannot clear under 23:59 graced end and must be excluded"
        );
        assert!(cannot(DEPTH, "2026-11-10T00", winter_evening, false, true));

        // US-DST summer date (2026-07-15): MCX persist end = 23:34:00 IST (already graced).
        // Evening MCX hours T14..T22 CAN clear tonight; T23 (ends 24:00) cannot.
        let summer_evening = ist(2026, 7, 15, 18, 30, 0);
        assert_eq!(
            last_depth_arrival_ist(summer_evening, false, None),
            ist(2026, 7, 15, 23, 34, 0)
        );
        for hour in 14..=22 {
            let p = format!("2026-07-15T{hour:02}");
            assert!(
                !cannot(DEPTH, &p, summer_evening, false, true),
                "summer evening hour {p} must stay counted for drain_hold"
            );
        }
        assert!(cannot(DEPTH, "2026-07-15T23", summer_evening, false, true));
        assert!(cannot(
            "market_depth_book",
            "2026-07-15T23",
            summer_evening,
            false,
            true
        ));
        assert!(!cannot(DEPTH, "2026-07-14T23", summer_evening, false, true));
        // Tick-sink tables keep counting (their sink can still ack).
        assert!(!cannot(
            "tick_quotes",
            "2026-07-15T23",
            summer_evening,
            false,
            true
        ));
        assert!(!cannot(
            "ticks",
            "2026-07-15T23",
            summer_evening,
            false,
            true
        ));
        // Untrusted clock or a malformed name: counted.
        assert!(!cannot(
            DEPTH,
            "2026-07-15T23",
            summer_evening,
            false,
            false
        ));
        assert!(!cannot(DEPTH, "2026-07-15X23", summer_evening, false, true));
        // Muhurat active flag keeps at least MCX graced persist end (23:34 summer > 19:34 Muhurat).
        assert_eq!(
            last_depth_arrival_ist(summer_evening, true, None),
            ist(2026, 7, 15, 23, 34, 0)
        );
        // After midnight before 09:00: session day is yesterday (2026-07-15 summer).
        let summer_night = ist(2026, 7, 16, 2, 0, 0);
        assert_eq!(
            last_depth_arrival_ist(summer_night, false, None),
            ist(2026, 7, 15, 23, 34, 0)
        );
        assert_eq!(
            last_depth_arrival_ist(summer_night, false, Some(false)),
            ist(2026, 7, 15, 23, 34, 0)
        );
        assert_eq!(
            last_depth_arrival_ist(summer_night, true, Some(true)),
            ist(2026, 7, 15, 23, 34, 0)
        );
        assert!(depth_hour_cannot_clear_tonight(
            DEPTH,
            "2026-07-15T23",
            summer_night,
            false,
            Some(false),
            true
        ));
        assert!(!depth_hour_cannot_clear_tonight(
            DEPTH,
            "2026-07-15T22",
            summer_night,
            false,
            Some(false),
            true
        ));
        // After midnight before 09:00 on a winter night (2026-11-10 02:00 -> session 2026-11-09):
        // T23 IS excluded (`true`) while T22 stays copyable (`false`).
        let winter_night = ist(2026, 11, 10, 2, 0, 0);
        assert_eq!(
            last_depth_arrival_ist(winter_night, false, Some(false)),
            ist(2026, 11, 9, 23, 59, 0)
        );
        assert!(depth_hour_cannot_clear_tonight(
            DEPTH,
            "2026-11-09T23",
            winter_night,
            false,
            Some(false),
            true
        ));
        assert!(!depth_hour_cannot_clear_tonight(
            DEPTH,
            "2026-11-09T22",
            winter_night,
            false,
            Some(false),
            true
        ));
        // At 09:00 the session day moves to today (2026-07-16).
        let before_open = ist(2026, 7, 16, 8, 59, 59);
        let at_open = ist(2026, 7, 16, 9, 0, 0);
        assert!(cannot(DEPTH, "2026-07-15T23", before_open, false, true));
        assert!(!cannot(DEPTH, "2026-07-15T23", at_open, false, true));
        assert_eq!(
            last_depth_arrival_ist(at_open, false, None),
            ist(2026, 7, 16, 23, 34, 0)
        );
    }

    #[test]
    fn test_last_depth_arrival_ist_with_mcx_enabled_and_disabled() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("valid summer date");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 11, 9).expect("valid winter date");

        // MCX enabled: 23:34 IST summer / 23:59 IST winter (no double ARRIVAL_GRACE_TAIL_SECS).
        assert_eq!(
            last_depth_arrival_ist_with_mcx(summer, true),
            23 * 3_600 + 34 * 60
        );
        assert_eq!(
            last_depth_arrival_ist_with_mcx(winter, true),
            23 * 3_600 + 59 * 60
        );

        // MCX disabled: NSE 15:45 + ARRIVAL_GRACE_TAIL_SECS (4 min) = 15:49 IST on both seasons.
        let nse_graced_end = i64::from(
            tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
                + tickvault_common::constants::ARRIVAL_GRACE_TAIL_SECS,
        );
        assert_eq!(nse_graced_end, 15 * 3_600 + 49 * 60);
        assert_eq!(
            last_depth_arrival_ist_with_mcx(summer, false),
            nse_graced_end
        );
        assert_eq!(
            last_depth_arrival_ist_with_mcx(winter, false),
            nse_graced_end
        );
    }

    proptest::proptest! {
        /// PR AA review finding 12: the exclusion is exactly "the highest ack
        /// any depth row can still carry reads NotAcked at the gate", so it
        /// can never leave out an hour the gate could clear tonight.
        #[test]
        fn proptest_cannot_clear_tonight_agrees_with_the_gate(
            day in 1_u32..=28,
            hour in 0_u32..=23,
            now_day_offset in 0_i64..=1,
            now_secs in 0_i64..86_400,
            muhurat in proptest::bool::ANY,
            yesterday in proptest::option::of(proptest::bool::ANY),
        ) {
            let partition = format!("2026-02-{day:02}T{hour:02}");
            let now = ist(2026, 2, day, 0, 0, 0)
                + chrono::TimeDelta::days(now_day_offset)
                + chrono::TimeDelta::seconds(now_secs);
            let span = hour_frame_seq_span(&partition).expect("span");
            let last = last_depth_arrival_ist(now, muhurat, yesterday);
            let last_utc = u64::try_from(
                last.and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS),
            )
            .expect("after epoch")
                * NANOS_PER_SEC;
            let highest_ack = last_utc + RECEIPT_SLOP_NANOS;
            let applied = AppliedSnapshot::default();
            let inputs = InFlightInputs {
                acked_high: highest_ack,
                last_frame_seq: highest_ack.max(span.hi) + 3_600 * SEC,
                wall_nanos: highest_ack.max(span.hi) + 3_600 * SEC,
                ..clear_inputs(&applied, span)
            };
            let gate_holds = hour_in_flight_verdict(span, &inputs) == InFlightVerdict::NotAcked;
            proptest::prop_assert_eq!(
                depth_hour_cannot_clear_tonight(DEPTH, &partition, now, muhurat, yesterday, true),
                gate_holds
            );
        }
    }

    /// A fresh temp directory for a test-owned watermark (never the global).
    fn reader_test_dir(tag: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tv-pifv-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    // ---- separate step windows (2026-11-16) ------------------------------

    /// Inputs where only the acknowledgement can hold: nothing unapplied,
    /// no rescue floor, the clock not ahead.
    fn ack_only_inputs(
        applied: &AppliedSnapshot,
        acked_high: u64,
        clock_step: crate::wal_clock_step::StepWindows,
    ) -> InFlightInputs<'_> {
        InFlightInputs {
            wal_bound: true,
            applied,
            deferred: None,
            rescue_floor_lowest: u64::MAX,
            acked_high,
            last_frame_seq: 0,
            wall_nanos: u64::MAX / 2,
            clock_step,
        }
    }

    fn hour_span_at(lo: u64) -> HourFrameSpan {
        HourFrameSpan {
            lo,
            hi: lo + 3_600 * SEC,
        }
    }

    /// Regression: 16 Nov 2026 live. A step on 12 Nov and one on 16 Nov were
    /// one union, so every hour between (13 Nov 09..15) was held as
    /// `clock_stepped`. Two steps 4 days apart now hold only the hours that
    /// overlap each. Bites: with the windows folded into one hull (the old
    /// union), the hour between reads `ClockStepped`.
    #[test]
    fn test_regression_two_steps_days_apart_hold_only_the_hours_overlapping_each() {
        use crate::wal_clock_step::{ClockStepLog, StepWindows};
        let day = 86_400 * SEC;
        let first = 1_794_480_080 * SEC; // 12 Nov 2026 16:11 IST
        let second = first + 4 * day; // 16 Nov 2026 16:11 IST
        let log = ClockStepLog::new();
        log.note(first, first, 1_760_000_000);
        log.note(second, second, 1_105_000_000);
        let windows = log.windows();
        assert_eq!(windows.len(), 2, "{windows:?}");
        let applied = AppliedSnapshot::default();
        // An hour on 13 Nov, acknowledged past its own end but not past the
        // newest step.
        let between = hour_span_at(first + day - 7 * 3_600 * SEC);
        let acked = between.hi + REPLAY_REORDER_SLACK_SEQ + 1;
        assert_eq!(
            hour_in_flight_verdict(between, &ack_only_inputs(&applied, acked, windows)),
            InFlightVerdict::Clear,
            "an hour between the two steps is not held for them"
        );
        let hull = windows.iter().fold(None::<(u64, u64)>, |acc, (lo, hi)| {
            Some(acc.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))))
        });
        assert_eq!(
            hour_in_flight_verdict(between, &ack_only_inputs(&applied, acked, hull.into())),
            InFlightVerdict::ClockStepped,
            "the old union held it"
        );
        // The hour the second step lies in, acknowledged past its own span
        // but not past that step's window, is held.
        let near = hour_span_at(second - 3_600 * SEC + 10 * SEC);
        let acked_near = near.hi + REPLAY_REORDER_SLACK_SEQ + 1;
        assert_eq!(
            hour_in_flight_verdict(near, &ack_only_inputs(&applied, acked_near, windows)),
            InFlightVerdict::ClockStepped
        );
        let _: StepWindows = windows;
    }

    /// Regression: 16 Nov 2026 live, point 2. A window carried over from the
    /// last process retires once it reads settled even while a newer step's
    /// window does not. With one union the new step merged into the carried
    /// window, and the union could settle only once both did, so a carried
    /// 12 Nov step lived on through every later step. Bites: with the
    /// windows folded into one union, the carried window never retires here.
    #[test]
    fn test_regression_a_carried_window_retires_once_settled_while_a_newer_one_stays() {
        use crate::wal_clock_step::ClockStepLog;
        let day = 86_400 * SEC;
        let old_at = 1_794_480_080 * SEC;
        let new_at = old_at + 4 * day;
        let dir = reader_test_dir("carried-retire");
        let earlier = ClockStepLog::new();
        earlier.bind(&dir, old_at);
        earlier.note(old_at, old_at, 1_760_000_000);
        earlier.persist_if_dirty();
        let log = ClockStepLog::new();
        log.bind(&dir, new_at - 10 * SEC);
        let carried = log.windows().iter().next().expect("carried over");
        log.note(new_at, new_at, 1_105_000_000);
        assert_eq!(log.windows().len(), 2);

        let wm = AppliedWatermark::new_for_tests();
        let wm_dir = reader_test_dir("carried-retire-wm");
        wm.bind(&wm_dir);
        // Both sinks acknowledged past the carried window, not the new one.
        let past_carried = carried.1 + REPLAY_REORDER_SLACK_SEQ + 1;
        wm.note_ticks_acked(past_carried);
        wm.note_depth_acked(past_carried);
        let marks = DeferredDepth::new_for_tests();
        let log_window = || log.windows();
        let log_retire = |w: (u64, u64), s: bool| log.retire_if_settled(w, s);
        let at_wall = || new_at + 3_600 * SEC;
        let no_lead = || 0;
        let verdict = process_in_flight_verdict_on(
            &ProcessInFlightState {
                watermark: &wm,
                deferred: &marks,
                clock_window: &log_window,
                retire_clock_window: &log_retire,
                last_frame_seq: &no_lead,
                wall_nanos: &at_wall,
                record_pending_lead: &|_, _| {},
            },
            DEPTH,
            hour_span_at(old_at - 3_600 * SEC + 20 * SEC),
        );
        assert_eq!(verdict, InFlightVerdict::Clear);
        let left: Vec<_> = log.windows().iter().collect();
        assert_eq!(left.len(), 1, "the carried window retired: {left:?}");
        assert!(left[0].0 > carried.1, "the newer window stays");
        // The drop is persisted: a restart carries only the newer window.
        log.persist_if_dirty();
        let restarted = ClockStepLog::new();
        restarted.bind(&dir, new_at + day);
        assert_eq!(restarted.windows().iter().collect::<Vec<_>>(), left);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wm_dir);
    }

    /// Regression: 17 Nov 2026 live. The old one-window union of 12 to 16
    /// Nov (1,257 buckets) loaded as one window and never retired: the
    /// applied watermark read every range of 128 buckets or wider as
    /// unapplied, so the window never settled and every hour inside it read
    /// `ClockStepped` (51 partitions held) over a clean state. Bites: with
    /// the old wide-range rule the window is not settled and the hour reads
    /// `ClockStepped`.
    #[test]
    fn test_regression_a_four_day_step_window_over_a_clean_state_settles_and_retires() {
        use crate::wal_clock_step::StepWindows;
        let window = (1_794_480_050_881_500_204_u64, 1_794_825_737_596_131_328_u64);
        let wm = AppliedWatermark::new_for_tests();
        let wm_dir = reader_test_dir("four-day-window");
        wm.bind(&wm_dir);
        let past = window.1 + REPLAY_REORDER_SLACK_SEQ + 1;
        wm.note_ticks_acked(past);
        wm.note_depth_acked(past);
        let marks = DeferredDepth::new_for_tests();
        let retired = std::cell::Cell::new(false);
        let settled_seen = std::cell::Cell::new(None);
        let windows = || {
            if retired.get() {
                StepWindows::EMPTY
            } else {
                StepWindows::from(Some(window))
            }
        };
        let retire = |w: (u64, u64), settled: bool| {
            assert_eq!(w, window);
            settled_seen.set(Some(settled));
            if settled {
                retired.set(true);
            }
            settled
        };
        let at_wall = || past + 3_600 * SEC;
        let no_lead = || 0;
        let hour = hour_span_at(window.0 + 86_400 * SEC);
        let state = ProcessInFlightState {
            watermark: &wm,
            deferred: &marks,
            clock_window: &windows,
            retire_clock_window: &retire,
            last_frame_seq: &no_lead,
            wall_nanos: &at_wall,
            record_pending_lead: &|_, _| {},
        };
        assert_eq!(
            process_in_flight_verdict_on(&state, DEPTH, hour),
            InFlightVerdict::Clear
        );
        assert_eq!(settled_seen.get(), Some(true), "the window read settled");
        assert!(retired.get(), "and retired");

        // Judged directly against the window (before it retired): clear.
        let applied = wm.snapshot();
        let inputs = ack_only_inputs(&applied, past, StepWindows::from(Some(window)));
        assert_eq!(
            hour_in_flight_verdict(hour, &inputs),
            InFlightVerdict::Clear
        );
        // One unapplied mark anywhere inside the window still holds the hour.
        wm.note_unapplied(window.0 + 3 * 86_400 * SEC);
        let marked = wm.snapshot();
        let inputs = ack_only_inputs(&marked, past, StepWindows::from(Some(window)));
        assert_eq!(
            hour_in_flight_verdict(hour, &inputs),
            InFlightVerdict::ClockStepped
        );
        let _ = std::fs::remove_dir_all(&wm_dir);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        /// 2026-11-16: the hours the separate windows hold are a SUPERSET of
        /// the hours any true step window reaches (each true window is
        /// inside a recorded one, so never less is held) and a SUBSET of the
        /// hours the old single union held. Steps up to 20 (past the cap of
        /// 8), spread over 10 days; the acknowledgement is the holding check.
        #[test]
        fn proptest_separate_windows_hold_a_superset_of_true_steps_and_a_subset_of_the_union(
            steps in proptest::collection::vec((0_u64..864_000, 2_u64..900), 1..20),
            hours in proptest::collection::vec(0_u64..240, 1..12),
            ack_secs in 0_u64..864_000,
        ) {
            use crate::wal_clock_step::{step_window, ClockStepLog, StepWindows};
            let base = 1_794_000_000 * SEC;
            let log = ClockStepLog::new();
            let mut truth = Vec::new();
            for (at, mag) in &steps {
                let at = base + at * SEC;
                log.note(at, at, mag * SEC);
                truth.push(step_window(at, at, mag * SEC).expect("a step"));
            }
            let windows = log.windows();
            proptest::prop_assert!(windows.len() <= crate::wal_clock_step::MAX_STEP_WINDOWS);
            let hull = truth.iter().fold((u64::MAX, 0), |(a, b), &(lo, hi)| (a.min(lo), b.max(hi)));
            for &(lo, hi) in &truth {
                proptest::prop_assert!(
                    windows.iter().any(|(n_lo, n_hi)| n_lo <= lo && hi <= n_hi),
                    "true window {:?} not inside {:?}", (lo, hi), windows
                );
            }
            for (lo, hi) in windows.iter() {
                proptest::prop_assert!(hull.0 <= lo && hi <= hull.1);
            }
            let applied = AppliedSnapshot::default();
            let acked = base + ack_secs * SEC;
            let stepped = |span: HourFrameSpan, w: StepWindows| {
                hour_in_flight_verdict(span, &ack_only_inputs(&applied, acked, w))
                    == InFlightVerdict::ClockStepped
            };
            for h in hours {
                let span = hour_span_at(base + h * 3_600 * SEC);
                let by_truth = truth.iter().any(|&t| stepped(span, Some(t).into()));
                let by_new = stepped(span, windows);
                let by_union = stepped(span, Some(hull).into());
                proptest::prop_assert!(!by_truth || by_new, "a true step's hour is held");
                proptest::prop_assert!(!by_new || by_union, "never more than the union");
            }
        }
    }

    /// The process reader over test-owned state reads each input it is
    /// given (PR AA review finding 9): unbound, unacked, the right sink's
    /// ack and rescue floor, the after-close marks on depth tables only,
    /// the clock lead, and the step window with its retire.
    #[test]
    fn test_process_in_flight_verdict_on_reads_each_process_input() {
        use crate::wal_clock_step::ClockStepLog;
        const TICKS: &str = "ticks";
        const BOOK: &str = "market_depth_book";
        let span = the_span();
        let past_span = span.hi + REPLAY_REORDER_SLACK_SEQ + 1;
        let wall = span.hi + 3_600 * SEC;
        let no_window = || crate::wal_clock_step::StepWindows::EMPTY;
        let no_retire = |_w: (u64, u64), _s: bool| false;
        let at_wall = || wall;
        let verdict_with =
            |wm: &AppliedWatermark, marks: &DeferredDepth, last: &dyn Fn() -> u64, table: &str| {
                process_in_flight_verdict_on(
                    &ProcessInFlightState {
                        watermark: wm,
                        deferred: marks,
                        clock_window: &no_window,
                        retire_clock_window: &no_retire,
                        last_frame_seq: last,
                        wall_nanos: &at_wall,
                        record_pending_lead: &|_, _| {},
                    },
                    table,
                    span,
                )
            };
        let marks = DeferredDepth::new_for_tests();

        // 1. Unbound: nothing can be proven, for either sink.
        let unbound = AppliedWatermark::new_for_tests();
        assert_eq!(
            verdict_with(&unbound, &marks, &at_wall, DEPTH),
            InFlightVerdict::WalNotBound
        );
        assert_eq!(
            verdict_with(&unbound, &marks, &at_wall, TICKS),
            InFlightVerdict::WalNotBound
        );

        // 2. Bound, nothing acked.
        let dir = reader_test_dir("acks");
        let wm = AppliedWatermark::new_for_tests();
        wm.bind(&dir);
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, DEPTH),
            InFlightVerdict::NotAcked
        );
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, TICKS),
            InFlightVerdict::NotAcked
        );

        // 3. Each table reads its own sink's acknowledgement.
        wm.note_depth_acked(past_span);
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, DEPTH),
            InFlightVerdict::Clear
        );
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, TICKS),
            InFlightVerdict::NotAcked
        );
        wm.note_ticks_acked(past_span);
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, TICKS),
            InFlightVerdict::Clear
        );

        // 4. A depth rescue floor holds depth tables only.
        let floor = wm
            .hold_rescue_floor(AppliedSink::Depth, span.lo, span.hi)
            .expect("free slot");
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, DEPTH),
            InFlightVerdict::RescueFloor
        );
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, TICKS),
            InFlightVerdict::Clear
        );
        wm.release_rescue_floor(floor);
        assert_eq!(
            verdict_with(&wm, &marks, &at_wall, DEPTH),
            InFlightVerdict::Clear
        );

        // 5. After-close marks hold the depth tables, never a tick table.
        let shed = DeferredDepth::new_for_tests();
        shed.note_shed(span.lo + SEC, ShedDepth::Inline);
        assert_eq!(
            verdict_with(&wm, &shed, &at_wall, DEPTH),
            InFlightVerdict::DeferredDepth
        );
        assert_eq!(
            verdict_with(&wm, &shed, &at_wall, BOOK),
            InFlightVerdict::DeferredDepth
        );
        assert_eq!(
            verdict_with(&wm, &shed, &at_wall, TICKS),
            InFlightVerdict::Clear
        );

        // 6. The frame counter ahead of the wall clock.
        let ahead = || wall + CLOCK_AHEAD_LIMIT_NANOS + 1;
        assert_eq!(
            verdict_with(&wm, &marks, &ahead, DEPTH),
            InFlightVerdict::ClockAhead
        );
        assert_eq!(
            verdict_with(&wm, &marks, &ahead, TICKS),
            InFlightVerdict::ClockAhead
        );

        // 7. A step window reaching the hour: held while its frames are not
        //    acked (and kept), then retired once both sinks pass it.
        let log = ClockStepLog::new();
        log.note(span.hi, span.hi, 10 * SEC);
        let window = log.windows().iter().next().expect("window recorded");
        assert!(window.1 > past_span + REPLAY_REORDER_SLACK_SEQ);
        let log_window = || log.windows();
        let log_retire = |w: (u64, u64), s: bool| log.retire_if_settled(w, s);
        let stepped = |wm: &AppliedWatermark| {
            process_in_flight_verdict_on(
                &ProcessInFlightState {
                    watermark: wm,
                    deferred: &marks,
                    clock_window: &log_window,
                    retire_clock_window: &log_retire,
                    last_frame_seq: &at_wall,
                    wall_nanos: &at_wall,
                    record_pending_lead: &|_, _| {},
                },
                DEPTH,
                span,
            )
        };
        assert_eq!(stepped(&wm), InFlightVerdict::ClockStepped);
        assert_eq!(
            log.windows(),
            Some(window).into(),
            "not settled, so not retired"
        );
        let past_window = window.1 + REPLAY_REORDER_SLACK_SEQ + 1;
        wm.note_depth_acked(past_window);
        wm.note_ticks_acked(past_window);
        assert_eq!(stepped(&wm), InFlightVerdict::Clear);
        assert!(
            !log.windows().is_recorded(),
            "settled, so retired and re-read"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The production reader passes the process globals, never a fresh
    /// instance (PR AA review finding 9; source scan, bite-tested below).
    #[test]
    fn test_process_in_flight_verdict_wrapper_passes_the_process_globals() {
        let source = include_str!("snapshot_gate.rs");
        let production = source
            .split("\n#[cfg(test)]\n")
            .next()
            .expect("production part");
        let wrapper = wrapper_body(production).expect("wrapper found");
        assert!(wrapper_reads_the_globals(wrapper), "{wrapper}");
        // Bite: the same scan refuses a wrapper that builds its own state.
        let doctored = wrapper.replace(
            "crate::wal_applied_watermark::applied_watermark()",
            "&crate::wal_applied_watermark::AppliedWatermark::new()",
        );
        assert_ne!(doctored, wrapper);
        assert!(!wrapper_reads_the_globals(&doctored));
        // Regression: 2026-11-09 — review of finding 9. Bite: a wrapper that
        // swaps the two `fn() -> u64` closures still compiles and names each
        // path once; the field scan refuses it.
        let swapped = wrapper
            .replace(
                "last_frame_seq: &crate::ws_frame_spill::current_frame_seq,",
                "last_frame_seq: &crate::wal_applied_watermark::wall_nanos,@",
            )
            .replace(
                "wall_nanos: &crate::wal_applied_watermark::wall_nanos,",
                "wall_nanos: &crate::ws_frame_spill::current_frame_seq,",
            )
            .replace('@', "");
        assert_ne!(swapped, wrapper);
        assert!(!wrapper_reads_the_globals(&swapped), "{swapped}");
    }

    /// 2026-11-23 (PR24a): the verdict records the pending frame-counter
    /// lead BEFORE it reads the step windows, so a lead the tick writer never
    /// sampled holds the hour. A 0.6 s lead (below the 1 s step floor)
    /// begun inside the hour, acknowledged past the hour but not past the
    /// lead window. Bites: with the recorder a no-op the verdict reads
    /// `Clear`; with the windows read first the order check fails.
    #[test]
    fn test_process_in_flight_verdict_on_calls_record_pending_lead_before_clock_window() {
        use crate::wal_clock_step::ClockStepLog;
        let span = the_span();
        let wall = span.hi + 3_600 * SEC;
        let lead_seq = wall + 600_000_000;
        let since = span.lo + 10 * SEC;
        let dir = reader_test_dir("pending-lead");
        let wm = AppliedWatermark::new_for_tests();
        wm.bind(&dir);
        let past_span = span.hi + REPLAY_REORDER_SLACK_SEQ + 1;
        wm.note_ticks_acked(past_span);
        wm.note_depth_acked(past_span);
        let marks = DeferredDepth::new_for_tests();
        let at_wall = || wall;
        let last = || lead_seq;
        let run = |record: &dyn Fn(u64, u64), log: &ClockStepLog| {
            let recorded = std::cell::Cell::new(false);
            let record_and_note = |w: u64, s: u64| {
                assert_eq!(
                    (w, s),
                    (wall, lead_seq),
                    "wall and sequence read once, passed on"
                );
                record(w, s);
                recorded.set(true);
            };
            let windows = || {
                assert!(
                    recorded.get(),
                    "the lead is recorded before the windows are read"
                );
                log.windows()
            };
            let retire = |w: (u64, u64), s: bool| log.retire_if_settled(w, s);
            process_in_flight_verdict_on(
                &ProcessInFlightState {
                    watermark: &wm,
                    deferred: &marks,
                    clock_window: &windows,
                    retire_clock_window: &retire,
                    last_frame_seq: &last,
                    wall_nanos: &at_wall,
                    record_pending_lead: &record_and_note,
                },
                "ticks",
                span,
            )
        };
        // The recorder turns the pending episode into a window: held.
        let log = ClockStepLog::new();
        let record = |w: u64, s: u64| {
            assert!(
                !log.record_pending_lead(since, w, s),
                "still ahead, not ended"
            );
        };
        assert_eq!(run(&record, &log), InFlightVerdict::ClockStepped);
        assert!(log.windows().is_recorded());
        // Bite: no recorder, no window, the hour reads clear.
        let bare = ClockStepLog::new();
        assert_eq!(run(&|_, _| {}, &bare), InFlightVerdict::Clear);
        // Source scan: the production body records before it reads windows.
        let source = include_str!("snapshot_gate.rs");
        let start = source
            .find("pub(crate) fn process_in_flight_verdict_on(")
            .expect("fn");
        let body = &source[start..];
        let body = &body[..body.find("\n\u{7d}\n").expect("end")];
        let record_at = body
            .find("(state.record_pending_lead)(wall, last_frame_seq);")
            .expect("records the lead");
        let windows_at = body.find("(state.clock_window)()").expect("reads windows");
        assert!(
            record_at < windows_at,
            "recorded before the windows are read"
        );
        // Review finding (2026-11-23): the wall is read BEFORE the frame
        // sequence, as the state's doc says.
        let wall_at = body
            .find("let wall = (state.wall_nanos)();")
            .expect("wall read");
        let seq_at = body
            .find("let last_frame_seq = (state.last_frame_seq)();")
            .expect("sequence read");
        assert!(wall_at < seq_at, "the wall is read before the sequence");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-11-23 (PR24a review): the window settlement reads the
    /// acknowledgement capped at the wall too. A step window whose top is
    /// past the wall, with both sinks acknowledged past that top (minted
    /// ahead of the wall), is NOT settled and is not retired. Bite: removing
    /// `.min(wall)` from `sink_inputs` reads the window settled and retires
    /// it.
    #[test]
    fn test_window_settlement_reads_acked_high_capped_at_the_wall() {
        use crate::wal_clock_step::StepWindows;
        let wall = 1_795_404_600 * SEC;
        let window = (wall - 600 * SEC, wall + 600 * SEC);
        let acked = window.1 + REPLAY_REORDER_SLACK_SEQ + SEC;
        let dir = reader_test_dir("settle-cap");
        let wm = AppliedWatermark::new_for_tests();
        wm.bind(&dir);
        wm.note_ticks_acked(acked);
        wm.note_depth_acked(acked);
        let marks = DeferredDepth::new_for_tests();
        let settled_seen = std::cell::Cell::new(None);
        let windows = || StepWindows::from(Some(window));
        let retire = |w: (u64, u64), settled: bool| {
            assert_eq!(w, window);
            settled_seen.set(Some(settled));
            settled
        };
        let at_wall = || wall;
        let state = ProcessInFlightState {
            watermark: &wm,
            deferred: &marks,
            clock_window: &windows,
            retire_clock_window: &retire,
            last_frame_seq: &at_wall,
            wall_nanos: &at_wall,
            record_pending_lead: &|_, _| {},
        };
        let hour = hour_span_at(wall - 3 * 3_600 * SEC);
        let _ = process_in_flight_verdict_on(&state, "ticks", hour);
        assert_eq!(
            settled_seen.get(),
            Some(false),
            "an acknowledgement past the wall settles no window"
        );
        // Bite, by hand: the same window over the raw acknowledgement reads
        // settled.
        let applied = wm.snapshot();
        let raw = ack_only_inputs(&applied, acked, StepWindows::EMPTY);
        assert!(clock_step_window_settled(window, &raw, &raw));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-11-23 (PR24a): the archive reads the acknowledged high-water mark
    /// capped at the wall. An acknowledgement minted ahead of the wall proves
    /// nothing about an hour the wall has not passed. Bite: without the cap
    /// the same state reads `Clear`.
    #[test]
    fn test_archive_reads_acked_high_capped_at_the_wall() {
        let span = the_span();
        // The wall is still inside the hour's slop; the counter (and the
        // acknowledgement) ran an hour ahead of it.
        let wall = span.hi;
        let acked = span.hi + 3_600 * SEC;
        let dir = reader_test_dir("acked-cap");
        let wm = AppliedWatermark::new_for_tests();
        wm.bind(&dir);
        wm.note_ticks_acked(acked);
        wm.note_depth_acked(acked);
        let marks = DeferredDepth::new_for_tests();
        let no_window = || crate::wal_clock_step::StepWindows::EMPTY;
        let no_retire = |_w: (u64, u64), _s: bool| false;
        let at_wall = || wall;
        for table in ["ticks", DEPTH] {
            let verdict = process_in_flight_verdict_on(
                &ProcessInFlightState {
                    watermark: &wm,
                    deferred: &marks,
                    clock_window: &no_window,
                    retire_clock_window: &no_retire,
                    last_frame_seq: &at_wall,
                    wall_nanos: &at_wall,
                    record_pending_lead: &|_, _| {},
                },
                table,
                span,
            );
            assert_eq!(verdict, InFlightVerdict::NotAcked, "{table}");
        }
        // Bite: the same inputs with the raw acknowledgement read clear.
        let applied = wm.snapshot();
        let uncapped = InFlightInputs {
            wal_bound: true,
            applied: &applied,
            deferred: None,
            rescue_floor_lowest: u64::MAX,
            acked_high: acked,
            last_frame_seq: wall,
            wall_nanos: wall,
            clock_step: crate::wal_clock_step::StepWindows::EMPTY,
        };
        assert_eq!(
            hour_in_flight_verdict(span, &uncapped),
            InFlightVerdict::Clear
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-11-23 (PR24a): only the archive's READ is capped. The stored
    /// watermark keeps an acknowledgement ahead of the wall, in RAM and in
    /// the file, because it seeds the frame counter at the next boot
    /// (`seed_frame_seq_from_disk`): a capped seed could mint `capture_seq`
    /// values already in the DEDUP key.
    #[test]
    fn test_stored_watermark_is_not_capped_at_the_wall() {
        let dir = reader_test_dir("stored-uncapped");
        let wm = AppliedWatermark::new_for_tests();
        wm.bind(&dir);
        let ahead = crate::wal_applied_watermark::wall_nanos() + 10 * SEC;
        wm.note_ticks_acked(ahead);
        wm.note_depth_acked(ahead - SEC);
        assert_eq!(wm.snapshot().hwm_ticks, ahead);
        assert_eq!(wm.snapshot().hwm_depth, ahead - SEC);
        // Two persists past the 60 s durability lag write the live value.
        let mono = 1_000 * SEC;
        wm.persist_at(mono);
        wm.persist_at(mono + 120 * SEC);
        assert_eq!(AppliedSnapshot::persisted_high_water(&dir), ahead);
        let _ = std::fs::remove_dir_all(&dir);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

        /// 2026-11-23 (PR24a): the wall cap can only hold more: whenever the
        /// verdict over the capped acknowledgement reads `Clear`, the
        /// verdict over the raw one does too, for any hour, wall, counter,
        /// acknowledgement and step window.
        #[test]
        fn proptest_capped_ack_clear_implies_uncapped_clear(
            hour in 0_u64..48,
            wall_off in 0_u64..(3 * 86_400),
            ack_off in 0_u64..(3 * 86_400),
            lead in 0_u64..4_000,
            step in proptest::option::of((0_u64..(3 * 86_400), 2_u64..7_200)),
        ) {
            use crate::wal_clock_step::{step_window, StepWindows};
            let base = 1_794_000_000 * SEC;
            let span = hour_span_at(base + hour * 3_600 * SEC);
            let wall = base + wall_off * SEC;
            let acked = base + ack_off * SEC;
            let last = wall + lead * 1_000_000;
            let windows = step.map_or(StepWindows::EMPTY, |(at, mag)| {
                let at = base + at * SEC;
                StepWindows::from(step_window(at, at, mag * SEC))
            });
            let applied = AppliedSnapshot::default();
            let inputs = |acked_high: u64| InFlightInputs {
                wal_bound: true,
                applied: &applied,
                deferred: None,
                rescue_floor_lowest: u64::MAX,
                acked_high,
                last_frame_seq: last,
                wall_nanos: wall,
                clock_step: windows,
            };
            let capped = hour_in_flight_verdict(span, &inputs(acked.min(wall)));
            let raw = hour_in_flight_verdict(span, &inputs(acked));
            proptest::prop_assert!(
                capped != InFlightVerdict::Clear || raw == InFlightVerdict::Clear,
                "capped {:?} raw {:?}", capped, raw
            );
        }
    }

    // Regression: 2026-11-09 — review of finding 12. The only guard that
    // turns the depth-hour exclusion off had no test: a recorded step window
    // or a frame counter more than `CLOCK_AHEAD_LIMIT_NANOS` ahead of the
    // wall makes it false, and the boundary is the gate's own `ClockAhead`
    // line.
    #[test]
    fn test_depth_ack_bound_trusted_truth_table() {
        let wall = 1_000 * SEC;
        assert!(depth_ack_bound_trusted(false, wall, wall));
        assert!(depth_ack_bound_trusted(false, 0, wall));
        assert!(depth_ack_bound_trusted(
            false,
            wall + CLOCK_AHEAD_LIMIT_NANOS,
            wall
        ));
        assert!(!depth_ack_bound_trusted(
            false,
            wall + CLOCK_AHEAD_LIMIT_NANOS + 1,
            wall
        ));
        assert!(!depth_ack_bound_trusted(true, wall, wall));
        assert!(!depth_ack_bound_trusted(true, 0, wall));
        // Saturating at the top of the range.
        assert!(depth_ack_bound_trusted(false, u64::MAX, u64::MAX));
        // Agrees with the gate: trusted exactly when the gate does not read
        // ClockAhead for the same lead.
        let span = hour_frame_seq_span("2026-02-10T09").expect("span");
        let applied = AppliedSnapshot::default();
        for lead in [0, CLOCK_AHEAD_LIMIT_NANOS, CLOCK_AHEAD_LIMIT_NANOS + 1] {
            let wall_nanos = span.hi + 3_600 * SEC;
            let inputs = InFlightInputs {
                acked_high: wall_nanos,
                last_frame_seq: wall_nanos + lead,
                wall_nanos,
                ..clear_inputs(&applied, span)
            };
            let ahead = hour_in_flight_verdict(span, &inputs) == InFlightVerdict::ClockAhead;
            assert_eq!(
                depth_ack_bound_trusted(false, wall_nanos + lead, wall_nanos),
                !ahead,
                "lead {lead}"
            );
        }
    }

    // Regression: 2026-11-09 — review of finding 12. The production wrapper
    // reads the three process globals into the right arguments, and both
    // archiver constructors wire it (source scan, bite-tested).
    #[test]
    fn test_process_depth_ack_bound_trusted_reads_the_globals_and_is_wired() {
        let source = include_str!("snapshot_gate.rs");
        let production = source
            .split("\n#[cfg(test)]\n")
            .next()
            .expect("production part");
        let start = production
            .find("pub(crate) fn process_depth_ack_bound_trusted()")
            .expect("wrapper");
        let body = &production[start..];
        // The escape is a closing brace: a bare one inside a string unbalances
        // the banned-pattern scanner's test-block tracking (it counts braces).
        let body = &body[..body.find("\n\u{7d}\n").expect("end")];
        let reads_in_order = |body: &str| {
            let step = body.find("crate::wal_clock_step::clock_step_windows().is_recorded(),");
            let seq = body.find("crate::ws_frame_spill::current_frame_seq(),");
            let wall = body.find("crate::wal_applied_watermark::wall_nanos(),");
            body.contains("depth_ack_bound_trusted(")
                && matches!((step, seq, wall), (Some(a), Some(b), Some(c)) if a < b && b < c)
        };
        assert!(reads_in_order(body), "{body}");
        let swapped = body
            .replace("current_frame_seq(),", "@")
            .replace("wall_nanos(),", "current_frame_seq(),")
            .replace('@', "wall_nanos(),");
        assert!(!reads_in_order(&swapped), "{swapped}");

        let archive = include_str!("../partition_archive.rs");
        let archive_production = archive
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("production part");
        let wiring = "depth_ack_bound_trusted: std::sync::Arc::new(\n                \
                      snapshot_gate::process_depth_ack_bound_trusted,";
        assert_eq!(
            archive_production.matches(wiring).count(),
            2,
            "PartitionArchiver::new and from_parts both wire the process guard"
        );
    }

    fn wrapper_body(source: &str) -> Option<&str> {
        let start = source.find("pub(crate) fn process_in_flight_verdict(")?;
        let rest = &source[start..];
        let end = rest.find("\n\u{7d}\n")?;
        Some(&rest[..end])
    }

    fn wrapper_reads_the_globals(wrapper: &str) -> bool {
        // Each global on its own FIELD (review of finding 9: matching the
        // path alone passed a wrapper that swapped two closures of one type).
        let once = [
            "watermark: crate::wal_applied_watermark::applied_watermark(),",
            "deferred: crate::wal_deferred_depth::deferred_depth(),",
            "clock_window: &crate::wal_clock_step::clock_step_windows,",
            "retire_clock_window: &crate::wal_clock_step::retire_clock_step_window_if_settled,",
            "last_frame_seq: &crate::ws_frame_spill::current_frame_seq,",
            "wall_nanos: &crate::wal_applied_watermark::wall_nanos,",
            "record_pending_lead: &crate::wal_clock_step::record_pending_counter_lead,",
            "process_in_flight_verdict_on(",
        ];
        let banned = ["new_for_tests", "::new()", "ClockStepLog"];
        once.iter()
            .all(|needle| wrapper.matches(needle).count() == 1)
            && banned.iter().all(|needle| !wrapper.contains(needle))
    }

    // ---- the protocol, through a scripted ArchiveIo ---------------------

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        WalRead {
            writer: i64,
            sequencer: i64,
        },
        Hold,
        HoldTimedOut,
        InFlight,
        Pause,
        Copy {
            writer: i64,
            max_target_after_hold: i64,
        },
        Recount,
        CommitVerified,
        Delete(String),
        Failure(ArchiveOutcome),
        Drop {
            writers_held_out: bool,
        },
    }

    /// A scripted archiver. `writer` advances by `catch_up` per pause until it
    /// reaches `sequencer`. Taking the hold commits `commit_on_hold` more
    /// transactions first (a writer that slipped in just before the lock).
    struct FakeIo {
        lock: &'static ArchiveQuiesce,
        writer: i64,
        sequencer: i64,
        catch_up: i64,
        commit_on_hold: i64,
        commit_after_copy: i64,
        hold_available: bool,
        in_flight: Vec<InFlightVerdict>,
        recount_rows: Option<u64>,
        post_commit_recount: Option<Option<RangeTally>>,
        uploaded_this_run: bool,
        probe_fails: bool,
        /// The next N WAL reads fail.
        probe_failures_left: u32,
        /// The next N recounts get no answer.
        recount_failures_left: u32,
        /// S3 refuses a delete (the box role has no permission on prod).
        delete_refused: bool,
        /// The detail of the last recorded failure.
        last_detail: String,
        audit_suspended: bool,
        suspend_audit_after_copy: bool,
        commit_verified_fails: bool,
        committed_verified: bool,
        held: bool,
        max_target_after_hold: i64,
        events: Vec<Event>,
    }

    impl FakeIo {
        fn new() -> Self {
            Self {
                lock: Box::leak(Box::new(ArchiveQuiesce::new())),
                writer: 10,
                sequencer: 10,
                catch_up: 1,
                commit_on_hold: 0,
                commit_after_copy: 0,
                hold_available: true,
                in_flight: Vec::new(),
                recount_rows: Some(3),
                post_commit_recount: None,
                uploaded_this_run: true,
                probe_fails: false,
                probe_failures_left: 0,
                recount_failures_left: 0,
                delete_refused: false,
                last_detail: String::new(),
                audit_suspended: false,
                suspend_audit_after_copy: false,
                commit_verified_fails: false,
                committed_verified: false,
                held: false,
                max_target_after_hold: 0,
                events: Vec::new(),
            }
        }

        fn count(&self, wanted: fn(&Event) -> bool) -> usize {
            self.events.iter().filter(|e| wanted(e)).count()
        }
    }

    fn tally(rows: u64) -> RangeTally {
        RangeTally {
            rows,
            max_ts: Some("2026-11-07T10:59:59.000000Z".to_string()),
        }
    }

    impl ArchiveIo for FakeIo {
        type Hold = tokio::sync::RwLockWriteGuard<'static, ()>;

        async fn read_wal_rows(&mut self) -> Result<Vec<WalTableRow>> {
            if self.probe_fails {
                anyhow::bail!("probe down");
            }
            if self.probe_failures_left > 0 {
                self.probe_failures_left -= 1;
                anyhow::bail!("QuestDB busy");
            }
            self.events.push(Event::WalRead {
                writer: self.writer,
                sequencer: self.sequencer,
            });
            if self.held {
                self.max_target_after_hold = self.max_target_after_hold.max(self.sequencer);
            }
            let mut rows = vec![row(DEPTH, false, Some(self.writer), Some(self.sequencer))];
            if self.audit_suspended {
                rows.push(row(
                    super::super::PARTITION_ARCHIVE_AUDIT_TABLE,
                    true,
                    Some(1),
                    Some(2),
                ));
            }
            Ok(rows)
        }

        async fn hold_old_hour_writers(&mut self, wait: Duration) -> Option<Self::Hold> {
            if !self.hold_available {
                self.events.push(Event::HoldTimedOut);
                return None;
            }
            // A writer committed just before the lock was taken.
            self.sequencer += self.commit_on_hold;
            let guard = self.lock.hold_writers(wait).await;
            self.held = guard.is_some();
            self.events.push(Event::Hold);
            guard
        }

        fn in_flight_now(&mut self, _table: &str, _span: HourFrameSpan) -> InFlightVerdict {
            self.events.push(Event::InFlight);
            if self.in_flight.is_empty() {
                InFlightVerdict::Clear
            } else {
                self.in_flight.remove(0)
            }
        }

        async fn pause_for(&mut self, _duration: Duration) {
            self.events.push(Event::Pause);
            self.writer = (self.writer + self.catch_up).min(self.sequencer);
        }

        async fn copy_and_verify(
            &mut self,
            table: &str,
            partition: &str,
            _start: &str,
            _end: &str,
            _summary: &mut ArchiveRunSummary,
        ) -> Option<CopiedPartition> {
            self.events.push(Event::Copy {
                writer: self.writer,
                max_target_after_hold: self.max_target_after_hold,
            });
            // The live writer keeps committing into the current hour.
            self.sequencer += self.commit_after_copy;
            if self.suspend_audit_after_copy {
                self.audit_suspended = true;
            }
            let proof =
                super::super::verify_archive(table, partition, 3, 30, 20, "ab", Some(3), Some(20))
                    .expect("proof");
            Some(CopiedPartition {
                proof,
                s3_key: "cold/key".to_string(),
                uploaded_this_run: self.uploaded_this_run,
                verified_tally: Some(tally(3)),
            })
        }

        async fn note_drop_intent(&mut self, _table: &str, _partition: &str) {}

        async fn recount_range(&mut self, _t: &str, _s: &str, _e: &str) -> Option<RangeTally> {
            self.events.push(Event::Recount);
            if self.recount_failures_left > 0 {
                self.recount_failures_left -= 1;
                return None;
            }
            if self.committed_verified
                && let Some(ref override_tally) = self.post_commit_recount
            {
                return override_tally.clone();
            }
            self.recount_rows.map(tally)
        }

        async fn delete_own_upload(&mut self, key: &str) -> Result<()> {
            self.events.push(Event::Delete(key.to_string()));
            if self.delete_refused {
                anyhow::bail!("AccessDenied");
            }
            Ok(())
        }

        fn note_failure(
            &mut self,
            _table: &str,
            _partition: &str,
            outcome: ArchiveOutcome,
            detail: &str,
            summary: &mut ArchiveRunSummary,
        ) {
            summary.failed += 1;
            self.last_detail = detail.to_string();
            self.events.push(Event::Failure(outcome));
        }

        async fn commit_verified_records(
            &mut self,
            table: &str,
            partition: &str,
            _copied: &CopiedPartition,
            summary: &mut ArchiveRunSummary,
        ) -> bool {
            self.events.push(Event::CommitVerified);
            if self.commit_verified_fails {
                self.note_failure(
                    table,
                    partition,
                    ArchiveOutcome::AuditFailed,
                    "simulated audit/amend failure",
                    summary,
                );
                return false;
            }
            self.committed_verified = true;
            true
        }

        async fn drop_verified(
            &mut self,
            _copied: CopiedPartition,
            summary: &mut ArchiveRunSummary,
        ) {
            summary.dropped += 1;
            let writers_held_out = self.lock.try_shared().is_none();
            self.events.push(Event::Drop { writers_held_out });
        }
    }

    fn gate(polls: u32) -> SnapshotGate {
        SnapshotGate {
            quiesce_wait: Duration::from_millis(50),
            snapshot_polls: polls,
        }
    }

    async fn run(io: &mut FakeIo, polls: u32) -> (PartitionStep, ArchiveRunSummary) {
        let mut summary = ArchiveRunSummary::default();
        let step =
            archive_with_snapshot_gate(io, DEPTH, PARTITION, gate(polls), &mut summary).await;
        (step, summary)
    }

    #[tokio::test]
    async fn test_happy_path_drops_once_with_the_writers_held_out() {
        let mut io = FakeIo::new();
        io.writer = 7; // a little behind at the start
        io.commit_after_copy = 4; // the live writer keeps committing
        let (step, summary) = run(&mut io, 10).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(
            io.events.last(),
            Some(&Event::Drop {
                writers_held_out: true
            }),
            "the drop runs while the quiesce lock is held: {:?}",
            io.events
        );
        // After the drop the lock is released.
        assert!(io.lock.try_shared().is_some());
        // The order: hold, in-flight, snapshot, copy, snapshot, in-flight,
        // recount, drop.
        let hold = io.events.iter().position(|e| *e == Event::Hold);
        let copy = io
            .events
            .iter()
            .position(|e| matches!(e, Event::Copy { .. }));
        let recount = io.events.iter().position(|e| *e == Event::Recount);
        assert!(hold < copy && copy < recount, "{:?}", io.events);
        assert_eq!(io.count(|e| *e == Event::InFlight), 2);
    }

    /// The snapshot target must be read AFTER the lock: a writer that
    /// committed between the pre-wait and the lock (sequencer 10 → 12) has
    /// rows of the old hour in transactions 11 and 12, so the export must
    /// wait until the writer reaches 12. A gate that reused the pre-wait's
    /// target (10) would export with the writer at 10.
    #[tokio::test]
    async fn test_s_read_before_lock_is_rejected() {
        let mut io = FakeIo::new();
        io.commit_on_hold = 2;
        let (step, summary) = run(&mut io, 10).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 1);
        let Some(Event::Copy {
            writer,
            max_target_after_hold,
        }) = io
            .events
            .iter()
            .find(|e| matches!(e, Event::Copy { .. }))
            .cloned()
        else {
            panic!("no copy: {:?}", io.events);
        };
        assert_eq!(
            max_target_after_hold, 12,
            "a WAL read happened under the lock"
        );
        assert!(
            writer >= 12,
            "the export waited for the snapshot taken under the lock (writer {writer}): {:?}",
            io.events
        );
        // At least one WAL read happened after the hold and before the copy.
        let hold = io
            .events
            .iter()
            .position(|e| *e == Event::Hold)
            .unwrap_or(usize::MAX);
        let copy = io
            .events
            .iter()
            .position(|e| matches!(e, Event::Copy { .. }))
            .unwrap_or(0);
        assert!(
            io.events[hold..copy]
                .iter()
                .any(|e| matches!(e, Event::WalRead { .. })),
            "{:?}",
            io.events
        );
    }

    #[tokio::test]
    async fn test_quiesce_timeout_keeps_the_partition_and_exports_nothing() {
        let mut io = FakeIo::new();
        io.hold_available = false;
        let (step, summary) = run(&mut io, 10).await;
        assert_eq!(step, PartitionStep::QuiesceBusy);
        assert_eq!(summary.held_quiesce_busy, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(io.count(|e| matches!(e, Event::Copy { .. })), 0);
        assert!(!step.exported());
        assert!(!step.wal_not_applied());
    }

    /// A real lock held by a writer: the archiver's bounded wait times out.
    #[tokio::test]
    async fn test_quiesce_held_by_a_writer_times_out_the_archiver() {
        let mut io = FakeIo::new();
        let writer = io.lock.try_shared();
        assert!(writer.is_some());
        let (step, summary) = run(&mut io, 10).await;
        assert_eq!(step, PartitionStep::QuiesceBusy);
        assert_eq!(summary.held_quiesce_busy, 1);
        assert_eq!(io.count(|e| matches!(e, Event::Copy { .. })), 0);
        drop(writer);
    }

    #[tokio::test]
    async fn test_in_flight_hour_is_held_before_export() {
        for (verdict, deferred) in [
            (InFlightVerdict::Unapplied, false),
            (InFlightVerdict::RescueFloor, false),
            (InFlightVerdict::NotAcked, false),
            (InFlightVerdict::ClockAhead, false),
            (InFlightVerdict::WalNotBound, false),
            (InFlightVerdict::DeferredDepth, true),
        ] {
            let mut io = FakeIo::new();
            io.in_flight = vec![verdict];
            let (step, summary) = run(&mut io, 10).await;
            assert_eq!(step, PartitionStep::Held, "{verdict:?}");
            assert_eq!(io.count(|e| matches!(e, Event::Copy { .. })), 0);
            assert_eq!(summary.failed, 0);
            if deferred {
                assert_eq!(summary.held_deferred_depth, 1);
                assert_eq!(summary.held_in_flight, 0);
            } else {
                assert_eq!(summary.held_in_flight, 1, "{verdict:?}");
                assert_eq!(summary.held_deferred_depth, 0);
            }
            assert!(!step.exported() && !step.wal_not_applied());
        }
    }

    #[tokio::test]
    async fn test_snapshot_timeout_keeps_and_blocks_the_table_with_bounded_polls() {
        let mut io = FakeIo::new();
        io.writer = 0;
        io.sequencer = 100;
        io.catch_up = 1;
        let (step, summary) = run(&mut io, 5).await;
        assert_eq!(step, PartitionStep::WalNotAppliedBeforeExport);
        assert!(step.wal_not_applied());
        assert!(!step.exported());
        assert_eq!(io.count(|e| *e == Event::Pause), 5, "bounded by the polls");
        assert_eq!(io.count(|e| *e == Event::Hold), 0, "no lock taken");
        assert_eq!(summary.failed, 0);
    }

    #[tokio::test]
    async fn test_suspended_or_unreadable_wal_keeps_the_partition() {
        let mut io = FakeIo::new();
        io.probe_fails = true;
        let (step, _) = run(&mut io, 5).await;
        assert_eq!(step, PartitionStep::WalNotAppliedBeforeExport);
        assert_eq!(io.count(|e| matches!(e, Event::Copy { .. })), 0);
    }

    #[tokio::test]
    async fn test_pre_drop_snapshot_behind_keeps_partition_and_object() {
        let mut io = FakeIo::new();
        io.commit_after_copy = 50;
        io.catch_up = 1;
        let (step, summary) = run(&mut io, 3).await;
        assert_eq!(step, PartitionStep::WalNotAppliedBeforeDrop);
        assert!(step.exported());
        assert_eq!(summary.dropped, 0);
        assert_eq!(io.count(|e| matches!(e, Event::Delete(_))), 0);
        assert_eq!(io.count(|e| matches!(e, Event::Drop { .. })), 0);
    }

    #[tokio::test]
    async fn test_pre_drop_in_flight_keeps_partition() {
        let mut io = FakeIo::new();
        io.in_flight = vec![InFlightVerdict::Clear, InFlightVerdict::Unapplied];
        let (step, summary) = run(&mut io, 3).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.held_in_flight, 1);
        assert_eq!(io.count(|e| matches!(e, Event::Drop { .. })), 0);
        assert_eq!(io.count(|e| *e == Event::Recount), 0);
    }

    #[tokio::test]
    async fn test_pre_drop_recount_mismatch_keeps_and_deletes_own_upload() {
        // This run uploaded the object: a changed partition removes it.
        let mut io = FakeIo::new();
        io.recount_rows = Some(4);
        let (step, summary) = run(&mut io, 3).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.failed, 1);
        assert!(io.events.contains(&Event::Delete("cold/key".to_string())));
        assert!(
            io.events
                .contains(&Event::Failure(ArchiveOutcome::CountMismatch))
        );
        assert_eq!(io.count(|e| matches!(e, Event::Drop { .. })), 0);

        // A REUSED object (an earlier run wrote it) is never deleted.
        let mut io = FakeIo::new();
        io.recount_rows = Some(4);
        io.uploaded_this_run = false;
        let (_, summary) = run(&mut io, 3).await;
        assert_eq!(summary.dropped, 0);
        assert_eq!(io.count(|e| matches!(e, Event::Delete(_))), 0);

        assert!(
            io.last_detail.contains("an earlier run wrote it"),
            "{}",
            io.last_detail
        );

        // An unavailable recount keeps the partition too, and (2026-12-24
        // audit) the object this run uploaded: nothing shows it is stale.
        let mut io = FakeIo::new();
        io.recount_rows = None;
        let (_, summary) = run(&mut io, 3).await;
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.failed, 1);
        assert_eq!(io.count(|e| matches!(e, Event::Delete(_))), 0);
        assert_eq!(io.count(|e| matches!(e, Event::Drop { .. })), 0);
        assert!(
            io.last_detail.contains("cold/key"),
            "the kept object is named: {}",
            io.last_detail
        );
    }

    /// Regression (2026-12-24 audit, id 77): the permanent failure row says
    /// what really happened to the stale object, after the delete was tried.
    #[tokio::test]
    async fn test_stale_object_outcome_reports_a_refused_delete() {
        for (refused, want) in [
            (false, "stale S3 object removed: cold/key"),
            (
                true,
                "stale S3 object LEFT in place (delete refused): cold/key",
            ),
        ] {
            let mut io = FakeIo::new();
            io.recount_rows = Some(4);
            io.delete_refused = refused;
            let (_, summary) = run(&mut io, 3).await;
            assert_eq!(summary.dropped, 0);
            assert!(io.last_detail.contains(want), "{}", io.last_detail);
        }
    }

    /// Regression (2026-12-24 audit, id 80): one recount or one WAL read that
    /// gets no answer no longer throws the finished copy's work away; more
    /// than the bounded retries still keeps the partition.
    #[tokio::test]
    async fn test_read_wal_rows_retried_and_the_recount_survive_one_busy_moment() {
        let mut io = FakeIo::new();
        io.recount_failures_left = PRE_DROP_RECOUNT_RETRIES;
        let (_, summary) = run(&mut io, 3).await;
        assert_eq!(summary.dropped, 1, "{:?}", io.events);
        let mut io = FakeIo::new();
        io.recount_failures_left = PRE_DROP_RECOUNT_RETRIES + 1;
        let (_, summary) = run(&mut io, 3).await;
        assert_eq!(summary.dropped, 0);

        let mut io = FakeIo::new();
        io.probe_failures_left = SNAPSHOT_PROBE_RETRIES;
        let (_, summary) = run(&mut io, 3).await;
        assert_eq!(summary.dropped, 1, "{:?}", io.events);
        let mut io = FakeIo::new();
        io.probe_failures_left = SNAPSHOT_PROBE_RETRIES + 1;
        let (step, _) = run(&mut io, 3).await;
        assert_eq!(step, PartitionStep::WalNotAppliedBeforeExport);
        assert_eq!(io.count(|e| matches!(e, Event::Copy { .. })), 0);
    }

    /// An unquiesced caller asks the pre-commit recount once: a retry would
    /// widen the time since its WAL-applied check.
    #[tokio::test]
    async fn test_recheck_and_drop_unquiesced_never_retries_the_recount() {
        let mut io = FakeIo::new();
        io.recount_failures_left = 1;
        let mut summary = ArchiveRunSummary::default();
        let copied = io
            .copy_and_verify("ticks", "2026-11-07", "", "", &mut summary)
            .await
            .expect("copied");
        recheck_and_drop(&mut io, "ticks", "2026-11-07", "", "", copied, &mut summary).await;
        assert_eq!(summary.dropped, 0);
        assert_eq!(io.count(|e| *e == Event::Recount), 1);
        assert_eq!(io.count(|e| matches!(e, Event::Delete(_))), 0);
    }

    #[tokio::test]
    async fn test_unparseable_partition_is_a_recorded_failure() {
        let mut io = FakeIo::new();
        let mut summary = ArchiveRunSummary::default();
        let step =
            archive_with_snapshot_gate(&mut io, DEPTH, "garbage", gate(3), &mut summary).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.failed, 1);
        assert_eq!(
            io.events,
            vec![Event::Failure(ArchiveOutcome::ExportFailed)]
        );
    }

    /// A configured snapshot wait of 0 still gives the pre-wait one poll.
    #[tokio::test]
    async fn test_zero_wait_pre_wait_still_polls_once() {
        let mut io = FakeIo::new();
        io.writer = 9;
        io.sequencer = 10;
        let (step, summary) = run(&mut io, 0).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 1);
        assert_eq!(io.count(|e| *e == Event::Pause), 1);
    }

    /// Wave-30 (DB-C2 on snapshot_gate hour-path): if `partition_archive_audit`
    /// flips to `suspended = true` before Step 6, `wait_for_snapshot` refuses
    /// fail-closed with `AuditSuspended` and `archive_with_snapshot_gate`
    /// aborts `DROP PARTITION` (and likewise refuses pre-export when already
    /// suspended).
    #[tokio::test]
    async fn test_audit_table_suspended_before_step6_aborts_drop_partition() {
        let mut io = FakeIo::new();
        io.suspend_audit_after_copy = true;
        let (step, summary) = run(&mut io, 5).await;
        assert_eq!(step, PartitionStep::WalNotAppliedBeforeDrop);
        assert_eq!(summary.dropped, 0, "DROP PARTITION must be aborted");
        assert_eq!(
            io.count(|e| matches!(e, Event::Copy { .. })),
            1,
            "export ran before audit suspended"
        );
        assert_eq!(
            io.count(|e| matches!(e, Event::Drop { .. })),
            0,
            "Drop event must never execute when partition_archive_audit is suspended"
        );
        assert_eq!(
            wait_for_snapshot(&mut io, DEPTH, 3).await,
            WalSnapshotVerdict::AuditSuspended
        );

        // Pre-export refusal when already suspended at Step 1.
        let mut io_pre = FakeIo::new();
        io_pre.audit_suspended = true;
        let (step_pre, summary_pre) = run(&mut io_pre, 5).await;
        assert_eq!(step_pre, PartitionStep::WalNotAppliedBeforeExport);
        assert_eq!(summary_pre.dropped, 0);
        assert_eq!(io_pre.count(|e| matches!(e, Event::Copy { .. })), 0);
        assert_eq!(io_pre.count(|e| matches!(e, Event::Drop { .. })), 0);
    }

    /// Wave-33 Attacker 2 C1: pre-drop recount runs BEFORE `commit_verified_records`
    /// (verified audit + Brutex amend), and `delete_own_upload` ONLY runs when
    /// recount fails BEFORE any audit/amend record references the S3 key. Once
    /// `commit_verified_records` is entered, failure withholds DROP and NEVER
    /// deletes the S3 object.
    #[tokio::test]
    async fn test_wave33_c1_recount_precedes_audit_amend_and_commit_failure_never_deletes() {
        // 1. Happy path: Copy < Recount(pre-commit) < CommitVerified < Recount(pre-drop) < Drop.
        let mut io = FakeIo::new();
        let (step, summary) = run(&mut io, 5).await;
        assert_eq!(step, PartitionStep::Done);
        assert_eq!(summary.dropped, 1);
        let copy = io
            .events
            .iter()
            .position(|e| matches!(e, Event::Copy { .. }));
        let recounts: Vec<usize> = io
            .events
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| (*e == Event::Recount).then_some(idx))
            .collect();
        assert_eq!(
            recounts.len(),
            1,
            "quiesced snapshot gate runs one pre-commit recount under the held lock: {:?}",
            io.events
        );
        let recount_before_commit = Some(recounts[0]);
        let commit = io.events.iter().position(|e| *e == Event::CommitVerified);
        let drop_pos = io
            .events
            .iter()
            .position(|e| matches!(e, Event::Drop { .. }));
        assert!(
            copy < recount_before_commit && recount_before_commit < commit && commit < drop_pos,
            "expected Copy < Recount < CommitVerified < Drop, got {:?}",
            io.events
        );

        // 2. Recount mismatch: Delete runs, CommitVerified NEVER runs.
        let mut io_mismatch = FakeIo::new();
        io_mismatch.recount_rows = Some(99);
        let (step_m, summary_m) = run(&mut io_mismatch, 5).await;
        assert_eq!(step_m, PartitionStep::Done);
        assert_eq!(summary_m.dropped, 0);
        assert_eq!(summary_m.failed, 1);
        assert!(
            !io_mismatch.events.contains(&Event::CommitVerified),
            "recount failure must abort BEFORE audit/amend emission: {:?}",
            io_mismatch.events
        );
        assert!(
            io_mismatch
                .events
                .contains(&Event::Delete("cold/key".to_string())),
            "stale upload may be deleted because no audit/amend referenced it"
        );

        // 3. CommitVerified failure: Drop withheld AND Delete NEVER runs even
        //    when this run uploaded the S3 object.
        let mut io_fail = FakeIo::new();
        io_fail.commit_verified_fails = true;
        io_fail.uploaded_this_run = true;
        let (step_f, summary_f) = run(&mut io_fail, 5).await;
        assert_eq!(step_f, PartitionStep::Done);
        assert_eq!(summary_f.dropped, 0);
        assert_eq!(summary_f.failed, 1);
        assert!(io_fail.events.contains(&Event::CommitVerified));
        assert_eq!(
            io_fail.count(|e| matches!(e, Event::Delete(_))),
            0,
            "S3 key must NEVER be deleted once commit_verified_records ran"
        );
        assert_eq!(io_fail.count(|e| matches!(e, Event::Drop { .. })), 0);
    }

    /// Wave-33 Reviewer 3 #3: on unquiesced tables (`recheck_and_drop` called
    /// by `process_one`), a late write landing during `commit_verified_records`
    /// (row count change, `max(ts)` change, or unavailable post-commit recount)
    /// MUST withhold DROP with `ArchiveOutcome::CountMismatch` AND MUST NOT
    /// delete the already-referenced S3 upload.
    #[tokio::test]
    async fn test_wave33_r3_post_commit_recount_mismatch_withholds_drop_without_deleting_upload() {
        // First prove the happy path runs BOTH recounts in strict order:
        // Recount(pre-commit) < CommitVerified < Recount(post-commit) < Drop.
        {
            let mut io = FakeIo::new();
            io.uploaded_this_run = true;
            let mut summary = ArchiveRunSummary::default();
            let copied = io
                .copy_and_verify("ticks", "2026-11-07", "", "", &mut summary)
                .await
                .expect("copied");
            let step =
                recheck_and_drop(&mut io, "ticks", "2026-11-07", "", "", copied, &mut summary)
                    .await;
            assert_eq!(step, PartitionStep::Done);
            assert_eq!(summary.dropped, 1);
            let recounts: Vec<usize> = io
                .events
                .iter()
                .enumerate()
                .filter_map(|(idx, e)| (*e == Event::Recount).then_some(idx))
                .collect();
            let commit = io.events.iter().position(|e| *e == Event::CommitVerified);
            let drop_pos = io
                .events
                .iter()
                .position(|e| matches!(e, Event::Drop { .. }));
            assert_eq!(
                recounts.len(),
                2,
                "unquiesced path runs 2 recounts: {:?}",
                io.events
            );
            assert!(
                Some(recounts[0]) < commit
                    && commit < Some(recounts[1])
                    && Some(recounts[1]) < drop_pos,
                "expected Recount(pre) < CommitVerified < Recount(post) < Drop, got {:?}",
                io.events
            );
        }

        for (label, post_tally) in [
            ("row count grew during commit", Some(tally(4))),
            (
                "max_ts advanced during commit",
                Some(RangeTally {
                    rows: 3,
                    max_ts: Some("2026-11-07T10:59:59.500000Z".to_string()),
                }),
            ),
            ("post-commit recount unavailable", None),
        ] {
            let mut io = FakeIo::new();
            io.uploaded_this_run = true;
            io.post_commit_recount = Some(post_tally);
            let mut summary = ArchiveRunSummary::default();
            let copied = io
                .copy_and_verify("ticks", "2026-11-07", "", "", &mut summary)
                .await
                .expect("copied");
            let step =
                recheck_and_drop(&mut io, "ticks", "2026-11-07", "", "", copied, &mut summary)
                    .await;
            assert_eq!(step, PartitionStep::Done, "{label}");
            assert_eq!(summary.dropped, 0, "{label}: drop must be withheld");
            assert_eq!(summary.failed, 1, "{label}: failure must be recorded");
            assert_eq!(
                io.count(|e| *e == Event::Recount),
                2,
                "{label}: both pre-commit and post-commit recounts must run: {:?}",
                io.events
            );
            assert!(
                io.events.contains(&Event::CommitVerified),
                "{label}: commit ran before the second recount"
            );
            assert!(
                io.events
                    .contains(&Event::Failure(ArchiveOutcome::CountMismatch)),
                "{label}: must record ArchiveOutcome::CountMismatch: {:?}",
                io.events
            );
            assert_eq!(
                io.count(|e| matches!(e, Event::Drop { .. })),
                0,
                "{label}: DROP must never execute on post-commit mismatch"
            );
            assert_eq!(
                io.count(|e| matches!(e, Event::Delete(_))),
                0,
                "{label}: S3 upload referenced by committed audit/amend must NEVER be deleted"
            );
        }
    }
}

// 2026-11-23 (PR24a): the frame-counter lead model. Declared last:
// source-scan guards treat everything after the first `#[cfg(test)] mod` as
// test code.
#[cfg(test)]
mod lead_model_tests;
